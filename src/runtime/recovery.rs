//! Recovery of failed conversation Turns.
//!
//! A failed root Turn has a pending recovery in the `recoveries` ledger. Once it
//! is due, the recovery is started as a new durable Turn in the same
//! conversation, with a system-event input that tells the agent to continue the
//! unfinished request. The new Turn goes through the normal acceptance path, so
//! it is executed, resumed after a crash and failed exactly like any other.
//!
//! The turn dispatcher runs the scan on its own loop, so a recovery does not
//! wait for a long Pulse activation or depend on Pulse being enabled.

use std::sync::Arc;

use chrono::Utc;
use tracing::{info, warn};

use crate::conversation::ConversationScope;
use crate::error::EgoPulseError;
use crate::runtime::AppState;
use crate::runtime::channel_input::{self, AcceptedScheduledTurn};
use crate::runtime::turn::{
    ResponseDelivery, ScheduledTurn, TurnInputKind, deserialize_scheduled_turn,
};
use crate::storage::{Database, Recovery, RecoverySource, RecoveryState, call_blocking};

/// Upper bound of recoveries started per database in one scan.
const RECOVERIES_PER_SCAN: usize = 32;

/// Starts every due conversation recovery in both databases.
///
/// A database failure leaves its recoveries pending for the next scan.
pub(crate) async fn recover_failed_turns(state: &Arc<AppState>) {
    for (scope, db) in state.scoped_databases() {
        let due = match call_blocking(Arc::clone(&db), |db| {
            db.list_due_recoveries(RecoverySource::Turn, Utc::now(), RECOVERIES_PER_SCAN)
        })
        .await
        {
            Ok(due) => due,
            Err(error) => {
                warn!(scope = %scope, error = %error, "turn recovery: failed to list due recoveries");
                continue;
            }
        };
        for recovery in due {
            if let Err(error) = recover_turn(state, scope, &db, &recovery).await {
                warn!(
                    scope = %scope,
                    recovery_id = %recovery.recovery_id,
                    failed_turn_id = %recovery.failed_run_id,
                    error = %error,
                    "turn recovery: failed to start recovery; retrying on the next scan"
                );
            }
        }
    }
}

/// Request key of the Turn that carries `recovery`. The key makes the
/// acceptance idempotent when a crash separates it from the dispatch record.
fn recovery_request_key(recovery: &Recovery) -> String {
    format!("recovery:{}", recovery.recovery_id)
}

async fn recover_turn(
    state: &Arc<AppState>,
    scope: ConversationScope,
    db: &Arc<Database>,
    recovery: &Recovery,
) -> Result<(), EgoPulseError> {
    let request_key = recovery_request_key(recovery);
    let failed = call_blocking(Arc::clone(db), {
        let turn_id = recovery.failed_run_id.clone();
        let request_key = request_key.clone();
        move |db| db.failed_turn_for_recovery(&turn_id, &request_key)
    })
    .await?;
    let Some(failed) = failed else {
        return close(
            db,
            recovery,
            RecoveryState::Abandoned,
            "failed_turn_missing",
        )
        .await;
    };
    if failed.superseded {
        return close(
            db,
            recovery,
            RecoveryState::Superseded,
            "conversation_moved_on",
        )
        .await;
    }
    let Some(template) = failed
        .scheduled_request_json
        .as_deref()
        .and_then(|json| deserialize_scheduled_turn(json).ok())
    else {
        return close(
            db,
            recovery,
            RecoveryState::Abandoned,
            "routing_unavailable",
        )
        .await;
    };

    let mut turn = ScheduledTurn {
        turn_id: uuid::Uuid::new_v4().to_string(),
        input: crate::recovery::recovery_input(
            recovery.failure_class,
            recovery.attempt,
            &failed.unknown_tools,
        ),
        input_kind: TurnInputKind::Recovery,
        origin_id: String::new(),
        received_at: None,
        config_snapshot: None,
        response_delivery: ResponseDelivery::Channel,
        context: template.context,
    };
    turn.context.request_key = request_key;
    turn.context.chain_depth = 0;
    turn.context.origin_id.clear();
    turn.context.trace_id.clear();
    turn.context.scope = scope;

    let (recovery_turn_id, accepted) = match channel_input::accept_scheduled_turn(state, turn).await
    {
        Ok(AcceptedScheduledTurn::Created(turn)) => (turn.turn_id.clone(), Some(*turn)),
        Ok(AcceptedScheduledTurn::Existing(run)) => (run.turn_id, None),
        Err(reason) => {
            return Err(EgoPulseError::Internal(format!(
                "recovery turn was not accepted: {reason}"
            )));
        }
    };
    call_blocking(Arc::clone(db), {
        let recovery_id = recovery.recovery_id.clone();
        let recovery_turn_id = recovery_turn_id.clone();
        move |db| db.mark_recovery_dispatched(&recovery_id, &recovery_turn_id)
    })
    .await?;
    info!(
        scope = %scope,
        recovery_id = %recovery.recovery_id,
        failed_turn_id = %recovery.failed_run_id,
        recovery_turn_id = %recovery_turn_id,
        attempt = recovery.attempt,
        "turn recovery: started recovery turn"
    );
    if let Some(turn) = accepted {
        channel_input::schedule_accepted_turn(state, turn);
    }
    Ok(())
}

