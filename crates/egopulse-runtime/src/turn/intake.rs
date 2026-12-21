//! Runtime boundary for channel-originated input.
//!
//! Channels normalize platform events first; this module translates those
//! normalized inputs into EgoPulse runtime work: `SurfaceContext`, Channel Log
//! persistence, and scheduled turn submission.

use std::sync::Arc;

use super::context::TurnContext;
use crate::agent_loop::session::resolve_chat_id;
use egopulse_core::conversation::{ConversationScope, SurfaceContext};
use egopulse_core::error::EgoPulseError;
use egopulse_core::observability::metrics;
use egopulse_core::turn_contract::RejectReason;
use egopulse_core::turn_contract::{
    ScheduledTurn, canonical_request_hash, serialize_scheduled_turn,
};
use egopulse_storage::storage::{AcceptOutcome, AcceptTurnParams};
use egopulse_storage::storage::{
    MessageKind, SenderKind, StageToolFollowupOutcome, StoredMessage, call_blocking,
};

/// Outcome of trying to attach ordinary human input to the current Tool phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolFollowupOutcome {
    /// The follow-up is durable and will be injected after Tool completion.
    Accepted,
    /// No unique `tools_pending` Turn exists; the caller should use normal
    /// input handling for this message.
    NoToolPhase,
}

/// Platform-specific key used to resolve a multi-agent Channel Log chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelLogKey {
    Discord(u64),
    Telegram(i64),
}

/// Human-originated message to persist in a multi-agent Channel Log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HumanChannelLogMessage {
    pub key: ChannelLogKey,
    pub scope: ConversationScope,
    pub id: String,
    pub sender_id: String,
    pub content: String,
    pub timestamp: String,
    pub recipient_agent_id: Option<String>,
}

/// Returns the storage scope represented by a channel's `secret` flag.
pub fn channel_scope_from_secret(secret: bool) -> ConversationScope {
    if secret {
        ConversationScope::Secret
    } else {
        ConversationScope::Normal
    }
}

/// Builds a surface context from channel-normalized input metadata.
pub fn build_channel_context(
    channel: &str,
    surface_user: &str,
    surface_thread: &str,
    chat_type: &str,
    agent_id: &str,
    scope: ConversationScope,
) -> SurfaceContext {
    let mut context = SurfaceContext::new(
        channel.to_string(),
        surface_user.to_string(),
        surface_thread.to_string(),
        chat_type.to_string(),
        agent_id.to_string(),
    );
    context.scope = scope;
    context
}

/// Resolves a Channel Log chat and stores one human-originated message.
pub async fn store_human_channel_log_message(
    state: &TurnContext,
    message: HumanChannelLogMessage,
) -> Option<i64> {
    let db = state.db_for(message.scope);
    let key = message.key;
    match call_blocking(Arc::clone(&db), move |db| match key {
        ChannelLogKey::Discord(channel_id) => db.resolve_channel_log_chat_id(channel_id),
        ChannelLogKey::Telegram(chat_id) => db.resolve_telegram_channel_log_chat_id(chat_id),
    })
    .await
    {
        Ok(chat_id) => {
            let stored = StoredMessage {
                id: message.id,
                chat_id,
                sender_id: message.sender_id,
                content: message.content,
                sender_kind: SenderKind::User,
                timestamp: message.timestamp,
                message_kind: MessageKind::Message,
                recipient_agent_id: message.recipient_agent_id,
                seq: None,
                turn_id: None,
                parent_message_id: None,
                finish_reason: None,
            };
            if let Err(error) = call_blocking(db, move |db| db.store_message_only(&stored)).await {
                tracing::warn!(
                    key = ?message.key,
                    error = %error,
                    "failed to store human message in Channel Log"
                );
            }
            Some(chat_id)
        }
        Err(error) => {
            tracing::warn!(
                key = ?message.key,
                error = %error,
                "failed to resolve Channel Log chat_id"
            );
            None
        }
    }
}

