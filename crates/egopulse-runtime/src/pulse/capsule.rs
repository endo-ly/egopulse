//! Pulse Capsule — gate evaluation, home surface resolution, and capsule construction.
//!
//! This module covers the preparation phase before a Pulse Activation:
//! 1. **Gate**: duplicate / active-turn check
//! 2. **Home Surface**: find the best chat for pulse delivery
//! 3. **Capsule**: build the LLM input from all resolved components

use std::sync::Arc;

use crate::agent_loop::execution::{CHANNEL_CONTEXT_MAX_CHARS, join_recent_within_budget};
use crate::agent_loop::message_format::RECOVERY_INSTRUCTIONS;
use egopulse_storage::storage::Database;

// ---------------------------------------------------------------------------
// Gate
// ---------------------------------------------------------------------------

/// Result of gate evaluation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum GateDecision {
    /// The intention should proceed to activation.
    Allow,
    /// The intention was already processed (duplicate due_key).
    Duplicate,
    /// The agent currently has an active turn; defer until next tick.
    DeferActive,
}

/// Evaluate whether a due intention should pass through the gate.
///
/// Gate v1 checks:
/// 1. Has this due_key already been processed? (check `pulse_runs`)
/// 2. Is the agent currently in an active turn?
///
/// # Errors
/// Returns `StorageError` when the database query fails.
pub(crate) async fn evaluate_gate(
    db: &Arc<Database>,
    agent_id: &str,
    intention_id: &str,
    due_key: &str,
    is_active: bool,
) -> Result<GateDecision, egopulse_core::error::StorageError> {
    let agent_id = agent_id.to_string();
    let intention_id = intention_id.to_string();
    let due_key = due_key.to_string();

    let has_run = egopulse_storage::storage::call_blocking(db.clone(), move |db| {
        db.has_pulse_due_run(&agent_id, &intention_id, &due_key)
    })
    .await?;

    if has_run {
        return Ok(GateDecision::Duplicate);
    }

    if is_active {
        return Ok(GateDecision::DeferActive);
    }

    Ok(GateDecision::Allow)
}

// ---------------------------------------------------------------------------
// Home Surface
// ---------------------------------------------------------------------------

/// Resolved home surface for pulse delivery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HomeSurface {
    pub chat_id: i64,
    pub channel: String,
    pub external_chat_id: String,
    pub chat_type: String,
}

use egopulse_storage::pulse_core::definition::{
    DeliverySpec, VALID_DELIVERY_CHANNELS, parse_web_chat_id,
};

/// Resolve the home surface for an agent.
///
/// Resolution order:
/// 1. `explicit_delivery` — if provided, resolve the exact chat from DB and
///    return `None` when it cannot be resolved. The user's stated destination
///    is never silently replaced by another conversation.
/// 2. Auto-resolve (no explicit delivery) — find the agent's most recent chat
///    on a sendable channel
/// 3. `None` — no sendable surface found
///
/// # Errors
/// Returns `StorageError` when the database query fails.
pub async fn resolve_home_surface(
    db: &Arc<Database>,
    agent_id: &str,
    available_channels: &[&str],
    explicit_delivery: Option<&DeliverySpec>,
) -> Result<Option<HomeSurface>, egopulse_core::error::StorageError> {
    if let Some(spec) = explicit_delivery {
        return resolve_explicit(db, agent_id, spec, available_channels).await;
    }

    resolve_auto(db, agent_id, available_channels).await
}

async fn resolve_explicit(
    db: &Arc<Database>,
    agent_id: &str,
    spec: &DeliverySpec,
    available_channels: &[&str],
) -> Result<Option<HomeSurface>, egopulse_core::error::StorageError> {
    if !available_channels.contains(&spec.channel.as_str()) {
        return Ok(None);
    }

    // Web is addressed by the WebUI's canonical session ID (`chat:{id}`), not
    // by a platform chat id. The chat id is global, so the resolved chat must
    // belong to this channel and agent.
    if spec.channel == "web" {
        let Some(chat_id) = parse_web_chat_id(&spec.external_chat_id) else {
            return Ok(None);
        };
        let chat = egopulse_storage::storage::call_blocking(db.clone(), move |db| {
            db.get_chat_by_id(chat_id)
        })
        .await?;
        return Ok(chat
            .filter(|info| info.channel == "web" && info.agent_id == agent_id)
            .map(home_surface_from_chat));
    }

    let channel = spec.channel.clone();
    // Users specify raw channel IDs (e.g. "1486391580586672158") but the DB
    // stores them in session-key format (e.g. "discord:1486391580586672158:agent:musa").
    // Build the full key so the query matches.
    let external_chat_id = format!(
        "{}:{}:agent:{}",
        spec.channel, spec.external_chat_id, agent_id
    );
    let agent_id = agent_id.to_string();

    let chat = egopulse_storage::storage::call_blocking(db.clone(), move |db| {
        db.get_chat_by_channel_external_and_agent(&channel, &external_chat_id, &agent_id)
    })
    .await?;

    Ok(chat.map(home_surface_from_chat))
}

