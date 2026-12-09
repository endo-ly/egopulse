//! Pulse scheduler — tick loop and single scan execution.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tracing::{info, warn};

use crate::config::AgentId;
use crate::error::EgoPulseError;
use crate::pulse::runner::ActivationResult;
use crate::runtime::AppState;
use crate::storage::Database;

const PULSE_ACTIVATION_TIMEOUT: Duration = Duration::from_secs(30 * 60);

async fn guard_activation<Fut>(
    fut: Fut,
    timeout: Duration,
) -> Result<ActivationResult, EgoPulseError>
where
    Fut: std::future::Future<Output = Result<ActivationResult, EgoPulseError>>,
{
    use futures_util::FutureExt;
    use std::panic::AssertUnwindSafe;

    match AssertUnwindSafe(tokio::time::timeout(timeout, fut))
        .catch_unwind()
        .await
    {
        Ok(Ok(result)) => result,
        Ok(Err(_elapsed)) => Err(EgoPulseError::Internal(format!(
            "pulse activation timeout after {}s",
            timeout.as_secs()
        ))),
        Err(panic_payload) => Err(EgoPulseError::Internal(format!(
            "pulse activation panicked: {}",
            extract_panic_message(&panic_payload)
        ))),
    }
}

fn extract_panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

/// Run a single pulse scan across all configured agents.
///
/// For each agent:
/// 1. Load PULSE.yaml → parse intentions
/// 2. For each intention → check due → evaluate gate → resolve home surface →
///    build capsule → run activation → handle output
/// 3. If parse error for one agent → warn and continue to next agent
/// 4. If execution error for one intention → warn and continue to next intention
pub(crate) async fn run_pulse_scan(state: &AppState) {
    let snapshot = state.config_manager.current_blocking();

    let timezone = snapshot.config.timezone.as_str();

    let state_root = Path::new(&snapshot.config.state_root);
    let now = Utc::now();

    for agent_id in snapshot.config.agents.keys() {
        scan_agent(
            state,
            state_root,
            agent_id,
            timezone,
            now,
            Arc::clone(&snapshot),
        )
        .await;
    }
}

/// Scan a single agent's PULSE.yaml and process all due intentions.
async fn scan_agent(
    state: &AppState,
    state_root: &Path,
    agent_id: &AgentId,
    timezone: &str,
    now: chrono::DateTime<Utc>,
    snapshot: Arc<crate::config::manager::ConfigSnapshot>,
) {
    let definition = match super::definition::load_pulse_definition(state_root, agent_id.as_str()) {
        Ok(d) => d,
        Err(e) => {
            warn!(
                agent_id = %agent_id,
                error = %e,
                "pulse scan: failed to load PULSE.yaml, skipping agent"
            );
            return;
        }
    };

    if !definition.enabled {
        tracing::debug!(agent_id = %agent_id, "pulse scan: agent pulse is disabled, skipping");
        return;
    }

    if definition.intentions.is_empty() {
        return;
    }

    for intention in &definition.intentions {
        process_intention_with_activation_timeout(
            state,
            agent_id,
            intention,
            definition.default_delivery.as_ref(),
            timezone,
            now,
            PULSE_ACTIVATION_TIMEOUT,
            Arc::clone(&snapshot),
        )
        .await;
    }
}

