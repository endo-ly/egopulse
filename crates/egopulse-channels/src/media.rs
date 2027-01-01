//! メディアファイルユーティリティ。
//!
//! 受信ファイルの保存および添付テキスト整形を提供する。
//! Discord / Telegram 等のチャネルハンドラから共通して利用される。

use std::path::Path;
#[cfg(any(feature = "channel-discord", feature = "channel-telegram"))]
use std::path::PathBuf;

#[cfg(any(feature = "channel-discord", feature = "channel-telegram"))]
use chrono::Utc;
use egopulse_core::speech::media::{audio_format_for_extension, audio_mime_for_extension};
#[cfg(any(feature = "channel-discord", feature = "channel-telegram"))]
use thiserror::Error;

/// メディア処理に関するエラー型。
#[cfg(any(feature = "channel-discord", feature = "channel-telegram"))]
#[derive(Error, Debug)]
pub(crate) enum MediaError {
    /// I/O 操作に失敗した。
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// ファイル名が不正（空文字列・パス区切り・パストラバーサル）。
    #[error("invalid filename: {0}")]
    InvalidFilename(String),

    /// パストラバーサル攻撃を検出した。
    #[error("path traversal detected: {0}")]
    PathTraversal(String),
}
#[cfg(any(feature = "channel-discord", feature = "channel-telegram"))]
impl egopulse_core::error::ClassifiedError for MediaError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::Io(_) => "media_io_failed",
            Self::InvalidFilename(_) => "media_invalid_filename",
            Self::PathTraversal(_) => "media_path_traversal",
        }
    }
}

/// 受信ファイル1件の上限バイト数 (50 MiB)。
#[cfg(any(feature = "channel-discord", feature = "channel-telegram"))]
pub(crate) const MAX_INBOUND_FILE_BYTES: usize = 50 * 1024 * 1024;

/// 受信ファイルを `workspace/media/inbound/` に保存する。
///
/// `workspace_dir` 直下に `media/inbound/` ディレクトリを作成し、
/// タイムスタンプと短縮 UUID 付きのファイル名でバイト列を書き出す。
///
/// # Errors
///
/// - `filename` が空文字列の場合 → [`MediaError::InvalidFilename`]
/// - `filename` に `..` が含まれる場合 → [`MediaError::PathTraversal`]
/// - `filename` に `/` または `\` が含まれる場合 → [`MediaError::InvalidFilename`]
/// - ディレクトリ作成やファイル書き込みに失敗した場合 → [`MediaError::Io`]
#[cfg(any(feature = "channel-discord", feature = "channel-telegram"))]
pub(crate) fn save_inbound_file(
    workspace_dir: &Path,
    filename: &str,
    data: &[u8],
) -> Result<PathBuf, MediaError> {
    let sanitized = sanitize_filename(filename)?;
    let timestamp = Utc::now().format("%Y%m%d-%H%M%S");
    let short_uuid = uuid::Uuid::new_v4().simple().to_string();
    let generated_name = format!("{timestamp}-{}-{sanitized}", &short_uuid[..8]);

    let inbound_dir = workspace_dir.join("media").join("inbound");
    std::fs::create_dir_all(&inbound_dir)?;

    let dest = inbound_dir.join(&generated_name);
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&dest)?;
    std::io::Write::write_all(&mut file, data)?;

    tracing::debug!(
        path = %dest.display(),
        size = data.len(),
        "saved inbound file"
    );

    Ok(dest)
}

/// 添付ファイルパスとユーザーテキストから通知テキストを組み立てる。
///
/// 各パスについて `[attachment: {full_path}]` 行を先頭に並べ、
/// `user_text` が空でなければ末尾に追加する。
#[cfg(any(feature = "channel-discord", feature = "channel-telegram"))]
pub(crate) fn format_attachment_text(paths: &[PathBuf], user_text: &str) -> String {
    if paths.is_empty() && user_text.is_empty() {
        return String::new();
    }

    let mut parts: Vec<String> = paths
        .iter()
        .map(|p| format!("[attachment: {}]", p.display()))
        .collect();

    if !user_text.is_empty() {
        parts.push(user_text.to_string());
    }

    parts.join("\n")
}

