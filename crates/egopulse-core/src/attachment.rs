//! チャネルへ配信した添付ファイルのメタデータ。
//!
//! Discord / Telegram はファイルを即時送信するためメタデータを必要としない。
//! Web は配信済みコピーを保持し、履歴から再生できるようにするため、
//! ツール結果とタイムラインの両方でこの型を運ぶ。

use serde::{Deserialize, Serialize};

/// Maximum attachment size accepted by any channel (50 MiB).
pub const MAX_ATTACHMENT_BYTES: usize = 50 * 1024 * 1024;

/// Formats the user-facing error for an attachment larger than `max_bytes`.
pub fn format_attachment_size_limit_error(max_bytes: usize) -> String {
    format!(
        "attachment exceeds the {} MiB limit",
        max_bytes / (1024 * 1024)
    )
}

/// A stored attachment that a client can fetch and render later.
///
/// `id` is an opaque `{uuid}.{ext}` token. The original file name is kept only
/// for display and download; the stored file is named by `id` so it cannot
/// escape the attachment directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentInfo {
    /// Fetch identifier in `{uuid}.{ext}` form.
    pub id: String,
    /// Original file name for display and download.
    pub filename: String,
    /// MIME type used by the Web UI to decide whether to render an audio player.
    pub content_type: String,
    /// Size of the stored attachment in bytes.
    pub size_bytes: u64,
}