fn home_surface_from_chat(chat: egopulse_storage::storage::ChatInfo) -> HomeSurface {
    HomeSurface {
        chat_id: chat.chat_id,
        channel: chat.channel,
        external_chat_id: chat.external_chat_id,
        chat_type: chat.chat_type,
    }
}

async fn resolve_auto(
    db: &Arc<Database>,
    agent_id: &str,
    available_channels: &[&str],
) -> Result<Option<HomeSurface>, egopulse_core::error::StorageError> {
    let sendable_channels = VALID_DELIVERY_CHANNELS
        .iter()
        .copied()
        .filter(|channel| available_channels.contains(channel))
        .collect::<Vec<_>>();
    if sendable_channels.is_empty() {
        return Ok(None);
    }

    let agent_id = agent_id.to_string();

    let chats = egopulse_storage::storage::call_blocking(db.clone(), move |db| {
        db.get_agent_chats_by_recent(&agent_id, &sendable_channels)
    })
    .await?;

    let Some(first) = chats.into_iter().next() else {
        return Ok(None);
    };

    Ok(Some(HomeSurface {
        chat_id: first.chat_id,
        channel: first.channel,
        external_chat_id: first.external_chat_id,
        chat_type: first.chat_type,
    }))
}

// ---------------------------------------------------------------------------
// Capsule
// ---------------------------------------------------------------------------

use egopulse_storage::pulse_core::definition::TemporalIntention;

const CORE_CONTRACT: &str = egopulse_storage::pulse_core::PULSE_CORE_CONTRACT;

/// Constructed Pulse Capsule ready to send to LLM.
#[derive(Clone, Debug)]
pub(crate) struct PulseCapsule {
    /// The complete prompt text to send as the user message.
    pub prompt: String,
}

/// The failed run a recovery activation continues.
#[derive(Clone, Debug)]
pub(crate) struct RecoveryContext {
    /// Run that failed.
    pub previous_run_id: String,
    /// Attempt number of the recovery activation.
    pub attempt: u32,
    pub started_at: String,
    pub finished_at: Option<String>,
    /// Error the failed run recorded.
    pub error: String,
    /// Failure entry of the failed run in the home conversation.
    pub failure_record: Option<String>,
}

/// Builds the capsule of an activation that recovers a failed run.
///
/// The intention and recent context are the same as for a normal activation;
/// the recovery section tells the agent to inspect the failure and the saved
/// tool history before continuing.
pub(crate) fn build_recovery_capsule(
    agent_id: &str,
    intention: &TemporalIntention,
    recent_messages: &[String],
    home_surface: &HomeSurface,
    now_rfc3339: &str,
    recovery: &RecoveryContext,
) -> PulseCapsule {
    const MAX_ERROR_CHARS: usize = 2000;

    let mut capsule = build_capsule(
        agent_id,
        intention,
        recent_messages,
        home_surface,
        now_rfc3339,
    );
    let prompt = &mut capsule.prompt;
    prompt.push_str(&format!(
        "\n\n## Recovery\n\n\
         This activation recovers a previous Pulse attempt that failed.\n\
         {RECOVERY_INSTRUCTIONS}\n\
         If the previous activation was meant to produce a report, finish it and return the report; do not return PULSE_OK just to end the recovery.\n\n"
    ));
    prompt.push_str(&format!("previous_run_id: {}\n", recovery.previous_run_id));
    prompt.push_str(&format!("attempt: {}\n", recovery.attempt));
    prompt.push_str(&format!("previous_started_at: {}\n", recovery.started_at));
    if let Some(finished_at) = &recovery.finished_at {
        prompt.push_str(&format!("previous_finished_at: {finished_at}\n"));
    }
    prompt.push_str(&format!(
        "error: {}\n",
        egopulse_core::util::text::truncate_by_chars(&recovery.error, MAX_ERROR_CHARS)
    ));
    if let Some(record) = &recovery.failure_record {
        prompt.push_str(&format!("failure_record: {record}\n"));
    }
    capsule
}