/// Attempts to durably stage ordinary human input for the unique Tool phase
/// of the context's chat.
pub async fn try_stage_tool_followup(
    state: &Arc<TurnContext>,
    context: SurfaceContext,
    input: String,
) -> Result<ToolFollowupOutcome, EgoPulseError> {
    Ok(
        match try_stage_tool_followup_with_turn_id(state, context, input).await? {
            Some(_) => ToolFollowupOutcome::Accepted,
            None => ToolFollowupOutcome::NoToolPhase,
        },
    )
}

/// Attempts to durably stage ordinary input and returns its owning Turn ID.
pub async fn try_stage_tool_followup_with_turn_id(
    state: &Arc<TurnContext>,
    mut context: SurfaceContext,
    input: String,
) -> Result<Option<String>, EgoPulseError> {
    if !state.supervisor.accepting_inputs() {
        tracing::info!("tool follow-up rejected: runtime not accepting input (shutdown)");
        metrics::inc_turn_queue_rejections("shutdown");
        return Err(EgoPulseError::ShutdownRequested);
    }
    if context.request_key.is_empty() {
        context.request_key = uuid::Uuid::new_v4().to_string();
    }
    let chat_id = resolve_chat_id(&state.turn_services(), &context).await?;
    let request_payload_hash = canonical_request_hash(&context, &input);
    let request_key = context.request_key;
    let sender_id = context.surface_user;
    let timestamp = chrono::Utc::now().to_rfc3339();
    let result = call_blocking(state.db_for(context.scope), move |db| {
        db.stage_tool_followup(
            chat_id,
            &request_key,
            &request_payload_hash,
            &sender_id,
            &input,
            &timestamp,
        )
    })
    .await?;
    Ok(match result {
        StageToolFollowupOutcome::Accepted(message) => Some(message.turn_id.ok_or_else(|| {
            EgoPulseError::Storage(egopulse_core::error::StorageError::CorruptData(
                "staged follow-up has no owning Turn".to_string(),
            ))
        })?),
        StageToolFollowupOutcome::NoToolPhase => None,
    })
}

/// Reports whether the context's chat has a non-terminal durable Turn.
pub async fn session_has_unfinished_turn(
    state: &Arc<TurnContext>,
    context: &SurfaceContext,
) -> Result<bool, EgoPulseError> {
    let chat_id = resolve_chat_id(&state.turn_services(), context).await?;
    call_blocking(state.db_for(context.scope), move |db| {
        db.has_unfinished_turn(chat_id)
    })
    .await
    .map_err(EgoPulseError::from)
}

