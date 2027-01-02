//! Resident worker speech provider (`kind: worker`).
//!
//! A single JSON-Lines worker process is spawned lazily and addressed one
//! request at a time under a mutex. Any transport failure (timeout,
//! cancellation, protocol error, EOF) discards the worker; the next
//! request spawns a fresh one. A worker that reported `{"ok": false}` is
//! the one case kept alive, because that is a well-formed response.

use std::path::Path;
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use egopulse_core::error::SpeechError;
use egopulse_core::ports::speech::{
    MAX_AUDIO_BYTES, SpeechSynthesizer, SynthesisRequest, SynthesizedAudio,
};
use egopulse_core::speech::media::{AUDIO_MEDIA_TYPES, audio_format_for_bytes};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::{CancellationToken, DropGuard};

use super::super::process::{
    GroupChild, read_output_file_limited, spawn_group, spawn_stderr_drain,
};
use super::voice_argument;

/// Maximum length of one JSON-Lines message in either direction.
const MAX_LINE_BYTES: usize = 64 * 1024;

/// One running worker process plus its framed stdio.
struct RunningWorker {
    child: GroupChild,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    last_used: Instant,
}

/// State shared between the synthesizer, in-flight requests, and the idle
/// watcher.
struct WorkerInner {
    state: AsyncMutex<Option<RunningWorker>>,
    shutdown: CancellationToken,
    watcher_once: Once,
}

/// Synthesizes speech through a resident worker process.
pub(crate) struct WorkerSynthesizer {
    command: Vec<String>,
    idle_timeout_secs: u64,
    timeout_secs: u64,
    inner: Arc<WorkerInner>,
    _shutdown_guard: DropGuard,
}

impl WorkerSynthesizer {
    /// Creates a worker synthesizer. The worker process is spawned lazily
    /// on the first request.
    pub(crate) fn new(command: Vec<String>, idle_timeout_secs: u64, timeout_secs: u64) -> Self {
        let inner = Arc::new(WorkerInner {
            state: AsyncMutex::new(None),
            shutdown: CancellationToken::new(),
            watcher_once: Once::new(),
        });
        let shutdown_guard = inner.shutdown.clone().drop_guard();
        Self {
            command,
            idle_timeout_secs,
            timeout_secs,
            inner,
            _shutdown_guard: shutdown_guard,
        }
    }

    /// Starts the idle watcher once, on first use (inside a runtime).
    fn ensure_watcher(&self) {
        let weak = Arc::downgrade(&self.inner);
        let shutdown = self.inner.shutdown.clone();
        let idle = Duration::from_secs(self.idle_timeout_secs);
        self.inner.watcher_once.call_once(move || {
            tokio::spawn(async move {
                let mut wait = idle;
                loop {
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => break,
                        _ = tokio::time::sleep(wait) => {}
                    }
                    let Some(inner) = weak.upgrade() else {
                        break;
                    };
                    // A busy or absent worker cannot expire sooner than one
                    // full idle period from now.
                    wait = idle;
                    let Ok(mut state) = inner.state.try_lock() else {
                        continue;
                    };
                    let Some(mut worker) = state.take() else {
                        continue;
                    };
                    let remaining = idle.saturating_sub(worker.last_used.elapsed());
                    if remaining.is_zero() {
                        worker.child.kill_and_reap().await;
                    } else {
                        wait = remaining;
                        *state = Some(worker);
                    }
                }
            });
        });
    }

    fn spawn_worker(&self) -> Result<RunningWorker, SpeechError> {
        let mut child = spawn_group(&self.command, true)?;
        let stdin = child.take_stdin().ok_or_else(|| {
            SpeechError::ProviderFailed("speech worker stdin was not piped".to_string())
        })?;
        let stdout = child.take_stdout().ok_or_else(|| {
            SpeechError::ProviderFailed("speech worker stdout was not piped".to_string())
        })?;
        if let Some(stderr) = child.take_stderr() {
            spawn_stderr_drain(stderr);
        }
        Ok(RunningWorker {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            last_used: Instant::now(),
        })
    }

    fn shutdown_error() -> SpeechError {
        SpeechError::ProviderFailed("speech worker synthesizer is shut down".to_string())
    }
}

