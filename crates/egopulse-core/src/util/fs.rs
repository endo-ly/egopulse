//! ファイルシステムの原子的書き込みユーティリティ。

use std::fs;
use std::io::{self, Write};
use std::path::Path;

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
}