async fn close(
    db: &Arc<Database>,
    recovery: &Recovery,
    state: RecoveryState,
    reason: &'static str,
) -> Result<(), EgoPulseError> {
    call_blocking(Arc::clone(db), {
        let recovery_id = recovery.recovery_id.clone();
        move |db| db.close_recovery(&recovery_id, state, reason)
    })
    .await?;
    info!(
        recovery_id = %recovery.recovery_id,
        failed_turn_id = %recovery.failed_run_id,
        state = %state,
        reason,
        "turn recovery: closed without a recovery turn"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::agent_loop::test_support::RecordingProvider;
    use crate::error::LlmError;
    use crate::llm::MessagesResponse;

    fn server_error() -> Result<MessagesResponse, LlmError> {
        Err(LlmError::ApiError {
            status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            body_preview: "test failure".to_string(),
            retry_after_secs: None,
        })
    }

    fn reply(text: &str) -> Result<MessagesResponse, LlmError> {
        Ok(MessagesResponse {
            content: text.to_string(),
            reasoning_content: None,
            tool_calls: Vec::new(),
            usage: None,
        })
    }

    /// Provider whose first Turn fails on every attempt and whose following
    /// calls answer with `replies`.
    fn failing_then(replies: &[&str]) -> RecordingProvider {
        let mut responses: Vec<_> = (0..crate::llm::MAX_ATTEMPTS)
            .map(|_| server_error())
            .collect();
        responses.extend(replies.iter().map(|text| reply(text)));
        let delays = vec![0; responses.len()];
        RecordingProvider::new(responses, delays)
    }

    fn make_recoveries_due(db: &Database) {
        db.get_conn()
            .expect("conn")
            .execute(
                "UPDATE recoveries SET due_at = '2000-01-01T00:00:00+00:00'",
                [],
            )
            .expect("make due");
    }

    fn recovery_row(db: &Database) -> (String, Option<String>, Option<String>) {
        db.get_conn()
            .expect("conn")
            .query_row(
                "SELECT state, recovery_run_id, closed_reason FROM recoveries",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("recovery row")
    }

    async fn wait_for_completed(db: &Database, turn_id: &str) {
        for _ in 0..200 {
            if db.get_turn_run(turn_id).expect("turn").state
                == crate::storage::TurnRunState::Completed
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("recovery turn {turn_id} did not complete");
    }

    #[tokio::test]
    async fn due_recovery_continues_the_failed_turn_in_the_same_conversation() {
        // Arrange: a root Turn fails on a transient provider error.
        let dir = tempfile::tempdir().expect("tempdir");
        let provider = failing_then(&["recovered answer"]);
        let state = Arc::new(crate::test_util::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(provider.clone()),
        ));
        let context = crate::test_util::cli_context("recovery-continues");
        crate::agent_loop::process_turn(&state.turn_dependencies(), &context, "summarize it")
            .await
            .expect_err("the first turn fails");
        make_recoveries_due(&state.db);

        // Act
        recover_failed_turns(&state).await;

        // Assert: the recovery started a Turn and that Turn answered.
        let (recovery_state, recovery_turn_id, _) = recovery_row(&state.db);
        assert_eq!(recovery_state, "dispatched");
        let recovery_turn_id = recovery_turn_id.expect("recovery turn id");
        wait_for_completed(&state.db, &recovery_turn_id).await;

        // Assert: the recovery input is a system event in the same conversation.
        let chat_id = state
            .db
            .get_turn_run(&recovery_turn_id)
            .expect("run")
            .chat_id;
        let messages = state.db.get_all_messages(chat_id).expect("messages");
        let kinds: Vec<_> = messages
            .iter()
            .map(|message| message.message_kind.to_string())
            .collect();
        assert_eq!(
            kinds,
            vec!["message", "turn_failure", "system_event", "message"]
        );
        assert!(
            messages[2]
                .content
                .starts_with("The previous turn ended without a final response")
        );
        assert_eq!(messages[3].content, "recovered answer");

        // Assert: the model read the failure and the recovery as system events.
        let last_request = provider.seen_messages().last().cloned().expect("request");
        let texts: Vec<String> = last_request
            .iter()
            .map(|message| message.content.as_text_lossy())
            .collect();
        assert!(
            texts
                .iter()
                .any(|text| text.starts_with("<system-event kind=\"turn_failure\">"))
        );
        assert!(
            texts
                .last()
                .is_some_and(|text| text.starts_with("<system-event kind=\"turn_recovery\">"))
        );
    }

    #[tokio::test]
    async fn recovery_is_superseded_when_the_conversation_moved_on() {
        // Arrange: the user sends another message after the failure.
        let dir = tempfile::tempdir().expect("tempdir");
        let provider = failing_then(&["answer to the next message"]);
        let state = Arc::new(crate::test_util::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(provider),
        ));
        let context = crate::test_util::cli_context("recovery-superseded");
        let runtime = state.turn_dependencies();
        crate::agent_loop::process_turn(&runtime, &context, "first")
            .await
            .expect_err("the first turn fails");
        crate::agent_loop::process_turn(&runtime, &context, "second")
            .await
            .expect("the next turn answers");
        make_recoveries_due(&state.db);

        // Act
        recover_failed_turns(&state).await;

        // Assert
        assert_eq!(
            recovery_row(&state.db),
            (
                "superseded".to_string(),
                None,
                Some("conversation_moved_on".to_string())
            )
        );
        let recovery_turns: i64 = state
            .db
            .get_conn()
            .expect("conn")
            .query_row(
                "SELECT COUNT(*) FROM turn_runs WHERE request_key LIKE 'recovery:%'",
                [],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(recovery_turns, 0);
    }

    #[tokio::test]
    async fn recovery_waits_until_it_is_due() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = Arc::new(crate::test_util::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(failing_then(&[])),
        ));
        let context = crate::test_util::cli_context("recovery-not-due");
        crate::agent_loop::process_turn(&state.turn_dependencies(), &context, "first")
            .await
            .expect_err("the first turn fails");

        // Act
        recover_failed_turns(&state).await;

        // Assert
        assert_eq!(recovery_row(&state.db), ("pending".to_string(), None, None));
    }
}
