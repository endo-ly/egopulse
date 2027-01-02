//! Output handling shared by the subprocesses of tools and speech providers.

use tokio::io::AsyncReadExt;
use tokio::process::ChildStderr;

/// How much of a command's stderr tail is retained for error reporting.
const STDERR_TAIL_BYTES: usize = 4 * 1024;

/// Reads stderr to EOF, retaining only its last 4 KiB.
pub(crate) async fn read_stderr_tail(mut stderr: ChildStderr) -> Vec<u8> {
    let mut tail: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stderr.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                tail.extend_from_slice(&buf[..read]);
                if tail.len() > STDERR_TAIL_BYTES {
                    tail.drain(..tail.len() - STDERR_TAIL_BYTES);
                }
            }
        }
    }
    tail
}