#[derive(Deserialize)]
struct WorkerResponse {
    ok: bool,
    path: Option<String>,
    mime_type: Option<String>,
    error: Option<String>,
}

fn invalid_response(detail: &str) -> SpeechError {
    SpeechError::InvalidWorkerResponse(detail.to_string())
}

/// Sends one request line and validates the single response line.
///
/// Covers reading the line, parsing it, rejecting buffered trailing data,
/// and checking a reported `path` against the requested one. A well-formed
/// `{"ok":false}` response is returned normally so the worker stays usable.
async fn round_trip(
    worker: &mut RunningWorker,
    request_line: &[u8],
    expected_path: &Path,
) -> Result<WorkerResponse, SpeechError> {
    worker.stdin.write_all(request_line).await?;
    worker.stdin.flush().await?;
    let line = read_worker_line(&mut worker.stdout).await?;
    if !worker.stdout.buffer().is_empty() {
        return Err(invalid_response(
            "worker returned more than one response line",
        ));
    }
    let response: WorkerResponse = serde_json::from_str(&line)
        .map_err(|_| invalid_response("worker response is not valid JSON"))?;
    if response.ok
        && let Some(reported) = &response.path
        && !paths_match(expected_path, Path::new(reported))
    {
        return Err(invalid_response(
            "worker output path does not match the requested path",
        ));
    }
    Ok(response)
}

/// Reads one newline-terminated line, failing as soon as it exceeds
/// [`MAX_LINE_BYTES`] instead of draining an unbounded stream.
async fn read_worker_line(reader: &mut BufReader<ChildStdout>) -> Result<String, SpeechError> {
    let mut line: Vec<u8> = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Err(invalid_response("worker closed the connection"));
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(available.len(), |index| index + 1);
        line.extend_from_slice(&available[..take]);
        if line.len() > MAX_LINE_BYTES {
            return Err(invalid_response(&format!(
                "worker response line exceeds {MAX_LINE_BYTES} bytes"
            )));
        }
        reader.consume(take);
        if newline.is_some() {
            return String::from_utf8(line)
                .map_err(|_| invalid_response("worker response is not valid UTF-8"));
        }
    }
}

fn paths_match(expected: &Path, reported: &Path) -> bool {
    match (expected.canonicalize(), reported.canonicalize()) {
        (Ok(expected), Ok(reported)) => expected == reported,
        _ => false,
    }
}

/// Resolves the `(extension, mime_type)` for worker output.
///
/// A declared MIME type must be registered and must not contradict the
/// detected format; the detected format wins, falling back to the declared
/// one when the bytes carry no recognizable signature.
fn resolve_audio_format(
    bytes: &[u8],
    claimed_mime_type: Option<&str>,
) -> Result<(String, String), SpeechError> {
    let detected = audio_format_for_bytes(bytes);
    let claimed = match claimed_mime_type {
        Some(claimed) => Some(
            AUDIO_MEDIA_TYPES
                .iter()
                .find(|(_, known)| known.eq_ignore_ascii_case(claimed))
                .copied()
                .ok_or_else(|| invalid_response("worker declared an unregistered mime_type"))?,
        ),
        None => None,
    };
    if let (Some((_, claimed_mime)), Some((_, detected_mime))) = (claimed, detected)
        && !claimed_mime.eq_ignore_ascii_case(detected_mime)
    {
        return Err(invalid_response(
            "worker declared mime_type does not match the audio bytes",
        ));
    }
    match detected.or(claimed) {
        Some((extension, mime_type)) => Ok((extension.to_string(), mime_type.to_string())),
        None => Err(SpeechError::ProviderFailed(
            "speech worker output is not a recognized audio format".to_string(),
        )),
    }
}

#[async_trait]
impl SpeechSynthesizer for WorkerSynthesizer {
    fn supports_continuation(&self) -> bool {
        true
    }

