//! Synthesized audio cache of [`AssetStore`], addressed by SHA-256 hex keys,
//! with atomic publication and LRU eviction.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::AssetStore;
use crate::error::StorageError;
use crate::ports::speech::SynthesizedAudio;
use crate::speech::media::AUDIO_MEDIA_TYPES;

/// Name prefix of files that are still being written.
const TEMP_PREFIX: &str = ".tmp-";

#[derive(Serialize, Deserialize)]
struct AudioAssetMetadata {
    sha256: String,
    mime_type: String,
    extension: String,
    byte_len: u64,
    created_at: String,
}

/// Ensures the private `audio/` directory exists under `assets_dir`.
pub(super) fn ensure_audio_dir(assets_dir: &Path) -> Result<PathBuf, StorageError> {
    let dir = assets_dir.join("audio");
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

fn is_valid_audio_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_audio_key(key: &str) -> Result<(), StorageError> {
    if is_valid_audio_key(key) {
        Ok(())
    } else {
        Err(StorageError::InvalidAsset(
            "audio asset key must be 64 lowercase hex characters".to_string(),
        ))
    }
}

/// Returns the canonical (lowercase) extension and MIME type for `ext`.
fn canonical_audio_extension(ext: &str) -> Option<(&'static str, &'static str)> {
    AUDIO_MEDIA_TYPES
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(ext))
        .copied()
}

fn write_atomic(dir: &Path, destination: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    let temp_path = dir.join(format!("{TEMP_PREFIX}{}", uuid::Uuid::new_v4()));
    let write_result = (|| -> Result<(), StorageError> {
        let mut options = std::fs::OpenOptions::new();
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
        std::fs::rename(&temp_path, destination)?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error);
    }
    Ok(())
}

fn touch_metadata(path: &Path) {
    match std::fs::OpenOptions::new().write(true).open(path) {
        Ok(file) => {
            if let Err(error) = file.set_modified(SystemTime::now()) {
                tracing::debug!("failed to update audio metadata mtime: {error}");
            }
        }
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            tracing::debug!("failed to open audio metadata for mtime update: {error}");
        }
        Err(_) => {}
    }
}

fn remove_best_effort(path: &Path) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => {
            tracing::debug!("failed to remove stale audio asset: {error}");
            false
        }
    }
}

/// Files found on disk for one asset key.
#[derive(Default)]
struct AudioFiles {
    metadata: Option<(PathBuf, u64, SystemTime)>,
    bodies: Vec<(PathBuf, u64)>,
}

/// A complete cache entry considered for eviction.
struct AudioEntry {
    key: String,
    metadata_path: PathBuf,
    body_path: PathBuf,
    total_len: u64,
    modified: SystemTime,
}

/// Removes leftovers, then evicts the least recently used entries until the
/// directory fits within `max_bytes`. Must run under the audio lock, which
/// guarantees that every temporary file found is abandoned.
fn sweep_audio(dir: &Path, protected_key: &str, max_bytes: u64) {
    let mut entries: Vec<AudioEntry> = match scan_audio_files(dir) {
        Ok(files) => files
            .into_iter()
            .filter_map(|(key, files)| retain_complete_entry(dir, key, files))
            .collect(),
        Err(error) => {
            tracing::warn!("failed to scan audio asset directory for eviction: {error}");
            return;
        }
    };

    let mut total: u64 = entries.iter().map(|entry| entry.total_len).sum();
    entries.sort_by_key(|entry| entry.modified);
    for entry in entries {
        if total <= max_bytes {
            break;
        }
        if entry.key != protected_key
            && remove_best_effort(&entry.body_path)
            && remove_best_effort(&entry.metadata_path)
        {
            total -= entry.total_len;
        }
    }
}

