//! Shared subprocess handling for the process-based speech providers.

use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use egopulse_core::error::SpeechError;
use process_wrap::tokio::{ChildWrapper, CommandWrap, ProcessGroup};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};

/// How much of a command's stderr tail is retained for error reporting.
pub(crate) const STDERR_TAIL_BYTES: usize = 4 * 1024;

/// A spawned provider process leading its own process group.
pub(crate) struct GroupChild {
    child: Box<dyn ChildWrapper>,
}

/// Spawns `argv` as a process-group leader with piped stdout and stderr, and
/// a piped stdin when `stdin` is set.
///
/// `argv[0]` is the program; the remaining entries are its arguments. An
/// empty `argv` is a provider failure rather than an OS spawn error.
pub(crate) fn spawn_group(argv: &[String], stdin: bool) -> Result<GroupChild, SpeechError> {
    let (program, args) = argv
        .split_first()
        .filter(|(program, _)| !program.trim().is_empty())
        .ok_or_else(|| SpeechError::ProviderFailed("speech command is empty".to_string()))?;
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .stdin(if stdin { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut wrapped = CommandWrap::from(command);
    wrapped.wrap(ProcessGroup::leader());
    Ok(GroupChild {
        child: wrapped.spawn()?,
    })
}

impl GroupChild {
    /// Takes the child's stdin pipe, if any was requested.
    pub(crate) fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin().take()
    }

    /// Takes the child's stdout pipe.
    pub(crate) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout().take()
    }

    /// Takes the child's stderr pipe.
    pub(crate) fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr().take()
    }

    /// Returns the exit status if the direct child has exited.
    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    /// Waits for the direct child to exit and reaps it.
    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait().await
    }

    /// SIGKILLs the whole process group and reaps the leader.
    pub(crate) async fn kill_and_reap(&mut self) {
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
    }
}

impl Drop for GroupChild {
    fn drop(&mut self) {
        // A dropped future cannot run cleanup code, so the group is killed
        // synchronously here. Explicit stop paths use `kill_and_reap`,
        // which also reaps.
        let _ = self.child.start_kill();
    }
}

/// Reads stderr to EOF, retaining only its last `max_bytes` bytes.
pub(crate) async fn read_stderr_tail(mut stderr: ChildStderr, max_bytes: usize) -> Vec<u8> {
    let mut tail: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stderr.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                tail.extend_from_slice(&buf[..read]);
                if tail.len() > max_bytes {
                    tail.drain(..tail.len() - max_bytes);
                }
            }
        }
    }
    tail
}

/// Drains stderr in the background, forwarding chunks to the debug log.
pub(crate) fn spawn_stderr_drain(mut stderr: ChildStderr) {
    tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        loop {
            match stderr.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let text = String::from_utf8_lossy(&buf[..read]);
                    let text = text.trim_end();
                    if !text.is_empty() {
                        tracing::debug!(stderr = %text, "speech worker stderr");
                    }
                }
            }
        }
    });
}

/// Reads a stream to completion, failing once more than `max_bytes` arrive.
pub(crate) async fn read_limited<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Vec<u8>, SpeechError> {
    let mut bytes = Vec::new();
    reader
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > max_bytes {
        return Err(SpeechError::PayloadTooLarge { max_bytes });
    }
    Ok(bytes)
}

/// Reads a provider-written output file, bounded by `max_bytes`.
///
/// `O_NOFOLLOW` rejects a symlink swap and `O_NONBLOCK` keeps a FIFO swap
/// from blocking the open; non-regular files are then rejected outright.
pub(crate) async fn read_output_file_limited(
    path: &Path,
    max_bytes: usize,
) -> Result<Vec<u8>, SpeechError> {
    let mut file = tokio::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .await
        .map_err(|error| {
            if error.raw_os_error() == Some(libc::ELOOP) {
                SpeechError::ProviderFailed("speech provider output is a symbolic link".to_string())
            } else {
                SpeechError::Io(std::sync::Arc::new(error))
            }
        })?;
    let metadata = file.metadata().await?;
    if !metadata.is_file() {
        return Err(SpeechError::ProviderFailed(
            "speech provider output is not a regular file".to_string(),
        ));
    }
    if metadata.len() > max_bytes as u64 {
        return Err(SpeechError::PayloadTooLarge { max_bytes });
    }
    read_limited(&mut file, max_bytes).await
}

/// Discards a stream to completion without buffering it.
pub(crate) async fn drain_to_end<R: AsyncRead + Unpin>(reader: &mut R) {
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

/// Bounds `work` by `timeout_secs`, mapping expiry and cancellation of
/// `cancel` onto speech errors.
///
/// `cancel` is checked first so an already-cancelled caller does not race
/// the work future.
pub(crate) async fn with_deadline<F, T>(
    work: F,
    cancel: &tokio_util::sync::CancellationToken,
    timeout_secs: u64,
) -> Result<T, SpeechError>
where
    F: std::future::Future<Output = Result<T, SpeechError>>,
{
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(SpeechError::Cancelled),
        _ = tokio::time::sleep(Duration::from_secs(timeout_secs)) => {
            Err(SpeechError::Timeout { timeout_secs })
        }
        result = work => result,
    }
}