/// Processes one intention with an explicit activation timeout. Production
/// passes [`PULSE_ACTIVATION_TIMEOUT`]; tests pass a short duration so they do
/// not need to wait the full 30 minutes.
#[allow(clippy::too_many_arguments)]
async fn process_intention_with_activation_timeout(
    state: &AppState,
    agent_id: &AgentId,
    intention: &super::definition::TemporalIntention,
    default_delivery: Option<&super::definition::DeliverySpec>,
    timezone: &str,
    now: chrono::DateTime<Utc>,
    activation_timeout: Duration,
    snapshot: Arc<crate::config::manager::ConfigSnapshot>,
) {
    let agent_id_str = agent_id.as_str();

    // 1. Skip disabled intentions
    if !intention.enabled {
        return;
    }

    // 2. Check due
    //    `interval` schedules anchor on the most recent successful activation,
    //    so we fetch it only for that schedule kind. `daily`/`weekly` never
    //    consult this value and must not be affected by a fetch failure.
    let last_success_at = if matches!(
        intention.schedule,
        super::definition::TemporalSchedule::Interval { .. }
    ) {
        match load_last_success_started_at(&state.db, agent_id_str, &intention.id).await {
            Ok(dt) => dt,
            Err(e) => {
                warn!(
                    agent_id = agent_id_str,
                    intention_id = %intention.id,
                    error = %e,
                    "pulse scan: failed to load last_success_at, skipping intention"
                );
                return;
            }
        }
    } else {
        None
    };
    let due_check =
        super::definition::check_due(agent_id_str, intention, now, timezone, last_success_at);
    if !due_check.due {
        return;
    }

    // 3. Evaluate gate
    let is_active = state.active_turns.is_active(agent_id_str);
    let decision = match super::capsule::evaluate_gate(
        &state.db,
        agent_id_str,
        &intention.id,
        &due_check.due_key,
        is_active,
    )
    .await
    {
        Ok(d) => d,
        Err(e) => {
            warn!(
                agent_id = agent_id_str,
                intention_id = %intention.id,
                error = %e,
                "pulse scan: gate evaluation failed"
            );
            return;
        }
    };

    match decision {
        super::capsule::GateDecision::Duplicate | super::capsule::GateDecision::DeferActive => {
            return;
        }
        super::capsule::GateDecision::Allow => {}
    }

    // 4. Create pulse_run
    let pulse_run_id = uuid::Uuid::new_v4().to_string();
    if let Err(e) = create_pulse_run(
        &state.db,
        &pulse_run_id,
        agent_id_str,
        &intention.id,
        &due_check.due_key,
        &intention.attention,
    )
    .await
    {
        warn!(
            agent_id = agent_id_str,
            intention_id = %intention.id,
            error = %e,
            "pulse scan: failed to create pulse_run, skipping"
        );
        return;
    }

    // 5. Resolve home surface
    let available_channels = state.channels.names();
    let explicit_delivery = intention.delivery.as_ref().or(default_delivery);
    let home_surface = match super::capsule::resolve_home_surface(
        &state.db,
        agent_id_str,
        &available_channels,
        explicit_delivery,
    )
    .await
    {
        Ok(Some(surface)) => surface,
        Ok(None) => {
            let reason = if explicit_delivery.is_some() {
                "explicit delivery could not be resolved"
            } else {
                "no sendable home surface"
            };
            if let Err(e) = update_run_skipped(&state.db, &pulse_run_id, reason).await {
                warn!(
                    pulse_run_id = %pulse_run_id,
                    error = %e,
                    "pulse scan: failed to mark pulse_run as skipped"
                );
            }
            return;
        }
        Err(e) => {
            warn!(
                agent_id = agent_id_str,
                error = %e,
                "pulse scan: failed to resolve home surface"
            );
            if let Err(e) =
                update_run_skipped(&state.db, &pulse_run_id, "home surface resolution failed").await
            {
                warn!(
                    pulse_run_id = %pulse_run_id,
                    error = %e,
                    "pulse scan: failed to mark pulse_run as skipped"
                );
            }
            return;
        }
    };

    // 6. Build capsule
    // Long-term memory is already injected via build_system_prompt() in the
    // system prompt; the capsule does not repeat it.
    let recent_messages = load_recent_messages(&state.db, home_surface.chat_id).await;
    let now_rfc3339 = now.to_rfc3339();

    let capsule = super::capsule::build_capsule(
        agent_id_str,
        intention,
        &recent_messages,
        &home_surface,
        &now_rfc3339,
    );

    // 7. Run activation (guarded by timeout)
    let activation_result = match guard_activation(
        super::runner::run_activation_with_snapshot(
            state,
            agent_id_str,
            &capsule,
            &home_surface,
            &pulse_run_id,
            Arc::clone(&snapshot),
        ),
        activation_timeout,
    )
    .await
    {
        Ok(result) => result,
        Err(e) => {
            warn!(
                agent_id = agent_id_str,
                intention_id = %intention.id,
                error = %e,
                "pulse scan: activation failed"
            );
            if let Err(e) = update_run_failed(&state.db, &pulse_run_id, &e.to_string()).await {
                warn!(
                    pulse_run_id = %pulse_run_id,
                    error = %e,
                    "pulse scan: failed to mark pulse_run as failed"
                );
            }
            return;
        }
    };

    // 8. Handle output
    if let Err(e) = super::output::handle_output(
        state,
        agent_id_str,
        intention,
        &home_surface,
        &activation_result,
        &pulse_run_id,
    )
    .await
    {
        warn!(
            agent_id = agent_id_str,
            intention_id = %intention.id,
            error = %e,
            "pulse scan: output handling failed"
        );
        return;
    }

    // 9. Archive fired `once` intentions on success. A failed or skipped run
    //    leaves the intention in place so the agent can inspect and repair it.
    //    The archive only removes the intention when the file still holds the
    //    exact definition that ran, so an edit made during the activation (e.g.
    //    a reschedule to tomorrow) survives.
    if matches!(
        intention.schedule,
        super::definition::TemporalSchedule::Once { .. }
    ) {
        let state_root = snapshot.config.state_root.clone();
        let _guard = super::definition::pulse_file_lock();
        match super::definition::archive_intention(
            std::path::Path::new(&state_root),
            agent_id_str,
            intention,
        ) {
            Ok(true) => {
                tracing::info!(
                    agent_id = agent_id_str,
                    intention_id = %intention.id,
                    "pulse scan: archived fired once intention"
                );
            }
            Ok(false) => {
                tracing::info!(
                    agent_id = agent_id_str,
                    intention_id = %intention.id,
                    "pulse scan: once intention changed during activation, keeping it"
                );
            }
            Err(e) => {
                warn!(
                    agent_id = agent_id_str,
                    intention_id = %intention.id,
                    error = %e,
                    "pulse scan: failed to archive fired once intention"
                );
            }
        }
    }
}

/// Create a pulse_run record via the blocking pool.
async fn create_pulse_run(
    db: &Arc<Database>,
    id: &str,
    agent_id: &str,
    intention_id: &str,
    due_key: &str,
    attention: &str,
) -> Result<(), crate::error::StorageError> {
    let id = id.to_string();
    let agent_id = agent_id.to_string();
    let intention_id = intention_id.to_string();
    let due_key = due_key.to_string();
    let attention = attention.to_string();
    crate::storage::call_blocking(Arc::clone(db), move |db| {
        db.try_create_pulse_run(&id, &agent_id, &intention_id, &due_key, &attention)
    })
    .await
}

/// Mark a pulse_run as skipped.
async fn update_run_skipped(
    db: &Arc<Database>,
    pulse_run_id: &str,
    reason: &str,
) -> Result<(), crate::error::StorageError> {
    let pulse_run_id = pulse_run_id.to_string();
    let reason = reason.to_string();
    crate::storage::call_blocking(Arc::clone(db), move |db| {
        db.update_pulse_run_skipped(&pulse_run_id, &reason)
    })
    .await
}

/// Mark a pulse_run as failed.
async fn update_run_failed(
    db: &Arc<Database>,
    pulse_run_id: &str,
    error_message: &str,
) -> Result<(), crate::error::StorageError> {
    let pulse_run_id = pulse_run_id.to_string();
    let error_message = error_message.to_string();
    crate::storage::call_blocking(Arc::clone(db), move |db| {
        db.update_pulse_run_failed(&pulse_run_id, &error_message)
    })
    .await
}