/// Groups the directory by asset key and removes abandoned temporary files.
fn scan_audio_files(dir: &Path) -> std::io::Result<BTreeMap<String, AudioFiles>> {
    let mut files: BTreeMap<String, AudioFiles> = BTreeMap::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(TEMP_PREFIX) {
            remove_best_effort(&path);
            continue;
        }
        let Some((key, extension)) = name.split_once('.') else {
            continue;
        };
        if !is_valid_audio_key(key) {
            continue;
        }
        let stat = entry.metadata()?;
        let group = files.entry(key.to_string()).or_default();
        if extension == "json" {
            group.metadata = Some((path, stat.len(), stat.modified()?));
        } else {
            group.bodies.push((path, stat.len()));
        }
    }
    Ok(files)
}

/// Keeps the body named by valid metadata and removes everything else.
fn retain_complete_entry(dir: &Path, key: String, files: AudioFiles) -> Option<AudioEntry> {
    let AudioFiles { metadata, bodies } = files;
    let live_body = metadata.as_ref().and_then(|(path, _, _)| {
        let metadata = read_metadata(path, &key).ok().flatten()?;
        Some(dir.join(format!("{key}.{}", metadata.extension)))
    });
    let mut kept = None;
    for (path, len) in bodies {
        if live_body.as_ref() == Some(&path) {
            kept = Some((path, len));
        } else {
            remove_best_effort(&path);
        }
    }
    let (metadata_path, metadata_len, modified) = metadata?;
    let Some((body_path, body_len)) = kept else {
        remove_best_effort(&metadata_path);
        return None;
    };
    Some(AudioEntry {
        key,
        metadata_path,
        body_path,
        total_len: metadata_len + body_len,
        modified,
    })
}

/// Reads the metadata published for `key`.
///
/// Returns `None` when it is absent, malformed, or names a media type outside
/// the audio table, so its extension is safe to use in a path.
fn read_metadata(path: &Path, key: &str) -> Result<Option<AudioAssetMetadata>, StorageError> {
    let Some(bytes) = read_if_present(path)? else {
        return Ok(None);
    };
    let Ok(metadata) = serde_json::from_slice::<AudioAssetMetadata>(&bytes) else {
        return Ok(None);
    };
    let consistent = metadata.sha256 == key
        && AUDIO_MEDIA_TYPES.contains(&(metadata.extension.as_str(), metadata.mime_type.as_str()));
    Ok(consistent.then_some(metadata))
}

fn read_if_present(path: &Path) -> Result<Option<Vec<u8>>, StorageError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

impl AssetStore {
    fn audio_dir(&self) -> PathBuf {
        self.root.join("audio")
    }

    fn audio_body_path(&self, asset_key: &str, extension: &str) -> PathBuf {
        self.audio_dir().join(format!("{asset_key}.{extension}"))
    }

    /// Validates `asset_key` and loads its metadata, returning the metadata
    /// and its file path. `None` means no complete entry exists.
    fn load_audio_metadata(
        &self,
        asset_key: &str,
    ) -> Result<Option<(AudioAssetMetadata, PathBuf)>, StorageError> {
        validate_audio_key(asset_key)?;
        let metadata_path = self.audio_dir().join(format!("{asset_key}.json"));
        let metadata = read_metadata(&metadata_path, asset_key)?;
        Ok(metadata.map(|metadata| (metadata, metadata_path)))
    }

    /// Loads previously persisted audio for `asset_key`.
    ///
    /// Corrupt or incomplete cache entries (missing body, size mismatch,
    /// broken metadata) are treated as cache misses.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidAsset`] when `asset_key` is not a
    /// 64-character lowercase hex string, and [`StorageError::Io`] for
    /// filesystem failures other than disappearance of the entry.
    pub fn load_audio(&self, asset_key: &str) -> Result<Option<SynthesizedAudio>, StorageError> {
        let Some((metadata, metadata_path)) = self.load_audio_metadata(asset_key)? else {
            return Ok(None);
        };
        let body_path = self.audio_body_path(asset_key, &metadata.extension);
        let Some(bytes) = read_if_present(&body_path)? else {
            return Ok(None);
        };
        if bytes.len() as u64 != metadata.byte_len {
            return Ok(None);
        }
        touch_metadata(&metadata_path);
        Ok(Some(SynthesizedAudio {
            bytes,
            mime_type: metadata.mime_type,
            extension: metadata.extension,
        }))
    }

