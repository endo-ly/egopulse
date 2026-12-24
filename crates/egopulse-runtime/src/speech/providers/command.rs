//! One-shot command speech provider (`kind: command`).

use async_trait::async_trait;
use egopulse_core::error::SpeechError;
use egopulse_core::ports::speech::{
    MAX_AUDIO_BYTES, ResolvedVoice, SpeechSynthesizer, SynthesisRequest, SynthesizedAudio,
};
use egopulse_core::speech::media::audio_format_for_bytes;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

use super::super::process::{
    STDERR_TAIL_BYTES, drain_to_end, read_limited, read_output_file_limited, read_stderr_tail,
    spawn_group, with_deadline,
};
use super::voice_argument;

/// Placeholder naming a voice model file argument.
const VOICE_FILE_PLACEHOLDER: &str = "{voice_file}";
/// Placeholder naming whichever voice argument the provider expects.
const VOICE_PLACEHOLDER: &str = "{voice}";
/// Placeholder naming the output file path argument.
const OUTPUT_FILE_PLACEHOLDER: &str = "{output_file}";
/// Placeholder naming the synthesized text argument.
const TEXT_PLACEHOLDER: &str = "{text}";
/// Placeholder naming the previous chunk's audio file argument.
const PREV_AUDIO_FILE_PLACEHOLDER: &str = "{prev_audio_file}";
/// Placeholder naming the previous chunk's text argument.
const PREV_TEXT_PLACEHOLDER: &str = "{prev_text}";

/// Synthesizes speech by running a one-shot command per chunk.
///
/// Arguments may contain `{voice_file}`, `{voice}`, `{output_file}`,
/// `{text}`, `{prev_audio_file}`, and `{prev_text}` placeholders (expanded
/// in a single pass). Arguments containing a previous-chunk placeholder
/// are dropped entirely when no continuation is available, so a flag/value
/// pair such as `--original-audio={prev_audio_file}` applies only from the
/// second chunk on. Without a `{text}` placeholder the text is written to
/// the command's stdin instead.
pub(crate) struct CommandSynthesizer {
    command: Vec<String>,
    timeout_secs: u64,
}

impl CommandSynthesizer {
    /// Creates a command synthesizer from its provider configuration fields.
    pub(crate) fn new(command: Vec<String>, timeout_secs: u64) -> Self {
        Self {
            command,
            timeout_secs,
        }
    }
}

/// Expands placeholders in `args` in a single left-to-right pass.
///
/// Replacement values are never rescanned, so text that itself contains a
/// placeholder-looking substring cannot trigger a second expansion.
/// Unknown placeholders are left untouched.
fn expand_args(args: &[String], replacements: &[(&str, String)]) -> Vec<String> {
    args.iter()
        .map(|arg| expand_arg(arg, replacements))
        .collect()
}

fn expand_arg(arg: &str, replacements: &[(&str, String)]) -> String {
    let mut expanded = String::with_capacity(arg.len());
    let mut rest = arg;
    while let Some(open) = rest.find('{') {
        let Some(close_offset) = rest[open..].find('}') else {
            break;
        };
        let close = open + close_offset;
        let placeholder = &rest[open..=close];
        let Some((_, value)) = replacements.iter().find(|(name, _)| *name == placeholder) else {
            expanded.push_str(&rest[..=open]);
            rest = &rest[open + 1..];
            continue;
        };
        expanded.push_str(&rest[..open]);
        expanded.push_str(value);
        rest = &rest[close + 1..];
    }
    expanded.push_str(rest);
    expanded
}

fn contains_placeholder(args: &[String], placeholder: &str) -> bool {
    args.iter().any(|arg| arg.contains(placeholder))
}

#[async_trait]
impl SpeechSynthesizer for CommandSynthesizer {
    fn supports_continuation(&self) -> bool {
        contains_placeholder(&self.command, PREV_AUDIO_FILE_PLACEHOLDER)
            || contains_placeholder(&self.command, PREV_TEXT_PLACEHOLDER)
    }

