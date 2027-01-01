use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::StorageError;

mod audio;

/// File store for image and synthesized audio assets under `{state_root}/runtime/assets/`.
#[derive(Debug, Clone)]
pub struct AssetStore {
    root: PathBuf,
    audio_lock: Arc<Mutex<()>>,
}

/// Reference to a stored image, keyed by SHA-256 hash of the original bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredImageAsset {
    pub image_ref: String,
    pub mime_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ImageAssetMetadata {
    image_ref: String,
    mime_type: String,
    byte_len: usize,
    created_at: String,
    sha256: String,
}

impl AssetStore {
    /// Create the asset store, ensuring the private `images/` and `audio/` directories exist.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the directories cannot be created or
    /// their permissions cannot be tightened.
    pub fn new(assets_dir: &Path) -> Result<Self, StorageError> {
        ensure_private_dir(&assets_dir.join("images"))?;
        audio::ensure_audio_dir(assets_dir)?;
        Ok(Self {
            root: assets_dir.to_path_buf(),
            audio_lock: Arc::new(Mutex::new(())),
        })
    }

    /// Parse a `data:<mime>;base64,...` URL, write the decoded bytes to disk (deduplicated by SHA-256).
    pub fn persist_image_data_url(&self, data_url: &str) -> Result<StoredImageAsset, StorageError> {
        let (mime_type, bytes) = parse_image_data_url(data_url)?;
        let sha256 = Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let images_dir = self.root.join("images");
        let data_path = self.image_data_path(&sha256)?;
        let metadata_path = self.image_metadata_path(&sha256)?;

        if !data_path.exists() {
            audio::write_atomic(&images_dir, &data_path, &bytes)?;
        }

        if !metadata_path.exists() {
            let metadata = ImageAssetMetadata {
                image_ref: sha256.clone(),
                mime_type: mime_type.clone(),
                byte_len: bytes.len(),
                created_at: Utc::now().to_rfc3339(),
                sha256: sha256.clone(),
            };
            let json = serde_json::to_string(&metadata).map_err(StorageError::SessionSerialize)?;
            audio::write_atomic(&images_dir, &metadata_path, json.as_bytes())?;
        }

        Ok(StoredImageAsset {
            image_ref: sha256,
            mime_type,
        })
    }

    /// Read a stored image back as a `data:<mime>;base64,...` URL.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidAsset`] when `image_ref` is not a
    /// 64-character lowercase hexadecimal SHA-256 key, and
    /// [`StorageError::NotFound`] when the image is missing.
    pub fn load_image_data_url(
        &self,
        image_ref: &str,
        mime_type: &str,
    ) -> Result<String, StorageError> {
        let data_path = self.image_data_path(image_ref)?;
        let bytes =
            std::fs::read(data_path).map_err(|error| map_missing_asset(error, image_ref))?;
        Ok(format!(
            "data:{mime_type};base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        ))
    }

    fn image_data_path(&self, image_ref: &str) -> Result<PathBuf, StorageError> {
        validate_asset_key("image", image_ref)?;
        Ok(self.root.join("images").join(format!("{image_ref}.bin")))
    }

    fn image_metadata_path(&self, image_ref: &str) -> Result<PathBuf, StorageError> {
        validate_asset_key("image", image_ref)?;
        Ok(self.root.join("images").join(format!("{image_ref}.json")))
    }
}

fn ensure_private_dir(dir: &Path) -> Result<(), StorageError> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn is_valid_asset_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_asset_key(kind: &str, key: &str) -> Result<(), StorageError> {
    if is_valid_asset_key(key) {
        Ok(())
    } else {
        Err(StorageError::InvalidAsset(format!(
            "{kind} asset key must be 64 lowercase hex characters"
        )))
    }
}

fn parse_image_data_url(data_url: &str) -> Result<(String, Vec<u8>), StorageError> {
    let Some(rest) = data_url.strip_prefix("data:") else {
        return Err(StorageError::InvalidAsset(
            "image data URL must start with data:".to_string(),
        ));
    };
    let Some((mime_type, base64_payload)) = rest.split_once(";base64,") else {
        return Err(StorageError::InvalidAsset(
            "image data URL must contain ;base64,".to_string(),
        ));
    };
    if mime_type.trim().is_empty() {
        return Err(StorageError::InvalidAsset(
            "image data URL is missing MIME type".to_string(),
        ));
    }

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(base64_payload)
        .map_err(|error| StorageError::InvalidAsset(format!("invalid image base64: {error}")))?;
    Ok((mime_type.to_string(), bytes))
}

fn map_missing_asset(error: std::io::Error, image_ref: &str) -> StorageError {
    if error.kind() == std::io::ErrorKind::NotFound {
        StorageError::NotFound(format!("image_ref:{image_ref}"))
    } else {
        StorageError::Io(error)
    }
}

#[cfg(test)]
mod tests {
    //! ファイルベースの画像アセットストレージ。
    //!
    //! data URL 形式の画像を SHA-256 ハッシュで内容アドレス指定し、
    //! 重複排除付きでファイルシステムに永続化する。未参照アセットの GC も提供する。

    use super::AssetStore;

    #[test]
    fn persists_and_hydrates_images_by_reference() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AssetStore::new(dir.path()).expect("store");
        let data_url = "data:image/png;base64,AAAA";

        let stored = store
            .persist_image_data_url(data_url)
            .expect("persist image");
        let hydrated = store
            .load_image_data_url(&stored.image_ref, &stored.mime_type)
            .expect("hydrate image");

        assert_eq!(stored.mime_type, "image/png");
        assert_eq!(hydrated, data_url);
    }

    #[test]
    fn load_rejects_invalid_image_reference() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AssetStore::new(dir.path()).expect("store");
        let invalid_refs = [
            String::new(),
            "abc".to_string(),
            "A".repeat(64),
            "g".repeat(64),
            format!("../{}", "a".repeat(61)),
            "a".repeat(63),
            format!("{}\0", "a".repeat(63)),
        ];

        for image_ref in &invalid_refs {
            let result = store.load_image_data_url(image_ref, "image/png");
            assert!(
                matches!(result, Err(crate::error::StorageError::InvalidAsset(_))),
                "load accepted {image_ref:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn images_use_private_permissions() {
        use std::os::unix::fs::PermissionsExt;

        // Arrange: an existing images directory with looser permissions.
        let dir = tempfile::tempdir().expect("tempdir");
        let images = dir.path().join("images");
        std::fs::create_dir_all(&images).expect("create images dir");
        std::fs::set_permissions(&images, std::fs::Permissions::from_mode(0o755))
            .expect("chmod images");

        // Act
        let store = AssetStore::new(dir.path()).expect("store");
        let stored = store
            .persist_image_data_url("data:image/png;base64,AAAA")
            .expect("persist image");

        // Assert
        let dir_mode = std::fs::metadata(&images)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700);
        for extension in ["bin", "json"] {
            let file = images.join(format!("{}.{extension}", stored.image_ref));
            let mode = std::fs::metadata(file)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{extension}");
        }
    }

    #[test]
    fn image_writes_leave_no_temporary_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AssetStore::new(dir.path()).expect("store");

        store
            .persist_image_data_url("data:image/png;base64,AAAA")
            .expect("persist image");

        let names: Vec<String> = std::fs::read_dir(dir.path().join("images"))
            .expect("read images dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(names.iter().all(|name| !name.starts_with(".tmp-")));
    }
}