/// Durably accepts a scheduled turn without handing it to the in-memory
/// scheduler. Promotion of staged follow-ups uses this boundary to finish its
/// staged-row cleanup before any child turn can start writing conversation
/// state.
pub(crate) async fn accept_scheduled_turn(
    state: &Arc<TurnContext>,
    mut scheduled: ScheduledTurn,
) -> Result<AcceptedScheduledTurn, RejectReason> {
    if scheduled.received_at.is_none() {
        scheduled.received_at = Some(chrono::Utc::now().to_rfc3339());
    }
    if scheduled.config_snapshot.is_none() {
        scheduled.config_snapshot = Some(state.config_manager.current_blocking());
    }

    // An empty request_key would collide on UNIQUE(chat_id, request_key) and
    // make every keyless turn on the same chat look like a duplicate. Assign a
    // stable key before the request is persisted so recovery reuses the same
    // one.
    if scheduled.context.request_key.is_empty() {
        scheduled.context.request_key = uuid::Uuid::new_v4().to_string();
    }
    // Generate the origin id at the acceptance boundary so live execution and
    // post-crash recovery share one identity (the DB row stores the same id).
    if scheduled.origin_id.is_empty() {
        scheduled.origin_id = uuid::Uuid::new_v4().to_string();
        scheduled.context.origin_id = scheduled.origin_id.clone();
    }
    let origin_id = scheduled.origin_id.clone();

    // Refuse new input the moment shutdown begins, before any commit.
    if !state.supervisor.accepting_inputs() {
        tracing::info!("turn rejected: runtime not accepting inputs (shutdown)");
        metrics::inc_turn_queue_rejections("shutdown");
        return Err(RejectReason::Shutdown);
    }

    // Acceptance-time origin checks BEFORE the commit so a rejected turn leaves
    // no runnable row: a terminated chain or a full origin tracker.
    if let Err(reason) = state.turn_tracker.reserve(&origin_id) {
        tracing::warn!(reason = %reason, "turn rejected at acceptance: origin tracker");
        metrics::inc_turn_queue_rejections(reason.as_str());
        return Err(reason);
    }

    // Durably accept the turn. On failure release the reservation so tracker
    // capacity is not leaked, and reject so the caller retries. Capacity
    // rejections (per-session / global durable-pending limits) are surfaced as
    // their own reason codes so callers can return the correct 429; they were
    // decided inside the same transaction as the INSERT, so no runnable row is
    // left behind.
    let accepted = match durably_accept_turn(state, &scheduled).await {
        Ok(outcome) => outcome,
        Err(error) => {
            state.turn_tracker.release(&origin_id);
            let reason = match &error {
                egopulse_core::error::EgoPulseError::Storage(
                    egopulse_core::error::StorageError::TurnSessionQueueFull,
                ) => {
                    tracing::info!(
                        chat_id = ?scheduled.context,
                        "turn rejected: per-session durable queue full"
                    );
                    metrics::inc_turn_queue_rejections("session_queue_full");
                    RejectReason::SessionQueueFull
                }
                egopulse_core::error::EgoPulseError::Storage(
                    egopulse_core::error::StorageError::TurnGlobalQueueFull,
                ) => {
                    tracing::info!("turn rejected: global durable queue full");
                    metrics::inc_turn_queue_rejections("global_queue_full");
                    RejectReason::GlobalQueueFull
                }
                egopulse_core::error::EgoPulseError::Storage(
                    egopulse_core::error::StorageError::Conflict(_),
                ) => {
                    metrics::inc_turn_queue_rejections("request_conflict");
                    RejectReason::RequestConflict
                }
                _ => {
                    tracing::warn!(error = %error, "durable accept failed; rejecting turn");
                    metrics::inc_turn_queue_rejections(RejectReason::Internal.as_str());
                    RejectReason::Internal
                }
            };
            return Err(reason);
        }
    };

    let run = match accepted {
        egopulse_storage::storage::AcceptOutcome::Created(run) => run,
        // Same request already accepted elsewhere: do not start a second
        // execution. Release this reservation; the existing owner holds its own.
        egopulse_storage::storage::AcceptOutcome::Existing(run) => {
            state.turn_tracker.release(&origin_id);
            return Ok(AcceptedScheduledTurn::Existing(Box::new(run)));
        }
    };
    // Stamp authoritative ids from the DB row; it is the source of truth for
    // execution, not the tentative ScheduledTurn id.
    scheduled.turn_id = run.turn_id.clone();
    if let Some(canonical_origin) = run.origin_id.as_deref() {
        scheduled.origin_id = canonical_origin.to_string();
        scheduled.context.origin_id = canonical_origin.to_string();
    }

    Ok(AcceptedScheduledTurn::Created(Box::new(scheduled)))
}

pub(crate) enum AcceptedScheduledTurn {
    Created(Box<ScheduledTurn>),
    Existing(Box<egopulse_storage::storage::TurnRun>),
}