    async fn synthesize(
        &self,
        req: SynthesisRequest,
        cancel: CancellationToken,
    ) -> Result<SynthesizedAudio, SpeechError> {
        if self.inner.shutdown.is_cancelled() {
            return Err(Self::shutdown_error());
        }
        if cancel.is_cancelled() {
            return Err(SpeechError::Cancelled);
        }
        let voice_arg = voice_argument(&req.voice)?;
        let output_temp = tempfile::Builder::new()
            .prefix("egopulse-tts-")
            .suffix(".wav")
            .tempfile()?;
        // The previous chunk's audio is materialized as a file the worker
        // can read as continuation context; the handle stays alive until
        // the response has been consumed.
        let prev_temp = match &req.continuation {
            Some(continuation) => {
                let suffix = format!(".{}", continuation.audio.extension);
                let temp = tempfile::Builder::new()
                    .prefix("egopulse-tts-prev-")
                    .suffix(&suffix)
                    .tempfile()?;
                tokio::fs::write(temp.path(), &continuation.audio.bytes).await?;
                Some(temp)
            }
            None => None,
        };
        let mut request_value = serde_json::json!({
            "text": req.text,
            "voice": voice_arg,
            "output": output_temp.path().display().to_string(),
            "options": req.options,
        });
        if let (Some(continuation), Some(prev_temp)) = (&req.continuation, &prev_temp) {
            request_value["continuation"] = serde_json::json!({
                "text": continuation.text,
                "audio_path": prev_temp.path().display().to_string(),
            });
        }
        let request_line = format!("{}\n", request_value);
        if request_line.len() > MAX_LINE_BYTES {
            return Err(SpeechError::ProviderFailed(format!(
                "speech worker request exceeds the line limit of {MAX_LINE_BYTES} bytes"
            )));
        }

        self.ensure_watcher();

        // Queueing for the mutex responds to cancellation and shutdown;
        // the synthesis timeout below applies only once the request runs.
        let mut lock = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(SpeechError::Cancelled),
            _ = self.inner.shutdown.cancelled() => return Err(Self::shutdown_error()),
            acquired = self.inner.state.lock() => acquired,
        };

        // Take the worker out so a failed request cannot leave a
        // desynchronized stream behind; it is put back only after a
        // well-formed response. Dropping this future drops the worker,
        // whose Drop kills its process group.
        let mut worker = match lock.take() {
            Some(mut existing) => {
                if matches!(existing.child.try_wait(), Ok(Some(_)) | Err(_)) {
                    existing.child.kill_and_reap().await;
                    self.spawn_worker()?
                } else {
                    existing
                }
            }
            None => self.spawn_worker()?,
        };

