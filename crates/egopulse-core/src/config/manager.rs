//! ConfigManager: immutable configuration snapshots with revision/fingerprint.
//!
//! * `ConfigSnapshot` — an immutable point-in-time view of validated config
//! * `ConfigManager` — owns the current snapshot
//! * Fingerprint computed from the persisted YAML and `.env` source (SHA-256)
//! * Monotonically increasing revision
//!
//! A Turn acquires `Arc<ConfigSnapshot>` at its execution boundary and holds
//! it until completion, preventing generation-mixing when config changes
//! mid-flight. Durable queued Turns receive that boundary snapshot from the
//! dispatcher rather than reacquiring a newer generation after dequeueing.
//!
//! The snapshot is captured **once** at the execution boundary and shared by
//! `accept_turn`, `prepare_turn`, and input persistence, so the fingerprint
//! stored in `turn_runs` and the snapshot actually used for Prompt/Provider
//! generation always belong to the same Config generation.
//!
//! `ConfigManager` serialises in-memory snapshot exchange and notification.
//! Persistence is guarded by process/file locks and source fingerprints so a
//! slow filesystem operation does not block readers or other in-memory work.
//! Turns keep the `Arc` acquired at their start and therefore never observe a
//! mixed configuration generation.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::{Mutex, RwLock};

use sha2::{Digest, Sha256};
use tokio::sync::watch;

use super::Config;
use super::source::ConfigSource;
use crate::error::{ConfigError, EgoPulseError};

/// Notification payload sent after a configuration snapshot is exchanged.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigChange {
    /// Monotonically increasing configuration revision.
    pub revision: u64,
    /// SHA-256 fingerprint of the persisted YAML and `.env` source.
    pub fingerprint: String,
}

/// Immutable snapshot of the configuration at a specific revision.
///
/// Created once when `ConfigManager` is initialized (or swapped) and never
/// mutated.  Turns should hold `Arc<ConfigSnapshot>` for their lifetime.
#[derive(Clone, Debug)]
pub struct ConfigSnapshot {
    /// Monotonically increasing generation number (1, 2, 3, …).
    pub revision: u64,

    /// SHA-256 hex digest of the config source at the time of snapshotting.
    /// Used to detect whether the config has changed since a Turn started.
    pub fingerprint: String,

    /// The validated configuration.
    pub config: Config,
}

impl ConfigSnapshot {
    /// Builds a snapshot from a validated `Config`.
    ///
    /// When `config_path` is present the persisted source is hashed, so any
    /// edit to the YAML or `.env` on disk produces a different fingerprint even
    /// if the parsed `Config` happens to be equivalent. This is simpler than a
    /// full `Serialize` derive for every config sub-struct and more stable than
    /// `Debug` output.
    ///
    /// When no path is given a fallback deterministic hash of the config
    /// fields is used.
    pub fn new(revision: u64, config: Config, config_path: Option<&Path>) -> Self {
        let fingerprint = config_path
            .and_then(|path| match source_fingerprint(path) {
                Ok(fingerprint) => Some(fingerprint),
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        path = %path.display(),
                        "failed to read config source for fingerprinting; using fallback fingerprint"
                    );
                    None
                }
            })
            .unwrap_or_else(|| fallback_fingerprint(&config));
        Self::with_fingerprint(revision, config, fingerprint)
    }

    fn with_fingerprint(revision: u64, config: Config, fingerprint: String) -> Self {
        Self {
            revision,
            fingerprint,
            config,
        }
    }
}

/// Computes a SHA-256 hex digest of arbitrary bytes.
fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Fallback fingerprint when the original file is unavailable.
///
/// Hashes the most stability-sensitive fields.  This is not exhaustive, but
/// sufficient for the fallback case (e.g. tests or in-memory builds).
fn fallback_fingerprint(config: &Config) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    config.default_provider.as_str().hash(&mut hasher);
    config.default_model.hash(&mut hasher);
    config.state_root.hash(&mut hasher);
    config.timezone.hash(&mut hasher);
    config.compaction.enabled.hash(&mut hasher);
    config.compaction.reserve_tokens.hash(&mut hasher);
    config.compaction.keep_recent_tokens.hash(&mut hasher);
    config.max_history_messages.hash(&mut hasher);
    config.default_agent.as_str().hash(&mut hasher);
    let mut providers = config.providers.iter().collect::<Vec<_>>();
    providers.sort_by(|(left, _), (right, _)| left.as_str().cmp(right.as_str()));
    for (k, v) in providers {
        k.as_str().hash(&mut hasher);
        v.label.hash(&mut hasher);
        v.base_url.hash(&mut hasher);
        v.default_model.hash(&mut hasher);
    }
    sha256_hex(&hasher.finish().to_le_bytes())
}

