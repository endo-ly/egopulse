//! Pulse output handling — routes activation results to the appropriate destination.
//!
//! After a Pulse Activation completes, this module decides what happens:
//! - **PULSE_OK** (silent): updates the pulse run, does not send or persist anything.
//! - **Notification**: persists a synthetic conversation turn to the normal session
//!   (updating both messages and session snapshot), sends to the channel adapter,
//!   and updates the pulse run.

use std::sync::Arc;

use tracing::{error, warn};

use crate::agent_loop::session::{
    LoadedSession, PersistedTurn, persist_phase, persist_phase_messages,
};
use crate::agent_loop::session_snapshot::SessionContext;
use crate::agent_loop::tool_execution::TOOL_RESULT_PREVIEW_MAX_CHARS;
use crate::pulse::capsule::HomeSurface;
use crate::pulse::runner::{ActivationResult, ToolPhase};
use crate::turn::TurnContext;
use crate::turn::notification::{NotificationFact, publish_notification};
use egopulse_core::conversation::{ConversationChanged, ConversationScope, SystemEventKind};
use egopulse_core::error::{ChannelError, EgoPulseError};
use egopulse_core::messages::Message;
use egopulse_core::util::text::truncate_by_chars;
use egopulse_storage::pulse_core::definition::{TemporalIntention, format_schedule};
use egopulse_storage::pulse_core::message_id;
use egopulse_storage::storage::{
    FailureEntry, MessageKind, PulseOutputKind, RecoveryPlan, StoredMessage,
};

/// Result of output handling.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OutputResult {
    /// Whether a notification was sent.
    pub notified: bool,
    /// The chat_id where the notification was sent (if any).
    pub chat_id: Option<i64>,
    /// The message_id of the sent notification (if any).
    pub message_id: Option<String>,
    /// The output text.
    pub output_text: String,
    /// The output kind (silent or notify).
    pub output_kind: PulseOutputKind,
}

/// Handle the output of a Pulse Activation.
///
/// - **PULSE_OK**: updates the pulse run as silent success. No session persistence.
/// - **Notification**: persists a synthetic conversation turn to the normal session
///   (updating both messages table AND session snapshot), sends via channel adapter,
///   and updates the pulse run.
///
/// # Errors
/// Returns `EgoPulseError` when database persistence, channel delivery, or pulse run updates fail.
pub(crate) async fn handle_output(
    state: &TurnContext,
    agent_id: &str,
    intention: &TemporalIntention,
    home_surface: &HomeSurface,
    activation_result: &ActivationResult,
    pulse_run_id: &str,
) -> Result<OutputResult, EgoPulseError> {
    match activation_result.output_kind {
        PulseOutputKind::Silent => {
            handle_silent(&state.db, &activation_result.output_text, pulse_run_id).await
        }
        PulseOutputKind::Notify => {
            handle_notify(
                state,
                agent_id,
                intention,
                home_surface,
                activation_result,
                pulse_run_id,
            )
            .await
        }
    }
}

/// Records a failed activation and marks the run failed.
///
/// The failure is part of the agent's experience: the synthetic input and the
/// completed tool phases are saved like a notified activation, and the failure
/// itself is saved as a system entry the next Turn reads. Marking the run
/// failed plans its recovery in the same transaction as that entry. Saving the
/// input and phases is best-effort; the run is marked failed even when they
/// cannot be stored.
///
/// # Errors
/// Returns [`EgoPulseError`] when the pulse run cannot be marked failed.
pub(crate) async fn handle_failure(
    state: &TurnContext,
    agent_id: &str,
    intention: &TemporalIntention,
    home_surface: &HomeSurface,
    pulse_run_id: &str,
    tool_phases: &[ToolPhase],
    error: &EgoPulseError,
) -> Result<Option<RecoveryPlan>, EgoPulseError> {
    let chat_id = home_surface.chat_id;
    let entry = match persist_failed_activation(
        state,
        agent_id,
        intention,
        chat_id,
        pulse_run_id,
        tool_phases,
    )
    .await
    {
        Ok(()) => Some(FailureEntry {
            chat_id,
            message_id: message_id::output(pulse_run_id),
            turn_id: None,
            text: format_failure_content(intention, error),
            event: SystemEventKind::PulseFailure,
        }),
        Err(persist_error) => {
            warn!(
                error = %persist_error,
                agent_id,
                intention_id = %intention.id,
                pulse_run_id,
                "pulse failure persistence failed"
            );
            None
        }
    };

    let run_id = pulse_run_id.to_string();
    let error_message = error.to_string();
    let class = error.failure_class();
    let recorded_entry = entry.is_some();
    let plan = egopulse_storage::storage::call_blocking(Arc::clone(&state.db), move |db| {
        db.fail_pulse_run(&run_id, &error_message, class, entry.as_ref())
    })
    .await?;
    if recorded_entry {
        state.conversation_events.publish(ConversationChanged {
            scope: ConversationScope::Normal,
            chat_id,
        });
    }
    Ok(plan)
}

/// Silent path: update pulse run, return without persisting anything.
async fn handle_silent(
    db: &Arc<egopulse_storage::storage::Database>,
    output_text: &str,
    pulse_run_id: &str,
) -> Result<OutputResult, EgoPulseError> {
    let output_text_owned = output_text.to_string();
    let pulse_run_id_owned = pulse_run_id.to_string();
    egopulse_storage::storage::call_blocking(db.clone(), move |db| {
        db.update_pulse_run_success(
            &pulse_run_id_owned,
            None,
            None,
            PulseOutputKind::Silent,
            &output_text_owned,
        )
    })
    .await?;

    Ok(OutputResult {
        notified: false,
        chat_id: None,
        message_id: None,
        output_text: output_text.to_string(),
        output_kind: PulseOutputKind::Silent,
    })
}