        let timeout = Duration::from_secs(self.timeout_secs);
        let work = round_trip(&mut worker, request_line.as_bytes(), output_temp.path());
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                worker.child.kill_and_reap().await;
                return Err(SpeechError::Cancelled);
            }
            _ = self.inner.shutdown.cancelled() => {
                worker.child.kill_and_reap().await;
                return Err(Self::shutdown_error());
            }
            _ = tokio::time::sleep(timeout) => {
                worker.child.kill_and_reap().await;
                return Err(SpeechError::Timeout {
                    timeout_secs: self.timeout_secs,
                });
            }
            result = work => match result {
                Ok(response) => response,
                Err(error) => {
                    worker.child.kill_and_reap().await;
                    return Err(error);
                }
            },
        };

        worker.last_used = Instant::now();
        *lock = Some(worker);

        if !response.ok {
            // A well-formed failure keeps the protocol synchronized.
            let detail = response
                .error
                .as_deref()
                .map(str::trim)
                .filter(|detail| !detail.is_empty())
                .unwrap_or("worker reported a synthesis failure");
            return Err(SpeechError::ProviderFailed(format!(
                "speech worker failed: {}",
                truncate(detail, 256)
            )));
        }

        // Reopen by path: the worker may have replaced the file via rename.
        // `O_NOFOLLOW` in the reader rejects a symlink swap.
        let bytes = read_output_file_limited(output_temp.path(), MAX_AUDIO_BYTES).await?;
        if bytes.is_empty() {
            return Err(SpeechError::ProviderFailed(
                "speech worker produced empty audio".to_string(),
            ));
        }
        let (extension, mime_type) = resolve_audio_format(&bytes, response.mime_type.as_deref())?;
        Ok(SynthesizedAudio {
            bytes,
            mime_type,
            extension,
        })
    }

    async fn shutdown(&self) {
        self.inner.shutdown.cancel();
        // An in-flight request observes the cancelled token, kills the
        // worker, and releases the lock promptly, so acquiring it here
        // cannot queue behind a long synthesis.
        let mut lock = self.inner.state.lock().await;
        if let Some(mut worker) = lock.take() {
            worker.child.kill_and_reap().await;
        }
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use egopulse_core::error::SpeechError;
    use egopulse_core::ports::speech::{ResolvedVoice, SpeechSynthesizer, SynthesisRequest};
    use tokio_util::sync::CancellationToken;

    use super::WorkerSynthesizer;
    use crate::speech::providers::test_support;

    const WORKER_SCRIPT: &str = r#"import json
import os
import sys
import time

mode = sys.argv[1]
pidfile = sys.argv[2]
extra = sys.argv[3] if len(sys.argv) > 3 else ""
open(pidfile, "w").write(str(os.getpid()))
WAV = b"RIFF$\x00\x00\x00WAVEfmt "

if mode == "crash_first" and not os.path.exists(extra):
    open(extra, "w").write("x")
    sys.exit(1)

for line in sys.stdin:
    open(pidfile + ".seen", "w").write("x")
    req = json.loads(line)
    slow = mode == "slow" or (
        mode == "slow_once" and not os.path.exists(extra)
    )
    if slow:
        if extra:
            open(extra, "w").write("x")
        time.sleep(60)
    if mode == "fail":
        print(json.dumps({"ok": False, "error": "synthesis exploded"}), flush=True)
        continue
    if mode == "continuation":
        cont = req.get("continuation") or {}
        data = open(cont.get("audio_path", ""), "rb").read() if cont else b""
        open(extra, "w").write(json.dumps({"text": cont.get("text"), "audio": list(data)}))
    if mode == "bigline":
        sys.stdout.write("x" * 70000 + "\n")
        sys.stdout.flush()
        time.sleep(60)
        continue
    payload = WAV
    if mode == "rename_replace":
        with open(req["output"] + ".tmp", "wb") as fh:
            fh.write(payload)
        os.rename(req["output"] + ".tmp", req["output"])
    elif mode == "badpath":
        with open(req["output"], "wb") as fh:
            fh.write(payload)
        print(json.dumps({"ok": True, "path": "/etc/passwd", "mime_type": "audio/wav"}), flush=True)
        continue
    elif mode == "badmime":
        with open(req["output"], "wb") as fh:
            fh.write(payload)
        print(json.dumps({"ok": True, "path": req["output"], "mime_type": "audio/mpeg"}), flush=True)
        continue
    elif mode == "unknownmime":
        with open(req["output"], "wb") as fh:
            fh.write(payload)
        print(json.dumps({"ok": True, "path": req["output"], "mime_type": "application/x-bogus"}), flush=True)
        continue
    elif mode == "extraline":
        with open(req["output"], "wb") as fh:
            fh.write(payload)
        line = json.dumps({"ok": True, "path": req["output"], "mime_type": "audio/wav"})
        sys.stdout.write(line + "\n" + line + "\n")
        sys.stdout.flush()
        continue
    elif mode == "fifo":
        os.unlink(req["output"])
        os.mkfifo(req["output"])
        print(json.dumps({"ok": True, "path": req["output"], "mime_type": "audio/wav"}), flush=True)
        continue
    elif mode == "symlink":
        os.unlink(req["output"])
        os.symlink("/etc/passwd", req["output"])
        print(json.dumps({"ok": True, "path": req["output"], "mime_type": "audio/wav"}), flush=True)
        continue
    else:
        with open(req["output"], "wb") as fh:
            fh.write(payload)
    print(json.dumps({"ok": True, "path": req["output"], "mime_type": "audio/wav"}), flush=True)
"#;

    struct Fixture {
        _dir: tempfile::TempDir,
        script: PathBuf,
        pidfile: PathBuf,
        extra: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let script = test_support::write_script(dir.path(), "fake-worker.py", WORKER_SCRIPT);
            let pidfile = dir.path().join("worker.pid");
            let extra = dir.path().join("extra");
            Self {
                _dir: dir,
                script,
                pidfile,
                extra,
            }
        }

        fn synthesizer(&self, mode: &str, idle_secs: u64, timeout_secs: u64) -> WorkerSynthesizer {
            WorkerSynthesizer::new(
                vec![
                    "python3".to_string(),
                    self.script.display().to_string(),
                    mode.to_string(),
                    self.pidfile.display().to_string(),
                    self.extra.display().to_string(),
                ],
                idle_secs,
                timeout_secs,
            )
        }

        fn seen_path(&self) -> PathBuf {
            let mut name = self.pidfile.clone().into_os_string();
            name.push(".seen");
            PathBuf::from(name)
        }

        async fn wait_for_file(&self, path: &Path) {
            test_support::wait_for_file(path).await;
        }

        fn recorded_pid(&self) -> i32 {
            std::fs::read_to_string(&self.pidfile)
                .unwrap()
                .trim()
                .parse()
                .unwrap()
        }

        async fn assert_pid_gone(&self) {
            test_support::assert_pid_gone(&self.pidfile).await;
        }
    }

    fn request(text: &str) -> SynthesisRequest {
        SynthesisRequest {
            text: text.to_string(),
            voice: ResolvedVoice::Preset("alloy".to_string()),
            options: BTreeMap::new(),
            continuation: None,
        }
    }

    #[tokio::test]
    async fn worker_request_includes_continuation_context() {
        use egopulse_core::ports::speech::{ContinuationContext, SynthesizedAudio};

        let fixture = Fixture::new();
        let synthesizer = fixture.synthesizer("continuation", 300, 10);
        let mut req = request("again");
        req.continuation = Some(ContinuationContext {
            text: "previous".to_string(),
            audio: SynthesizedAudio {
                bytes: vec![1, 2, 3],
                mime_type: "audio/wav".to_string(),
                extension: "wav".to_string(),
            },
        });

        let audio = synthesizer
            .synthesize(req, CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(audio.extension, "wav");
        let seen: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&fixture.extra).unwrap()).unwrap();
        assert_eq!(seen["text"], "previous");
        assert_eq!(seen["audio"], serde_json::json!([1, 2, 3]));
        synthesizer.shutdown().await;
    }

    #[tokio::test]
    async fn worker_synthesizes_and_reuses_process() {
        // Arrange
        let fixture = Fixture::new();
        let synthesizer = fixture.synthesizer("ok", 300, 10);

        // Act
        let first = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap();
        let pid_after_first = fixture.recorded_pid();
        let second = synthesizer
            .synthesize(request("again"), CancellationToken::new())
            .await
            .unwrap();

        // Assert
        assert_eq!(first.extension, "wav");
        assert_eq!(second.extension, "wav");
        assert_eq!(fixture.recorded_pid(), pid_after_first);
        synthesizer.shutdown().await;
    }

    #[tokio::test]
    async fn worker_rename_replaced_output_is_read_by_path() {
        // Arrange
        let fixture = Fixture::new();
        let synthesizer = fixture.synthesizer("rename_replace", 300, 10);

        // Act
        let audio = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap();

        // Assert
        assert_eq!(audio.extension, "wav");
        synthesizer.shutdown().await;
    }

    #[tokio::test]
    async fn worker_failure_response_keeps_worker_alive() {
        // Arrange
        let fixture = Fixture::new();
        let synthesizer = fixture.synthesizer("fail", 300, 10);

        // Act
        let error = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();
        let pid_after_failure = fixture.recorded_pid();
        let second_error = synthesizer
            .synthesize(request("again"), CancellationToken::new())
            .await
            .unwrap_err();

        // Assert
        assert!(matches!(error, SpeechError::ProviderFailed(_)), "{error:?}");
        assert!(matches!(second_error, SpeechError::ProviderFailed(_)));
        assert_eq!(fixture.recorded_pid(), pid_after_failure);
        synthesizer.shutdown().await;
    }

    #[tokio::test]
    async fn worker_rejects_escaping_output_path() {
        // Arrange
        let fixture = Fixture::new();
        let synthesizer = fixture.synthesizer("badpath", 300, 10);

        // Act
        let error = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();

        // Assert
        assert!(
            matches!(error, SpeechError::InvalidWorkerResponse(_)),
            "{error:?}"
        );
        fixture.assert_pid_gone().await;
    }

    #[tokio::test]
    async fn worker_rejects_extra_response_line_and_kills_worker() {
        // Arrange
        let fixture = Fixture::new();
        let synthesizer = fixture.synthesizer("extraline", 300, 10);

        // Act
        let error = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();

        // Assert: a second buffered line would desynchronize the stream.
        assert!(
            matches!(error, SpeechError::InvalidWorkerResponse(_)),
            "{error:?}"
        );
        fixture.assert_pid_gone().await;
    }

    #[tokio::test]
    async fn worker_rejects_mismatched_and_unknown_mime_type() {
        // Arrange
        let fixture = Fixture::new();
        let mismatched = fixture.synthesizer("badmime", 300, 10);
        let unknown = fixture.synthesizer("unknownmime", 300, 10);

        // Act / Assert
        let error = mismatched
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            matches!(error, SpeechError::InvalidWorkerResponse(_)),
            "{error:?}"
        );
        let error = unknown
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            matches!(error, SpeechError::InvalidWorkerResponse(_)),
            "{error:?}"
        );
        mismatched.shutdown().await;
        unknown.shutdown().await;
    }

    #[tokio::test]
    async fn worker_rejects_symlinked_output() {
        // Arrange
        let fixture = Fixture::new();
        let synthesizer = fixture.synthesizer("symlink", 300, 10);

        // Act
        let error = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();

        // Assert: /etc/passwd content is never returned as audio.
        assert!(
            matches!(
                error,
                SpeechError::ProviderFailed(_) | SpeechError::InvalidWorkerResponse(_)
            ),
            "{error:?}"
        );
        synthesizer.shutdown().await;
    }

    #[tokio::test]
    async fn worker_rejects_fifo_output_without_blocking() {
        // Arrange
        let fixture = Fixture::new();
        let synthesizer = fixture.synthesizer("fifo", 300, 10);

        // Act
        let error = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();

        // Assert: the FIFO is rejected instead of blocking the open.
        assert!(matches!(error, SpeechError::ProviderFailed(_)), "{error:?}");
        synthesizer.shutdown().await;
    }

    #[tokio::test]
    async fn worker_restarts_after_crash() {
        // Arrange: the first spawn exits immediately; the next spawn serves.
        let fixture = Fixture::new();
        let synthesizer = fixture.synthesizer("crash_first", 300, 10);

        // Act
        let first = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await;
        let audio = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap();

        // Assert
        assert!(first.is_err(), "{first:?}");
        assert_eq!(audio.extension, "wav");
        synthesizer.shutdown().await;
    }

    #[tokio::test]
    async fn worker_timeout_kills_the_worker() {
        // Arrange
        let fixture = Fixture::new();
        let synthesizer = fixture.synthesizer("slow", 300, 1);

        // Act
        let error = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();

        // Assert
        assert!(matches!(error, SpeechError::Timeout { .. }), "{error:?}");
        fixture.assert_pid_gone().await;
    }

    #[tokio::test]
    async fn worker_cancel_kills_the_worker() {
        // Arrange
        let fixture = Fixture::new();
        let synthesizer = fixture.synthesizer("slow", 300, 60);
        let cancel = CancellationToken::new();
        let canceller = cancel.clone();
        let seen = fixture.seen_path();
        tokio::spawn(async move {
            test_support::wait_for_file(&seen).await;
            canceller.cancel();
        });

        // Act
        let error = synthesizer
            .synthesize(request("hello"), cancel)
            .await
            .unwrap_err();

        // Assert
        assert!(matches!(error, SpeechError::Cancelled), "{error:?}");
        fixture.assert_pid_gone().await;
    }

    #[tokio::test]
    async fn worker_oversized_response_line_kills_the_worker() {
        // Arrange
        let fixture = Fixture::new();
        let synthesizer = fixture.synthesizer("bigline", 300, 10);

        // Act
        let error = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();

        // Assert
        assert!(
            matches!(error, SpeechError::InvalidWorkerResponse(_)),
            "{error:?}"
        );
        fixture.assert_pid_gone().await;
    }

    #[tokio::test]
    async fn worker_oversized_request_line_is_rejected_before_sending() {
        // Arrange
        let fixture = Fixture::new();
        let synthesizer = fixture.synthesizer("ok", 300, 10);
        let huge_text = "x".repeat(70 * 1024);

        // Act
        let error = synthesizer
            .synthesize(request(&huge_text), CancellationToken::new())
            .await
            .unwrap_err();

        // Assert: no worker was ever spawned for the oversized request.
        assert!(matches!(error, SpeechError::ProviderFailed(_)), "{error:?}");
        assert!(!fixture.pidfile.exists());
    }

    #[tokio::test]
    async fn worker_idle_timeout_stops_the_worker() {
        // Arrange
        let fixture = Fixture::new();
        let synthesizer = fixture.synthesizer("ok", 1, 10);
        synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap();

        // Act / Assert: condition-wait for the idle watcher to stop it.
        fixture.assert_pid_gone().await;
    }

    #[tokio::test]
    async fn worker_shutdown_during_synthesis_stops_promptly() {
        // Arrange
        let fixture = Fixture::new();
        let synthesizer = std::sync::Arc::new(fixture.synthesizer("slow", 300, 60));
        let task_synthesizer = synthesizer.clone();
        let task = tokio::spawn(async move {
            task_synthesizer
                .synthesize(request("hello"), CancellationToken::new())
                .await
        });
        fixture.wait_for_file(&fixture.seen_path()).await;

        // Act
        tokio::time::timeout(Duration::from_secs(2), synthesizer.shutdown())
            .await
            .expect("shutdown returned promptly during synthesis");

        // Assert
        let outcome = task.await.unwrap();
        assert!(outcome.is_err(), "{outcome:?}");
        fixture.assert_pid_gone().await;
    }

    #[tokio::test]
    async fn worker_dropped_request_kills_and_next_request_restarts() {
        // Arrange: first request sleeps in the worker; later requests are fast.
        let fixture = Fixture::new();
        let synthesizer = std::sync::Arc::new(fixture.synthesizer("slow_once", 300, 60));
        let task_synthesizer = synthesizer.clone();
        let task = tokio::spawn(async move {
            task_synthesizer
                .synthesize(request("hello"), CancellationToken::new())
                .await
        });
        fixture.wait_for_file(&fixture.seen_path()).await;
        let first_pid = fixture.recorded_pid();

        // Act: aborting drops the synthesize future mid-response.
        task.abort();
        let _ = task.await;

        // Assert: the desynchronized worker is gone and the next request
        // runs on a fresh process.
        fixture.assert_pid_gone().await;
        let audio = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(audio.extension, "wav");
        assert_ne!(fixture.recorded_pid(), first_pid);
        synthesizer.shutdown().await;
    }

    #[tokio::test]
    async fn worker_synthesize_after_shutdown_fails_without_respawn() {
        // Arrange
        let fixture = Fixture::new();
        let synthesizer = fixture.synthesizer("ok", 300, 10);
        synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap();
        let pid_before = fixture.recorded_pid();
        synthesizer.shutdown().await;

        // Act
        let error = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();

        // Assert
        assert!(matches!(error, SpeechError::ProviderFailed(_)), "{error:?}");
        assert_eq!(fixture.recorded_pid(), pid_before);
    }
}