    /// Checks whether a complete entry exists for `asset_key` without
    /// reading its body.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidAsset`] for an invalid key and
    /// [`StorageError::Io`] for filesystem failures other than disappearance
    /// of the entry.
    pub fn audio_exists(&self, asset_key: &str) -> Result<bool, StorageError> {
        let Some((metadata, _metadata_path)) = self.load_audio_metadata(asset_key)? else {
            return Ok(false);
        };
        let body_path = self.audio_body_path(asset_key, &metadata.extension);
        match std::fs::metadata(&body_path) {
            Ok(stat) => Ok(stat.is_file() && stat.len() == metadata.byte_len),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Persists `audio` under `asset_key`, then evicts least recently used
    /// entries (by metadata mtime) until the audio directory fits within
    /// `max_bytes`. The just-written key is never evicted by its own write,
    /// even if it alone exceeds `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidAsset`] for an invalid key or an
    /// extension/MIME pair outside the audio table, and
    /// [`StorageError::Io`] for filesystem failures.
    pub fn persist_audio(
        &self,
        asset_key: &str,
        audio: &SynthesizedAudio,
        max_bytes: u64,
    ) -> Result<(), StorageError> {
        validate_audio_key(asset_key)?;
        let Some((extension, mime_type)) = canonical_audio_extension(&audio.extension) else {
            return Err(StorageError::InvalidAsset(
                "unsupported audio extension".to_string(),
            ));
        };
        if audio.mime_type != mime_type {
            return Err(StorageError::InvalidAsset(
                "audio mime_type does not match extension".to_string(),
            ));
        }

        let _guard = self
            .audio_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = ensure_audio_dir(&self.root)?;
        let body_path = dir.join(format!("{asset_key}.{extension}"));
        let metadata_path = dir.join(format!("{asset_key}.json"));

        write_atomic(&dir, &body_path, &audio.bytes)?;
        let metadata = AudioAssetMetadata {
            sha256: asset_key.to_string(),
            mime_type: mime_type.to_string(),
            extension: extension.to_string(),
            byte_len: audio.bytes.len() as u64,
            created_at: Utc::now().to_rfc3339(),
        };
        let metadata_bytes =
            serde_json::to_vec(&metadata).map_err(StorageError::SessionSerialize)?;
        write_atomic(&dir, &metadata_path, &metadata_bytes)?;

        sweep_audio(&dir, asset_key, max_bytes);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn test_key(seed: u8) -> String {
        format!("{seed:02x}").repeat(32)
    }

    fn wav_audio(fill: u8, len: usize) -> SynthesizedAudio {
        SynthesizedAudio {
            bytes: vec![fill; len],
            mime_type: "audio/wav".to_string(),
            extension: "wav".to_string(),
        }
    }

    fn set_mtime(path: &Path, time: SystemTime) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open for mtime")
            .set_modified(time)
            .expect("set mtime");
    }

    fn audio_dir_total(dir: &Path) -> u64 {
        std::fs::read_dir(dir)
            .expect("read audio dir")
            .flatten()
            .filter_map(|entry| entry.metadata().ok())
            .map(|metadata| metadata.len())
            .sum()
    }

    #[test]
    fn persist_and_load_roundtrip_audio() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AssetStore::new(dir.path()).expect("store");
        let key = test_key(1);
        let audio = wav_audio(7, 128);

        // Act
        store
            .persist_audio(&key, &audio, u64::MAX)
            .expect("persist");
        let loaded = store.load_audio(&key).expect("load");

        // Assert
        let loaded = loaded.expect("cache hit");
        assert_eq!(loaded.bytes, audio.bytes);
        assert_eq!(loaded.mime_type, audio.mime_type);
        assert_eq!(loaded.extension, audio.extension);
    }

    #[cfg(unix)]
    #[test]
    fn audio_files_and_directory_use_private_permissions() {
        use std::os::unix::fs::PermissionsExt;

        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AssetStore::new(dir.path()).expect("store");
        let key = test_key(2);

        // Act
        store
            .persist_audio(&key, &wav_audio(1, 16), u64::MAX)
            .expect("persist");

        // Assert
        let audio_dir = dir.path().join("audio");
        let dir_mode = std::fs::metadata(&audio_dir)
            .expect("dir")
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700);
        for name in [format!("{key}.wav"), format!("{key}.json")] {
            let mode = std::fs::metadata(audio_dir.join(&name))
                .expect("file")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{name}");
        }
    }

