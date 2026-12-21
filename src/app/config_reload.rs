//! Hot reload of configuration edits made outside the runtime.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egopulse_core::config::ConfigManager;
use egopulse_core::config::manager::source_fingerprint;
use egopulse_core::error::{ConfigError, EgoPulseError};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

const POLL_INTERVAL: Duration = Duration::from_millis(250);
/// How long an edit must stay unchanged before it is applied.
const DEBOUNCE: Duration = Duration::from_millis(500);

/// Applies stable edits of the file at `path` through `config_manager`.
///
/// Edits that fail validation are logged and leave the active configuration
/// untouched.
pub(super) async fn run_config_reload_loop(
    path: PathBuf,
    config_manager: Arc<ConfigManager>,
    shutdown: CancellationToken,
) -> Result<(), EgoPulseError> {
    let active = config_manager.current_blocking().fingerprint.clone();
    let mut debouncer = ReloadDebouncer::new(active);
    let mut interval = tokio::time::interval(POLL_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            () = shutdown.cancelled() => {
                info!("config reload watcher: shutdown requested, exiting loop");
                return Ok(());
            }
            _ = interval.tick() => {}
        }

        match source_fingerprint(&path) {
            Ok(fingerprint) => {
                let now = Instant::now();
                let active = config_manager.current_blocking();
                if debouncer.observe(&active.fingerprint, &fingerprint, now) {
                    reload(&config_manager, &mut debouncer, &fingerprint, now);
                }
            }
            Err(error) => {
                if debouncer.source_unavailable() {
                    warn!(%error, "config reload watcher: source became unavailable");
                }
            }
        }
    }
}

fn reload(
    config_manager: &ConfigManager,
    debouncer: &mut ReloadDebouncer,
    observed: &str,
    now: Instant,
) {
    match config_manager.reload_from_file() {
        Ok(snapshot) => {
            debouncer.clear_pending();
            if snapshot.fingerprint == observed {
                info!(
                    revision = snapshot.revision,
                    "configuration reloaded from file"
                );
            } else {
                debug!(
                    revision = snapshot.revision,
                    observed_fingerprint = observed,
                    active_fingerprint = %snapshot.fingerprint,
                    "config reload watcher: source changed during reload; re-observing"
                );
            }
        }
        Err(error) => {
            warn!(%error, "config reload watcher: rejected file change");
            if is_retryable(&error) {
                debouncer.retry_pending(now);
            } else {
                debouncer.clear_pending();
            }
        }
    }
}

/// Whether reloading the same edit again can succeed.
fn is_retryable(error: &EgoPulseError) -> bool {
    matches!(
        error,
        EgoPulseError::Config(
            ConfigError::ConfigReadFailed { .. }
                | ConfigError::ConfigSourceChangedDuringReload
                | ConfigError::ConfigLockFailed { .. }
        )
    )
}

/// Decides when an observed edit has been stable for long enough to apply.
struct ReloadDebouncer {
    /// Last fingerprint seen, or `None` while the source is unreadable.
    observed: Option<String>,
    /// When the current edit was first seen, until it is applied or rejected.
    pending_since: Option<Instant>,
}

impl ReloadDebouncer {
    fn new(active: String) -> Self {
        Self {
            observed: Some(active),
            pending_since: None,
        }
    }

    /// Records `fingerprint` and returns whether it should be applied now.
    fn observe(&mut self, active: &str, fingerprint: &str, now: Instant) -> bool {
        let changed = self.observed.as_deref() != Some(fingerprint);
        if changed {
            self.observed = Some(fingerprint.to_string());
        }
        if fingerprint == active {
            self.pending_since = None;
        } else if changed {
            self.pending_since = Some(now);
        }
        self.pending_since
            .is_some_and(|since| now.duration_since(since) >= DEBOUNCE)
    }

    fn clear_pending(&mut self) {
        self.pending_since = None;
    }

    fn retry_pending(&mut self, now: Instant) {
        self.pending_since = Some(now);
    }

    /// Forgets the source and returns whether it was readable until now.
    fn source_unavailable(&mut self) -> bool {
        self.pending_since = None;
        self.observed.take().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACTIVE: &str = "active";
    const MOMENT: Duration = Duration::from_millis(1);

    fn debouncer() -> ReloadDebouncer {
        ReloadDebouncer::new(ACTIVE.to_string())
    }

    #[test]
    fn edit_is_applied_once_after_the_debounce_window() {
        let start = Instant::now();
        let mut debouncer = debouncer();

        assert!(!debouncer.observe(ACTIVE, "edited", start));
        assert!(!debouncer.observe(ACTIVE, "edited", start + DEBOUNCE - MOMENT));
        assert!(debouncer.observe(ACTIVE, "edited", start + DEBOUNCE));

        debouncer.clear_pending();
        assert!(!debouncer.observe(ACTIVE, "edited", start + DEBOUNCE * 3));
    }

    #[test]
    fn reverted_edit_restarts_the_window() {
        let start = Instant::now();
        let mut debouncer = debouncer();

        assert!(!debouncer.observe(ACTIVE, "edited", start));
        assert!(!debouncer.observe(ACTIVE, ACTIVE, start + DEBOUNCE));
        assert!(!debouncer.observe(ACTIVE, "edited", start + DEBOUNCE + MOMENT));
    }

    #[test]
    fn retried_edit_waits_for_another_window() {
        let start = Instant::now();
        let mut debouncer = debouncer();

        assert!(!debouncer.observe(ACTIVE, "edited", start));
        debouncer.retry_pending(start + DEBOUNCE);
        assert!(!debouncer.observe(ACTIVE, "edited", start + DEBOUNCE + MOMENT));
        assert!(debouncer.observe(ACTIVE, "edited", start + DEBOUNCE * 2));
    }

    #[test]
    fn unavailable_source_is_reported_once() {
        let mut debouncer = debouncer();

        assert!(debouncer.source_unavailable());
        assert!(!debouncer.source_unavailable());
    }

    #[test]
    fn only_transient_errors_are_retried() {
        let path = PathBuf::from("config.yaml");
        let read_error = ConfigError::ConfigReadFailed {
            path: path.clone(),
            source: std::io::Error::other("temporary read failure"),
        };
        let validation_error = ConfigError::ConfigParseFailed {
            path,
            detail: "invalid".to_string(),
        };

        assert!(is_retryable(&read_error.into()));
        assert!(!is_retryable(&validation_error.into()));
    }
}