/// Maximum number of recent Home Surface messages included in a capsule.
pub(super) const PULSE_RECENT_MESSAGES_LIMIT: usize = 10;

/// Build a Pulse Capsule from the resolved components.
///
/// # Arguments
/// * `agent_id` - Agent identifier
/// * `intention` - The due intention
/// * `recent_messages` - Recent user-visible messages from Home Surface, oldest
///   first. The newest ones within [`CHANNEL_CONTEXT_MAX_CHARS`] are included.
/// * `home_surface` - The resolved home surface
/// * `now_rfc3339` - Current timestamp in RFC3339
pub(crate) fn build_capsule(
    agent_id: &str,
    intention: &TemporalIntention,
    recent_messages: &[String],
    home_surface: &HomeSurface,
    now_rfc3339: &str,
) -> PulseCapsule {
    let mut sections = String::new();

    // Header
    sections.push_str("# Pulse Activation\n\n");
    sections.push_str(&format!("agent_id: {agent_id}\n"));
    sections.push_str(&format!("intention_id: {}\n", intention.id));
    sections.push_str("trigger: temporal_due\n");
    sections.push_str("home_surface:\n");
    sections.push_str(&format!("  channel: {}\n", home_surface.channel));
    sections.push_str(&format!(
        "  external_chat_id: {}\n",
        home_surface.external_chat_id
    ));
    sections.push_str(&format!("now: {now_rfc3339}\n\n"));

    // Core Contract
    sections.push_str("## Core Contract\n\n");
    sections.push_str(CORE_CONTRACT);
    sections.push_str("\n\n");

    // Temporal Intention
    sections.push_str("## Temporal Intention\n\n");
    sections.push_str(&intention.attention);
    sections.push_str("\n\n");

    // Recent Visible Context
    sections.push_str("## Recent Visible Context\n\n");
    if recent_messages.is_empty() {
        sections.push_str("No recent context.\n\n");
    } else {
        sections.push_str(&join_recent_within_budget(
            recent_messages,
            CHANNEL_CONTEXT_MAX_CHARS,
        ));
        sections.push_str("\n\n");
    }

    PulseCapsule { prompt: sections }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use egopulse_storage::pulse_core::definition::TemporalSchedule;

    // --- Gate tests ---

    fn test_db() -> (Arc<Database>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = egopulse_storage::test_support::open_database(&db_path).expect("db");
        (Arc::new(db), dir)
    }

    #[tokio::test]
    async fn gate_blocks_duplicate_due_key() {
        let (db, _dir) = test_db();
        db.try_create_pulse_run("run-1", "agent-a", "int-1", "2025-01-01", "attention")
            .expect("create pulse run");

        let decision = evaluate_gate(&db, "agent-a", "int-1", "2025-01-01", false)
            .await
            .expect("gate");

        assert_eq!(decision, GateDecision::Duplicate);
    }

    #[tokio::test]
    async fn gate_defers_active_agent_without_run_record() {
        let (db, _dir) = test_db();

        let decision = evaluate_gate(&db, "agent-a", "int-1", "2025-01-01", true)
            .await
            .expect("gate");

        assert_eq!(decision, GateDecision::DeferActive);

        let has_run = db
            .has_pulse_due_run("agent-a", "int-1", "2025-01-01")
            .expect("has run");
        assert!(!has_run, "defer should not consume the due_key");
    }

    #[tokio::test]
    async fn gate_allows_deferred_due_key_on_next_tick() {
        let (db, _dir) = test_db();

        let first = evaluate_gate(&db, "agent-a", "int-1", "2025-01-01", true)
            .await
            .expect("gate first");
        assert_eq!(first, GateDecision::DeferActive);

        let second = evaluate_gate(&db, "agent-a", "int-1", "2025-01-01", false)
            .await
            .expect("gate second");
        assert_eq!(second, GateDecision::Allow);
    }

    // --- Home Surface tests ---

    fn insert_chat(
        db: &Database,
        channel: &str,
        external_chat_id: &str,
        chat_type: &str,
        agent_id: &str,
        last_message_time: &str,
    ) -> i64 {
        let chat_id = db
            .resolve_or_create_chat_id(channel, external_chat_id, chat_type, agent_id)
            .expect("create chat");
        let conn = egopulse_storage::test_support::connection(db).expect("pool");
        conn.execute(
            "UPDATE chats SET last_message_time = ?1 WHERE chat_id = ?2",
            rusqlite::params![last_message_time, chat_id],
        )
        .expect("set last_message_time");
        chat_id
    }

    #[tokio::test]
    async fn home_surface_uses_latest_sendable_agent_chat() {
        let (db, _dir) = test_db();

        let _discord_id = insert_chat(
            &db,
            "discord",
            "discord:111",
            "dm",
            "agent-a",
            "2024-01-01T00:00:00Z",
        );

        let telegram_id = insert_chat(
            &db,
            "telegram",
            "telegram:222",
            "dm",
            "agent-a",
            "2024-06-01T00:00:00Z",
        );

        let surface = resolve_home_surface(&db, "agent-a", &["discord", "telegram"], None)
            .await
            .expect("resolve")
            .expect("should find surface");

        assert_eq!(surface.chat_id, telegram_id);
        assert_eq!(surface.channel, "telegram");
    }

    #[tokio::test]
    async fn home_surface_uses_latest_web_chat_when_available() {
        // Arrange
        let (db, _dir) = test_db();

        let _discord_id = insert_chat(
            &db,
            "discord",
            "discord:111",
            "dm",
            "agent-a",
            "2024-01-01T00:00:00Z",
        );

        let web_id = insert_chat(
            &db,
            "web",
            "web:session-1:agent:agent-a",
            "web",
            "agent-a",
            "2024-06-01T00:00:00Z",
        );

        // Act
        let surface = resolve_home_surface(&db, "agent-a", &["discord", "telegram", "web"], None)
            .await
            .expect("resolve")
            .expect("should find surface");

        // Assert
        assert_eq!(surface.chat_id, web_id);
        assert_eq!(surface.channel, "web");
        assert_eq!(surface.external_chat_id, "web:session-1:agent:agent-a");
    }

    #[tokio::test]
    async fn home_surface_skips_chats_on_unavailable_channels() {
        let (db, _dir) = test_db();

        let discord_id = insert_chat(
            &db,
            "discord",
            "discord:333",
            "dm",
            "agent-a",
            "2024-01-01T00:00:00Z",
        );

        let _web_id = insert_chat(
            &db,
            "web",
            "web:444",
            "dm",
            "agent-a",
            "2024-06-01T00:00:00Z",
        );

        let surface = resolve_home_surface(&db, "agent-a", &["discord"], None)
            .await
            .expect("resolve")
            .expect("should find surface");

        assert_eq!(surface.chat_id, discord_id);
        assert_eq!(surface.channel, "discord");
    }

    #[tokio::test]
    async fn home_surface_skips_when_no_sendable_chat() {
        let (db, _dir) = test_db();

        insert_chat(
            &db,
            "web",
            "web:555",
            "dm",
            "agent-a",
            "2024-06-01T00:00:00Z",
        );

        let surface = resolve_home_surface(&db, "agent-a", &["discord", "telegram"], None)
            .await
            .expect("resolve");

        assert!(surface.is_none());
    }

    #[tokio::test]
    async fn home_surface_does_not_use_default_delivery() {
        let (db, _dir) = test_db();

        insert_chat(
            &db,
            "cli",
            "cli:666",
            "cli",
            "agent-a",
            "2024-06-01T00:00:00Z",
        );
        insert_chat(
            &db,
            "tui",
            "tui:777",
            "tui",
            "agent-a",
            "2024-06-01T00:00:00Z",
        );

        let surface = resolve_home_surface(&db, "agent-a", &["discord", "telegram"], None)
            .await
            .expect("resolve");

        assert!(surface.is_none());
    }

    #[tokio::test]
    async fn home_surface_skips_sendable_db_chat_when_adapter_unavailable() {
        let (db, _dir) = test_db();
        insert_chat(
            &db,
            "discord",
            "discord:888",
            "dm",
            "agent-a",
            "2024-06-01T00:00:00Z",
        );

        let surface = resolve_home_surface(&db, "agent-a", &["telegram"], None)
            .await
            .expect("resolve");

        assert!(surface.is_none());
    }

    // --- explicit delivery tests ---

    #[tokio::test]
    async fn explicit_delivery_resolves_from_db() {
        let (db, _dir) = test_db();

        let chat_id = insert_chat(
            &db,
            "discord",
            "discord:999:agent:agent-a",
            "dm",
            "agent-a",
            "2024-01-01T00:00:00Z",
        );

        let spec = DeliverySpec {
            channel: "discord".to_string(),
            external_chat_id: "999".to_string(),
        };

        let surface = resolve_home_surface(&db, "agent-a", &["discord"], Some(&spec))
            .await
            .expect("resolve")
            .expect("should find surface");

        assert_eq!(surface.chat_id, chat_id);
        assert_eq!(surface.channel, "discord");
        assert_eq!(surface.external_chat_id, "discord:999:agent:agent-a");
    }

    #[tokio::test]
    async fn explicit_web_delivery_resolves_by_session_id() {
        // Arrange
        let (db, _dir) = test_db();

        let chat_id = insert_chat(
            &db,
            "web",
            "web:session-1:agent:agent-a",
            "web",
            "agent-a",
            "2024-01-01T00:00:00Z",
        );
        let spec = DeliverySpec {
            channel: "web".to_string(),
            external_chat_id: format!("chat:{chat_id}"),
        };

        // Act
        let surface = resolve_home_surface(&db, "agent-a", &["web"], Some(&spec))
            .await
            .expect("resolve")
            .expect("should find surface");

        // Assert
        assert_eq!(surface.chat_id, chat_id);
        assert_eq!(surface.channel, "web");
        assert_eq!(surface.external_chat_id, "web:session-1:agent:agent-a");
    }

    #[tokio::test]
    async fn explicit_web_delivery_rejects_another_agents_session() {
        // Arrange
        let (db, _dir) = test_db();

        let chat_id = insert_chat(
            &db,
            "web",
            "web:session-1:agent:agent-b",
            "web",
            "agent-b",
            "2024-01-01T00:00:00Z",
        );
        let spec = DeliverySpec {
            channel: "web".to_string(),
            external_chat_id: format!("chat:{chat_id}"),
        };

        // Act
        let surface = resolve_home_surface(&db, "agent-a", &["web"], Some(&spec))
            .await
            .expect("resolve");

        // Assert
        assert!(surface.is_none());
    }

    #[tokio::test]
    async fn explicit_web_delivery_rejects_a_non_web_session() {
        // Arrange
        let (db, _dir) = test_db();

        let chat_id = insert_chat(
            &db,
            "discord",
            "discord:999:agent:agent-a",
            "dm",
            "agent-a",
            "2024-01-01T00:00:00Z",
        );
        let spec = DeliverySpec {
            channel: "web".to_string(),
            external_chat_id: format!("chat:{chat_id}"),
        };

        // Act
        let surface = resolve_home_surface(&db, "agent-a", &["web"], Some(&spec))
            .await
            .expect("resolve");

        // Assert
        assert!(surface.is_none());
    }

    #[tokio::test]
    async fn explicit_web_delivery_rejects_an_invalid_session_address() {
        // Arrange
        let (db, _dir) = test_db();

        let _chat_id = insert_chat(
            &db,
            "web",
            "web:session-1:agent:agent-a",
            "web",
            "agent-a",
            "2024-01-01T00:00:00Z",
        );
        let spec = DeliverySpec {
            channel: "web".to_string(),
            external_chat_id: "session-1".to_string(),
        };

        // Act
        let surface = resolve_home_surface(&db, "agent-a", &["web"], Some(&spec))
            .await
            .expect("resolve");

        // Assert
        assert!(surface.is_none());
    }

    #[tokio::test]
    async fn explicit_delivery_returns_none_when_chat_not_found() {
        let (db, _dir) = test_db();

        let _auto_chat = insert_chat(
            &db,
            "discord",
            "discord:auto:agent:agent-a",
            "dm",
            "agent-a",
            "2024-06-01T00:00:00Z",
        );

        let spec = DeliverySpec {
            channel: "discord".to_string(),
            external_chat_id: "nonexistent".to_string(),
        };

        let surface = resolve_home_surface(&db, "agent-a", &["discord"], Some(&spec))
            .await
            .expect("resolve");

        assert!(
            surface.is_none(),
            "an unresolvable explicit delivery must not fall back to another chat"
        );
    }

    #[tokio::test]
    async fn explicit_delivery_returns_none_when_adapter_missing() {
        let (db, _dir) = test_db();

        let _chat_id = insert_chat(
            &db,
            "discord",
            "discord:111:agent:agent-a",
            "dm",
            "agent-a",
            "2024-01-01T00:00:00Z",
        );

        let _auto_telegram_chat = insert_chat(
            &db,
            "telegram",
            "telegram:auto:agent:agent-a",
            "dm",
            "agent-a",
            "2024-06-01T00:00:00Z",
        );

        let spec = DeliverySpec {
            channel: "discord".to_string(),
            external_chat_id: "111".to_string(),
        };

        let surface = resolve_home_surface(&db, "agent-a", &["telegram"], Some(&spec))
            .await
            .expect("resolve");

        assert!(
            surface.is_none(),
            "an explicit delivery must not fall back to a different channel"
        );
    }

    #[tokio::test]
    async fn explicit_delivery_scoped_to_agent() {
        let (db, _dir) = test_db();

        let _other_agent_chat = insert_chat(
            &db,
            "discord",
            "discord:999:agent:agent-b",
            "dm",
            "agent-b",
            "2024-01-01T00:00:00Z",
        );

        let _auto_chat = insert_chat(
            &db,
            "discord",
            "discord:auto:agent:agent-a",
            "dm",
            "agent-a",
            "2024-06-01T00:00:00Z",
        );

        let spec = DeliverySpec {
            channel: "discord".to_string(),
            external_chat_id: "999".to_string(),
        };

        let surface = resolve_home_surface(&db, "agent-a", &["discord"], Some(&spec))
            .await
            .expect("resolve");

        assert!(
            surface.is_none(),
            "must not resolve to another agent's chat nor fall back to auto"
        );
    }

    #[tokio::test]
    async fn no_delivery_falls_back_to_auto_resolve() {
        let (db, _dir) = test_db();

        let chat_id = insert_chat(
            &db,
            "discord",
            "discord:auto:agent:agent-a",
            "dm",
            "agent-a",
            "2024-06-01T00:00:00Z",
        );

        let surface = resolve_home_surface(&db, "agent-a", &["discord"], None)
            .await
            .expect("resolve")
            .expect("should find surface");

        assert_eq!(surface.chat_id, chat_id);
        assert_eq!(surface.channel, "discord");
    }

    // --- Capsule tests ---

    fn test_intention() -> TemporalIntention {
        TemporalIntention {
            id: "morning_review".to_string(),
            enabled: true,
            schedule: TemporalSchedule::Daily {
                at: "09:00".to_string(),
            },
            attention: "Check today's schedule and unresolved items.".to_string(),
            delivery: None,
        }
    }

    fn test_home_surface() -> HomeSurface {
        HomeSurface {
            chat_id: 42,
            channel: "discord".to_string(),
            external_chat_id: "1234567890123456789".to_string(),
            chat_type: "dm".to_string(),
        }
    }

    #[test]
    fn capsule_includes_contract_intention_and_recent_context() {
        let intention = test_intention();
        let surface = test_home_surface();
        let recent = vec!["User said hello".to_string(), "Bot replied hi".to_string()];

        let capsule = build_capsule(
            "lyre",
            &intention,
            &recent,
            &surface,
            "2026-05-10T09:00:00+09:00",
        );

        let prompt = &capsule.prompt;
        assert!(prompt.contains("# Pulse Activation"));
        assert!(prompt.contains("agent_id: lyre"));
        assert!(prompt.contains("intention_id: morning_review"));
        assert!(prompt.contains("trigger: temporal_due"));
        assert!(prompt.contains("channel: discord"));
        assert!(prompt.contains("external_chat_id: 1234567890123456789"));
        assert!(prompt.contains("now: 2026-05-10T09:00:00+09:00"));
        assert!(prompt.contains("## Core Contract"));
        assert!(prompt.contains("PULSE_OK"));
        assert!(prompt.contains("## Temporal Intention"));
        assert!(prompt.contains("Check today's schedule and unresolved items."));
        assert!(prompt.contains("## Recent Visible Context"));
        assert!(prompt.contains("User said hello"));
        assert!(prompt.contains("Bot replied hi"));
    }

    #[test]
    fn recovery_capsule_adds_the_failed_run_after_the_normal_capsule() {
        // Arrange
        let intention = test_intention();
        let surface = test_home_surface();
        let recovery = RecoveryContext {
            previous_run_id: "run-1".to_string(),
            attempt: 2,
            started_at: "2026-05-10T09:00:00+09:00".to_string(),
            finished_at: Some("2026-05-10T09:45:00+09:00".to_string()),
            error: "activation_timeout: no result within 2700s".to_string(),
            failure_record: Some("pulse:run-1:output".to_string()),
        };

        // Act
        let capsule = build_recovery_capsule(
            "lyre",
            &intention,
            &[],
            &surface,
            "2026-05-10T09:50:00+09:00",
            &recovery,
        );

        // Assert
        let prompt = &capsule.prompt;
        let (normal, recovery_section) = prompt
            .split_once("\n\n## Recovery\n\n")
            .expect("recovery section");
        assert!(normal.contains("## Temporal Intention"));
        assert!(recovery_section.starts_with(&format!(
            "This activation recovers a previous Pulse attempt that failed.\n{RECOVERY_INSTRUCTIONS}\n"
        )));
        assert!(
            !recovery_section.contains("\n "),
            "lines must not carry source indentation"
        );
        assert!(recovery_section.contains("previous_run_id: run-1\n"));
        assert!(recovery_section.contains("attempt: 2\n"));
        assert!(recovery_section.contains("previous_finished_at: 2026-05-10T09:45:00+09:00\n"));
        assert!(recovery_section.contains("error: activation_timeout: no result within 2700s\n"));
        assert!(recovery_section.contains("failure_record: pulse:run-1:output\n"));
    }

    #[test]
    fn capsule_uses_recent_visible_messages_from_messages_table() {
        let intention = test_intention();
        let surface = test_home_surface();
        let mut recent = Vec::new();
        for i in 0..PULSE_RECENT_MESSAGES_LIMIT {
            recent.push(format!("Message number {i}"));
        }

        let capsule = build_capsule(
            "lyre",
            &intention,
            &recent,
            &surface,
            "2026-05-10T09:00:00+09:00",
        );

        let prompt = &capsule.prompt;
        for i in 0..PULSE_RECENT_MESSAGES_LIMIT {
            assert!(
                prompt.contains(&format!("Message number {i}")),
                "prompt should contain message {i}"
            );
        }
    }

    #[test]
    fn capsule_keeps_the_newest_messages_within_the_character_budget() {
        // Arrange
        let recent = vec![
            "old message".to_string(),
            "z".repeat(CHANNEL_CONTEXT_MAX_CHARS),
            "newer message".to_string(),
            "newest message".to_string(),
        ];

        // Act
        let capsule = build_capsule(
            "lyre",
            &test_intention(),
            &recent,
            &test_home_surface(),
            "2026-05-10T09:00:00+09:00",
        );

        // Assert
        let (_, context) = capsule
            .prompt
            .split_once("## Recent Visible Context\n\n")
            .expect("recent context section");
        assert_eq!(context, "newer message\nnewest message\n\n");
    }

    #[test]
    fn capsule_excludes_full_session_and_internal_history() {
        let intention = test_intention();
        let surface = test_home_surface();

        let capsule = build_capsule(
            "lyre",
            &intention,
            &[],
            &surface,
            "2026-05-10T09:00:00+09:00",
        );

        let prompt = &capsule.prompt;
        assert!(
            !prompt.contains("## Full Session"),
            "capsule should not contain full session section"
        );
        assert!(
            !prompt.contains("## Internal History"),
            "capsule should not contain internal history section"
        );
        assert!(
            !prompt.contains("session_history"),
            "capsule should not contain session_history"
        );

        assert!(prompt.contains("# Pulse Activation"));
        assert!(prompt.contains("## Core Contract"));
    }

    #[test]
    fn capsule_shows_no_recent_context_when_empty() {
        let intention = test_intention();
        let surface = test_home_surface();

        let capsule = build_capsule(
            "lyre",
            &intention,
            &[],
            &surface,
            "2026-05-10T09:00:00+09:00",
        );

        assert!(
            capsule.prompt.contains("No recent context."),
            "capsule should show 'No recent context.' when no messages"
        );
    }
}