/// Returns the fingerprint of the persisted configuration source.
///
/// # Errors
///
/// Returns [`ConfigError`] when a source file cannot be read or when the YAML
/// and `.env` were not written by the same save.
pub fn source_fingerprint(path: &Path) -> Result<String, ConfigError> {
    Ok(ConfigSource::read(path)?.fingerprint())
}

/// Owns the current `ConfigSnapshot`.
///
/// `current_blocking()` returns a cheap `Arc` clone; callers must not hold
/// the read lock across await points.
pub struct ConfigManager {
    inner: RwLock<Arc<ConfigSnapshot>>,
    update_lock: Mutex<()>,
    config_path: Option<PathBuf>,
    changes: watch::Sender<ConfigChange>,
}

impl ConfigManager {
    /// Initialises the manager with revision `1`.
    pub fn new(config: Config, config_path: Option<&Path>) -> Self {
        let snapshot = Arc::new(ConfigSnapshot::new(1, config, config_path));
        let change = ConfigChange {
            revision: snapshot.revision,
            fingerprint: snapshot.fingerprint.clone(),
        };
        let (changes, _) = watch::channel(change);
        Self {
            inner: RwLock::new(snapshot),
            update_lock: Mutex::new(()),
            config_path: config_path.map(Path::to_path_buf),
            changes,
        }
    }

    /// The secrets file paired with the managed config file.
    pub fn dotenv(&self) -> super::secret_ref::DotenvFile {
        super::secret_ref::DotenvFile::for_config(self.config_path.as_deref())
    }

    /// Returns a clone of the current snapshot reference.
    pub fn current_blocking(&self) -> Arc<ConfigSnapshot> {
        Arc::clone(&*self.inner.read().expect("ConfigManager lock"))
    }

    /// Subscribes to the latest configuration revision.
    pub fn subscribe(&self) -> watch::Receiver<ConfigChange> {
        self.changes.subscribe()
    }

    /// Applies a validated candidate and persists it before publishing it.
    ///
    /// `expected_fingerprint` provides optimistic concurrency control for
    /// callers that built the candidate from a previously observed snapshot.
    /// The update lock covers the in-memory comparison and snapshot exchange.
    /// Persistence uses its own process/file locks and the current fingerprint
    /// to prevent concurrent callers from silently overwriting one another.
    pub fn apply_candidate(
        &self,
        candidate: Config,
        expected_fingerprint: Option<&str>,
    ) -> Result<Arc<ConfigSnapshot>, EgoPulseError> {
        self.apply_candidate_with_removed_dotenv_keys(candidate, expected_fingerprint, &[])
    }