/// Load up to 10 recent messages for the given chat (for capsule context).
///
/// Uses the LLM-visible view, which includes runs that ended without a result.
async fn load_recent_messages(db: &Arc<Database>, chat_id: i64) -> Vec<String> {
    crate::storage::call_blocking(Arc::clone(db), move |db| {
        let messages = db.get_recent_context_messages(chat_id, 10)?;
        Ok(messages.into_iter().map(|m| m.content).collect())
    })
    .await
    .unwrap_or_default()
}

/// Load the most recent successful activation time for `(agent_id,
/// intention_id)`. Used to evaluate `interval` schedules relative to the
/// last success; `daily`/`weekly` intentions ignore the result.
async fn load_last_success_started_at(
    db: &Arc<Database>,
    agent_id: &str,
    intention_id: &str,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, crate::error::StorageError> {
    let agent_id = agent_id.to_string();
    let intention_id = intention_id.to_string();
    crate::storage::call_blocking(Arc::clone(db), move |db| {
        db.get_last_success_started_at(&agent_id, &intention_id)
    })
    .await
}

/// Run the pulse scheduler tick loop.
///
/// Scans every `tick_interval`. `daily` / `weekly` / `interval` intentions
/// fire on the first scan after their time, because they are directions of
/// attention. A `once` intention is an appointment-style reminder, so the loop
/// wakes at its exact due instant (still bounded by `tick_interval` when the
/// reminder is further away), and a definition save through the pulse tool
/// wakes the loop immediately so newly added reminders are honored within the
/// same tick window. Each tick first starts the due recoveries of failed
/// conversation Turns, so a failure is picked up on the next tick like any
/// other signal. Runs until `shutdown` is cancelled, at which point it returns
/// promptly.
pub(crate) async fn run_pulse_scheduler(
    state: Arc<AppState>,
    shutdown: tokio_util::sync::CancellationToken,
) {
    let mut changes = state.config_manager.subscribe();
    info!("pulse scheduler started");

    loop {
        let snapshot = state.config_manager.current_blocking();
        let pulse = snapshot.config.pulse();
        let tick_interval = Duration::from_secs(pulse.tick_interval_secs);

        let now = Utc::now();
        let earliest_once = earliest_once_due(&snapshot, now);
        let delay = next_scan_delay(now, tick_interval, earliest_once);

        tokio::select! {
            _ = shutdown.cancelled() => {
                info!("pulse scheduler: shutdown requested, exiting loop");
                return;
            }
            changed = changes.changed() => {
                if changed.is_err() {
                    return;
                }
                continue;
            }
            _ = super::definition::pulse_changed().notified() => {}
            _ = tokio::time::sleep(delay) => {}
        }
        crate::runtime::recovery::recover_failed_turns(&state).await;
        run_pulse_scan(&state).await;
    }
}

/// Compute the earliest strictly-future `once` due instant across all agents.
///
/// Only `once` intentions participate: they are appointment-style reminders
/// whose stated time matters, so the scheduler wakes at that instant instead of
/// waiting for the next tick. Recurring kinds keep the ambient scan cadence.
/// Disabled agents, disabled intentions, and unreadable definitions are
/// ignored here; the scan itself reports parse failures.
fn earliest_once_due(
    snapshot: &crate::config::manager::ConfigSnapshot,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let state_root = Path::new(&snapshot.config.state_root);
    let timezone = snapshot.config.timezone.as_str();
    let mut earliest: Option<DateTime<Utc>> = None;

    for agent_id in snapshot.config.agents.keys() {
        let Ok(definition) =
            super::definition::load_pulse_definition(state_root, agent_id.as_str())
        else {
            continue;
        };
        if !definition.enabled {
            continue;
        }

        for intention in &definition.intentions {
            if !intention.enabled {
                continue;
            }
            if !matches!(
                intention.schedule,
                super::definition::TemporalSchedule::Once { .. }
            ) {
                continue;
            }
            let Some(due) = super::definition::estimate_next_due(intention, now, timezone, None)
            else {
                continue;
            };
            if due <= now {
                continue;
            }
            earliest = Some(earliest.map_or(due, |current| current.min(due)));
        }
    }

    earliest
}

/// Delay until the next scan: the exact `once` due instant when it falls inside
/// the tick window, otherwise the tick interval. Clamped to at least one second
/// so boundary instants cannot spin the loop.
fn next_scan_delay(
    now: DateTime<Utc>,
    tick_interval: Duration,
    earliest_once: Option<DateTime<Utc>>,
) -> Duration {
    let fallback = tick_interval.max(Duration::from_secs(1));
    match earliest_once {
        Some(due) if due > now => (due - now)
            .to_std()
            .unwrap_or(fallback)
            .clamp(Duration::from_secs(1), fallback),
        _ => fallback,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AgentConfig, AgentId, PulseConfig};
    use crate::storage::PulseRunStatus;
    use std::fs;

    fn build_pulse_state(
        dir: &tempfile::TempDir,
        pulse_config: PulseConfig,
        agents: Vec<(&str, &str)>,
    ) -> AppState {
        build_pulse_state_with_llm(dir, pulse_config, agents, Arc::new(MockPulseLlm::new()))
    }

    fn build_pulse_state_with_llm(
        dir: &tempfile::TempDir,
        pulse_config: PulseConfig,
        agents: Vec<(&str, &str)>,
        llm: Arc<dyn crate::llm::LlmProvider>,
    ) -> AppState {
        let state_root = dir.path().to_str().expect("utf8");
        let mut config = crate::test_util::test_config(state_root);
        config.pulse = pulse_config;

        config.agents.clear();
        for (agent_id, pulse_yaml_content) in &agents {
            config.agents.insert(
                AgentId::new(agent_id),
                AgentConfig {
                    label: agent_id.to_string(),
                    ..Default::default()
                },
            );
            if !pulse_yaml_content.is_empty() {
                let agents_dir = dir.path().join("agents").join(agent_id);
                fs::create_dir_all(&agents_dir).expect("create agent dir");
                fs::write(agents_dir.join("PULSE.yaml"), pulse_yaml_content)
                    .expect("write PULSE.yaml");
            }
        }

        let mut channels = crate::channels::adapter::ChannelRegistry::new();
        channels.register(Arc::new(MockChannelAdapter("discord")));
        channels.register(Arc::new(MockChannelAdapter("telegram")));

        crate::test_util::build_state_with_config(
            config.clone(),
            Some(llm),
            None,
            Some(Arc::new(Database::new(&config.db_path()).expect("db"))),
            Some(Arc::new(channels)),
        )
    }

    fn default_pulse_config() -> PulseConfig {
        PulseConfig {
            tick_interval_secs: 60,
        }
    }

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
        use chrono::TimeZone;
        Utc.with_ymd_and_hms(y, mo, d, h, mi, s)
            .single()
            .expect("valid utc")
    }

    // --- activation context ---

    #[tokio::test]
    async fn activation_context_includes_turn_failures() {
        // Arrange: a Turn that ended without a response is part of what the
        // next activation must know.
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_pulse_state(&dir, default_pulse_config(), vec![("lyre", "")]);
        let chat_id = state
            .db
            .resolve_or_create_chat_id("web", "web:pulse-context", "web", "lyre")
            .expect("chat");
        {
            let conn = state.db.get_conn().expect("pool");
            for (id, sender, content, kind) in [
                ("msg-1", "user", "hello", "message"),
                (
                    "turn-failure:turn-1",
                    "system",
                    "LLM API server error. Please try again later.",
                    "turn_failure",
                ),
            ] {
                conn.execute(
                    "INSERT INTO messages (id, chat_id, sender_id, content, sender_kind, timestamp, message_kind, seq)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7,
                        (SELECT COALESCE(MAX(seq), 0) + 1 FROM messages WHERE chat_id = ?2))",
                    rusqlite::params![id, chat_id, sender, content, sender, "2026-11-06T00:00:00Z", kind],
                )
                .expect("store message");
            }
        }

        // Act
        let messages = load_recent_messages(&state.db, chat_id).await;

        // Assert
        assert_eq!(
            messages,
            vec![
                "hello".to_string(),
                "LLM API server error. Please try again later.".to_string()
            ]
        );
    }

    // --- next scan delay tests (once reservation) ---

    #[test]
    fn next_scan_delay_wakes_at_once_due_inside_tick_window() {
        // Arrange: tick 30m, once due in 20m → wake at the due instant
        let now = utc(2026, 5, 10, 0, 0, 0);
        let due = now + chrono::Duration::minutes(20);

        // Act
        let delay = next_scan_delay(now, Duration::from_secs(30 * 60), Some(due));

        // Assert
        assert_eq!(delay, Duration::from_secs(20 * 60));
    }

    #[test]
    fn next_scan_delay_uses_tick_interval_when_once_due_is_further_away() {
        // Arrange: tick 30m, once due in 50m
        let now = utc(2026, 5, 10, 0, 0, 0);
        let due = now + chrono::Duration::minutes(50);

        // Act
        let delay = next_scan_delay(now, Duration::from_secs(30 * 60), Some(due));

        // Assert: the loop must still wake every tick to re-evaluate
        assert_eq!(delay, Duration::from_secs(30 * 60));
    }

    #[test]
    fn next_scan_delay_ignores_past_or_current_once_due() {
        // Arrange: a stale or just-due instant must not spin the loop
        let now = utc(2026, 5, 10, 0, 0, 0);
        let tick = Duration::from_secs(30 * 60);

        // Act + Assert
        assert_eq!(
            next_scan_delay(now, tick, Some(now - chrono::Duration::hours(1))),
            tick
        );
        assert_eq!(next_scan_delay(now, tick, Some(now)), tick);
        assert_eq!(next_scan_delay(now, tick, None), tick);
    }

    #[test]
    fn next_scan_delay_clamps_sub_second_once_due_to_one_second() {
        // Arrange
        let now = utc(2026, 5, 10, 0, 0, 0);
        let due = now + chrono::Duration::milliseconds(300);

        // Act
        let delay = next_scan_delay(now, Duration::from_secs(30 * 60), Some(due));

        // Assert
        assert_eq!(delay, Duration::from_secs(1));
    }

    #[test]
    fn earliest_once_due_picks_the_soonest_once_across_agents() {
        // Arrange: agent-a has a far-future once, agent-b a nearer one, and
        // recurring intentions must not participate at all.
        let dir = tempfile::tempdir().expect("tempdir");
        let agent_a = "\
intentions:
  - id: far_reminder
    schedule:
      kind: once
      date: \"2999-01-03\"
      at: \"00:00\"
    attention: far
";
        let agent_b = "\
intentions:
  - id: daily_check
    schedule:
      kind: daily
      at: \"00:00\"
    attention: recurring
  - id: near_reminder
    schedule:
      kind: once
      date: \"2999-01-02\"
      at: \"00:00\"
    attention: near
";
        let state = build_pulse_state(
            &dir,
            default_pulse_config(),
            vec![("agent-a", agent_a), ("agent-b", agent_b)],
        );
        let snapshot = state.config_manager.current_blocking();
        let now = utc(2026, 5, 10, 0, 0, 0);

        // Act
        let earliest = earliest_once_due(&snapshot, now);

        // Assert: the 2999-01-02 once wins over 2999-01-03 and the daily is ignored
        let expected = super::super::definition::estimate_next_due(
            &super::super::definition::load_pulse_definition(
                std::path::Path::new(&snapshot.config.state_root),
                "agent-b",
            )
            .expect("load agent-b")
            .intentions[1],
            now,
            "UTC",
            None,
        );
        assert_eq!(earliest, expected);
        assert!(earliest.is_some(), "a future once must be reported");
    }

    #[test]
    fn earliest_once_due_ignores_disabled_agents_and_intentions() {
        // Arrange: only recurring + disabled once exist
        let dir = tempfile::tempdir().expect("tempdir");
        let disabled_agent = "\
enabled: false
intentions:
  - id: reminder
    schedule:
      kind: once
      date: \"2999-01-01\"
      at: \"00:00\"
    attention: disabled agent
";
        let disabled_intention = "\
intentions:
  - id: daily_check
    schedule:
      kind: daily
      at: \"00:00\"
    attention: recurring only
  - id: paused_reminder
    enabled: false
    schedule:
      kind: once
      date: \"2999-01-01\"
      at: \"00:00\"
    attention: paused
";
        let state = build_pulse_state(
            &dir,
            default_pulse_config(),
            vec![("agent-a", disabled_agent), ("agent-b", disabled_intention)],
        );
        let snapshot = state.config_manager.current_blocking();

        // Act
        let earliest = earliest_once_due(&snapshot, utc(2026, 5, 10, 0, 0, 0));

        // Assert
        assert_eq!(earliest, None);
    }

    fn valid_daily_pulse_yaml() -> String {
        "\
intentions:
  - id: morning_review
    schedule:
      kind: daily
      at: \"00:00\"
    attention: Check today.
"
        .to_string()
    }

    fn valid_interval_pulse_yaml() -> String {
        "\
intentions:
  - id: periodic_report
    schedule:
      kind: interval
      interval_days: 3
      at: \"00:00\"
    attention: Periodic report.
"
        .to_string()
    }

    fn valid_once_pulse_yaml() -> String {
        // Today at 00:00 local time: due any moment of the current day.
        let today = chrono::Utc::now().format("%Y-%m-%d");
        format!(
            "\
intentions:
  - id: one_shot_reminder
    schedule:
      kind: once
      date: \"{today}\"
      at: \"00:00\"
    attention: One-shot reminder.
"
        )
    }

    /// Inserts a terminal `success` pulse_run with an explicit `started_at`,
    /// bypassing the running→success lifecycle. Used to simulate a past
    /// successful activation when testing `interval` schedules.
    fn insert_success_run(
        db: &Arc<Database>,
        id: &str,
        agent_id: &str,
        intention_id: &str,
        started_at: &str,
    ) {
        let conn = db.get_conn().expect("pool");
        conn.execute(
            "INSERT INTO pulse_runs
                 (id, agent_id, intention_id, due_key, chat_id, message_id,
                  status, started_at, finished_at, output_kind, output_text, error_message)
             VALUES (?1, ?2, ?3, ?4, NULL, NULL, 'success', ?5, ?5, 'silent', 'PULSE_OK', NULL)",
            rusqlite::params![
                id,
                agent_id,
                intention_id,
                format!("{agent_id}:{intention_id}:past"),
                started_at
            ],
        )
        .expect("insert success run");
    }

    fn count_agent_runs(db: &Arc<Database>, agent_id: &str) -> usize {
        let conn = db.get_conn().expect("pool");
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pulse_runs WHERE agent_id = ?1",
                rusqlite::params![agent_id],
                |row| row.get(0),
            )
            .expect("count");
        count as usize
    }

    fn latest_run_status(db: &Arc<Database>, agent_id: &str) -> PulseRunStatus {
        let conn = db.get_conn().expect("pool");
        let status_str: String = conn
            .query_row(
                "SELECT status FROM pulse_runs WHERE agent_id = ?1 ORDER BY started_at DESC LIMIT 1",
                rusqlite::params![agent_id],
                |row| row.get(0),
            )
            .expect("status");
        status_str.parse().expect("parse status")
    }

    #[tokio::test]
    async fn scheduler_skips_agent_when_pulse_disabled() {
        // Arrange: agent-level `enabled: false` suppresses the whole agent
        let dir = tempfile::tempdir().expect("tempdir");
        let disabled_pulse_yaml = "\
enabled: false
intentions:
  - id: morning_review
    schedule:
      kind: daily
      at: \"00:00\"
    attention: Check today.
";
        let state = build_pulse_state(
            &dir,
            default_pulse_config(),
            vec![("default", disabled_pulse_yaml)],
        );

        let _chat = state
            .db
            .resolve_or_create_chat_id("discord", "discord:123", "dm", "default")
            .expect("chat");

        // Act
        run_pulse_scan(&state).await;

        // Assert
        assert_eq!(
            count_agent_runs(&state.db, "default"),
            0,
            "disabled agent pulse should not create any runs"
        );
    }

    #[tokio::test]
    async fn scheduler_scan_loads_all_configured_agents() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_pulse_state(
            &dir,
            default_pulse_config(),
            vec![
                ("agent-a", &valid_daily_pulse_yaml()),
                ("agent-b", &valid_daily_pulse_yaml()),
            ],
        );

        let _chat_a = state
            .db
            .resolve_or_create_chat_id("discord", "discord:a", "dm", "agent-a")
            .expect("chat a");
        let _chat_b = state
            .db
            .resolve_or_create_chat_id("telegram", "telegram:b", "dm", "agent-b")
            .expect("chat b");

        // Act
        run_pulse_scan(&state).await;

        // Assert
        assert_eq!(
            count_agent_runs(&state.db, "agent-a"),
            1,
            "agent-a should have 1 pulse_run"
        );
        assert_eq!(
            count_agent_runs(&state.db, "agent-b"),
            1,
            "agent-b should have 1 pulse_run"
        );
    }

    #[tokio::test]
    async fn scheduler_runs_due_intention_once() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_pulse_state(
            &dir,
            default_pulse_config(),
            vec![("default", &valid_daily_pulse_yaml())],
        );

        let _chat = state
            .db
            .resolve_or_create_chat_id("discord", "discord:123", "dm", "default")
            .expect("chat");

        // Act
        run_pulse_scan(&state).await;
        run_pulse_scan(&state).await;

        // Assert
        assert_eq!(
            count_agent_runs(&state.db, "default"),
            1,
            "should have exactly 1 pulse_run after two scans"
        );
    }

    #[tokio::test]
    async fn scheduler_continues_after_agent_parse_error() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let invalid_yaml = "\
intentions:
  - id: bad_time
    schedule:
      kind: daily
      at: \"25:00\"
    attention: test