    #[test]
    fn audio_exists_reports_complete_entries_without_loading() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AssetStore::new(dir.path()).expect("store");
        let key = test_key(21);
        assert!(!store.audio_exists(&key).expect("exists"));
        store
            .persist_audio(&key, &wav_audio(1, 32), u64::MAX)
            .expect("persist");
        assert!(store.audio_exists(&key).expect("exists"));

        // Act: the body disappears.
        std::fs::remove_file(dir.path().join("audio").join(format!("{key}.wav")))
            .expect("remove body");
        let exists = store.audio_exists(&key).expect("exists");

        // Assert
        assert!(!exists);
        assert!(matches!(
            store.audio_exists("bad"),
            Err(StorageError::InvalidAsset(_))
        ));
    }

    #[test]
    fn load_missing_audio_is_a_miss() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AssetStore::new(dir.path()).expect("store");

        // Act & Assert
        assert!(store.load_audio(&test_key(3)).expect("load").is_none());
    }

    #[test]
    fn invalid_keys_are_rejected_by_load_and_persist() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AssetStore::new(dir.path()).expect("store");
        let invalid_keys = [
            String::new(),
            "abc".to_string(),
            "A".repeat(64),
            "g".repeat(64),
            format!("../{}", "a".repeat(61)),
            "a".repeat(63),
        ];

        // Act & Assert
        for key in &invalid_keys {
            assert!(
                matches!(store.load_audio(key), Err(StorageError::InvalidAsset(_))),
                "load accepted {key:?}"
            );
            assert!(
                matches!(
                    store.persist_audio(key, &wav_audio(1, 4), u64::MAX),
                    Err(StorageError::InvalidAsset(_))
                ),
                "persist accepted {key:?}"
            );
        }
    }

    #[test]
    fn persist_rejects_unknown_extension_and_mismatched_mime() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AssetStore::new(dir.path()).expect("store");
        let key = test_key(4);
        let exe = SynthesizedAudio {
            bytes: vec![1],
            mime_type: "audio/wav".to_string(),
            extension: "exe".to_string(),
        };
        let mismatched = SynthesizedAudio {
            bytes: vec![1],
            mime_type: "text/plain".to_string(),
            extension: "wav".to_string(),
        };

        // Act & Assert
        assert!(matches!(
            store.persist_audio(&key, &exe, u64::MAX),
            Err(StorageError::InvalidAsset(_))
        ));
        assert!(matches!(
            store.persist_audio(&key, &mismatched, u64::MAX),
            Err(StorageError::InvalidAsset(_))
        ));
    }

    #[test]
    fn corrupt_entries_are_cache_misses() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AssetStore::new(dir.path()).expect("store");
        let key = test_key(5);
        let audio_dir = dir.path().join("audio");
        let body = audio_dir.join(format!("{key}.wav"));
        let metadata = audio_dir.join(format!("{key}.json"));

        // Broken JSON.
        store
            .persist_audio(&key, &wav_audio(1, 32), u64::MAX)
            .expect("persist");
        std::fs::write(&metadata, "not json").expect("corrupt metadata");
        assert!(store.load_audio(&key).expect("load").is_none());

        // Missing body.
        store
            .persist_audio(&key, &wav_audio(1, 32), u64::MAX)
            .expect("persist");
        std::fs::remove_file(&body).expect("remove body");
        assert!(store.load_audio(&key).expect("load").is_none());

        // Size mismatch.
        store
            .persist_audio(&key, &wav_audio(1, 32), u64::MAX)
            .expect("persist");
        std::fs::write(&body, [9]).expect("truncate body");
        assert!(store.load_audio(&key).expect("load").is_none());

        // Tampered extension must never be used as a path.
        store
            .persist_audio(&key, &wav_audio(1, 32), u64::MAX)
            .expect("persist");
        let tampered = serde_json::json!({
            "sha256": key,
            "mime_type": "audio/wav",
            "extension": "../evil",
            "byte_len": 32,
            "created_at": "2026-01-01T00:00:00+00:00",
        });
        std::fs::write(&metadata, tampered.to_string()).expect("tamper metadata");
        assert!(store.load_audio(&key).expect("load").is_none());

        // Metadata belonging to another key.
        store
            .persist_audio(&key, &wav_audio(1, 32), u64::MAX)
            .expect("persist");
        let foreign = serde_json::json!({
            "sha256": test_key(6),
            "mime_type": "audio/wav",
            "extension": "wav",
            "byte_len": 32,
            "created_at": "2026-01-01T00:00:00+00:00",
        });
        std::fs::write(&metadata, foreign.to_string()).expect("tamper metadata");
        assert!(store.load_audio(&key).expect("load").is_none());
    }

    #[test]
    fn load_updates_metadata_mtime() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AssetStore::new(dir.path()).expect("store");
        let key = test_key(7);
        store
            .persist_audio(&key, &wav_audio(1, 16), u64::MAX)
            .expect("persist");
        let metadata_path = dir.path().join("audio").join(format!("{key}.json"));
        let old = SystemTime::now() - Duration::from_secs(3600);
        set_mtime(&metadata_path, old);

        // Act
        let loaded = store.load_audio(&key).expect("load");

        // Assert
        assert!(loaded.is_some());
        let updated = std::fs::metadata(&metadata_path)
            .expect("metadata")
            .modified()
            .expect("mtime");
        assert!(updated > old, "mtime was not refreshed");
    }

    #[test]
    fn eviction_removes_oldest_metadata_first() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AssetStore::new(dir.path()).expect("store");
        let (old_key, new_key, trigger_key) = (test_key(8), test_key(9), test_key(10));
        store
            .persist_audio(&old_key, &wav_audio(1, 200), u64::MAX)
            .expect("persist old");
        store
            .persist_audio(&new_key, &wav_audio(2, 100), u64::MAX)
            .expect("persist new");
        let now = SystemTime::now();
        let audio_dir = dir.path().join("audio");
        set_mtime(
            &audio_dir.join(format!("{old_key}.json")),
            now - Duration::from_secs(100),
        );
        set_mtime(
            &audio_dir.join(format!("{new_key}.json")),
            now - Duration::from_secs(50),
        );
        let total_before = audio_dir_total(&audio_dir);

        // Act
        store
            .persist_audio(&trigger_key, &wav_audio(3, 100), total_before)
            .expect("persist trigger");

        // Assert
        assert!(store.load_audio(&old_key).expect("load").is_none());
        assert!(store.load_audio(&new_key).expect("load").is_some());
        assert!(store.load_audio(&trigger_key).expect("load").is_some());
    }

    #[test]
    fn recently_loaded_entry_survives_eviction() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AssetStore::new(dir.path()).expect("store");
        let (touched_key, untouched_key, trigger_key) = (test_key(11), test_key(12), test_key(13));
        store
            .persist_audio(&touched_key, &wav_audio(1, 200), u64::MAX)
            .expect("persist touched");
        store
            .persist_audio(&untouched_key, &wav_audio(2, 100), u64::MAX)
            .expect("persist untouched");
        let now = SystemTime::now();
        let audio_dir = dir.path().join("audio");
        set_mtime(
            &audio_dir.join(format!("{touched_key}.json")),
            now - Duration::from_secs(100),
        );
        set_mtime(
            &audio_dir.join(format!("{untouched_key}.json")),
            now - Duration::from_secs(50),
        );
        assert!(store.load_audio(&touched_key).expect("load").is_some());
        let total_before = audio_dir_total(&audio_dir);

        // Act
        store
            .persist_audio(&trigger_key, &wav_audio(3, 100), total_before)
            .expect("persist trigger");

        // Assert
        assert!(store.load_audio(&touched_key).expect("load").is_some());
        assert!(store.load_audio(&untouched_key).expect("load").is_none());
        assert!(store.load_audio(&trigger_key).expect("load").is_some());
    }

    #[test]
    fn oversized_single_write_evicts_others_but_keeps_itself() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AssetStore::new(dir.path()).expect("store");
        let other_key = test_key(14);
        let big_key = test_key(15);
        store
            .persist_audio(&other_key, &wav_audio(1, 50), u64::MAX)
            .expect("persist other");

        // Act
        store
            .persist_audio(&big_key, &wav_audio(2, 100), 10)
            .expect("persist oversized");

        // Assert
        assert!(store.load_audio(&other_key).expect("load").is_none());
        assert!(store.load_audio(&big_key).expect("load").is_some());
    }

    #[test]
    fn persist_sweeps_orphans_and_temp_files() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AssetStore::new(dir.path()).expect("store");
        let audio_dir = dir.path().join("audio");
        let orphan_body = audio_dir.join(format!("{}.wav", test_key(16)));
        let orphan_json = audio_dir.join(format!("{}.json", test_key(17)));
        let broken_json = audio_dir.join(format!("{}.json", test_key(18)));
        let broken_body = audio_dir.join(format!("{}.wav", test_key(18)));
        let temp = audio_dir.join(".tmp-1234-deadbeef");
        std::fs::write(&orphan_body, [1, 2]).expect("orphan body");
        std::fs::write(&orphan_json, "{}").expect("orphan json");
        std::fs::write(&broken_json, "garbage").expect("broken json");
        std::fs::write(&broken_body, [1]).expect("broken body");
        std::fs::write(&temp, [1]).expect("temp file");

        // Act
        store
            .persist_audio(&test_key(19), &wav_audio(3, 40), u64::MAX)
            .expect("persist");

        // Assert
        assert!(!orphan_body.exists());
        assert!(!orphan_json.exists());
        assert!(!broken_json.exists());
        assert!(!broken_body.exists());
        assert!(!temp.exists());
        assert!(store.load_audio(&test_key(19)).expect("load").is_some());
    }

    #[test]
    fn rewrite_with_new_extension_removes_old_body() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AssetStore::new(dir.path()).expect("store");
        let key = test_key(20);
        store
            .persist_audio(&key, &wav_audio(1, 32), u64::MAX)
            .expect("persist wav");
        let mp3 = SynthesizedAudio {
            bytes: vec![9; 24],
            mime_type: "audio/mpeg".to_string(),
            extension: "mp3".to_string(),
        };

        // Act
        store
            .persist_audio(&key, &mp3, u64::MAX)
            .expect("persist mp3");

        // Assert
        let audio_dir = dir.path().join("audio");
        assert!(!audio_dir.join(format!("{key}.wav")).exists());
        let loaded = store.load_audio(&key).expect("load").expect("hit");
        assert_eq!(loaded.extension, "mp3");
        assert_eq!(loaded.bytes, mp3.bytes);
    }

    #[test]
    fn concurrent_persists_all_remain_loadable() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AssetStore::new(dir.path()).expect("store");
        let keys: Vec<String> = (32..40).map(test_key).collect();

        // Act
        std::thread::scope(|scope| {
            for key in &keys {
                let store = store.clone();
                scope.spawn(move || {
                    store
                        .persist_audio(key, &wav_audio(5, 64), u64::MAX)
                        .expect("persist");
                });
            }
        });

        // Assert
        for key in &keys {
            assert!(store.load_audio(key).expect("load").is_some(), "{key}");
        }
    }
}