/// 未知の拡張子を保存するときの拡張子。
///
/// Web UI は `audio/` で始まる Content-Type だけを再生可能な添付として扱い、
/// それ以外はダウンロードさせる。
const FALLBACK_MEDIA_EXTENSION: &str = "bin";
/// 未知の拡張子を配信するときの Content-Type。
const FALLBACK_MEDIA_CONTENT_TYPE: &str = "application/octet-stream";

/// 元ファイル名から、保存用拡張子と Content-Type を決める。
///
/// 大文字小文字は正規化し、英数字以外を含む拡張子や長すぎる拡張子は
/// `bin` として扱う。返す拡張子は必ず登録済みの音声形式または
/// [`FALLBACK_MEDIA_EXTENSION`] のいずれかになる。
pub(crate) fn outbound_media_kind(filename: &str) -> (&'static str, &'static str) {
    let Some(extension) = Path::new(filename)
        .extension()
        .and_then(|extension| extension.to_str())
    else {
        return (FALLBACK_MEDIA_EXTENSION, FALLBACK_MEDIA_CONTENT_TYPE);
    };
    let normalized = extension.to_ascii_lowercase();
    if normalized.len() > 8 || !normalized.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return (FALLBACK_MEDIA_EXTENSION, FALLBACK_MEDIA_CONTENT_TYPE);
    }
    audio_format_for_extension(&normalized)
        .unwrap_or((FALLBACK_MEDIA_EXTENSION, FALLBACK_MEDIA_CONTENT_TYPE))
}

/// 保存済み添付の拡張子から Content-Type を返す。
///
/// `bin` はダウンロード用の `application/octet-stream`、それ以外は
/// 登録済みの音声形式だけを受け付ける。
pub(crate) fn attachment_content_type(extension: &str) -> Option<&'static str> {
    if extension.eq_ignore_ascii_case(FALLBACK_MEDIA_EXTENSION) {
        return Some(FALLBACK_MEDIA_CONTENT_TYPE);
    }
    audio_mime_for_extension(extension)
}

/// ファイル名を検証・サニタイズする。
///
/// - 空文字列を拒否
/// - `..` を拒否（パストラバーサル）
/// - `/` および `\` を拒否
/// - 先頭のドットを除去（隠しファイル化防止）
#[cfg(any(feature = "channel-discord", feature = "channel-telegram"))]
fn sanitize_filename(filename: &str) -> Result<String, MediaError> {
    if filename.is_empty() {
        return Err(MediaError::InvalidFilename(
            "filename must not be empty".to_string(),
        ));
    }

    if filename.contains("..") {
        return Err(MediaError::PathTraversal(
            "filename must not contain '..'".to_string(),
        ));
    }

    if filename.contains('/') || filename.contains('\\') {
        return Err(MediaError::InvalidFilename(
            "filename must not contain path separators".to_string(),
        ));
    }

    let stripped = filename.trim_start_matches('.');

    if stripped.is_empty() {
        return Err(MediaError::InvalidFilename(
            "filename must not consist only of dots".to_string(),
        ));
    }

    Ok(stripped.to_string())
}