/// Notification path: send to channel, persist synthetic turn with session snapshot, update pulse run.
async fn handle_notify(
    state: &TurnContext,
    agent_id: &str,
    intention: &TemporalIntention,
    home_surface: &HomeSurface,
    activation_result: &ActivationResult,
    pulse_run_id: &str,
) -> Result<OutputResult, EgoPulseError> {
    let chat_id = home_surface.chat_id;
    let output_text = &activation_result.output_text;

    let adapter = match state.channels.get(&home_surface.channel) {
        Some(a) => a,
        None => {
            warn!(
                channel = %home_surface.channel,
                "pulse channel adapter not found, marking run as failed"
            );
            let error = ChannelError::NotFound(format!(
                "channel adapter not found: {}",
                home_surface.channel
            ));
            mark_pulse_run_failed_or_log(&state.db, pulse_run_id, &error.to_string()).await;
            return Err(EgoPulseError::Channel(error));
        }
    };

    // Send first — if delivery fails, nothing is persisted to the session.
    if let Err(e) = adapter
        .send_text(&home_surface.external_chat_id, output_text)
        .await
    {
        warn!(
            error = %e,
            channel = %home_surface.channel,
            "pulse send failed"
        );
        let error = ChannelError::SendFailed(format!("pulse channel send failed: {e}"));
        mark_pulse_run_failed_or_log(&state.db, pulse_run_id, &error.to_string()).await;
        return Err(EgoPulseError::Channel(error));
    }

    // Delivery succeeded — persist the notification to session.
    let message_id = match persist_notification_with_session(
        state,
        agent_id,
        intention,
        chat_id,
        activation_result,
        pulse_run_id,
    )
    .await
    {
        Ok(id) => id,
        Err(e) => {
            warn!(
                error = %e,
                agent_id,
                intention_id = %intention.id,
                "pulse notification persistence failed (message was delivered)"
            );
            let error_msg = e.to_string();
            mark_pulse_run_failed_or_log(&state.db, pulse_run_id, &error_msg).await;
            return Err(e);
        }
    };

    publish_notification(
        &state.notification_events,
        ConversationScope::Normal,
        NotificationFact::Pulse {
            chat_id,
            message_id: message_id.clone(),
        },
    );

    let msg_id_for_update = message_id.clone();
    let output_for_update = output_text.to_string();
    let pulse_run_id_owned = pulse_run_id.to_string();
    egopulse_storage::storage::call_blocking(Arc::clone(&state.db), move |db| {
        db.update_pulse_run_success(
            &pulse_run_id_owned,
            Some(chat_id),
            Some(&msg_id_for_update),
            PulseOutputKind::Notify,
            &output_for_update,
        )
    })
    .await?;

    Ok(OutputResult {
        notified: true,
        chat_id: Some(chat_id),
        message_id: Some(message_id),
        output_text: output_text.to_string(),
        output_kind: PulseOutputKind::Notify,
    })
}

async fn mark_pulse_run_failed_or_log(
    db: &Arc<egopulse_storage::storage::Database>,
    pulse_run_id: &str,
    error_message: &str,
) {
    let db = Arc::clone(db);
    let run_id = pulse_run_id.to_string();
    let error_message = error_message.to_string();
    let result = egopulse_storage::storage::call_blocking(db, move |db| {
        db.update_pulse_run_failed(&run_id, &error_message)
    })
    .await;
    if let Err(update_err) = result {
        error!(
            pulse_run_id = %pulse_run_id,
            error = %update_err,
            "failed to mark pulse_run as failed"
        );
    }
}

async fn persist_failed_activation(
    state: &TurnContext,
    agent_id: &str,
    intention: &TemporalIntention,
    chat_id: i64,
    pulse_run_id: &str,
    tool_phases: &[ToolPhase],
) -> Result<(), EgoPulseError> {
    let loaded = crate::agent_loop::session::load_messages_for_turn(
        &state.turn_services(),
        ConversationScope::Normal,
        chat_id,
    )
    .await?;
    let (revision, session_context) =
        persist_pulse_input(state, intention, chat_id, pulse_run_id, loaded).await?;
    persist_tool_phases(
        state,
        agent_id,
        chat_id,
        pulse_run_id,
        tool_phases,
        revision,
        session_context,
    )
    .await?;
    Ok(())
}

async fn persist_pulse_input(
    state: &TurnContext,
    intention: &TemporalIntention,
    chat_id: i64,
    pulse_run_id: &str,
    loaded: LoadedSession,
) -> Result<(i64, SessionContext), EgoPulseError> {
    let synthetic_input = StoredMessage {
        id: message_id::input(pulse_run_id),
        sender_id: "pulse".to_string(),
        message_kind: MessageKind::SystemEvent,
        ..StoredMessage::user(
            chat_id,
            "pulse".to_string(),
            format_synthetic_content(intention),
        )
    };
    let synthetic_message = Message::user(&synthetic_input.content);
    let mut session_context = SessionContext {
        checkpoint: loaded.context.checkpoint.clone(),
        messages: Arc::new((*loaded.context.messages).clone()),
        last_usage: loaded.context.last_usage.clone(),
    };
    let mut input_messages = (*session_context.messages).clone();
    input_messages.push(synthetic_message.clone());
    session_context.messages = Arc::new(input_messages);

    let PersistedTurn { revision, context } = persist_phase(
        &state.turn_services(),
        ConversationScope::Normal,
        synthetic_input,
        synthetic_message,
        session_context,
        loaded.session_revision,
    )
    .await?;
    Ok((revision, context))
}

async fn persist_tool_phases(
    state: &TurnContext,
    agent_id: &str,
    chat_id: i64,
    pulse_run_id: &str,
    tool_phases: &[ToolPhase],
    mut revision: i64,
    mut session_context: SessionContext,
) -> Result<(i64, SessionContext), EgoPulseError> {
    for phase in tool_phases {
        let mut messages = (*session_context.messages).clone();
        messages.push(phase.assistant_message.clone());
        session_context.messages = Arc::new(messages);
        let PersistedTurn {
            revision: next_revision,
            context: persisted_context,
        } = persist_phase(
            &state.turn_services(),
            ConversationScope::Normal,
            StoredMessage {
                id: phase.assistant_message_id.clone(),
                ..StoredMessage::assistant(
                    chat_id,
                    agent_id.to_string(),
                    phase.assistant_text.clone(),
                )
            },
            phase.assistant_message.clone(),
            session_context,
            Some(revision),
        )
        .await?;
        revision = next_revision;
        session_context = persisted_context;

        if !phase.tool_messages.is_empty() {
            let mut messages = (*session_context.messages).clone();
            messages.extend(phase.tool_messages.iter().cloned());
            session_context.messages = Arc::new(messages);
            let PersistedTurn {
                revision: next_revision,
                context: persisted_context,
            } = persist_phase_messages(
                &state.turn_services(),
                ConversationScope::Normal,
                StoredMessage {
                    id: message_id::tool_result(pulse_run_id),
                    ..StoredMessage::tool_result_preview(
                        chat_id,
                        agent_id.to_string(),
                        truncate_by_chars(
                            &phase.tool_result_preview,
                            TOOL_RESULT_PREVIEW_MAX_CHARS,
                        ),
                        phase.assistant_message_id.clone(),
                    )
                },
                phase.tool_messages.clone(),
                session_context,
                Some(revision),
            )
            .await?;
            revision = next_revision;
            session_context = persisted_context;
        }
    }
    Ok((revision, session_context))
}