    /// Applies a candidate and deletes the named secrets from `.env` when the
    /// resulting config no longer references them.
    pub fn apply_candidate_with_removed_dotenv_keys(
        &self,
        candidate: Config,
        expected_fingerprint: Option<&str>,
        removed_dotenv_keys: &[String],
    ) -> Result<Arc<ConfigSnapshot>, EgoPulseError> {
        let (current, path) = {
            let _update_guard =
                self.update_lock
                    .lock()
                    .map_err(|_| ConfigError::ConfigLockPoisoned {
                        lock: "config update",
                    })?;
            let current = self.current_blocking();

            if let Some(expected) = expected_fingerprint
                && expected != current.fingerprint
            {
                return Err(ConfigError::ConfigConflict {
                    expected: expected.to_string(),
                    current: current.fingerprint.clone(),
                }
                .into());
            }

            let path = self
                .config_path
                .clone()
                .ok_or(ConfigError::ConfigPathUnavailable)?;
            (current, path)
        };

        let persisted_fingerprint = super::persist::with_config_lock(&path, || {
            source_fingerprint(&path).map_err(EgoPulseError::from)
        })?;
        if persisted_fingerprint != current.fingerprint {
            return Err(ConfigError::ConfigConflict {
                expected: expected_fingerprint
                    .unwrap_or(current.fingerprint.as_str())
                    .to_string(),
                current: persisted_fingerprint,
            }
            .into());
        }

        super::loader::validate_runtime_candidate(&candidate)?;
        ensure_reloadable(&current.config, &candidate)?;

        let revision = current
            .revision
            .checked_add(1)
            .ok_or(ConfigError::ConfigRevisionExhausted)?;

        let fingerprint = super::persist::save_config_with_secrets_if_unchanged(
            &candidate,
            &path,
            &current.fingerprint,
            removed_dotenv_keys,
        )?;
        let snapshot = Arc::new(ConfigSnapshot::with_fingerprint(
            revision,
            candidate,
            fingerprint,
        ));

        let _update_guard =
            self.update_lock
                .lock()
                .map_err(|_| ConfigError::ConfigLockPoisoned {
                    lock: "config update",
                })?;
        let latest = self.current_blocking();
        if latest.fingerprint == snapshot.fingerprint {
            return Ok(latest);
        }
        if latest.revision != current.revision || latest.fingerprint != current.fingerprint {
            return Err(ConfigError::ConfigConflict {
                expected: current.fingerprint.clone(),
                current: latest.fingerprint.clone(),
            }
            .into());
        }
        if snapshot.fingerprint == current.fingerprint {
            return Ok(current);
        }

        Ok(self.publish(snapshot))
    }

    /// Reloads the persisted configuration without rewriting the source file.
    ///
    /// Invalid or non-reloadable external edits return an error and leave the
    /// current snapshot untouched. A file whose fingerprint is already active
    /// is treated as a no-op.
    pub fn reload_from_file(&self) -> Result<Arc<ConfigSnapshot>, EgoPulseError> {
        let (current, path) = {
            let _update_guard =
                self.update_lock
                    .lock()
                    .map_err(|_| ConfigError::ConfigLockPoisoned {
                        lock: "config update",
                    })?;
            let current = self.current_blocking();
            let path = self
                .config_path
                .clone()
                .ok_or(ConfigError::ConfigPathUnavailable)?;
            (current, path)
        };

        let loaded = super::persist::with_config_lock(&path, || {
            let source = ConfigSource::read(&path)?;
            let fingerprint = source.fingerprint();
            if fingerprint == current.fingerprint {
                return Ok(None);
            }

            let candidate = super::loader::build_config(Some(&source), false)?;
            super::loader::validate_runtime_candidate(&candidate)?;
            ensure_reloadable(&current.config, &candidate)?;
            Ok(Some((candidate, fingerprint)))
        })?;
        let Some((candidate, fingerprint)) = loaded else {
            return Ok(current);
        };

        let revision = current
            .revision
            .checked_add(1)
            .ok_or(ConfigError::ConfigRevisionExhausted)?;
        let snapshot = Arc::new(ConfigSnapshot::with_fingerprint(
            revision,
            candidate,
            fingerprint,
        ));

        let _update_guard =
            self.update_lock
                .lock()
                .map_err(|_| ConfigError::ConfigLockPoisoned {
                    lock: "config update",
                })?;
        let latest = self.current_blocking();
        if latest.revision != current.revision || latest.fingerprint != current.fingerprint {
            return Err(ConfigError::ConfigConflict {
                expected: current.fingerprint.clone(),
                current: latest.fingerprint.clone(),
            }
            .into());
        }
        Ok(self.publish(snapshot))
    }

    fn publish(&self, snapshot: Arc<ConfigSnapshot>) -> Arc<ConfigSnapshot> {
        let change = ConfigChange {
            revision: snapshot.revision,
            fingerprint: snapshot.fingerprint.clone(),
        };
        *self.inner.write().expect("ConfigManager lock") = Arc::clone(&snapshot);
        let _ = self.changes.send(change);
        snapshot
    }
}