    async fn synthesize(
        &self,
        req: SynthesisRequest,
        cancel: CancellationToken,
    ) -> Result<SynthesizedAudio, SpeechError> {
        if cancel.is_cancelled() {
            return Err(SpeechError::Cancelled);
        }
        let voice_arg = voice_argument(&req.voice)?;
        let uses_voice_file = contains_placeholder(&self.command, VOICE_FILE_PLACEHOLDER);
        if uses_voice_file && matches!(req.voice, ResolvedVoice::Preset(_)) {
            return Err(SpeechError::ProviderFailed(
                "{voice_file} requires a voice file, but the resolved voice is a preset"
                    .to_string(),
            ));
        }
        let uses_output_file = contains_placeholder(&self.command, OUTPUT_FILE_PLACEHOLDER);
        let uses_text = contains_placeholder(&self.command, TEXT_PLACEHOLDER);

        // The temp file handle stays alive until the output has been read;
        // dropping it removes the file either way.
        let output_temp = if uses_output_file {
            Some(
                tempfile::Builder::new()
                    .prefix("egopulse-tts-")
                    .suffix(".wav")
                    .tempfile()?,
            )
        } else {
            None
        };
        // The previous chunk's audio is materialized as a file for tools
        // that take a continuation recording path; the handle stays alive
        // until the command has finished reading its output.
        let wants_prev = contains_placeholder(&self.command, PREV_AUDIO_FILE_PLACEHOLDER)
            || contains_placeholder(&self.command, PREV_TEXT_PLACEHOLDER);
        let prev_temp = match &req.continuation {
            Some(continuation) if wants_prev => {
                let suffix = format!(".{}", continuation.audio.extension);
                let temp = tempfile::Builder::new()
                    .prefix("egopulse-tts-prev-")
                    .suffix(&suffix)
                    .tempfile()?;
                tokio::fs::write(temp.path(), &continuation.audio.bytes).await?;
                Some(temp)
            }
            _ => None,
        };
        let replacements: Vec<(&str, String)> = vec![
            (VOICE_FILE_PLACEHOLDER, voice_arg.clone()),
            (VOICE_PLACEHOLDER, voice_arg),
            (
                OUTPUT_FILE_PLACEHOLDER,
                output_temp
                    .as_ref()
                    .map(|temp| temp.path().display().to_string())
                    .unwrap_or_default(),
            ),
            (TEXT_PLACEHOLDER, req.text.clone()),
            (
                PREV_AUDIO_FILE_PLACEHOLDER,
                prev_temp
                    .as_ref()
                    .map(|temp| temp.path().display().to_string())
                    .unwrap_or_default(),
            ),
            (
                PREV_TEXT_PLACEHOLDER,
                req.continuation
                    .as_ref()
                    .map(|continuation| continuation.text.clone())
                    .unwrap_or_default(),
            ),
        ];
        let effective_command: Vec<String> = if req.continuation.is_none() {
            self.command
                .iter()
                .filter(|arg| {
                    !arg.contains(PREV_AUDIO_FILE_PLACEHOLDER)
                        && !arg.contains(PREV_TEXT_PLACEHOLDER)
                })
                .cloned()
                .collect()
        } else {
            self.command.clone()
        };
        let argv = expand_args(&effective_command, &replacements);

        let mut child = spawn_group(&argv, !uses_text)?;
        let mut stdin_pipe = child.take_stdin();
        let mut stdout_pipe = child.take_stdout();
        let mut stderr_pipe = child.take_stderr();
        let stdin_text = req.text;

        // One future joined together: dropping it (timeout / cancel) drops
        // the child, whose Drop kills the process group.
        let work = async move {
            let stdin_fut = async move {
                if let Some(mut stdin) = stdin_pipe.take() {
                    // A child that exits without reading stdin surfaces here
                    // as BrokenPipe; the exit status decides success.
                    let _ = stdin.write_all(stdin_text.as_bytes()).await;
                    let _ = stdin.shutdown().await;
                }
            };
            let stdout_fut = async move {
                match stdout_pipe.take() {
                    Some(mut stdout) if uses_output_file => {
                        drain_to_end(&mut stdout).await;
                        Ok(Vec::new())
                    }
                    Some(mut stdout) => read_limited(&mut stdout, MAX_AUDIO_BYTES).await,
                    None => Err(SpeechError::ProviderFailed(
                        "speech command stdout was not piped".to_string(),
                    )),
                }
            };
            let stderr_fut = async move {
                match stderr_pipe.take() {
                    Some(stderr) => read_stderr_tail(stderr, STDERR_TAIL_BYTES).await,
                    None => Vec::new(),
                }
            };
            let (_, stdout_result, stderr, status_result) =
                tokio::join!(stdin_fut, stdout_fut, stderr_fut, child.wait());
            Ok::<_, SpeechError>((status_result, stdout_result, stderr))
        };
        let (status_result, stdout_result, stderr) =
            with_deadline(work, &cancel, self.timeout_secs).await?;

        // An oversized stdout stops the reader early, so the child may die
        // on SIGPIPE; that must not mask the size error as a status error.
        let stdout_result = match stdout_result {
            Err(error @ SpeechError::PayloadTooLarge { .. }) => return Err(error),
            other => other,
        };
        let status = status_result?;
        if !status.success() {
            let detail = String::from_utf8_lossy(&stderr);
            let detail = detail.trim();
            let message = if detail.is_empty() {
                format!("speech command exited with status {status}")
            } else {
                format!("speech command exited with status {status}: {detail}")
            };
            return Err(SpeechError::ProviderFailed(message));
        }

        let bytes = if let Some(temp) = &output_temp {
            read_output_file_limited(temp.path(), MAX_AUDIO_BYTES).await?
        } else {
            stdout_result?
        };
        let (extension, mime_type) = audio_format_for_bytes(&bytes).ok_or_else(|| {
            SpeechError::ProviderFailed(
                "speech command output is not a recognized audio format".to_string(),
            )
        })?;
        Ok(SynthesizedAudio {
            bytes,
            mime_type: mime_type.to_string(),
            extension: extension.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    use crate::speech::providers::test_support;

    #[test]
    fn expand_args_is_single_pass() {
        // Arrange
        let args = vec![
            "--voice={voice_file}".to_string(),
            "say {text}".to_string(),
            "{unknown}".to_string(),
        ];
        let replacements: Vec<(&str, String)> = vec![
            ("{voice_file}", "/v/model.gguf".to_string()),
            ("{text}", "literal {voice_file} and {text}".to_string()),
        ];

        // Act
        let expanded = expand_args(&args, &replacements);

        // Assert: inserted text is not rescanned for placeholders.
        assert_eq!(expanded[0], "--voice=/v/model.gguf");
        assert_eq!(expanded[1], "say literal {voice_file} and {text}");
        assert_eq!(expanded[2], "{unknown}");
    }

    fn wav_header() -> Vec<u8> {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&36u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes
    }

    fn fake_tts_script(dir: &Path, body: &str) -> PathBuf {
        test_support::write_script(dir, "fake-tts.sh", &format!("{body}\n"))
    }

    fn sh_command(script: &Path, args: &[&str]) -> Vec<String> {
        let mut command = vec!["sh".to_string(), script.display().to_string()];
        command.extend(args.iter().map(|arg| (*arg).to_string()));
        command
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
    async fn command_synthesizer_produces_audio_from_stdout() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let script = fake_tts_script(dir.path(), "printf 'RIFF\\044\\000\\000\\000WAVEfmt '");
        let synthesizer = CommandSynthesizer::new(sh_command(&script, &[]), 10);

        // Act
        let audio = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap();

        // Assert
        assert_eq!(audio.extension, "wav");
        assert_eq!(audio.mime_type, "audio/wav");
        assert_eq!(&audio.bytes, &wav_header());
    }

    #[tokio::test]
    async fn command_synthesizer_writes_text_to_stdin_concurrently() {
        // Arrange: the script echoes stdin after the WAV header, so the
        // delivered text is part of the asserted output. The payload exceeds
        // a pipe buffer, which deadlocks unless stdin writing and stdout
        // reading progress concurrently.
        let dir = tempfile::tempdir().unwrap();
        let script = fake_tts_script(dir.path(), "printf 'RIFF\\044\\000\\000\\000WAVEfmt '\ncat");
        let synthesizer = CommandSynthesizer::new(sh_command(&script, &["--speak"]), 10);
        let text = "x".repeat(200 * 1024);

        // Act
        let audio = synthesizer
            .synthesize(request(&text), CancellationToken::new())
            .await
            .unwrap();

        // Assert
        assert_eq!(audio.extension, "wav");
        let mut expected = wav_header();
        expected.extend_from_slice(text.as_bytes());
        assert_eq!(audio.bytes, expected);
    }

    #[tokio::test]
    async fn command_synthesizer_writes_output_file() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let script = fake_tts_script(
            dir.path(),
            "printf 'RIFF\\044\\000\\000\\000WAVEfmt ' > \"$2\"",
        );
        let synthesizer =
            CommandSynthesizer::new(sh_command(&script, &["--output", "{output_file}"]), 10);

        // Act
        let audio = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap();

        // Assert
        assert_eq!(audio.extension, "wav");
        assert_eq!(&audio.bytes, &wav_header());
    }

    #[tokio::test]
    async fn command_synthesizer_omits_previous_chunk_args_without_continuation() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("argv.txt");
        let script = fake_tts_script(
            dir.path(),
            &format!(
                "printf '%s\\n' \"$@\" > '{}'\nprintf 'RIFF\\044\\000\\000\\000WAVEfmt '",
                record.display()
            ),
        );
        let synthesizer = CommandSynthesizer::new(
            sh_command(
                &script,
                &[
                    "--prev-audio={prev_audio_file}",
                    "--prev-text={prev_text}",
                    "--text={text}",
                ],
            ),
            10,
        );

        let audio = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(audio.extension, "wav");
        assert_eq!(std::fs::read_to_string(&record).unwrap(), "--text=hello\n");
    }

    #[tokio::test]
    async fn command_synthesizer_expands_previous_chunk_args_with_continuation() {
        use egopulse_core::ports::speech::{ContinuationContext, SynthesizedAudio};

        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("argv.txt");
        let script = fake_tts_script(
            dir.path(),
            &format!(
                "printf '%s\\n' \"$@\" > '{}'\ncat \"$1\" > /dev/null\nprintf 'RIFF\\044\\000\\000\\000WAVEfmt '",
                record.display()
            ),
        );
        let synthesizer = CommandSynthesizer::new(
            sh_command(
                &script,
                &[
                    "{prev_audio_file}",
                    "--prev-text={prev_text}",
                    "--text={text}",
                ],
            ),
            10,
        );
        let mut req = request("again");
        req.continuation = Some(ContinuationContext {
            text: "previous".to_string(),
            audio: SynthesizedAudio {
                bytes: wav_header(),
                mime_type: "audio/wav".to_string(),
                extension: "wav".to_string(),
            },
        });

        let audio = synthesizer
            .synthesize(req, CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(audio.extension, "wav");
        let recorded = std::fs::read_to_string(&record).unwrap();
        let lines: Vec<&str> = recorded.lines().collect();
        assert_eq!(lines.len(), 3, "recorded argv: {recorded}");
        assert!(lines[0].ends_with(".wav"), "prev audio arg: {}", lines[0]);
        assert_eq!(lines[1], "--prev-text=previous");
        assert_eq!(lines[2], "--text=again");
    }

    #[tokio::test]
    async fn command_synthesizer_tolerates_large_stderr() {
        // Arrange: several hundred KiB of stderr must not deadlock on a
        // full pipe while the child runs.
        let dir = tempfile::tempdir().unwrap();
        let script = fake_tts_script(
            dir.path(),
            "i=0\nwhile [ $i -lt 6000 ]; do printf 'diagnostic line with padding\\n' >&2; i=$((i+1)); done\nprintf 'RIFF\\044\\000\\000\\000WAVEfmt '",
        );
        let synthesizer = CommandSynthesizer::new(sh_command(&script, &[]), 10);

        // Act
        let audio = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap();

        // Assert
        assert_eq!(audio.extension, "wav");
    }

    #[tokio::test]
    async fn command_synthesizer_reports_nonzero_exit_with_stderr_tail() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let script = fake_tts_script(dir.path(), "printf 'boom happened' >&2\nexit 3");
        let synthesizer = CommandSynthesizer::new(sh_command(&script, &[]), 10);

        // Act
        let error = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();

        // Assert
        match error {
            SpeechError::ProviderFailed(message) => {
                assert!(message.contains("boom happened"), "{message}");
            }
            other => panic!("expected ProviderFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn command_synthesizer_ignores_broken_pipe_when_child_exits_early() {
        // Arrange: payload exceeds the pipe buffer, the child never reads
        // stdin and exits successfully after writing audio.
        let dir = tempfile::tempdir().unwrap();
        let script = fake_tts_script(dir.path(), "printf 'RIFF\\044\\000\\000\\000WAVEfmt '");
        let synthesizer = CommandSynthesizer::new(sh_command(&script, &[]), 10);
        let long_text = "x".repeat(1024 * 1024);

        // Act
        let audio = synthesizer
            .synthesize(request(&long_text), CancellationToken::new())
            .await
            .unwrap();

        // Assert
        assert_eq!(audio.extension, "wav");
    }

    #[tokio::test]
    async fn command_synthesizer_rejects_oversized_stdout_as_payload_too_large() {
        // Arrange: the child writes one byte past the limit.
        let dir = tempfile::tempdir().unwrap();
        let script = fake_tts_script(
            dir.path(),
            &format!("head -c {} /dev/zero", MAX_AUDIO_BYTES + 1),
        );
        let synthesizer = CommandSynthesizer::new(sh_command(&script, &[]), 10);

        // Act
        let error = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();

        // Assert
        assert!(
            matches!(error, SpeechError::PayloadTooLarge { .. }),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn command_synthesizer_rejects_voice_file_placeholder_for_preset() {
        // Arrange
        let synthesizer = CommandSynthesizer::new(
            vec![
                "tts".to_string(),
                "--voice".to_string(),
                VOICE_FILE_PLACEHOLDER.to_string(),
            ],
            10,
        );

        // Act
        let error = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();

        // Assert
        assert!(matches!(error, SpeechError::ProviderFailed(_)), "{error:?}");
    }

    #[tokio::test]
    async fn command_synthesizer_requires_existing_voice_file() {
        // Arrange
        let synthesizer =
            CommandSynthesizer::new(vec!["tts".to_string(), VOICE_PLACEHOLDER.to_string()], 10);
        let mut req = request("hello");
        req.voice = ResolvedVoice::File(PathBuf::from("/nonexistent/voice.gguf"));

        // Act
        let error = synthesizer
            .synthesize(req, CancellationToken::new())
            .await
            .unwrap_err();

        // Assert
        assert!(
            matches!(error, SpeechError::VoiceFileNotFound { .. }),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn command_synthesizer_rejects_unrecognized_output() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let script = fake_tts_script(dir.path(), "printf 'not audio at all'");
        let synthesizer = CommandSynthesizer::new(sh_command(&script, &[]), 10);

        // Act
        let error = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();

        // Assert
        assert!(matches!(error, SpeechError::ProviderFailed(_)), "{error:?}");
    }

    #[tokio::test]
    async fn command_synthesizer_timeout_kills_process_group() {
        // Arrange: the script spawns a grandchild that records its PID and
        // then sleeps; a timeout must kill the whole group, not just the
        // direct child.
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let script = fake_tts_script(
            dir.path(),
            &format!("sleep 60 & echo $! > {}; wait", pid_file.display()),
        );
        let synthesizer = CommandSynthesizer::new(sh_command(&script, &[]), 1);

        // Act
        let error = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();

        // Assert
        assert!(matches!(error, SpeechError::Timeout { .. }), "{error:?}");
        test_support::assert_pid_gone(&pid_file).await;
    }

    #[tokio::test]
    async fn command_synthesizer_cancel_kills_process_group() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let script = fake_tts_script(
            dir.path(),
            &format!("sleep 60 & echo $! > {}; wait", pid_file.display()),
        );
        let synthesizer = CommandSynthesizer::new(sh_command(&script, &[]), 60);
        let cancel = CancellationToken::new();
        let canceller = cancel.clone();
        let canceller_pid_file = pid_file.clone();
        tokio::spawn(async move {
            test_support::wait_for_file(&canceller_pid_file).await;
            canceller.cancel();
        });

        // Act
        let error = synthesizer
            .synthesize(request("hello"), cancel)
            .await
            .unwrap_err();

        // Assert
        assert!(matches!(error, SpeechError::Cancelled), "{error:?}");
        test_support::assert_pid_gone(&pid_file).await;
    }
}