/// Builds the conversation entry of a failed Pulse activation.
///
/// The entry is read by both the user and the agent, so it carries the
/// user-facing error summary; the full error stays in `pulse_runs`.
fn format_failure_content(intention: &TemporalIntention, error: &EgoPulseError) -> String {
    format!(
        "[Pulse: {}] failed.\nSchedule: {}\nError: {}",
        intention.id,
        format_schedule(&intention.schedule),
        error.user_facing_summary()
    )
}

/// Build the synthetic user-visible content for a Pulse intention injection.
///
/// Format:
/// ```text
/// [Pulse: <intention_id>]
/// Schedule: <schedule>
/// Attention:
/// <attention>
/// ```
fn format_synthetic_content(intention: &TemporalIntention) -> String {
    let schedule_text = format_schedule(&intention.schedule);
    format!(
        "[Pulse: {}]\nSchedule: {}\nAttention:\n{}",
        intention.id,
        schedule_text,
        intention.attention.trim()
    )
}

async fn persist_notification_with_session(
    state: &TurnContext,
    agent_id: &str,
    intention: &TemporalIntention,
    chat_id: i64,
    activation_result: &ActivationResult,
    pulse_run_id: &str,
) -> Result<String, EgoPulseError> {
    let loaded = crate::agent_loop::session::load_messages_for_turn(
        &state.turn_services(),
        ConversationScope::Normal,
        chat_id,
    )
    .await?;

    persist_notification_with_loaded(
        state,
        agent_id,
        intention,
        chat_id,
        activation_result,
        pulse_run_id,
        loaded,
    )
    .await
}