fn ensure_reloadable(current: &Config, candidate: &Config) -> Result<(), ConfigError> {
    if current.log_level != candidate.log_level {
        return Err(reload_forbidden("log_level"));
    }
    if current.web_fetch != candidate.web_fetch {
        return Err(reload_forbidden("web_fetch"));
    }
    if current.db.backup != candidate.db.backup {
        return Err(reload_forbidden("db.backup"));
    }
    if current.state_root != candidate.state_root {
        return Err(reload_forbidden("state_root"));
    }
    if current.needs_secret_db() != candidate.needs_secret_db() {
        return Err(reload_forbidden("secret_db"));
    }

    if current.web_enabled() != candidate.web_enabled() {
        return Err(reload_forbidden("channels.web.enabled"));
    }
    if current.web_host() != candidate.web_host() {
        return Err(reload_forbidden("channels.web.host"));
    }
    if current.web_port() != candidate.web_port() {
        return Err(reload_forbidden("channels.web.port"));
    }

    if channel_enabled(current, "discord") != channel_enabled(candidate, "discord") {
        return Err(reload_forbidden("channels.discord.enabled"));
    }
    if discord_bots(current) != discord_bots(candidate) {
        return Err(reload_forbidden("channels.discord.bots"));
    }

    if channel_enabled(current, "telegram") != channel_enabled(candidate, "telegram") {
        return Err(reload_forbidden("channels.telegram.enabled"));
    }
    if telegram_bots(current) != telegram_bots(candidate) {
        return Err(reload_forbidden("channels.telegram.telegram_bots"));
    }

    if current.voice_enabled() != candidate.voice_enabled() {
        return Err(reload_forbidden("channels.voice.enabled"));
    }

    Ok(())
}

fn reload_forbidden(field: &str) -> ConfigError {
    ConfigError::ConfigReloadForbidden {
        field: field.to_string(),
    }
}

fn channel_enabled(config: &Config, channel: &str) -> bool {
    config.channel_enabled(channel)
}

fn discord_bots(config: &Config) -> Option<Vec<(String, Option<String>)>> {
    bot_identities(
        config
            .channels
            .get("discord")
            .and_then(|channel| channel.discord_bots.as_ref())
            .map(|bots| bots.iter().map(|(id, bot)| (id, bot.token.as_ref()))),
    )
}

fn telegram_bots(config: &Config) -> Option<Vec<(String, Option<String>)>> {
    bot_identities(
        config
            .channels
            .get("telegram")
            .and_then(|channel| channel.telegram_bots.as_ref())
            .map(|bots| bots.iter().map(|(id, bot)| (id, bot.token.as_ref()))),
    )
}