#[cfg(all(test, any(feature = "channel-discord", feature = "channel-telegram")))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn save_inbound_file_creates_file_with_timestamp_name() {
        // Arrange
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let workspace = dir.path();
        let content = b"hello world";

        // Act
        let result = save_inbound_file(workspace, "photo.png", content);

        // Assert
        let path = result.expect("save should succeed");
        assert!(path.exists());
        assert!(
            path.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .ends_with("-photo.png")
        );
        let saved = fs::read(&path).expect("should read saved file");
        assert_eq!(saved, content);
    }

    #[test]
    fn save_inbound_file_uses_unique_short_uuid_names() {
        // Arrange
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let workspace = dir.path();

        // Act
        let first = save_inbound_file(workspace, "photo.png", b"first").expect("save first");
        let second = save_inbound_file(workspace, "photo.png", b"second").expect("save second");

        // Assert
        assert_ne!(first, second);
        assert!(first.exists());
        assert!(second.exists());
        let name = first.file_name().unwrap().to_str().unwrap();
        let parts: Vec<&str> = name.split('-').collect();
        assert!(parts.len() >= 4, "unexpected name: {name}");
        assert_eq!(parts[2].len(), 8, "unexpected name: {name}");
        assert!(
            parts[2].chars().all(|c| c.is_ascii_hexdigit()),
            "unexpected name: {name}"
        );
        assert!(name.ends_with("-photo.png"));
    }

    #[test]
    fn save_inbound_file_rejects_path_traversal() {
        // Arrange
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let workspace = dir.path();

        // Act
        let result = save_inbound_file(workspace, "../../../etc/passwd", b"data");

        // Assert
        let err = result.expect_err("should reject path traversal");
        assert!(matches!(err, MediaError::PathTraversal(_)));
    }

    #[test]
    fn save_inbound_file_rejects_empty_filename() {
        // Arrange
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let workspace = dir.path();

        // Act
        let result = save_inbound_file(workspace, "", b"data");

        // Assert
        let err = result.expect_err("should reject empty filename");
        assert!(matches!(err, MediaError::InvalidFilename(_)));
    }

    #[test]
    fn format_attachment_text_with_user_text() {
        // Arrange
        let paths = vec![PathBuf::from(
            "/workspace/media/inbound/20260428-123456-photo.png",
        )];
        let user_text = "check this out";

        // Act
        let result = format_attachment_text(&paths, user_text);

        // Assert
        assert_eq!(
            result,
            "[attachment: /workspace/media/inbound/20260428-123456-photo.png]\ncheck this out"
        );
    }

    #[test]
    fn format_attachment_text_without_user_text() {
        // Arrange
        let paths = vec![PathBuf::from(
            "/workspace/media/inbound/20260428-123456-photo.png",
        )];
        let user_text = "";

        // Act
        let result = format_attachment_text(&paths, user_text);

        // Assert
        assert_eq!(
            result,
            "[attachment: /workspace/media/inbound/20260428-123456-photo.png]"
        );
    }

    #[test]
    fn format_attachment_text_multiple_files() {
        // Arrange
        let paths = vec![
            PathBuf::from("/workspace/media/inbound/a.png"),
            PathBuf::from("/workspace/media/inbound/b.pdf"),
        ];
        let user_text = "see attached";

        // Act
        let result = format_attachment_text(&paths, user_text);

        // Assert
        assert_eq!(
            result,
            "[attachment: /workspace/media/inbound/a.png]\n\
             [attachment: /workspace/media/inbound/b.pdf]\n\
             see attached"
        );
    }

    #[test]
    fn format_attachment_text_empty_inputs_returns_empty() {
        let result = format_attachment_text(&[], "");

        assert!(result.is_empty());
    }
}

#[cfg(test)]
mod media_kind_tests {
    use super::*;

    #[test]
    fn outbound_media_kind_maps_supported_audio() {
        // Arrange / Act / Assert
        assert_eq!(outbound_media_kind("reply.mp3"), ("mp3", "audio/mpeg"));
        assert_eq!(outbound_media_kind("REPLY.MP3"), ("mp3", "audio/mpeg"));
        assert_eq!(outbound_media_kind("voice.wav"), ("wav", "audio/wav"));
        assert_eq!(outbound_media_kind("voice.opus"), ("opus", "audio/ogg"));
    }

    #[test]
    fn outbound_media_kind_falls_back_to_bin() {
        // Arrange / Act / Assert
        assert_eq!(
            outbound_media_kind("notes.pdf"),
            (FALLBACK_MEDIA_EXTENSION, FALLBACK_MEDIA_CONTENT_TYPE)
        );
        assert_eq!(
            outbound_media_kind("no-extension"),
            (FALLBACK_MEDIA_EXTENSION, FALLBACK_MEDIA_CONTENT_TYPE)
        );
        assert_eq!(
            outbound_media_kind("weird.!!!!"),
            (FALLBACK_MEDIA_EXTENSION, FALLBACK_MEDIA_CONTENT_TYPE)
        );
    }

    #[test]
    fn attachment_content_type_rejects_unknown_extensions() {
        // Arrange / Act / Assert
        assert_eq!(attachment_content_type("mp3"), Some("audio/mpeg"));
        assert_eq!(
            attachment_content_type("bin"),
            Some("application/octet-stream")
        );
        assert_eq!(attachment_content_type("html"), None);
        assert_eq!(attachment_content_type(""), None);
    }
}