async fn persist_notification_with_loaded(
    state: &TurnContext,
    agent_id: &str,
    intention: &TemporalIntention,
    chat_id: i64,
    activation_result: &ActivationResult,
    pulse_run_id: &str,
    loaded: LoadedSession,
) -> Result<String, EgoPulseError> {
    let output_text = &activation_result.output_text;

    let (revision, session_context) =
        persist_pulse_input(state, intention, chat_id, pulse_run_id, loaded).await?;

    let (revision, mut session_context) = persist_tool_phases(
        state,
        agent_id,
        chat_id,
        pulse_run_id,
        &activation_result.tool_phases,
        revision,
        session_context,
    )
    .await?;

    let assistant_id = message_id::output(pulse_run_id);
    let assistant_msg = StoredMessage {
        id: assistant_id.clone(),
        ..StoredMessage::assistant(chat_id, agent_id.to_string(), output_text.to_string())
    };

    let assistant_message = Message::assistant(output_text);
    let mut messages = (*session_context.messages).clone();
    messages.push(assistant_message.clone());
    session_context.messages = Arc::new(messages);

    persist_phase(
        &state.turn_services(),
        ConversationScope::Normal,
        assistant_msg,
        assistant_message,
        session_context,
        Some(revision),
    )
    .await?;

    Ok(assistant_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pulse::runner::ToolPhase;
    use crate::test_support::TestChannelRegistry;
    use crate::turn::TurnContext;
    use egopulse_core::messages::MessageRole;
    use egopulse_core::ports::channel::ChannelAdapter;
    use egopulse_storage::storage::{Database, SenderKind};
    use std::sync::Arc;

    #[test]
    fn format_synthetic_content_covers_schedule_and_attention_cases() {
        let cases = [
            (
                TemporalIntention {
                    id: "morning_review".to_string(),
                    enabled: true,
                    schedule: egopulse_storage::pulse_core::definition::TemporalSchedule::Daily {
                        at: "08:00".to_string(),
                    },
                    attention: "Check today's schedule.\n".to_string(),
                    delivery: None,
                },
                "[Pulse: morning_review]\nSchedule: daily 08:00\nAttention:\nCheck today's schedule.",
            ),
            (
                TemporalIntention {
                    id: "weekly_reflection".to_string(),
                    enabled: true,
                    schedule: egopulse_storage::pulse_core::definition::TemporalSchedule::Weekly {
                        day: "sun".to_string(),
                        at: "21:00".to_string(),
                    },
                    attention: "Reflect on the week.".to_string(),
                    delivery: None,
                },
                "[Pulse: weekly_reflection]\nSchedule: weekly sun 21:00\nAttention:\nReflect on the week.",
            ),
            (
                TemporalIntention {
                    id: "test".to_string(),
                    enabled: true,
                    schedule: egopulse_storage::pulse_core::definition::TemporalSchedule::Daily {
                        at: "09:00".to_string(),
                    },
                    attention: "  hello world  \n\n".to_string(),
                    delivery: None,
                },
                "[Pulse: test]\nSchedule: daily 09:00\nAttention:\nhello world",
            ),
        ];

        for (intention, expected) in cases {
            assert_eq!(format_synthetic_content(&intention), expected);
        }
    }

    /// A no-op channel adapter for testing that records nothing but succeeds.
    struct MockChannelAdapter(&'static str);

    #[async_trait::async_trait]
    impl ChannelAdapter for MockChannelAdapter {
        fn name(&self) -> &str {
            self.0
        }
        async fn send_text(&self, _external_chat_id: &str, _text: &str) -> Result<(), String> {
            Ok(())
        }
    }

    fn build_test_state(dir: &tempfile::TempDir) -> TurnContext {
        let mut channels = TestChannelRegistry::new();
        channels.register(Arc::new(MockChannelAdapter("discord")));
        channels.register(Arc::new(MockChannelAdapter("web")));
        build_test_state_with_channels(dir, Arc::new(channels))
    }

    fn build_test_state_with_channels(
        dir: &tempfile::TempDir,
        channels: Arc<TestChannelRegistry>,
    ) -> TurnContext {
        let state_root = dir.path().to_str().expect("utf8").to_string();
        let config = egopulse_core::test_support::test_config(&state_root);
        let db =
            Arc::new(egopulse_storage::test_support::open_database(&config.db_path()).expect("db"));
        crate::test_support::build_state_with_config(config, None, None, Some(db), Some(channels))
    }

    fn test_intention(id: &str) -> TemporalIntention {
        TemporalIntention {
            id: id.to_string(),
            enabled: true,
            schedule: egopulse_storage::pulse_core::definition::TemporalSchedule::Daily {
                at: "09:00".to_string(),
            },
            attention: "Check today's schedule and unresolved items.".to_string(),
            delivery: None,
        }
    }

    fn test_home_surface(chat_id: i64) -> HomeSurface {
        HomeSurface {
            chat_id,
            channel: "discord".to_string(),
            external_chat_id: "discord:123".to_string(),
            chat_type: "dm".to_string(),
        }
    }

    fn create_pulse_run(db: &Database, id: &str, agent_id: &str, intention_id: &str) {
        db.try_create_pulse_run(id, agent_id, intention_id, "2026-05-11T09:00", "attention")
            .expect("create pulse run");
    }

    fn insert_chat(db: &Database, agent_id: &str) -> i64 {
        db.resolve_or_create_chat_id("discord", "discord:123", "dm", agent_id)
            .expect("create chat")
    }

    #[tokio::test]
    async fn pulse_ok_sends_nothing_and_persists_no_session() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_test_state(&dir);
        let agent_id = "lyre";
        let intention = test_intention("morning_review");
        let pulse_run_id = "run-001";

        let chat_id = insert_chat(&state.db, agent_id);
        create_pulse_run(&state.db, pulse_run_id, agent_id, &intention.id);

        let home_surface = test_home_surface(chat_id);
        let activation = ActivationResult {
            output_text: "PULSE_OK".to_string(),
            output_kind: PulseOutputKind::Silent,
            tool_phases: Vec::new(),
        };
        let mut notifications = state.notification_events.subscribe();

        // Act
        let result = handle_output(
            &state,
            agent_id,
            &intention,
            &home_surface,
            &activation,
            pulse_run_id,
        )
        .await
        .expect("handle_output");

        // Assert
        assert!(!result.notified);
        assert!(result.chat_id.is_none());
        assert!(result.message_id.is_none());
        assert_eq!(result.output_text, "PULSE_OK");
        assert_eq!(result.output_kind, PulseOutputKind::Silent);
        assert!(
            notifications.try_recv().is_err(),
            "silent pulse output must not emit a notification"
        );

        let run = state
            .db
            .get_pulse_run(pulse_run_id)
            .expect("get run")
            .expect("exists");
        assert_eq!(
            run.status,
            egopulse_storage::storage::PulseRunStatus::Success
        );
        assert_eq!(run.output_kind, Some(PulseOutputKind::Silent));
        assert!(run.chat_id.is_none());
        assert!(run.message_id.is_none());

        let messages = state.db.get_all_messages(chat_id).expect("messages");
        assert!(
            messages.is_empty(),
            "PULSE_OK should not persist any messages"
        );
    }

    #[tokio::test]
    async fn notify_persists_synthetic_input_and_turn_like_normal_conversation() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_test_state(&dir);
        let agent_id = "lyre";
        let intention = test_intention("morning_review");
        let pulse_run_id = "run-003";
        let notification_text = "Good morning! You have 2 tasks today.";

        let chat_id = insert_chat(&state.db, agent_id);
        create_pulse_run(&state.db, pulse_run_id, agent_id, &intention.id);

        let home_surface = test_home_surface(chat_id);
        let activation = ActivationResult {
            output_text: notification_text.to_string(),
            output_kind: PulseOutputKind::Notify,
            tool_phases: Vec::new(),
        };

        // Act
        handle_output(
            &state,
            agent_id,
            &intention,
            &home_surface,
            &activation,
            pulse_run_id,
        )
        .await
        .expect("handle_output");

        // Assert
        let messages = state.db.get_all_messages(chat_id).expect("messages");
        assert_eq!(messages.len(), 2);

        let synthetic = &messages[0];
        assert!(synthetic.content.starts_with("[Pulse: morning_review]"));
        assert!(synthetic.content.contains("Schedule: daily 09:00"));
        assert!(synthetic.content.contains("Attention:"));
        assert!(
            synthetic
                .content
                .contains("Check today's schedule and unresolved items.")
        );
        assert_eq!(synthetic.sender_kind, SenderKind::User);
        assert_eq!(synthetic.message_kind, MessageKind::SystemEvent);
        assert_eq!(synthetic.sender_id, "pulse");

        let assistant = &messages[1];
        assert_eq!(assistant.content, notification_text);
        assert_eq!(assistant.sender_kind, SenderKind::Assistant);
        assert_eq!(assistant.message_kind, MessageKind::Message);
        assert_eq!(assistant.sender_id, agent_id);
    }

    #[tokio::test]
    async fn notify_updates_session_snapshot() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_test_state(&dir);
        let agent_id = "lyre";
        let intention = test_intention("snapshot_test");
        let pulse_run_id = "run-snapshot-001";
        let notification_text = "Session snapshot should be updated.";

        let chat_id = insert_chat(&state.db, agent_id);
        create_pulse_run(&state.db, pulse_run_id, agent_id, &intention.id);

        let home_surface = test_home_surface(chat_id);
        let activation = ActivationResult {
            output_text: notification_text.to_string(),
            output_kind: PulseOutputKind::Notify,
            tool_phases: Vec::new(),
        };

        // Act
        handle_output(
            &state,
            agent_id,
            &intention,
            &home_surface,
            &activation,
            pulse_run_id,
        )
        .await
        .expect("handle_output");

        // Assert: session snapshot should exist and contain the messages
        let snapshot = state
            .db
            .load_session_snapshot(chat_id, 10)
            .expect("load snapshot");
        let session_json = snapshot
            .messages_json
            .as_deref()
            .expect("session json should exist");
        assert!(
            session_json.contains("[Pulse: snapshot_test]"),
            "session snapshot should contain synthetic input"
        );
        assert!(
            session_json.contains(notification_text),
            "session snapshot should contain assistant response"
        );
    }

    #[tokio::test]
    async fn failure_persists_input_and_reason_in_the_session() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_test_state(&dir);
        let agent_id = "lyre";
        let intention = test_intention("research_content");
        let pulse_run_id = "run-failure-001";
        let chat_id = insert_chat(&state.db, agent_id);
        create_pulse_run(&state.db, pulse_run_id, agent_id, &intention.id);
        let home_surface = test_home_surface(chat_id);
        let error = EgoPulseError::Llm(egopulse_core::error::LlmError::ApiError {
            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
            body_preview: "The inference service is overloaded.".to_string(),
            retry_after_secs: None,
        });

        // Act
        handle_failure(
            &state,
            agent_id,
            &intention,
            &home_surface,
            pulse_run_id,
            &[],
            &error,
        )
        .await
        .expect("record failure");

        // Assert: the run points at the failure entry, which announces the
        // planned recovery of this transient failure.
        let run = state
            .db
            .get_pulse_run(pulse_run_id)
            .expect("get run")
            .expect("exists");
        let failure_id = egopulse_storage::pulse_core::message_id::output(pulse_run_id);
        let expected_entry = "[Pulse: research_content] failed.\n\
             Schedule: daily 09:00\n\
             Error: LLM API rate limited. Please try again later.\n\
             EgoPulse will try to continue automatically in about 5 minutes.";
        assert_eq!(
            run.status,
            egopulse_storage::storage::PulseRunStatus::Failed
        );
        assert_eq!(run.chat_id, Some(chat_id));
        assert_eq!(run.message_id.as_deref(), Some(failure_id.as_str()));
        assert_eq!(run.output_text.as_deref(), Some(expected_entry));
        assert!(
            run.error_message
                .as_deref()
                .is_some_and(|error| error.contains("429 Too Many Requests")),
            "the full error stays in pulse_runs"
        );

        // Assert: the synthetic input and the failure are system entries.
        let messages = state.db.get_all_messages(chat_id).expect("messages");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].message_kind, MessageKind::SystemEvent);
        assert!(messages[0].content.starts_with("[Pulse: research_content]"));
        assert_eq!(messages[1].id, failure_id);
        assert_eq!(messages[1].sender_kind, SenderKind::System);
        assert_eq!(messages[1].message_kind, MessageKind::TurnFailure);
        assert_eq!(messages[1].content, expected_entry);

        // Assert: the agent reads the failure as a system event.
        let snapshot = state
            .db
            .load_session_snapshot(chat_id, 10)
            .expect("load snapshot");
        let snapshot: serde_json::Value =
            serde_json::from_str(snapshot.messages_json.as_deref().expect("snapshot json"))
                .expect("snapshot");
        let last = snapshot["messages"]
            .as_array()
            .and_then(|messages| messages.last())
            .expect("last message");
        assert_eq!(last["role"], "user");
        assert_eq!(
            last["content"],
            format!("<system-event kind=\"pulse_failure\">\n{expected_entry}\n</system-event>")
        );

        // Assert: the recovery is planned for the failed run.
        let (source, failed_run_id, attempt): (String, String, u32) =
            egopulse_storage::test_support::connection(&state.db)
                .expect("conn")
                .query_row(
                    "SELECT source_kind, failed_run_id, attempt FROM recoveries",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .expect("recovery");
        assert_eq!(
            (source.as_str(), failed_run_id.as_str(), attempt),
            ("pulse", pulse_run_id, 2)
        );
    }

    #[tokio::test]
    async fn failure_persists_partial_tool_phases_in_the_session() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_test_state(&dir);
        let agent_id = "lyre";
        let intention = test_intention("fix_queue");
        let pulse_run_id = "run-failure-phases";
        let chat_id = insert_chat(&state.db, agent_id);
        create_pulse_run(&state.db, pulse_run_id, agent_id, &intention.id);
        let home_surface = test_home_surface(chat_id);
        let phase = ToolPhase {
            assistant_message_id: format!("pulse:{pulse_run_id}:step:test"),
            assistant_message: Message::assistant("launching the fix agent"),
            assistant_text: "launching the fix agent".to_string(),
            tool_messages: vec![Message::tool("call-1", "the fix agent created PR #127")],
            tool_result_preview: "the fix agent created PR #127".to_string(),
        };
        let error = EgoPulseError::Internal("pulse activation timeout after 2700s".to_string());

        // Act
        handle_failure(
            &state,
            agent_id,
            &intention,
            &home_surface,
            pulse_run_id,
            std::slice::from_ref(&phase),
            &error,
        )
        .await
        .expect("record failure");

        // Assert: the completed tool phase is part of the conversation.
        let messages = state.db.get_all_messages(chat_id).expect("messages");
        assert_eq!(messages.len(), 4);
        assert!(
            messages
                .iter()
                .any(|message| message.content.contains("PR #127")),
            "tool history should be persisted: {messages:?}"
        );
        let context = state
            .db
            .get_recent_context_messages(chat_id, 10)
            .expect("context");
        assert!(
            context
                .iter()
                .any(|message| message.content.contains("PR #127")),
            "tool history should be visible to the next turn"
        );
    }

    #[tokio::test]
    async fn notify_to_a_web_home_surface_reaches_the_original_session() {
        // Arrange: resolve the target from the WebUI session ID and verify the
        // notification is persisted in the original session.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut channels = TestChannelRegistry::new();
        channels.register(Arc::new(MockChannelAdapter("web")));
        let state = build_test_state_with_channels(&dir, Arc::new(channels));
        let agent_id = "lyre";
        let intention = test_intention("web_review");
        let pulse_run_id = "run-web-001";
        let notification_text = "Web notification.";

        let chat_id = state
            .db
            .resolve_or_create_chat_id("web", "web:session-1:agent:lyre", "web", agent_id)
            .expect("chat");
        let spec = egopulse_storage::pulse_core::definition::DeliverySpec {
            channel: "web".to_string(),
            external_chat_id: format!("chat:{chat_id}"),
        };
        let home_surface =
            crate::pulse::capsule::resolve_home_surface(&state.db, agent_id, &["web"], Some(&spec))
                .await
                .expect("resolve")
                .expect("web surface");
        create_pulse_run(&state.db, pulse_run_id, agent_id, &intention.id);
        let activation = ActivationResult {
            output_text: notification_text.to_string(),
            output_kind: PulseOutputKind::Notify,
            tool_phases: Vec::new(),
        };

        // Act
        let result = handle_output(
            &state,
            agent_id,
            &intention,
            &home_surface,
            &activation,
            pulse_run_id,
        )
        .await
        .expect("handle_output");

        // Assert
        assert!(result.notified);
        assert_eq!(result.chat_id, Some(chat_id));
        let messages = state.db.get_all_messages(chat_id).expect("messages");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].content, notification_text);
        let run = state
            .db
            .get_pulse_run(pulse_run_id)
            .expect("get run")
            .expect("exists");
        assert_eq!(
            run.status,
            egopulse_storage::storage::PulseRunStatus::Success
        );
        assert_eq!(run.chat_id, Some(chat_id));
    }

    #[tokio::test]
    async fn notify_retries_the_synthetic_input_after_a_concurrent_session_write() {
        // Arrange: a web notification is the delivery, so a snapshot conflict
        // must not drop it.
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_test_state(&dir);
        let agent_id = "lyre";
        let intention = test_intention("conflict_review");
        let pulse_run_id = "run-conflict-001";
        let notification_text = "Retried notification.";

        let chat_id = state
            .db
            .resolve_or_create_chat_id("web", "web:conflict:agent:lyre", "web", agent_id)
            .expect("chat");
        create_pulse_run(&state.db, pulse_run_id, agent_id, &intention.id);

        let seed = StoredMessage::user(chat_id, "user:test".to_string(), "seed".to_string());
        state
            .db
            .store_message_with_session(
                &seed,
                &egopulse_storage::test_support::session_envelope(
                    r#"[{"role":"user","content":"seed"}]"#,
                ),
                None,
            )
            .expect("seed session");
        let stale = crate::agent_loop::session::load_messages_for_turn(
            &state.turn_services(),
            ConversationScope::Normal,
            chat_id,
        )
        .await
        .expect("load stale session");

        // Another turn commits to the same session before Pulse persists.
        let concurrent =
            StoredMessage::user(chat_id, "user:test".to_string(), "concurrent".to_string());
        state
            .db
            .store_message_with_session(
                &concurrent,
                &egopulse_storage::test_support::session_envelope(
                    r#"[{"role":"user","content":"seed"},{"role":"user","content":"concurrent"}]"#,
                ),
                stale.session_revision,
            )
            .expect("advance session");

        let activation = ActivationResult {
            output_text: notification_text.to_string(),
            output_kind: PulseOutputKind::Notify,
            tool_phases: Vec::new(),
        };

        // Act
        let result = persist_notification_with_loaded(
            &state,
            agent_id,
            &intention,
            chat_id,
            &activation,
            pulse_run_id,
            stale,
        )
        .await;

        // Assert
        assert!(result.is_ok(), "pulse persistence must retry: {result:?}");
        let messages = state.db.get_all_messages(chat_id).expect("messages");
        let contents = messages
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>();
        assert_eq!(contents.len(), 4);
        assert!(contents.contains(&"seed"));
        assert!(contents.contains(&"concurrent"));
        assert!(
            contents
                .iter()
                .any(|content| content.starts_with("[Pulse: conflict_review]")),
            "synthetic input missing: {contents:?}"
        );
        assert!(contents.contains(&notification_text));
    }

    #[tokio::test]
    async fn notify_persists_tool_phases_like_normal_conversation() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_test_state(&dir);
        let agent_id = "lyre";
        let intention = test_intention("tool_phase_test");
        let pulse_run_id = "run-tool-phase-001";
        let notification_text = "I checked the file.";

        let chat_id = insert_chat(&state.db, agent_id);
        create_pulse_run(&state.db, pulse_run_id, agent_id, &intention.id);

        let home_surface = test_home_surface(chat_id);
        let assistant_message = Message {
            role: MessageRole::Assistant,
            content: egopulse_core::messages::MessageContent::text("I'll inspect it."),
            reasoning_content: None,
            tool_calls: vec![egopulse_core::messages::ToolCall {
                id: "call-read".to_string(),
                name: "read".to_string(),
                arguments: serde_json::json!({"path": "notes.md"}),
                invalid_arguments: None,
            }],
            tool_call_id: None,
            finish_reason: None,
        };
        let tool_message = Message {
            role: MessageRole::Tool,
            content: egopulse_core::messages::MessageContent::text(
                "{\"status\":\"success\",\"result\":\"ok\"}",
            ),
            reasoning_content: None,
            tool_calls: Vec::new(),
            tool_call_id: Some("call-read".to_string()),
            finish_reason: None,
        };
        let activation = ActivationResult {
            output_text: notification_text.to_string(),
            output_kind: PulseOutputKind::Notify,
            tool_phases: vec![ToolPhase {
                assistant_message_id: "assistant-tool-1".to_string(),
                assistant_message,
                assistant_text: "I'll inspect it.".to_string(),
                tool_messages: vec![tool_message],
                tool_result_preview: "ok".to_string(),
            }],
        };

        // Act
        handle_output(
            &state,
            agent_id,
            &intention,
            &home_surface,
            &activation,
            pulse_run_id,
        )
        .await
        .expect("handle_output");

        // Assert
        let messages = state.db.get_all_messages(chat_id).expect("messages");
        assert_eq!(messages.len(), 4);
        assert!(
            messages
                .iter()
                .any(|message| message.content.starts_with("[Pulse: tool_phase_test]"))
        );
        assert!(
            messages
                .iter()
                .any(|message| message.content == "I'll inspect it.")
        );
        assert!(messages.iter().any(|message| message.content == "ok"));
        assert!(
            messages
                .iter()
                .any(|message| message.content == notification_text)
        );

        let snapshot = state
            .db
            .load_session_snapshot(chat_id, 10)
            .expect("load snapshot");
        let session_json = snapshot.messages_json.expect("session json");
        assert!(session_json.contains("call-read"));
        assert!(session_json.contains(notification_text));

        let synthetic = messages
            .iter()
            .find(|message| message.content.starts_with("[Pulse: tool_phase_test]"))
            .expect("synthetic input persisted");
        let tool_phase_assistant = messages
            .iter()
            .find(|message| message.id == "assistant-tool-1")
            .expect("tool phase assistant persisted");
        let tool_result = messages
            .iter()
            .find(|message| message.content == "ok")
            .expect("tool result persisted");
        assert_eq!(
            tool_result.parent_message_id.as_deref(),
            Some("assistant-tool-1"),
            "tool result preview must link to its issuing assistant message"
        );
        let final_response = messages
            .iter()
            .find(|message| message.content == notification_text)
            .expect("final response persisted");

        assert!(
            synthetic.timestamp <= tool_phase_assistant.timestamp,
            "synthetic must not follow tool phase assistant: {} > {}",
            synthetic.timestamp,
            tool_phase_assistant.timestamp
        );
        assert!(
            tool_phase_assistant.timestamp <= tool_result.timestamp,
            "tool phase assistant must not follow tool result: {} > {}",
            tool_phase_assistant.timestamp,
            tool_result.timestamp
        );
        assert!(
            tool_result.timestamp <= final_response.timestamp,
            "final response must not precede tool result. \
             Regression: reusing an earlier timestamp would let /api/history's \
             timestamp sort pull the final response ahead of the tool cards. \
             tool_result={}, final_response={}",
            tool_result.timestamp,
            final_response.timestamp
        );
    }

    #[tokio::test]
    async fn notify_does_not_store_pulse_capsule_body() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_test_state(&dir);
        let agent_id = "lyre";
        let intention = test_intention("check_in");
        let pulse_run_id = "run-004";
        let capsule_prompt_text = "# Pulse Activation\n## Core Contract\nYou are an agent.";
        let notification_text = "All quiet. Nothing to report.";

        let chat_id = insert_chat(&state.db, agent_id);
        create_pulse_run(&state.db, pulse_run_id, agent_id, &intention.id);

        let home_surface = test_home_surface(chat_id);
        let activation = ActivationResult {
            output_text: notification_text.to_string(),
            output_kind: PulseOutputKind::Notify,
            tool_phases: Vec::new(),
        };

        // Act
        handle_output(
            &state,
            agent_id,
            &intention,
            &home_surface,
            &activation,
            pulse_run_id,
        )
        .await
        .expect("handle_output");

        // Assert
        let messages = state.db.get_all_messages(chat_id).expect("messages");
        for msg in &messages {
            assert!(
                !msg.content.contains("# Pulse Activation"),
                "capsule prompt body should not be persisted: found in message {}",
                msg.id
            );
            assert!(
                !msg.content.contains("## Core Contract"),
                "capsule prompt body should not be persisted: found in message {}",
                msg.id
            );
            assert!(
                !msg.content.contains(capsule_prompt_text),
                "capsule prompt body should not be persisted: found in message {}",
                msg.id
            );
        }
    }

    #[tokio::test]
    async fn notify_updates_pulse_run_with_message_id() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_test_state(&dir);
        let agent_id = "lyre";
        let intention = test_intention("weekly_report");
        let pulse_run_id = "run-005";
        let notification_text = "Weekly summary: 42 conversations processed.";

        let chat_id = insert_chat(&state.db, agent_id);
        create_pulse_run(&state.db, pulse_run_id, agent_id, &intention.id);

        let home_surface = test_home_surface(chat_id);
        let activation = ActivationResult {
            output_text: notification_text.to_string(),
            output_kind: PulseOutputKind::Notify,
            tool_phases: Vec::new(),
        };

        // Act
        let result = handle_output(
            &state,
            agent_id,
            &intention,
            &home_surface,
            &activation,
            pulse_run_id,
        )
        .await
        .expect("handle_output");

        // Assert
        let run = state
            .db
            .get_pulse_run(pulse_run_id)
            .expect("get run")
            .expect("exists");
        assert_eq!(
            run.status,
            egopulse_storage::storage::PulseRunStatus::Success
        );
        assert_eq!(run.chat_id, Some(chat_id));
        assert!(run.message_id.is_some());
        assert_eq!(run.message_id.as_deref(), result.message_id.as_deref());
        assert_eq!(run.output_kind, Some(PulseOutputKind::Notify));
        assert_eq!(run.output_text.as_deref(), Some(notification_text));
    }

    #[tokio::test]
    async fn notify_publishes_pulse_notify_event_with_persisted_message_id() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_test_state(&dir);
        let agent_id = "lyre";
        let intention = test_intention("notify_event");
        let pulse_run_id = "run-notify-event";
        let chat_id = insert_chat(&state.db, agent_id);
        create_pulse_run(&state.db, pulse_run_id, agent_id, &intention.id);
        let home_surface = test_home_surface(chat_id);
        let activation = ActivationResult {
            output_text: "Notify event body.".to_string(),
            output_kind: PulseOutputKind::Notify,
            tool_phases: Vec::new(),
        };
        let mut notifications = state.notification_events.subscribe();

        // Act
        handle_output(
            &state,
            agent_id,
            &intention,
            &home_surface,
            &activation,
            pulse_run_id,
        )
        .await
        .expect("handle_output");

        // Assert
        assert_eq!(
            notifications.try_recv().expect("notification"),
            egopulse_core::conversation::NotificationEvent {
                kind: egopulse_core::conversation::NotificationKind::PulseNotify,
                scope: ConversationScope::Normal,
                chat_id,
                message_id: message_id::output(pulse_run_id),
            }
        );
        assert!(
            notifications.try_recv().is_err(),
            "one notify output must emit exactly one notification"
        );
    }

    #[tokio::test]
    async fn notify_publishes_event_before_run_success_update() {
        // Arrange: dropping pulse_runs makes update_pulse_run_success fail
        // after the conversation history has been persisted.
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_test_state(&dir);
        let agent_id = "lyre";
        let intention = test_intention("notify_event_order");
        let pulse_run_id = "run-notify-event-order";
        let chat_id = insert_chat(&state.db, agent_id);
        create_pulse_run(&state.db, pulse_run_id, agent_id, &intention.id);
        {
            let conn = egopulse_storage::test_support::connection(&state.db).expect("pool");
            conn.execute("DROP TABLE pulse_runs", rusqlite::params![])
                .expect("drop pulse_runs");
        }
        let home_surface = test_home_surface(chat_id);
        let activation = ActivationResult {
            output_text: "Persisted before run update.".to_string(),
            output_kind: PulseOutputKind::Notify,
            tool_phases: Vec::new(),
        };
        let mut notifications = state.notification_events.subscribe();

        // Act
        let result = handle_output(
            &state,
            agent_id,
            &intention,
            &home_surface,
            &activation,
            pulse_run_id,
        )
        .await;

        // Assert
        assert!(result.is_err(), "run update failure must still surface");
        assert_eq!(
            notifications.try_recv().expect("notification"),
            egopulse_core::conversation::NotificationEvent {
                kind: egopulse_core::conversation::NotificationKind::PulseNotify,
                scope: ConversationScope::Normal,
                chat_id,
                message_id: message_id::output(pulse_run_id),
            }
        );
    }

    #[tokio::test]
    async fn notify_marks_failed_when_persist_fails() {
        // Arrange: drop the messages table to force a DB error
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_test_state(&dir);
        let agent_id = "lyre";
        let intention = test_intention("broken_intention");
        let pulse_run_id = "run-006";

        let chat_id = insert_chat(&state.db, agent_id);
        create_pulse_run(&state.db, pulse_run_id, agent_id, &intention.id);

        let home_surface = test_home_surface(chat_id);
        let activation = ActivationResult {
            output_text: "This should fail.".to_string(),
            output_kind: PulseOutputKind::Notify,
            tool_phases: Vec::new(),
        };

        {
            let conn = egopulse_storage::test_support::connection(&state.db).expect("pool");
            conn.execute("DROP TABLE messages", rusqlite::params![])
                .expect("drop messages");
        }

        // Act
        let result = handle_output(
            &state,
            agent_id,
            &intention,
            &home_surface,
            &activation,
            pulse_run_id,
        )
        .await;

        // Assert
        assert!(
            result.is_err(),
            "handle_output should fail when persistence fails"
        );
    }

    #[tokio::test]
    async fn notify_missing_adapter_fails_without_persisting_session_messages() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_test_state_with_channels(&dir, Arc::new(TestChannelRegistry::new()));
        let agent_id = "lyre";
        let intention = test_intention("missing_adapter");
        let pulse_run_id = "run-missing-adapter-001";

        let chat_id = insert_chat(&state.db, agent_id);
        create_pulse_run(&state.db, pulse_run_id, agent_id, &intention.id);

        let home_surface = test_home_surface(chat_id);
        let activation = ActivationResult {
            output_text: "This should not be persisted.".to_string(),
            output_kind: PulseOutputKind::Notify,
            tool_phases: Vec::new(),
        };

        // Act
        let result = handle_output(
            &state,
            agent_id,
            &intention,
            &home_surface,
            &activation,
            pulse_run_id,
        )
        .await;

        // Assert
        assert!(result.is_err());
        let messages = state.db.get_all_messages(chat_id).expect("messages");
        assert!(
            messages.is_empty(),
            "missing adapter should fail before session persistence"
        );
    }

    #[test]
    fn pulse_synthetic_sets_user_kind() {
        let msg = StoredMessage {
            id: "test-pulse".to_string(),
            chat_id: 1,
            sender_id: "pulse".to_string(),
            content: "[Pulse: test] content".to_string(),
            sender_kind: SenderKind::User,
            timestamp: "2024-01-01T00:00:00Z".to_string(),
            message_kind: MessageKind::SystemEvent,
            recipient_agent_id: None,
            seq: None,
            turn_id: None,
            parent_message_id: None,
            finish_reason: None,
        };
        assert_eq!(msg.sender_kind, SenderKind::User);
        assert_eq!(msg.sender_id, "pulse");
        assert_eq!(msg.message_kind, MessageKind::SystemEvent);
    }

    struct ErrorCountLayer {
        count: Arc<std::sync::Mutex<usize>>,
    }

    impl<S> tracing_subscriber::Layer<S> for ErrorCountLayer
    where
        S: tracing::Subscriber,
    {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if *event.metadata().level() == tracing::Level::ERROR {
                *self.count.lock().expect("error count lock") += 1;
            }
        }
    }

    fn capture_error_logs() -> (
        Arc<std::sync::Mutex<usize>>,
        tracing::subscriber::DefaultGuard,
    ) {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        let count = Arc::new(std::sync::Mutex::new(0usize));
        let layer = ErrorCountLayer {
            count: Arc::clone(&count),
        };
        let guard = tracing_subscriber::registry().with(layer).set_default();
        (count, guard)
    }

    #[tokio::test]
    async fn handle_notify_logs_error_when_failed_update_db_errors() {
        // Arrange: capture tracing ERROR events on this thread
        let (error_count, _guard) = capture_error_logs();

        // Arrange: empty channel registry → adapter-not-found error path
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_test_state_with_channels(&dir, Arc::new(TestChannelRegistry::new()));
        let agent_id = "lyre";
        let intention = test_intention("db_err_test");
        let pulse_run_id = "run-db-err-001";

        let chat_id = insert_chat(&state.db, agent_id);
        create_pulse_run(&state.db, pulse_run_id, agent_id, &intention.id);

        let home_surface = test_home_surface(chat_id);
        let activation = ActivationResult {
            output_text: "msg".to_string(),
            output_kind: PulseOutputKind::Notify,
            tool_phases: Vec::new(),
        };

        // Drop pulse_runs so update_pulse_run_failed returns Err
        {
            let conn = egopulse_storage::test_support::connection(&state.db).expect("pool");
            conn.execute("DROP TABLE pulse_runs", rusqlite::params![])
                .expect("drop pulse_runs");
        }

        // Act
        let result = handle_output(
            &state,
            agent_id,
            &intention,
            &home_surface,
            &activation,
            pulse_run_id,
        )
        .await;

        // Assert: original Err still propagates
        assert!(
            result.is_err(),
            "handle_output should still return Err for adapter not found"
        );

        // Assert: DB error was surfaced via error! (currently swallowed by .ok())
        let captured = *error_count.lock().expect("error count lock");
        assert!(
            captured >= 1,
            "expected at least one error! log for DB failure, got {captured}"
        );
    }

    #[tokio::test]
    async fn handle_notify_succeeds_silently_when_failed_update_db_succeeds() {
        // Arrange: capture tracing ERROR events on this thread
        let (error_count, _guard) = capture_error_logs();

        // Arrange: empty channel registry → adapter-not-found path,
        // but pulse_runs table is intact so update_pulse_run_failed succeeds.
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_test_state_with_channels(&dir, Arc::new(TestChannelRegistry::new()));
        let agent_id = "lyre";
        let intention = test_intention("silent_err_test");
        let pulse_run_id = "run-silent-001";

        let chat_id = insert_chat(&state.db, agent_id);
        create_pulse_run(&state.db, pulse_run_id, agent_id, &intention.id);

        let home_surface = test_home_surface(chat_id);
        let activation = ActivationResult {
            output_text: "msg".to_string(),
            output_kind: PulseOutputKind::Notify,
            tool_phases: Vec::new(),
        };

        // Act
        let result = handle_output(
            &state,
            agent_id,
            &intention,
            &home_surface,
            &activation,
            pulse_run_id,
        )
        .await;

        // Assert: Err returned (adapter not found) but DB write succeeded,
        // so no error! log should be emitted.
        assert!(
            result.is_err(),
            "handle_output should return Err for missing adapter"
        );
        let captured = *error_count.lock().expect("error count lock");
        assert_eq!(
            captured, 0,
            "no error! log expected when update_pulse_run_failed succeeds, got {captured}"
        );

        // Assert: run was marked failed as expected
        let run = state
            .db
            .get_pulse_run(pulse_run_id)
            .expect("get run")
            .expect("exists");
        assert_eq!(
            run.status,
            egopulse_storage::storage::PulseRunStatus::Failed
        );
    }
}