fn bot_identities<'a, I>(bots: Option<I>) -> Option<Vec<(String, Option<String>)>>
where
    I: IntoIterator<
        Item = (
            &'a crate::config::BotId,
            Option<&'a crate::config::secret_ref::ResolvedValue>,
        ),
    >,
{
    let mut bots = bots?
        .into_iter()
        .map(|(id, token)| {
            (
                id.to_string(),
                token.map(|token| sha256_hex(token.value().as_bytes())),
            )
        })
        .collect::<Vec<_>>();
    bots.sort_by(|left, right| left.0.cmp(&right.0));
    Some(bots)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn test_config() -> Config {
        crate::test_support::test_config("/tmp/egopulse-manager-test")
    }

    fn file_manager() -> (tempfile::TempDir, ConfigManager, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("egopulse.config.yaml");
        let mut config = crate::test_support::test_config(dir.path().to_str().expect("utf8"));
        config
            .channels
            .get_mut(&crate::config::ChannelName::new("web"))
            .expect("test web channel")
            .enabled = Some(false);
        crate::config::persist::save_config_with_secrets(&config, &path).expect("save config");
        let manager = ConfigManager::new(config, Some(&path));
        (dir, manager, path)
    }

    #[test]
    fn dotenv_follows_the_config_file_not_the_state_root() {
        // Arrange: the state root points elsewhere than the config directory.
        let config = crate::test_support::test_config("/srv/egopulse-state");
        let config_path = Path::new("/home/user/.egopulse/egopulse.config.yaml");

        // Act
        let manager = ConfigManager::new(config, Some(config_path));

        // Assert
        assert_eq!(
            manager.dotenv().path(),
            Some(Path::new("/home/user/.egopulse/.env"))
        );
    }

    #[test]
    fn snapshot_stores_revision_and_fingerprint() {
        let config = test_config();
        let snap = ConfigSnapshot::new(1, config.clone(), None);
        assert_eq!(snap.revision, 1);
        assert!(!snap.fingerprint.is_empty());
        assert_eq!(snap.config.state_root, config.state_root);
    }

    #[test]
    fn same_config_same_fallback_fingerprint() {
        let config = test_config();
        let a = ConfigSnapshot::new(1, config.clone(), None);
        let b = ConfigSnapshot::new(2, config, None);
        assert_eq!(
            a.fingerprint, b.fingerprint,
            "same config should yield same fingerprint"
        );
    }

    #[test]
    fn different_config_different_fallback_fingerprint() {
        let mut config_a = test_config();
        let config_b = config_a.clone();
        config_a.timezone = String::from("UTC+different");
        let a = ConfigSnapshot::new(1, config_a, None);
        let b = ConfigSnapshot::new(1, config_b, None);
        assert_ne!(
            a.fingerprint, b.fingerprint,
            "different config should yield different fingerprint"
        );
    }

    #[test]
    fn manager_returns_current_snapshot() {
        let config = test_config();
        let manager = ConfigManager::new(config, None);
        let snap = manager.current_blocking();
        assert_eq!(snap.revision, 1);
        assert!(!snap.fingerprint.is_empty());
    }

    #[test]
    fn apply_candidate_persists_swaps_and_notifies() {
        let (_dir, manager, path) = file_manager();
        let before = manager.current_blocking();
        let mut candidate = before.config.clone();
        candidate.timezone = "Asia/Tokyo".to_string();
        let changes = manager.subscribe();

        let after = manager
            .apply_candidate(candidate, Some(&before.fingerprint))
            .expect("apply candidate");

        assert_eq!(after.revision, before.revision + 1);
        assert_ne!(after.fingerprint, before.fingerprint);
        assert_eq!(after.config.timezone, "Asia/Tokyo");
        assert_eq!(changes.borrow().revision, after.revision);
        let persisted = Config::load_allow_missing_api_key(Some(&path)).expect("reload config");
        assert_eq!(persisted.timezone, "Asia/Tokyo");
    }

    #[test]
    fn apply_candidate_removes_secrets_from_dotenv() {
        let (dir, manager, _path) = file_manager();
        let before = manager.current_blocking();
        let mut with_secret = before.config.clone();
        let old_secret = crate::config::secret_ref::env_resolved_value("REMOVE_ME", "old-secret");
        with_secret
            .providers
            .get_mut(&crate::config::ProviderId::new("openai"))
            .expect("provider")
            .api_key = Some(old_secret);
        let with_secret = manager
            .apply_candidate(with_secret, Some(&before.fingerprint))
            .expect("save secret");
        let env_path = dir.path().join(".env");
        assert!(
            std::fs::read_to_string(&env_path)
                .expect(".env")
                .contains("REMOVE_ME=old-secret")
        );

        let mut candidate = with_secret.config.clone();
        let new_secret = crate::config::secret_ref::env_resolved_value("KEEP_ME", "new-secret");
        candidate
            .providers
            .get_mut(&crate::config::ProviderId::new("openai"))
            .expect("provider")
            .api_key = Some(new_secret);
        manager
            .apply_candidate_with_removed_dotenv_keys(
                candidate,
                Some(&with_secret.fingerprint),
                &["REMOVE_ME".into()],
            )
            .expect("remove secret");

        let dotenv = std::fs::read_to_string(&env_path).expect(".env");
        assert!(!dotenv.contains("REMOVE_ME"));
        assert!(dotenv.contains("KEEP_ME=new-secret"));
    }

    #[test]
    fn invalid_candidate_keeps_snapshot_and_file_unchanged() {
        let (_dir, manager, path) = file_manager();
        let before = manager.current_blocking();
        let file_before = std::fs::read(&path).expect("read config");
        let mut candidate = before.config.clone();
        candidate.default_provider = crate::config::ProviderId::new("missing");

        let error = manager
            .apply_candidate(candidate, Some(&before.fingerprint))
            .expect_err("invalid candidate must fail");

        assert!(matches!(
            error,
            EgoPulseError::Config(ConfigError::InvalidProviderReference { .. })
        ));
        assert_eq!(manager.current_blocking().revision, before.revision);
        assert_eq!(std::fs::read(&path).expect("read config"), file_before);
    }

    #[test]
    fn missing_provider_api_key_is_rejected_without_partial_apply() {
        let (_dir, manager, path) = file_manager();
        let before = manager.current_blocking();
        let file_before = std::fs::read(&path).expect("read config");
        let mut candidate = before.config.clone();
        candidate
            .providers
            .get_mut(&crate::config::ProviderId::new("openai"))
            .expect("provider")
            .api_key = None;

        let error = manager
            .apply_candidate(candidate, Some(&before.fingerprint))
            .expect_err("missing provider key must fail");

        assert!(matches!(
            error,
            EgoPulseError::Config(ConfigError::MissingProviderApiKey { provider })
                if provider == "openai"
        ));
        assert_eq!(manager.current_blocking().revision, before.revision);
        assert_eq!(std::fs::read(&path).expect("read config"), file_before);
    }

    #[test]
    fn non_reloadable_candidate_is_rejected_without_partial_apply() {
        let (dir, manager, path) = file_manager();
        let before = manager.current_blocking();
        let file_before = std::fs::read(&path).expect("read config");
        let mut candidate = before.config.clone();
        candidate.state_root = dir.path().join("other").display().to_string();

        let error = manager
            .apply_candidate(candidate, Some(&before.fingerprint))
            .expect_err("state root change must fail");

        assert!(matches!(
            error,
            EgoPulseError::Config(ConfigError::ConfigReloadForbidden { field })
                if field == "state_root"
        ));
        assert_eq!(manager.current_blocking().revision, before.revision);
        assert_eq!(std::fs::read(&path).expect("read config"), file_before);
    }

    #[test]
    fn expected_fingerprint_rejects_stale_concurrent_update() {
        let (_dir, manager, _path) = file_manager();
        let manager = Arc::new(manager);
        let before = manager.current_blocking();

        let mut first = before.config.clone();
        first.timezone = "Asia/Tokyo".to_string();
        let mut second = before.config.clone();
        second.timezone = "America/New_York".to_string();
        let expected = before.fingerprint.clone();

        let manager_a = Arc::clone(&manager);
        let expected_a = expected.clone();
        let first_handle =
            std::thread::spawn(move || manager_a.apply_candidate(first, Some(&expected_a)));
        let manager_b = Arc::clone(&manager);
        let second_handle =
            std::thread::spawn(move || manager_b.apply_candidate(second, Some(&expected)));

        let first_result = first_handle.join().expect("first thread");
        let second_result = second_handle.join().expect("second thread");
        let conflict_count = [first_result, second_result]
            .into_iter()
            .filter(|result| {
                matches!(
                    result,
                    Err(EgoPulseError::Config(ConfigError::ConfigConflict { .. }))
                )
            })
            .count();
        assert_eq!(conflict_count, 1);
        assert_eq!(manager.current_blocking().revision, 2);
    }

    #[test]
    fn external_source_change_rejects_api_overwrite() {
        let (_dir, manager, path) = file_manager();
        let before = manager.current_blocking();

        let mut external = before.config.clone();
        external.timezone = "Asia/Tokyo".to_string();
        crate::config::persist::save_config_with_secrets(&external, &path)
            .expect("write external config");

        let mut candidate = before.config.clone();
        candidate.timezone = "America/New_York".to_string();
        let error = manager
            .apply_candidate(candidate, Some(&before.fingerprint))
            .expect_err("external edit must cause a conflict");

        assert!(matches!(
            error,
            EgoPulseError::Config(ConfigError::ConfigConflict { .. })
        ));
        assert_eq!(manager.current_blocking().revision, before.revision);
        let persisted = Config::load_allow_missing_api_key(Some(&path)).expect("load config");
        assert_eq!(persisted.timezone, "Asia/Tokyo");
    }

    #[test]
    fn external_dotenv_change_rejects_api_overwrite() {
        let (_dir, manager, path) = file_manager();
        let before = manager.current_blocking();
        let env_path = path.parent().expect("config parent").join(".env");
        std::fs::write(&env_path, "EXTERNAL_SECRET=rotated\n").expect("write dotenv");

        let mut candidate = before.config.clone();
        candidate.timezone = "America/New_York".to_string();
        let error = manager
            .apply_candidate(candidate, Some(&before.fingerprint))
            .expect_err("mixed YAML and dotenv generations must be rejected");

        assert!(matches!(
            error,
            EgoPulseError::Config(ConfigError::ConfigSourceGenerationMismatch { .. })
        ));
        assert_eq!(manager.current_blocking().revision, before.revision);
        assert_eq!(
            std::fs::read_to_string(env_path).expect("read dotenv"),
            "EXTERNAL_SECRET=rotated\n"
        );
    }

    #[test]
    fn secret_source_change_advances_snapshot_even_when_yaml_is_unchanged() {
        let (_dir, manager, _path) = file_manager();
        let before = manager.current_blocking();
        let mut first = before.config.clone();
        first
            .providers
            .get_mut(&crate::config::ProviderId::new("openai"))
            .expect("provider")
            .api_key = Some(crate::config::secret_ref::env_resolved_value(
            "OPENAI_API_KEY",
            "initial-secret",
        ));
        let first = manager
            .apply_candidate(first, Some(&before.fingerprint))
            .expect("set env-backed provider key");

        let mut second = first.config.clone();
        second
            .providers
            .get_mut(&crate::config::ProviderId::new("openai"))
            .expect("provider")
            .api_key = Some(crate::config::secret_ref::env_resolved_value(
            "OPENAI_API_KEY",
            "rotated-secret",
        ));
        let second = manager
            .apply_candidate(second, Some(&first.fingerprint))
            .expect("rotate env-backed provider key");

        assert_eq!(second.revision, first.revision + 1);
        assert_ne!(second.fingerprint, first.fingerprint);
        assert_eq!(
            second
                .config
                .providers
                .get(&crate::config::ProviderId::new("openai"))
                .expect("provider")
                .api_key
                .as_ref()
                .expect("api key")
                .value(),
            "rotated-secret"
        );
    }

    #[test]
    fn reload_from_file_swaps_only_after_valid_external_edit() {
        let (_dir, manager, path) = file_manager();
        let before = manager.current_blocking();
        // Reload resolves LOG_LEVEL from the environment before the file, while
        // the initial state comes from memory; pin it so reload sees no change.
        let _log_level =
            crate::test_support::EnvVarGuard::set("LOG_LEVEL", &before.config.log_level);
        let mut candidate = before.config.clone();
        candidate.timezone = "Asia/Tokyo".to_string();
        crate::config::persist::save_config_with_secrets(&candidate, &path).expect("edit config");

        let after = manager.reload_from_file().expect("reload config");

        assert_eq!(after.revision, 2);
        assert_eq!(after.config.timezone, "Asia/Tokyo");
    }

    #[cfg(unix)]
    #[test]
    fn reload_pairs_the_fingerprint_with_the_contents_it_parsed() {
        // Arrange: resolving the secret edits the file that is being loaded.
        let (_dir, manager, path) = file_manager();
        let _log_level = crate::test_support::EnvVarGuard::set(
            "LOG_LEVEL",
            &manager.current_blocking().config.log_level,
        );
        let mut candidate = manager.current_blocking().config.clone();
        candidate.timezone = "Asia/Tokyo".to_string();
        candidate
            .providers
            .get_mut(&crate::config::ProviderId::new("openai"))
            .expect("provider")
            .api_key = Some(crate::config::secret_ref::ResolvedValue::ExecRef {
            value: "secret".to_string(),
            command: format!("echo '# edited' >> {} && echo secret", path.display()),
        });
        crate::config::persist::save_config_with_secrets(&candidate, &path).expect("edit config");
        let parsed = source_fingerprint(&path).expect("fingerprint");

        // Act
        let after = manager.reload_from_file().expect("reload config");

        // Assert: the later edit stays visible as a difference to apply next.
        assert_eq!(after.config.timezone, "Asia/Tokyo");
        assert_eq!(after.fingerprint, parsed);
        assert_ne!(source_fingerprint(&path).expect("fingerprint"), parsed);
    }

    #[test]
    fn reload_from_file_rejects_missing_provider_api_key() {
        let (_dir, manager, path) = file_manager();
        let before = manager.current_blocking();
        let mut candidate = before.config.clone();
        candidate
            .providers
            .get_mut(&crate::config::ProviderId::new("openai"))
            .expect("provider")
            .api_key = None;
        crate::config::persist::save_config_with_secrets(&candidate, &path)
            .expect("write invalid config");

        let error = manager
            .reload_from_file()
            .expect_err("missing provider key must reject reload");

        assert!(matches!(
            error,
            EgoPulseError::Config(ConfigError::MissingProviderApiKey { provider })
                if provider == "openai"
        ));
        assert_eq!(manager.current_blocking().revision, before.revision);
    }
}
