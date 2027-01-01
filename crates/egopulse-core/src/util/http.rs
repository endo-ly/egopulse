//! Bounded HTTP response body readers.

use thiserror::Error;

/// Failure returned when reading an HTTP response body with an explicit byte limit.
#[derive(Debug, Error)]
pub enum BoundedReadError {
    /// The declared or streamed body exceeded `max_bytes`.
    #[error("response exceeded maximum size of {max_bytes} bytes")]
    TooLarge {
        /// Declared or accumulated byte count that exceeded the limit.
        size: u64,
        /// Configured upper bound in bytes.
        max_bytes: u64,
    },
    /// The underlying HTTP transport failed while streaming chunks.
    #[error("failed to read response body: {0}")]
    Transport(#[from] reqwest::Error),
}

/// Reads an HTTP response body into memory, enforcing `max_bytes` against both
/// `Content-Length` and the streamed chunk total.
///
/// # Errors
///
/// Returns [`BoundedReadError::TooLarge`] when the body exceeds `max_bytes` and
/// [`BoundedReadError::Transport`] when reading a chunk fails.
pub async fn read_response_bounded(
    response: reqwest::Response,
    max_bytes: u64,
) -> Result<Vec<u8>, BoundedReadError> {
    read_response_bounded_with_progress(response, max_bytes, |_, _| {}).await
}

/// Reads an HTTP response body into memory with an explicit byte limit,
/// invoking `on_progress(downloaded_bytes, declared_total_bytes)` after each chunk.
///
/// # Errors
///
/// Returns [`BoundedReadError::TooLarge`] when the body exceeds `max_bytes` and
/// [`BoundedReadError::Transport`] when reading a chunk fails.
pub async fn read_response_bounded_with_progress<F>(
    mut response: reqwest::Response,
    max_bytes: u64,
    mut on_progress: F,
) -> Result<Vec<u8>, BoundedReadError>
where
    F: FnMut(u64, Option<u64>),
{
    let total = response.content_length().filter(|total| *total > 0);
    if let Some(total) = total
        && total > max_bytes
    {
        return Err(BoundedReadError::TooLarge {
            size: total,
            max_bytes,
        });
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let downloaded = (bytes.len() as u64).checked_add(chunk.len() as u64).ok_or(
            BoundedReadError::TooLarge {
                size: u64::MAX,
                max_bytes,
            },
        )?;
        if downloaded > max_bytes {
            return Err(BoundedReadError::TooLarge {
                size: downloaded,
                max_bytes,
            });
        }
        bytes.extend_from_slice(&chunk);
        on_progress(downloaded, total);
    }
    Ok(bytes)
}

/// Reads an HTTP response body as lossy UTF-8 text within `max_bytes`.
///
/// # Errors
///
/// Returns [`BoundedReadError::TooLarge`] when the body exceeds `max_bytes` and
/// [`BoundedReadError::Transport`] when reading a chunk fails.
pub async fn read_response_text_bounded(
    response: reqwest::Response,
    max_bytes: u64,
) -> Result<String, BoundedReadError> {
    let bytes = read_response_bounded(response, max_bytes).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Reads up to `max_bytes` of an HTTP response body as lossy UTF-8 for error
/// diagnostics, stopping cleanly if the body is larger or a read error occurs.
pub async fn read_response_text_lossy_prefix(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> String {
    let mut bytes = Vec::new();
    while bytes.len() < max_bytes {
        let Ok(Some(chunk)) = response.chunk().await else {
            break;
        };
        let remaining = max_bytes.saturating_sub(bytes.len());
        let take = remaining.min(chunk.len());
        bytes.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            break;
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}