/// Persists the full request to `turn_runs` as `accepted` before scheduling.
///
/// Uses the same `(chat_id, request_key)` identity and canonical payload hash
/// the executor will use, so the executor's later `accept_or_get_turn` call
/// finds the same row (idempotent `Existing`) instead of creating a duplicate.
/// The fully serialized [`ScheduledTurn`] is stored in `scheduled_request_json`
/// so the turn dispatcher can rebuild and resume it after a crash.
async fn durably_accept_turn(
    state: &TurnContext,
    scheduled: &ScheduledTurn,
) -> Result<AcceptOutcome, EgoPulseError> {
    let scope = scheduled.context.scope;
    let chat_id = resolve_chat_id(&state.turn_services(), &scheduled.context).await?;
    let request_hash = canonical_request_hash(&scheduled.context, &scheduled.input);
    let scheduled_json = serialize_scheduled_turn(scheduled)?;
    let snapshot = scheduled
        .config_snapshot
        .clone()
        .unwrap_or_else(|| state.config_manager.current_blocking());
    let request_key = scheduled.context.request_key.clone();
    let origin_id = if scheduled.origin_id.is_empty() {
        None
    } else {
        Some(scheduled.origin_id.clone())
    };
    let revision = snapshot.revision as i64;
    let fingerprint = snapshot.fingerprint.clone();
    call_blocking(state.db_for(scope), move |db| {
        db.accept_or_get_turn(AcceptTurnParams {
            chat_id,
            request_key: &request_key,
            config_revision: revision,
            config_fingerprint: Some(&fingerprint),
            request_payload_hash: &request_hash,
            origin_id: origin_id.as_deref(),
            scheduled_request_json: Some(&scheduled_json),
        })
    })
    .await
    .map_err(EgoPulseError::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_support::build_sleep_state;

    fn build_test_state(dir: &tempfile::TempDir) -> TurnContext {
        let config = egopulse_core::test_support::test_config(dir.path().to_str().expect("utf8"));
        build_sleep_state(config, Some(dir.path().join("egopulse.config.yaml")))
    }

    #[test]
    fn channel_scope_from_secret_maps_channel_flag() {
        assert_eq!(channel_scope_from_secret(true), ConversationScope::Secret);
        assert_eq!(channel_scope_from_secret(false), ConversationScope::Normal);
    }

    #[test]
    fn build_channel_context_applies_scope_and_session_identity() {
        let context = build_channel_context(
            "discord",
            "alice",
            "123",
            "discord",
            "reviewer",
            ConversationScope::Secret,
        );

        assert_eq!(context.channel, "discord");
        assert_eq!(context.surface_user, "alice");
        assert_eq!(context.surface_thread, "123");
        assert_eq!(context.chat_type, "discord");
        assert_eq!(context.agent_id, "reviewer");
        assert_eq!(context.scope, ConversationScope::Secret);
        assert_eq!(context.session_key(), "discord:123:agent:reviewer");
    }

    #[tokio::test]
    async fn store_human_channel_log_message_persists_discord_message() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_test_state(&dir);

        let chat_id = store_human_channel_log_message(
            &state,
            HumanChannelLogMessage {
                key: ChannelLogKey::Discord(42),
                scope: ConversationScope::Normal,
                id: "cl-42".to_string(),
                sender_id: "user:discord:7".to_string(),
                content: "hello".to_string(),
                timestamp: "2026-06-25T00:00:00Z".to_string(),
                recipient_agent_id: Some("lyre".to_string()),
            },
        )
        .await
        .expect("channel log chat id");

        let messages = state
            .db_for(ConversationScope::Normal)
            .get_recent_messages(chat_id, 10)
            .expect("messages");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].id, "cl-42");
        assert_eq!(messages[0].sender_id, "user:discord:7");
        assert_eq!(messages[0].sender_kind, SenderKind::User);
        assert_eq!(messages[0].content, "hello");
        assert_eq!(messages[0].recipient_agent_id.as_deref(), Some("lyre"));
    }

    #[tokio::test]
    async fn tool_followup_is_rejected_during_shutdown_before_resolution() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = Arc::new(build_test_state(&dir));
        state.supervisor.shutdown().await;
        let context = build_channel_context(
            "cli",
            "local_user",
            "shutdown-follow-up",
            "cli",
            "default",
            ConversationScope::Normal,
        );

        // Act
        let result = try_stage_tool_followup(&state, context, "follow-up".to_string()).await;

        // Assert
        assert!(matches!(result, Err(EgoPulseError::ShutdownRequested)));
    }
}
