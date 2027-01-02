//! The persisted configuration source: the YAML file and the `.env` next to it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::MAX_CONFIG_FILE_BYTES;
use super::secret_ref::{CONFIG_SOURCE_GENERATION_PREFIX, DotenvFile, parse_dotenv_contents};
use crate::error::ConfigError;
use crate::util::fs::{read_optional_to_string_bounded, read_to_string_bounded};

/// Contents of both files from one read.
///
/// Fingerprinting and parsing the same value guarantees that a fingerprint
/// always describes the configuration built with it, even while the files are
/// being edited.
pub(super) struct ConfigSource {
    path: PathBuf,
    yaml: String,
    /// Empty when the file does not exist.
    dotenv: String,
}

impl ConfigSource {
    /// Reads the YAML file at `path` and its `.env`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::ConfigReadFailed`] when either file cannot be
    /// read, and [`ConfigError::ConfigSourceGenerationMismatch`] when they were
    /// not written by the same save.
    pub(super) fn read(path: &Path) -> Result<Self, ConfigError> {
        let read_failed = |path: &Path| {
            let path = path.to_path_buf();
            move |source| ConfigError::ConfigReadFailed { path, source }
        };
        let yaml =
            read_to_string_bounded(path, MAX_CONFIG_FILE_BYTES).map_err(read_failed(path))?;
        let dotenv = match DotenvFile::for_config(Some(path)).path() {
            Some(dotenv_path) => {
                read_optional_to_string_bounded(dotenv_path, MAX_CONFIG_FILE_BYTES)
                    .map_err(read_failed(dotenv_path))?
                    .unwrap_or_default()
            }
            None => String::new(),
        };

        let (yaml_generation, dotenv_generation) = (generation(&yaml), generation(&dotenv));
        if yaml_generation != dotenv_generation {
            return Err(ConfigError::ConfigSourceGenerationMismatch {
                yaml: yaml_generation,
                dotenv: dotenv_generation,
            });
        }
        Ok(Self {
            path: path.to_path_buf(),
            yaml,
            dotenv,
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn yaml(&self) -> &str {
        &self.yaml
    }

    pub(super) fn dotenv_values(&self) -> HashMap<String, String> {
        parse_dotenv_contents(&self.dotenv)
    }

    /// Returns the SHA-256 hex digest of both files.
    pub(super) fn fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"egopulse-config-source-v1\0yaml\0");
        hasher.update(&self.yaml);
        hasher.update(b"\0dotenv\0");
        hasher.update(&self.dotenv);
        super::manager::hex(&hasher.finalize())
    }
}

/// Returns the marker that one save writes into both files.
fn generation(contents: &str) -> Option<String> {
    contents.lines().find_map(|line| {
        line.strip_prefix(CONFIG_SOURCE_GENERATION_PREFIX)
            .map(str::to_owned)
    })
}