";
        let state = build_pulse_state(
            &dir,
            default_pulse_config(),
            vec![
                ("agent-a", invalid_yaml),
                ("agent-b", &valid_daily_pulse_yaml()),
            ],
        );

        let _chat_b = state
            .db
            .resolve_or_create_chat_id("telegram", "telegram:b", "dm", "agent-b")
            .expect("chat b");

        // Act
        run_pulse_scan(&state).await;

        // Assert
        assert_eq!(
            count_agent_runs(&state.db, "agent-a"),
            0,
            "agent-a with invalid PULSE.yaml should have no runs"
        );
        assert_eq!(
            count_agent_runs(&state.db, "agent-b"),
            1,
            "agent-b should have 1 run"
        );
    }

    #[tokio::test]
    async fn scheduler_runs_interval_intention_on_first_scan() {
        // Arrange: no prior success → first activation should fire immediately
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_pulse_state(
            &dir,
            default_pulse_config(),
            vec![("default", &valid_interval_pulse_yaml())],
        );

        let _chat = state
            .db
            .resolve_or_create_chat_id("discord", "discord:123", "dm", "default")
            .expect("chat");

        // Act
        run_pulse_scan(&state).await;

        // Assert
        assert_eq!(
            count_agent_runs(&state.db, "default"),
            1,
            "first interval scan should fire once"
        );
    }

    #[tokio::test]
    async fn scheduler_skips_interval_intention_within_window() {
        // Arrange: a success 1 day ago, interval=3 → window not yet elapsed
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_pulse_state(
            &dir,
            default_pulse_config(),
            vec![("default", &valid_interval_pulse_yaml())],
        );

        let _chat = state
            .db
            .resolve_or_create_chat_id("discord", "discord:123", "dm", "default")
            .expect("chat");

        let one_day_ago = (chrono::Utc::now() - chrono::Duration::days(1)).to_rfc3339();
        insert_success_run(
            &state.db,
            "past-success",
            "default",
            "periodic_report",
            &one_day_ago,
        );

        // Act
        run_pulse_scan(&state).await;

        // Assert: no new run created (only the pre-inserted success remains)
        assert_eq!(
            count_agent_runs(&state.db, "default"),
            1,
            "should not fire within the interval window after a success"
        );
    }

    #[tokio::test]
    async fn scheduler_fires_interval_intention_after_window_elapsed() {
        // Arrange: a success 5 days ago, interval=3 → window elapsed → due
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_pulse_state(
            &dir,
            default_pulse_config(),
            vec![("default", &valid_interval_pulse_yaml())],
        );

        let _chat = state
            .db
            .resolve_or_create_chat_id("discord", "discord:123", "dm", "default")
            .expect("chat");

        let five_days_ago = (chrono::Utc::now() - chrono::Duration::days(5)).to_rfc3339();
        insert_success_run(
            &state.db,
            "past-success",
            "default",
            "periodic_report",
            &five_days_ago,
        );

        // Act
        run_pulse_scan(&state).await;

        // Assert: a new run is created on top of the pre-inserted one
        assert_eq!(
            count_agent_runs(&state.db, "default"),
            2,
            "should fire once the interval window has elapsed"
        );
    }

    #[tokio::test]
    async fn runtime_starts_with_local_api_when_external_channels_are_disabled() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = crate::test_util::test_config(dir.path().to_str().expect("utf8"));
        config.channels.clear();
        let socket_path =
            crate::runtime::local_api::socket_path(std::path::Path::new(&config.state_root));

        let state = crate::runtime::build_app_state(config)
            .await
            .expect("build state");

        // Act
        let runtime = tokio::spawn(crate::runtime::start_channels(state.clone()));
        for _ in 0..20 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        // Assert
        assert!(socket_path.exists(), "runtime should expose the local API");

        state.supervisor.shutdown().await;
        runtime.abort();
        let _ = runtime.await;
        assert!(
            !socket_path.exists(),
            "runtime shutdown should remove socket"
        );
    }

    #[tokio::test]
    async fn scheduler_continues_after_agent_error() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_pulse_state(
            &dir,
            default_pulse_config(),
            vec![
                ("agent-a", &valid_daily_pulse_yaml()),
                ("agent-b", &valid_daily_pulse_yaml()),
            ],
        );

        // agent-b has a sendable chat, agent-a does not
        let _chat_b = state
            .db
            .resolve_or_create_chat_id("telegram", "telegram:b", "dm", "agent-b")
            .expect("chat b");

        // Act
        run_pulse_scan(&state).await;

        // Assert
        assert_eq!(
            count_agent_runs(&state.db, "agent-a"),
            1,
            "agent-a should have 1 run (skipped)"
        );
        assert_eq!(
            latest_run_status(&state.db, "agent-a"),
            PulseRunStatus::Skipped,
            "agent-a run should be skipped"
        );

        assert_eq!(
            count_agent_runs(&state.db, "agent-b"),
            1,
            "agent-b should have 1 run"
        );
        assert_eq!(
            latest_run_status(&state.db, "agent-b"),
            PulseRunStatus::Success,
            "agent-b run should succeed"
        );
    }

    struct MockPulseLlm;

    struct MockChannelAdapter(&'static str);

    #[async_trait::async_trait]
    impl crate::channels::adapter::ChannelAdapter for MockChannelAdapter {
        fn name(&self) -> &str {
            self.0
        }

        fn chat_type_routes(&self) -> Vec<(&str, crate::channels::adapter::ConversationKind)> {
            vec![("dm", crate::channels::adapter::ConversationKind::Private)]
        }

        async fn send_text(&self, _external_chat_id: &str, _text: &str) -> Result<(), String> {
            Ok(())
        }
    }

    impl MockPulseLlm {
        fn new() -> Self {
            Self
        }
    }

    #[async_trait::async_trait]
    impl crate::llm::LlmProvider for MockPulseLlm {
        fn provider_name(&self) -> &str {
            "mock-pulse"
        }

        fn model_name(&self) -> &str {
            "mock-pulse-model"
        }

        async fn send_message(
            &self,
            _system: &str,
            _messages: std::sync::Arc<Vec<crate::llm::Message>>,
            _tools: Option<std::sync::Arc<Vec<crate::llm::ToolDefinition>>>,
        ) -> Result<crate::llm::MessagesResponse, crate::error::LlmError> {
            Ok(crate::llm::MessagesResponse {
                content: "PULSE_OK".to_string(),
                reasoning_content: None,
                tool_calls: vec![],
                usage: Some(crate::llm::LlmUsage {
                    input_tokens: 0,
                    output_tokens: 0,
                    cached_input_tokens: None,
                }),
            })
        }

        async fn send_message_streaming(
            &self,
            system: &str,
            messages: std::sync::Arc<Vec<crate::llm::Message>>,
            tools: Option<std::sync::Arc<Vec<crate::llm::ToolDefinition>>>,
            on_delta: &(dyn Fn(String) + Send + Sync),
        ) -> Result<crate::llm::MessagesResponse, crate::error::LlmError> {
            let _ = on_delta;
            self.send_message(system, messages, tools).await
        }
    }

    #[tokio::test]
    async fn scheduler_skips_disabled_intention() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let disabled_pulse_yaml = "\
intentions:
  - id: morning_review
    enabled: false
    schedule:
      kind: daily
      at: \"00:00\"
    attention: Check today.
";
        let state = build_pulse_state(
            &dir,
            default_pulse_config(),
            vec![("default", disabled_pulse_yaml)],
        );

        let _chat = state
            .db
            .resolve_or_create_chat_id("discord", "discord:123", "dm", "default")
            .expect("chat");

        // Act
        run_pulse_scan(&state).await;

        // Assert
        assert_eq!(
            count_agent_runs(&state.db, "default"),
            0,
            "disabled intention should not create any pulse_run"
        );
    }

    #[tokio::test]
    async fn scheduler_runs_only_enabled_intentions_when_mixed() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let mixed_pulse_yaml = "\
intentions:
  - id: active_check
    schedule:
      kind: daily
      at: \"00:00\"
    attention: Active one.
  - id: paused_check
    enabled: false
    schedule:
      kind: daily
      at: \"00:00\"
    attention: Paused one.
