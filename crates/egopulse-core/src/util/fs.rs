//! ファイルシステムの原子的書き込みユーティリティ。

use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;

use tokio::io::{AsyncRead, AsyncReadExt};

/// Reads a UTF-8 file of at most `max_bytes` if it exists, returning `Ok(None)`
/// only on `NotFound`.
///
/// Other I/O failures (such as invalid UTF-8 or permission errors) are
/// propagated instead of being collapsed into absence.
///
/// # Errors
///
/// Returns any error of [`read_to_string_bounded`] other than
/// [`io::ErrorKind::NotFound`].
pub fn read_optional_to_string_bounded(path: &Path, max_bytes: u64) -> io::Result<Option<String>> {
    match read_to_string_bounded(path, max_bytes) {
        Ok(contents) => Ok(Some(contents)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Reads all bytes from `reader`, failing with [`io::ErrorKind::FileTooLarge`]
/// if the stream produces more than `max_bytes`.
///
/// # Errors
///
/// Returns [`io::ErrorKind::FileTooLarge`] when the stream exceeds `max_bytes`,
/// or any underlying I/O read error.
pub fn read_bounded<R: Read>(reader: R, max_bytes: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    reject_oversized(bytes, max_bytes)
}

/// Asynchronous counterpart of [`read_bounded`].
///
/// # Errors
///
/// Returns [`io::ErrorKind::FileTooLarge`] when the stream exceeds `max_bytes`,
/// or any underlying I/O read error.
pub async fn read_bounded_async<R: AsyncRead + Unpin>(
    reader: R,
    max_bytes: u64,
) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .await?;
    reject_oversized(bytes, max_bytes)
}

fn reject_oversized(bytes: Vec<u8>, max_bytes: u64) -> io::Result<Vec<u8>> {
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("input exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    Ok(bytes)
}

/// Reads a file into memory with an explicit `max_bytes` upper bound.
///
/// # Errors
///
/// Returns [`io::ErrorKind::FileTooLarge`] when the file exceeds `max_bytes`,
/// or any underlying filesystem open/read error.
pub fn read_file_bounded(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    read_bounded(file, max_bytes)
}

/// Reads a UTF-8 file into memory with an explicit `max_bytes` upper bound.
///
/// # Errors
///
/// Returns [`io::ErrorKind::FileTooLarge`] when the file exceeds `max_bytes`,
/// [`io::ErrorKind::InvalidData`] when the bytes are not valid UTF-8, or any
/// underlying filesystem open/read error.
pub fn read_to_string_bounded(path: &Path, max_bytes: u64) -> io::Result<String> {
    let bytes = read_file_bounded(path, max_bytes)?;
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Prefix of temporary files staged while publishing an atomic write.
pub(crate) const ATOMIC_TEMP_PREFIX: &str = ".tmp-";

/// Writes `bytes` to `path` through a sibling temporary file with private
/// permissions, then renames it into place atomically.
///
/// # Errors
///
/// Returns the underlying I/O error when the temporary file cannot be created,
/// written, synced, or renamed. Any temporary file created by this call is
/// removed before returning.
pub(crate) fn write_atomic_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let temp_path = parent.join(format!("{ATOMIC_TEMP_PREFIX}{}", uuid::Uuid::new_v4()));

    let result = (|| -> io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, path)?;
        Ok(())
    })();

    if let Err(error) = result {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }

    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir_entry_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .expect("read dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn write_atomic_private_cleans_up_temp_file_when_rename_fails() {
        // Arrange: the destination is a directory, so the final rename fails
        // after the temporary file has been staged next to it.
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target");
        fs::create_dir(&target).expect("create target dir");

        // Act
        let result = write_atomic_private(&target, b"secret");

        // Assert
        assert!(result.is_err());
        assert_eq!(
            dir_entry_names(dir.path()),
            vec!["target".to_string()],
            "no temporary file may remain after a failed write"
        );
    }

    #[test]
    fn write_atomic_private_overwrites_with_private_permissions() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join(".env");
        fs::write(&target, "old").expect("write old");

        // Act
        write_atomic_private(&target, b"new").expect("write atomically");

        // Assert
        assert_eq!(fs::read(&target).expect("read target"), b"new");
        assert_eq!(dir_entry_names(dir.path()), vec![".env".to_string()]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn read_optional_to_string_bounded_distinguishes_missing_from_unreadable() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("missing.txt");
        let invalid = dir.path().join("invalid.txt");
        let valid = dir.path().join("valid.txt");
        fs::write(&invalid, [0xff, 0xfe]).expect("write invalid");
        fs::write(&valid, "hello").expect("write valid");

        // Act / Assert
        assert_eq!(
            read_optional_to_string_bounded(&missing, 5).expect("missing"),
            None
        );
        assert_eq!(
            read_optional_to_string_bounded(&valid, 5)
                .expect("valid")
                .as_deref(),
            Some("hello")
        );
        let err =
            read_optional_to_string_bounded(&invalid, 5).expect_err("invalid utf8 must error");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let err = read_optional_to_string_bounded(&valid, 4).expect_err("overflow must error");
        assert_eq!(err.kind(), io::ErrorKind::FileTooLarge);
    }

    #[tokio::test]
    async fn read_bounded_async_accepts_the_exact_limit_and_rejects_overflow() {
        // Arrange
        let input = b"abcd".as_slice();

        // Act
        let exact = read_bounded_async(input, 4).await;
        let over = read_bounded_async(input, 3).await;

        // Assert
        assert_eq!(exact.expect("exact"), b"abcd");
        assert_eq!(
            over.expect_err("overflow must fail").kind(),
            io::ErrorKind::FileTooLarge
        );
    }

    #[test]
    fn read_file_bounded_enforces_exact_and_overflow_limits() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("payload.bin");
        fs::write(&path, b"abcd").expect("write");

        // Act / Assert
        assert_eq!(read_file_bounded(&path, 4).expect("exact"), b"abcd");
        let err = read_file_bounded(&path, 3).expect_err("overflow must fail");
        assert_eq!(err.kind(), io::ErrorKind::FileTooLarge);
    }
}