";
        let state = build_pulse_state(
            &dir,
            default_pulse_config(),
            vec![("default", mixed_pulse_yaml)],
        );

        let _chat = state
            .db
            .resolve_or_create_chat_id("discord", "discord:123", "dm", "default")
            .expect("chat");

        // Act
        run_pulse_scan(&state).await;

        // Assert
        assert_eq!(
            count_agent_runs(&state.db, "default"),
            1,
            "only enabled intention should create a pulse_run"
        );

        // Verify it was the enabled one
        let conn = state.db.get_conn().expect("pool");
        let intention_id: String = conn
            .query_row(
                "SELECT intention_id FROM pulse_runs WHERE agent_id = ?1",
                rusqlite::params!["default"],
                |row| row.get(0),
            )
            .expect("intention_id");
        drop(conn);
        assert_eq!(intention_id, "active_check");
    }

    #[tokio::test]
    async fn once_intention_is_archived_after_successful_run() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_pulse_state(
            &dir,
            default_pulse_config(),
            vec![("default", &valid_once_pulse_yaml())],
        );

        let _chat = state
            .db
            .resolve_or_create_chat_id("discord", "discord:123", "dm", "default")
            .expect("chat");

        // Act
        run_pulse_scan(&state).await;

        // Assert: the run succeeded and the intention was removed from the file
        assert_eq!(
            count_agent_runs(&state.db, "default"),
            1,
            "once intention should fire exactly once"
        );
        assert_eq!(
            latest_run_status(&state.db, "default"),
            PulseRunStatus::Success
        );

        let definition = super::super::definition::load_pulse_definition(
            std::path::Path::new(dir.path().to_str().expect("utf8")),
            "default",
        )
        .expect("load pulse definition");
        assert!(
            definition.intentions.is_empty(),
            "fired once intention should be archived, got: {:?}",
            definition
                .intentions
                .iter()
                .map(|intention| intention.id.as_str())
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn once_intention_stays_when_notification_fails() {
        // Arrange: no sendable home surface → run is skipped, intention stays
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_pulse_state(
            &dir,
            default_pulse_config(),
            vec![("default", &valid_once_pulse_yaml())],
        );

        // Act
        run_pulse_scan(&state).await;

        // Assert
        assert_eq!(
            count_agent_runs(&state.db, "default"),
            1,
            "run should be recorded as skipped"
        );
        assert_eq!(
            latest_run_status(&state.db, "default"),
            PulseRunStatus::Skipped
        );

        let definition = super::super::definition::load_pulse_definition(
            std::path::Path::new(dir.path().to_str().expect("utf8")),
            "default",
        )
        .expect("load pulse definition");
        assert_eq!(
            definition.intentions.len(),
            1,
            "skipped once intention must stay in the file for conversational repair"
        );
    }

    #[tokio::test]
    async fn guard_activation_returns_err_on_timeout() {
        use std::future::pending;
        use std::time::Duration;

        let pending_future = pending::<Result<ActivationResult, EgoPulseError>>();
        let result = guard_activation(pending_future, Duration::from_millis(100)).await;

        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("timeout"),
            "expected timeout in error message, got: {msg}"
        );
    }

    #[tokio::test]
    async fn guard_activation_catches_panic() {
        use std::time::Duration;

        async fn panicking_activation() -> Result<ActivationResult, EgoPulseError> {
            panic!("boom from activation")
        }

        let result = guard_activation(panicking_activation(), Duration::from_secs(60)).await;

        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("panic"),
            "expected panic in error message, got: {msg}"
        );
    }

    struct PendingLlm;

    #[async_trait::async_trait]
    impl crate::llm::LlmProvider for PendingLlm {
        fn provider_name(&self) -> &str {
            "pending-mock"
        }

        fn model_name(&self) -> &str {
            "pending-mock-model"
        }

        async fn send_message(
            &self,
            _system: &str,
            _messages: std::sync::Arc<Vec<crate::llm::Message>>,
            _tools: Option<std::sync::Arc<Vec<crate::llm::ToolDefinition>>>,
        ) -> Result<crate::llm::MessagesResponse, crate::error::LlmError> {
            std::future::pending().await
        }

        async fn send_message_streaming(
            &self,
            system: &str,
            messages: std::sync::Arc<Vec<crate::llm::Message>>,
            tools: Option<std::sync::Arc<Vec<crate::llm::ToolDefinition>>>,
            on_delta: &(dyn Fn(String) + Send + Sync),
        ) -> Result<crate::llm::MessagesResponse, crate::error::LlmError> {
            let _ = on_delta;
            self.send_message(system, messages, tools).await
        }
    }

    struct PanickingLlm;

    #[async_trait::async_trait]
    impl crate::llm::LlmProvider for PanickingLlm {
        fn provider_name(&self) -> &str {
            "panicking-mock"
        }

        fn model_name(&self) -> &str {
            "panicking-mock-model"
        }

        async fn send_message(
            &self,
            _system: &str,
            _messages: std::sync::Arc<Vec<crate::llm::Message>>,
            _tools: Option<std::sync::Arc<Vec<crate::llm::ToolDefinition>>>,
        ) -> Result<crate::llm::MessagesResponse, crate::error::LlmError> {
            panic!("panicking-mock-llm: boom from send_message")
        }

        async fn send_message_streaming(
            &self,
            system: &str,
            messages: std::sync::Arc<Vec<crate::llm::Message>>,
            tools: Option<std::sync::Arc<Vec<crate::llm::ToolDefinition>>>,
            on_delta: &(dyn Fn(String) + Send + Sync),
        ) -> Result<crate::llm::MessagesResponse, crate::error::LlmError> {
            let _ = on_delta;
            self.send_message(system, messages, tools).await
        }
    }

    #[tokio::test]
    async fn process_intention_marks_run_failed_on_activation_timeout() {
        use std::time::Duration;

        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_pulse_state_with_llm(
            &dir,
            default_pulse_config(),
            vec![("default", &valid_daily_pulse_yaml())],
            Arc::new(PendingLlm),
        );

        let _chat = state
            .db
            .resolve_or_create_chat_id("discord", "discord:123", "dm", "default")
            .expect("chat");

        let definition = super::super::definition::load_pulse_definition(
            std::path::Path::new(&state.config.state_root),
            "default",
        )
        .expect("load pulse definition");
        let intention = &definition.intentions[0];
        let agent_id = AgentId::new("default");
        let now = chrono::Utc::now();

        let result = tokio::time::timeout(
            Duration::from_secs(3),
            process_intention_with_activation_timeout(
                &state,
                &agent_id,
                intention,
                definition.default_delivery.as_ref(),
                "UTC",
                now,
                Duration::from_millis(100),
                state.config_manager.current_blocking(),
            ),
        )
        .await;

        assert!(
            result.is_ok(),
            "inner activation timeout should fire before outer wall-clock, got Elapsed"
        );

        assert_eq!(
            count_agent_runs(&state.db, "default"),
            1,
            "timeout should still create exactly 1 pulse_run"
        );
        assert_eq!(
            latest_run_status(&state.db, "default"),
            PulseRunStatus::Failed,
            "pulse_run should be marked failed on activation timeout"
        );
    }

    #[tokio::test]
    async fn process_intention_marks_run_failed_on_activation_panic() {
        use std::time::Duration;

        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_pulse_state_with_llm(
            &dir,
            default_pulse_config(),
            vec![("default", &valid_daily_pulse_yaml())],
            Arc::new(PanickingLlm),
        );

        let _chat = state
            .db
            .resolve_or_create_chat_id("discord", "discord:123", "dm", "default")
            .expect("chat");

        let definition = super::super::definition::load_pulse_definition(
            std::path::Path::new(&state.config.state_root),
            "default",
        )
        .expect("load pulse definition");
        let intention = &definition.intentions[0];
        let agent_id = AgentId::new("default");
        let now = chrono::Utc::now();

        let result = tokio::time::timeout(
            Duration::from_secs(3),
            process_intention_with_activation_timeout(
                &state,
                &agent_id,
                intention,
                definition.default_delivery.as_ref(),
                "UTC",
                now,
                Duration::from_secs(60),
                state.config_manager.current_blocking(),
            ),
        )
        .await;

        assert!(
            result.is_ok(),
            "panic should be caught by guard_activation, got Elapsed"
        );

        assert_eq!(
            count_agent_runs(&state.db, "default"),
            1,
            "panic should still create exactly 1 pulse_run"
        );
        assert_eq!(
            latest_run_status(&state.db, "default"),
            PulseRunStatus::Failed,
            "pulse_run should be marked failed on activation panic"
        );

        let conn = state.db.get_conn().expect("pool");
        let error_msg: String = conn
            .query_row(
                "SELECT error_message FROM pulse_runs WHERE agent_id = ?1 ORDER BY started_at DESC LIMIT 1",
                rusqlite::params!["default"],
                |row| row.get(0),
            )
            .expect("error_message");
        drop(conn);
        assert!(
            error_msg.contains("panic"),
            "error_message should mention panic, got: {error_msg}"
        );
    }
}
