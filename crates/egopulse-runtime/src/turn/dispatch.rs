//! Durable turn dispatch and scheduled turn execution.

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::context::TurnContext;
use super::intake;
use super::intake::{AcceptedScheduledTurn, accept_scheduled_turn};
use super::notification::publish_notification;
use super::observer::{TurnObserver, TurnOutcome};
use super::progress::ToolProgressCoordinator;
use super::scheduler::OriginExecution;
use crate::agent_loop::{resume_input_committed_turn, resume_tools_completed_turn};
use egopulse_core::config::manager::ConfigSnapshot;
use egopulse_core::conversation::{ConversationScope, SurfaceContext};
use egopulse_core::error::EgoPulseError;
use egopulse_core::observability::metrics;
use egopulse_core::observability::status::RuntimeStatus;
use egopulse_core::turn_contract::{
    MAX_GLOBAL_QUEUED_TURNS, ORIGIN_TTL, RejectReason, ResponseDelivery, ScheduleResult,
    ScheduledTurn, StopReason, SubmitOutcome, TurnInputKind, deserialize_scheduled_turn,
};
use egopulse_storage::storage::{
    DURABLE_PAYLOAD_INVALID_ERROR_KIND, Database, Recovery, RecoverySource, RecoveryState,
    TurnFailure, TurnRunState, call_blocking,
};

// ---------------------------------------------------------------------------
// Durable turn dispatcher
// ---------------------------------------------------------------------------

/// Interval of the periodic scan. It starts recoveries as they become due and
/// picks up durable work that no wake-up announced, such as turns whose earlier
/// scan hit a database error.
const DISPATCHER_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Durable turns read per page, so that no single query holds a connection or
/// its result set for a large backlog.
const DISPATCHER_BATCH_LIMIT: i64 = 256;

/// Pages read per tick and database, so that a huge backlog cannot monopolise a
/// tick.
const MAX_PAGES_PER_TICK: i64 = 8;

const _: () = assert!(
    DISPATCHER_BATCH_LIMIT * MAX_PAGES_PER_TICK >= MAX_GLOBAL_QUEUED_TURNS as i64,
    "one tick must reach every turn the durable queue accepts"
);

/// Upper bound of recoveries started per database in one scan.
///
/// An outage can leave many recoveries due at the same moment. Starting them in
/// portions keeps them from hitting a provider that has just come back all at
/// once and from crowding out new input.
const RECOVERIES_PER_SCAN: usize = 32;

/// First and longest wait between attempts of a durable storage operation. Lock
/// contention clears within milliseconds; a longer outage is probed every few
/// seconds so the session resumes soon after the database does.
const STORAGE_RETRY_INITIAL_BACKOFF: Duration = Duration::from_millis(50);
const STORAGE_RETRY_MAX_BACKOFF: Duration = Duration::from_secs(5);

/// How long a finished turn waits for its last progress edit to reach the
/// channel. Generous enough for a rate-limited edit, and a small part of the
/// turn drain deadline at shutdown.
const TOOL_PROGRESS_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

struct PreparedScheduledTurn {
    turn: ScheduledTurn,
    session_key: String,
    origin_id: String,
}

/// Long-lived turn dispatcher loop: scans both databases for durably accepted
/// turns and due recoveries until shutdown, whenever it is woken and at least
/// every [`DISPATCHER_POLL_INTERVAL`].
pub async fn run_turn_dispatcher(
    state: Arc<TurnContext>,
    shutdown: CancellationToken,
) -> Result<(), EgoPulseError> {
    loop {
        if shutdown.is_cancelled() {
            break;
        }
        if let Err(error) = dispatch_durable_turns(&state).await {
            tracing::warn!(error = %error, "turn dispatcher scan failed");
        }
        recover_failed_turns(&state).await;
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = state.dispatcher_wake.notified() => {}
            _ = tokio::time::sleep(DISPATCHER_POLL_INTERVAL) => {}
        }
    }
    Ok(())
}

/// Re-enqueues durably accepted or safely resumable turns found in the
/// databases. Each is rebuilt from its persisted request and re-submitted in
/// acceptance order; the scheduler deduplicates by `turn_id`, so re-scanning a
/// turn that is already running or queued is an idempotent no-op and no
/// per-process dedup set is needed. A database failure leaves the row pending
/// so the next scan retries. An invalid persisted payload is terminalized as
/// `failed`, while turns the scheduler cannot accept yet (capacity) stay in
/// their durable state and are retried as capacity frees.
///
/// Each tick scans from the head (`("", "")`) with in-tick cursor pagination.
/// Because the scheduler deduplicates already-owned turns (a cheap HashMap
/// lookup that neither spawns a task nor enqueues a duplicate), re-reading the
/// busy prefix every tick is a no-op for those turns. Capacity-rejected turns
/// are *not* advanced past permanently: they stay in the DB and are revisited
/// on the next tick from the head, so no turn is ever permanently skipped.
/// Bounded by `MAX_PAGES_PER_TICK` so a huge backlog cannot monopolise a single
/// tick; remaining turns are reached on subsequent ticks.
async fn dispatch_durable_turns(state: &Arc<TurnContext>) -> Result<(), EgoPulseError> {
    let mut backlog_total: u64 = 0;
    let mut backlog_ok = true;
    for (scope, db) in state.scoped_databases() {
        promote_terminal_staged_messages(state, scope, Arc::clone(&db)).await?;
        match dispatch_durable_turns_for_scope(state, scope, db).await? {
            Some(count) => backlog_total += count,
            None => backlog_ok = false,
        }
    }
    if backlog_ok {
        metrics::set_durable_pending_turns(backlog_total as usize);
    }
    Ok(())
}

/// Promotes staged human messages left behind by a terminal Tool phase into
/// fresh root Turns. The operation is shared by startup recovery and the live
/// dispatcher scan, and deletes the staged row only after durable acceptance.
async fn promote_terminal_staged_messages(
    state: &Arc<TurnContext>,
    scope: ConversationScope,
    db: Arc<Database>,
) -> Result<(), EgoPulseError> {
    let staged = call_blocking(Arc::clone(&db), |db| {
        db.list_terminal_staged_user_messages(DISPATCHER_BATCH_LIMIT as usize)
    })
    .await?;

    let mut groups: Vec<(String, Option<String>)> = Vec::new();
    for terminal in staged {
        let Some(parent_turn_id) = terminal.message.turn_id.clone() else {
            tracing::warn!(
                scope = %scope,
                message_id = %terminal.message.id,
                "cannot promote staged follow-up: message has no owning turn"
            );
            continue;
        };
        if let Some((_, payload)) = groups
            .iter_mut()
            .find(|(turn_id, _)| turn_id == &parent_turn_id)
        {
            if payload.is_none() {
                *payload = terminal.scheduled_request_json;
            }
        } else {
            groups.push((parent_turn_id, terminal.scheduled_request_json));
        }
    }

    for (parent_turn_id, payload) in groups {
        let Some(payload) = payload else {
            tracing::warn!(
                scope = %scope,
                turn_id = %parent_turn_id,
                "cannot promote staged follow-up: terminal turn has no routing payload"
            );
            continue;
        };
        let messages = call_blocking(Arc::clone(&db), {
            let parent_turn_id = parent_turn_id.clone();
            move |db| db.list_staged_user_messages(&parent_turn_id)
        })
        .await?;
        if messages.is_empty() {
            continue;
        }

        let template = match deserialize_scheduled_turn(&payload) {
            Ok(turn) => turn,
            Err(error) => {
                tracing::warn!(
                    scope = %scope,
                    turn_id = %parent_turn_id,
                    error = %error,
                    "cannot promote staged follow-up: routing payload is invalid"
                );
                continue;
            }
        };
        let parent_request_key = template.context.request_key.clone();
        let child_request_keys: Vec<String> =
            messages.iter().map(|message| message.id.clone()).collect();
        let observer_transferred =
            if matches!(&template.response_delivery, ResponseDelivery::ClientOwned) {
                state
                    .turn_observers
                    .transfer_many(&parent_request_key, &child_request_keys)
                    || child_request_keys
                        .iter()
                        .all(|request_key| state.turn_observers.has_live_observer(request_key))
            } else {
                false
            };

        let mut accepted_turns = Vec::new();
        for message in messages {
            let mut turn = root_turn_in_conversation_of(
                &template,
                scope,
                message.id.clone(),
                message.content.clone(),
                TurnInputKind::Direct,
            );
            turn.received_at = Some(message.timestamp.clone());
            turn.context.surface_user = message.sender_id.clone();

            match intake::accept_scheduled_turn(state, turn).await {
                Ok(intake::AcceptedScheduledTurn::Created(turn)) => {
                    let observer_attached = observer_transferred
                        || (matches!(&template.response_delivery, ResponseDelivery::ClientOwned)
                            && state.turn_observers.has_live_observer(&message.id));
                    if observer_attached {
                        // Register the initial event before scheduling can
                        // start the turn. All staged-row cleanup is complete
                        // before the accepted child is handed to the scheduler.
                        //
                        // The child persists its input under the staged row's
                        // id — the canonical client-issued message id — so
                        // the event announces that same id. No prediction, no
                        // rename: the optimistic bubble already carries it.
                        state.turn_observers.queue_initial_event(
                            message.id.clone(),
                            crate::agent_loop::event::AgentEvent::UserInputInjected {
                                message_id: message.id.clone(),
                                sender_id: message.sender_id.clone(),
                                text: message.content.clone(),
                                timestamp: message.timestamp.clone(),
                            },
                        );
                    }
                    let chat_id = message.chat_id;
                    let message_id = message.id;
                    call_blocking(Arc::clone(&db), move |db| {
                        db.delete_staged_user_message_after_promotion(chat_id, &message_id)
                    })
                    .await?;
                    accepted_turns.push(*turn);
                }
                Ok(intake::AcceptedScheduledTurn::Existing(_)) => {
                    let chat_id = message.chat_id;
                    let message_id = message.id;
                    call_blocking(Arc::clone(&db), move |db| {
                        db.delete_staged_user_message_after_promotion(chat_id, &message_id)
                    })
                    .await?;
                }
                Err(reason) => {
                    tracing::warn!(
                        scope = %scope,
                        message_id = %message.id,
                        reason = %reason,
                        "staged follow-up promotion deferred after Turn rejection"
                    );
                }
            }
        }
        for turn in accepted_turns {
            schedule_accepted_turn(state, turn);
        }
    }
    Ok(())
}

/// Builds a new root Turn in the conversation of `template`, the persisted
/// request of an earlier Turn. The new Turn starts its own origin chain.
fn root_turn_in_conversation_of(
    template: &ScheduledTurn,
    scope: ConversationScope,
    request_key: String,
    input: String,
    input_kind: TurnInputKind,
) -> ScheduledTurn {
    let mut turn = template.clone();
    turn.turn_id = uuid::Uuid::new_v4().to_string();
    turn.input = input;
    turn.input_kind = input_kind;
    turn.origin_id.clear();
    turn.received_at = None;
    turn.context.request_key = request_key;
    turn.context.chain_depth = 0;
    turn.context.origin_id.clear();
    turn.context.trace_id.clear();
    turn.context.scope = scope;
    turn
}

/// Starts every due recovery of a failed Turn in both databases.
///
/// A recovery becomes a new durable Turn in the failed Turn's conversation,
/// whose system-event input asks the agent to continue the unfinished request.
/// It goes through the normal acceptance path, so it is executed, resumed
/// after a crash and failed like any other Turn. A recovery that cannot start
/// now stays pending for the next scan.
async fn recover_failed_turns(state: &Arc<TurnContext>) {
    for (scope, db) in state.scoped_databases() {
        let due = match call_blocking(Arc::clone(&db), |db| {
            db.list_due_recoveries(
                RecoverySource::Turn,
                chrono::Utc::now(),
                RECOVERIES_PER_SCAN,
            )
        })
        .await
        {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!(scope = %scope, error = %error, "turn recovery: failed to list due recoveries");
                continue;
            }
        };
        for recovery in due {
            if let Err(error) = recover_turn(state, scope, &db, &recovery).await {
                tracing::warn!(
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

async fn recover_turn(
    state: &Arc<TurnContext>,
    scope: ConversationScope,
    db: &Arc<Database>,
    recovery: &Recovery,
) -> Result<(), EgoPulseError> {
    // The key makes the acceptance idempotent when a crash separates it from
    // the dispatch record, and keeps the recovery Turn from superseding itself.
    let request_key = format!("recovery:{}", recovery.recovery_id);
    let failed = call_blocking(Arc::clone(db), {
        let turn_id = recovery.failed_run_id.clone();
        let request_key = request_key.clone();
        move |db| db.failed_turn_for_recovery(&turn_id, &request_key)
    })
    .await?;
    let Some(failed) = failed else {
        return close_recovery(
            db,
            recovery,
            RecoveryState::Abandoned,
            "failed_turn_missing",
        )
        .await;
    };
    if failed.superseded {
        return close_recovery(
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
        return close_recovery(
            db,
            recovery,
            RecoveryState::Abandoned,
            "routing_unavailable",
        )
        .await;
    };

    let mut turn = root_turn_in_conversation_of(
        &template,
        scope,
        request_key,
        crate::agent_loop::message_format::format_turn_recovery_input(
            recovery.failure_class,
            recovery.attempt,
            &failed.unknown_tools,
        ),
        TurnInputKind::Recovery,
    );
    turn.response_delivery = ResponseDelivery::Channel;

    let (recovery_turn_id, accepted) = match intake::accept_scheduled_turn(state, turn).await {
        Ok(intake::AcceptedScheduledTurn::Created(turn)) => (turn.turn_id.clone(), Some(*turn)),
        Ok(intake::AcceptedScheduledTurn::Existing(run)) => (run.turn_id, None),
        Err(reason) => {
            tracing::info!(
                scope = %scope,
                recovery_id = %recovery.recovery_id,
                reason = %reason,
                "turn recovery: recovery turn deferred after rejection"
            );
            return Ok(());
        }
    };
    call_blocking(Arc::clone(db), {
        let recovery_id = recovery.recovery_id.clone();
        let recovery_turn_id = recovery_turn_id.clone();
        move |db| db.mark_recovery_dispatched(&recovery_id, &recovery_turn_id)
    })
    .await?;
    tracing::info!(
        scope = %scope,
        recovery_id = %recovery.recovery_id,
        failed_turn_id = %recovery.failed_run_id,
        recovery_turn_id = %recovery_turn_id,
        attempt = recovery.attempt,
        "turn recovery: started recovery turn"
    );
    if let Some(turn) = accepted {
        schedule_accepted_turn(state, turn);
    }
    Ok(())
}

async fn close_recovery(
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
    tracing::info!(
        recovery_id = %recovery.recovery_id,
        failed_turn_id = %recovery.failed_run_id,
        state = %state,
        reason,
        "turn recovery: closed without a recovery turn"
    );
    Ok(())
}

async fn dispatch_durable_turns_for_scope(
    state: &Arc<TurnContext>,
    scope: ConversationScope,
    db: Arc<Database>,
) -> Result<Option<u64>, EgoPulseError> {
    let backlog = match call_blocking(Arc::clone(&db), |db| db.count_durable_pending()).await {
        Ok(count) => Some(count as u64),
        Err(error) => {
            tracing::warn!(
                scope = %scope,
                error = %error,
                "durable backlog count failed; retaining previous gauge"
            );
            None
        }
    };

    let mut after_at = String::new();
    let mut after_id = String::new();
    for _ in 0..MAX_PAGES_PER_TICK {
        let batch = call_blocking(Arc::clone(&db), {
            let after_at = after_at.clone();
            let after_id = after_id.clone();
            move |db| {
                db.scan_durable_resumable_turns_after(&after_at, &after_id, DISPATCHER_BATCH_LIMIT)
            }
        })
        .await
        .map_err(EgoPulseError::from)?;

        let batch_len = batch.len();
        for egopulse_storage::storage::DurablePendingTurn {
            turn_id,
            accepted_at,
            scheduled_request_json: json,
        } in batch
        {
            // Advance the in-tick cursor before dispatching so the next page
            // resumes after this turn regardless of the dispatch outcome.
            after_at = accepted_at;
            after_id = turn_id.clone();

            let mut turn = match deserialize_scheduled_turn(&json) {
                Ok(turn) => turn,
                Err(_) => {
                    terminalize_invalid_durable_turn(&db, scope, &turn_id).await?;
                    continue;
                }
            };
            turn.turn_id = turn_id;
            // Re-enqueue. The scheduler deduplicates by `turn_id`, so a turn
            // already running or queued is an idempotent no-op; a turn rejected
            // by capacity stays in its durable state for the next tick.
            let _ = enqueue_durable_turn(state, turn);
        }

        if (batch_len as i64) < DISPATCHER_BATCH_LIMIT {
            break;
        }
    }

    Ok(backlog)
}

async fn terminalize_invalid_durable_turn(
    db: &Arc<Database>,
    scope: ConversationScope,
    turn_id: &str,
) -> Result<(), EgoPulseError> {
    let failed_turn_id = turn_id.to_owned();
    match call_blocking(Arc::clone(db), move |db| {
        db.fail_invalid_durable_turn(&failed_turn_id)
    })
    .await
    {
        Ok(()) => {
            metrics::inc_durable_payload_invalid();
            tracing::warn!(
                scope = %scope,
                turn_id,
                error_kind = DURABLE_PAYLOAD_INVALID_ERROR_KIND,
                "terminalized durable turn with invalid payload"
            );
        }
        Err(egopulse_core::error::StorageError::Conflict(_)) => {
            tracing::debug!(
                scope = %scope,
                turn_id,
                "durable turn state changed before invalid payload terminalization"
            );
        }
        Err(error) => return Err(EgoPulseError::from(error)),
    }
    Ok(())
}

/// Runs a durable storage operation until it succeeds or fails conclusively.
///
/// Returns `Some` with the successful attempt's value, or `None` when
/// `is_conclusive` classified an error as an answer that retrying cannot change.
///
/// # Errors
///
/// Returns [`EgoPulseError`] only when shutdown begins mid-retry.
async fn retry_durable_storage<Attempt, AttemptFuture, T, IsConclusive>(
    state: &TurnContext,
    identifier: &str,
    operation: &str,
    mut attempt: Attempt,
    is_conclusive: IsConclusive,
) -> Result<Option<T>, EgoPulseError>
where
    Attempt: FnMut() -> AttemptFuture,
    AttemptFuture: std::future::Future<Output = Result<T, egopulse_core::error::StorageError>>,
    IsConclusive: Fn(&egopulse_core::error::StorageError) -> bool,
{
    let mut backoff = STORAGE_RETRY_INITIAL_BACKOFF;

    loop {
        match attempt().await {
            Ok(result) => return Ok(Some(result)),
            Err(error) if is_conclusive(&error) => {
                tracing::debug!(
                    operation,
                    identifier,
                    error = %error,
                    "durable storage operation has a conclusive error; not retrying"
                );
                return Ok(None);
            }
            Err(error) => {
                if state.supervisor.is_shutting_down() {
                    tracing::info!(
                        operation,
                        identifier,
                        error = %error,
                        "shutdown during durable storage retry; leaving state blocked"
                    );
                    return Err(EgoPulseError::from(error));
                }
                tracing::warn!(
                    operation,
                    identifier,
                    backoff_ms = backoff.as_millis(),
                    error = %error,
                    "durable storage operation failed; retrying with backoff"
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(STORAGE_RETRY_MAX_BACKOFF);
            }
        }
    }
}

/// Persists the durable rejection of a turn, retrying across transient storage
/// failures so a momentary DB hiccup does not leave a rejected turn runnable.
/// Queued turns are cancelled; turns that already started execution are moved
/// to `uncertain` because their external output or side effects cannot be
/// discarded safely.
///
/// The synchronous SQLite write is performed on a blocking thread via
/// [`call_blocking`] so it never stalls the async executor. The call sites are
/// fail-closed: a returned `Err` means the turn could not be durably stopped,
/// and the caller must NOT mark the turn complete or start the next queued turn
/// for the same session (see [`execute_scheduled_turn`]).
///
/// Retries indefinitely with exponential backoff so a transient
/// DB outage does not wedge the session permanently — once the DB recovers the
/// rejection lands and the session advances. A `Conflict` (the turn already
/// moved past the stoppable point, e.g. another executor raced ahead) is
/// treated as success: the turn is no longer owned by this rejection path.
/// The loop aborts only on shutdown, returning `Err` so the caller can exit.
///
/// # Errors
///
/// Returns [`EgoPulseError`] only when shutdown begins mid-retry.
async fn persist_turn_rejection(
    state: &TurnContext,
    scope: egopulse_core::conversation::ConversationScope,
    turn_id: &str,
    reason: &str,
    note: &str,
) -> Result<(), EgoPulseError> {
    let db = state.db_for(scope);
    let turn_id = turn_id.to_owned();
    let identifier = turn_id.clone();
    let reason = reason.to_owned();
    let note = note.to_owned();

    let transition = retry_durable_storage(
        state,
        &identifier,
        "reject_turn",
        move || {
            let db = Arc::clone(&db);
            let turn_id = turn_id.clone();
            let reason = reason.clone();
            let note = note.clone();
            call_blocking(db, move |db| {
                let run = db.get_turn_run(&turn_id)?;
                if run.state.is_terminal() {
                    return Ok(None);
                }
                match run.state {
                    TurnRunState::Accepted | TurnRunState::InputCommitted => {
                        db.cancel_turn(&turn_id, &reason, &note)?;
                        Ok(None)
                    }
                    _ => db
                        .fail_turn(
                            &turn_id,
                            TurnRunState::Uncertain,
                            TurnFailure::with_public(
                                &reason,
                                &note,
                                egopulse_core::error::TURN_UNCERTAIN_PUBLIC_MESSAGE,
                            ),
                        )
                        .map(Some),
                }
            })
        },
        |error| {
            matches!(
                error,
                egopulse_core::error::StorageError::NotFound(_)
                    | egopulse_core::error::StorageError::Conflict(_)
            )
        },
    )
    .await?
    .flatten();
    if let Some(transition) = transition {
        publish_notification(&state.notification_events, scope, transition.into());
    }
    Ok(())
}

/// Durably records an origin's terminal stop reason in `turn_origins` so a
/// terminated chain survives a restart and is not silently resumed by the
/// dispatcher. Fail-closed: a failure is returned to the caller, which must NOT
/// start the next queued turn for the session — the in-memory tracker already
/// enforces the stop for this process, but the durable write protects the
/// post-restart window. Retries indefinitely with exponential backoff so a
/// transient DB outage does not wedge the session; the loop aborts only on
/// shutdown.
///
/// # Errors
///
/// Returns [`EgoPulseError`] only when shutdown begins mid-retry.
async fn persist_origin_terminal_reason(
    state: &TurnContext,
    scope: egopulse_core::conversation::ConversationScope,
    origin_id: &str,
    reason: StopReason,
) -> Result<(), EgoPulseError> {
    let db = state.db_for(scope);
    let origin_id = origin_id.to_owned();
    let identifier = origin_id.clone();
    let reason = reason.to_string();

    retry_durable_storage(
        state,
        &identifier,
        "upsert_turn_origin",
        move || {
            let db = Arc::clone(&db);
            let origin_id = origin_id.clone();
            let reason = reason.clone();
            call_blocking(db, move |db| {
                db.upsert_turn_origin(&origin_id, Some(&reason))
            })
        },
        |_| false,
    )
    .await?;
    Ok(())
}

/// Recovers durable tool and turn state on startup for every initialized scope.
///
/// Recovery is fail-closed: a failure in any database is returned so startup
/// cannot accept new turns while durable state is only partially recovered.
pub async fn recover_durable_state(state: &Arc<TurnContext>) -> Result<(), EgoPulseError> {
    for (scope, db) in state.scoped_databases() {
        recover_durable_state_for_db(&db, scope)?;
    }
    for (scope, db) in state.scoped_databases() {
        promote_terminal_staged_messages(state, scope, Arc::clone(&db)).await?;
    }
    Ok(())
}

fn recover_durable_state_for_db(
    db: &Database,
    scope: ConversationScope,
) -> Result<(), EgoPulseError> {
    match db.recover_running_tools() {
        Ok(recovered) if !recovered.is_empty() => {
            for tool in &recovered {
                tracing::info!(
                    scope = %scope,
                    turn_id = %tool.turn_id,
                    tool_call_id = %tool.tool_call_id,
                    tool_name = %tool.tool_name,
                    from = "running",
                    to = %tool.recovered_to,
                    "recovered tool_call on startup"
                );
            }
        }
        Ok(_) => {}
        Err(error) => return Err(EgoPulseError::from(error)),
    }
    match db.recover_interrupted_turns() {
        Ok(recovered) if !recovered.is_empty() => {
            for turn in &recovered {
                tracing::info!(
                    scope = %scope,
                    turn_id = %turn.turn_id,
                    chat_id = turn.chat_id,
                    from = %turn.from,
                    to = %turn.recovered_to,
                    "recovered turn_run on startup"
                );
            }
        }
        Ok(_) => {}
        Err(error) => return Err(EgoPulseError::from(error)),
    }
    Ok(())
}

/// Rehydrates the in-memory origin tracker from durable turn state after a
/// restart so chain limits and terminal guards survive process loss.
pub fn rehydrate_origin_tracker(state: &TurnContext) -> Result<(), EgoPulseError> {
    let ttl_secs = ORIGIN_TTL.as_secs() as i64;
    for (scope, db) in state.scoped_databases() {
        rehydrate_origin_tracker_for_db(state, &db, scope, ttl_secs)?;
    }
    Ok(())
}

fn rehydrate_origin_tracker_for_db(
    state: &TurnContext,
    db: &Database,
    scope: ConversationScope,
    ttl_secs: i64,
) -> Result<(), EgoPulseError> {
    let origins = db.recover_origin_tracker(ttl_secs)?;
    if !origins.is_empty() {
        tracing::info!(
            scope = %scope,
            count = origins.len(),
            "rehydrated origin tracker from turn_runs"
        );
        state.turn_tracker.rehydrate_executed(&origins);
    }
    Ok(())
}

/// Submits an agent turn and starts execution immediately when the session is idle.
///
/// Returns [`SubmitOutcome`] so callers can distinguish an accepted turn
/// (started or queued) from a queue-capacity rejection. Rejections are logged
/// centrally here so no turn is silently dropped.
pub async fn submit_agent_turn(
    state: &Arc<TurnContext>,
    context: SurfaceContext,
    input: String,
) -> SubmitOutcome {
    submit_scheduled_turn(
        state,
        ScheduledTurn {
            turn_id: uuid::Uuid::new_v4().to_string(),
            origin_id: context.origin_id.clone(),
            context,
            input,
            input_kind: TurnInputKind::Direct,
            config_snapshot: None,
            received_at: Some(chrono::Utc::now().to_rfc3339()),
            response_delivery: ResponseDelivery::Channel,
        },
    )
    .await
}

/// Submits a turn through the shared durable scheduler and observes its output.
pub async fn submit_observed_agent_turn(
    state: &Arc<TurnContext>,
    context: SurfaceContext,
    input: String,
) -> Result<TurnObserver, RejectReason> {
    submit_observed_agent_turn_with_identity(state, context, input)
        .await
        .and_then(|submission| match submission {
            ObservedTurnSubmission::Created {
                observer: Some(observer),
                ..
            } => Ok(observer),
            ObservedTurnSubmission::Existing { .. } => Err(RejectReason::Internal),
            ObservedTurnSubmission::Created { observer: None, .. } => Err(RejectReason::Internal),
        })
}

/// A client-owned Turn together with its live observer and durable identity.
pub enum ObservedTurnSubmission {
    Created {
        observer: Option<TurnObserver>,
        outcome: SubmitOutcome,
        turn_id: String,
    },
    Existing {
        run: Box<egopulse_storage::storage::TurnRun>,
        observer: Option<TurnObserver>,
    },
}

/// Submits a client-owned Turn and returns its durable identity.
pub async fn submit_observed_agent_turn_with_identity(
    state: &Arc<TurnContext>,
    mut context: SurfaceContext,
    input: String,
) -> Result<ObservedTurnSubmission, RejectReason> {
    if context.request_key.is_empty() {
        context.request_key = format!("tui:{}", uuid::Uuid::new_v4());
    }
    let request_key = context.request_key.clone();
    let scheduled = ScheduledTurn {
        turn_id: uuid::Uuid::new_v4().to_string(),
        origin_id: context.origin_id.clone(),
        context,
        input,
        input_kind: TurnInputKind::Direct,
        config_snapshot: None,
        received_at: Some(chrono::Utc::now().to_rfc3339()),
        response_delivery: ResponseDelivery::ClientOwned,
    };
    match accept_scheduled_turn(state, scheduled).await {
        Ok(AcceptedScheduledTurn::Created(scheduled)) => {
            let turn_id = scheduled.turn_id.clone();
            let observer = state.turn_observers.register_if_absent(request_key);
            let outcome = schedule_and_spawn(state, *scheduled);
            Ok(ObservedTurnSubmission::Created {
                observer,
                outcome,
                turn_id,
            })
        }
        Ok(AcceptedScheduledTurn::Existing(run)) => {
            let observer = (!run.state.is_terminal())
                .then(|| state.turn_observers.register_if_absent(request_key))
                .flatten();
            Ok(ObservedTurnSubmission::Existing { run, observer })
        }
        Err(reason) => Err(reason),
    }
}

/// Submits an agent turn and starts execution immediately when the session is idle.
///
/// The turn is durably accepted (its full request persisted to `turn_runs` as
/// `accepted`) **before** it is handed to the in-memory scheduler, so a crash
/// during shutdown can never lose an accepted turn: the turn dispatcher resumes
/// it from the database on the next startup.
///
/// Acceptance contract: once the DB commit succeeds the turn *is* accepted and
/// the caller observes success. Every rejection (shutdown, terminated chain,
/// origin tracker capacity) is decided **before** the commit, so a rejected
/// turn never leaves a runnable row that the dispatcher would later execute.
/// In-memory scheduler capacity after the commit is a wait-time problem, not a
/// rejection: the turn stays `accepted` and the dispatcher retries as capacity
/// frees.
pub async fn submit_scheduled_turn(
    state: &Arc<TurnContext>,
    scheduled: ScheduledTurn,
) -> SubmitOutcome {
    match accept_scheduled_turn(state, scheduled).await {
        Ok(AcceptedScheduledTurn::Created(scheduled)) => schedule_and_spawn(state, *scheduled),
        Ok(AcceptedScheduledTurn::Existing(_)) => SubmitOutcome::Queued,
        Err(reason) => SubmitOutcome::Rejected(reason),
    }
}

/// Re-enqueues an already-durably-accepted turn (used by the turn dispatcher
/// to resume or retry turns). Performs no acceptance work and no origin
/// reservation: live turns reserved at intake, and recovered origins are
/// rehydrated. The scheduler deduplicates by `turn_id`, so repeat dispatch is
/// an idempotent no-op; capacity overflow defers to the next scan.
pub(super) fn enqueue_durable_turn(
    state: &Arc<TurnContext>,
    scheduled: ScheduledTurn,
) -> SubmitOutcome {
    schedule_and_spawn(state, scheduled)
}

/// Schedules a turn that has already crossed the durable acceptance boundary.
pub(crate) fn schedule_accepted_turn(state: &Arc<TurnContext>, scheduled: ScheduledTurn) {
    let _ = schedule_and_spawn(state, scheduled);
}

/// Hands the turn to the in-memory scheduler, spawning execution immediately
/// when the session is idle. A scheduler rejection (capacity) is converted to
/// `Queued` rather than surfaced: the turn is already durably accepted, so it
/// must never be reported as rejected to the caller. The dispatcher retries as
/// capacity frees.
fn schedule_and_spawn(state: &Arc<TurnContext>, scheduled: ScheduledTurn) -> SubmitOutcome {
    // Shutdown gate: never start a new turn task once shutdown has begun. The
    // durable turn stays in `turn_runs` and is resumed on the next startup, so
    // the supervisor only owns the in-flight turns it is draining (the
    // dispatcher, an input producer, is still running at this point and would
    // otherwise spawn into the fresh post-drain JoinSet).
    if state.supervisor.is_shutting_down() {
        return SubmitOutcome::Queued;
    }
    match state.turn_scheduler.submit(scheduled) {
        ScheduleResult::Started(turn) => {
            let turn = *turn;
            let state = Arc::clone(state);
            let supervisor = Arc::clone(&state.supervisor);
            supervisor.spawn_turn(Box::pin(async move {
                execute_scheduled_turn(&state, turn).await;
            }));
            SubmitOutcome::Started
        }
        // Enqueued or already-owned by the scheduler: the turn waits in
        // `turn_runs` for the dispatcher / completion drain.
        ScheduleResult::Enqueued | ScheduleResult::AlreadyOwned => SubmitOutcome::Queued,
        ScheduleResult::DeferredCapacity => {
            tracing::debug!("turn deferred: in-memory scheduler at capacity; dispatcher retries");
            SubmitOutcome::Queued
        }
    }
}

pub(crate) fn execute_scheduled_turn(
    state: &TurnContext,
    turn: ScheduledTurn,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
    Box::pin(async move {
        let Some(prepared) = prepare_scheduled_turn(state, turn).await else {
            return;
        };

        let current_state = match load_durable_turn_state(state, &prepared.turn).await {
            DurableTurnStateLookup::Found(state) => Some(state),
            DurableTurnStateLookup::Missing => {
                if matches!(
                    &prepared.turn.response_delivery,
                    ResponseDelivery::ClientOwned
                ) {
                    finish_observer(
                        state,
                        &prepared.turn,
                        "durable turn was not found".to_string(),
                    );
                    return;
                }
                None
            }
            DurableTurnStateLookup::Shutdown => {
                finish_observer(
                    state,
                    &prepared.turn,
                    EgoPulseError::ShutdownRequested.user_message(),
                );
                return;
            }
        };
        let config_snapshot = prepared
            .turn
            .config_snapshot
            .clone()
            .unwrap_or_else(|| state.config_manager.current_blocking());

        let Some(execution) =
            begin_scheduled_turn(state, &prepared, current_state, &config_snapshot).await
        else {
            finish_observer(
                state,
                &prepared.turn,
                "turn rejected by runtime stop condition".to_string(),
            );
            return;
        };

        let settled =
            execute_and_publish_scheduled_turn(state, &prepared, current_state, config_snapshot)
                .await;
        // The next turn of the session may belong to another origin.
        drop(execution);
        if settled {
            drain_next_queued_turn(state, &prepared.session_key).await;
        }
    })
}

// ---------------------------------------------------------------------------
// Scheduled turn lifecycle
// ---------------------------------------------------------------------------

async fn prepare_scheduled_turn(
    state: &TurnContext,
    mut turn: ScheduledTurn,
) -> Option<PreparedScheduledTurn> {
    turn.context.trace_id = uuid::Uuid::new_v4().to_string();
    let session_key = turn.session_key();
    let origin_id = if turn.origin_id.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        turn.origin_id.clone()
    };
    state
        .runtime_status
        .touch_channel_activity(&turn.context.channel);

    if state.supervisor.is_shutting_down() {
        tracing::info!(
            agent_id = %turn.context.agent_id,
            origin_id = %origin_id,
            "shutdown in progress: not starting submitted turn"
        );
        state.turn_tracker.release(&origin_id);
        finish_observer(
            state,
            &turn,
            EgoPulseError::ShutdownRequested.user_message(),
        );
        return None;
    }

    if let Some(reason) = state.turn_tracker.terminal_reason(&origin_id) {
        tracing::warn!(
            agent_id = %turn.context.agent_id,
            origin_id = %origin_id,
            reason = ?reason,
            "dropping turn: origin already has terminal stop reason"
        );

        let reason_text = reason.to_string();
        match persist_turn_rejection(
            state,
            turn.context.scope,
            &turn.turn_id,
            &reason_text,
            "origin chain already terminated",
        )
        .await
        {
            Ok(()) => {
                state.turn_tracker.release(&origin_id);
                finish_observer(state, &turn, "turn chain already terminated".to_string());
                drain_next_queued_turn(state, &session_key).await;
            }
            Err(error) => {
                tracing::error!(
                    error = %error,
                    turn_id = %turn.turn_id,
                    "durable rejection failed; leaving turn blocked until DB recovers"
                );
            }
        }
        return None;
    }

    Some(PreparedScheduledTurn {
        turn,
        session_key,
        origin_id,
    })
}

enum DurableTurnStateLookup {
    Found(TurnRunState),
    Missing,
    Shutdown,
}

async fn load_durable_turn_state(
    state: &TurnContext,
    turn: &ScheduledTurn,
) -> DurableTurnStateLookup {
    let lookup = retry_durable_storage(
        state,
        &turn.turn_id,
        "get_turn_run",
        || {
            let turn_id = turn.turn_id.clone();
            call_blocking(state.db_for(turn.context.scope), move |db| {
                db.get_turn_run(&turn_id).map(|run| run.state)
            })
        },
        |error| matches!(error, egopulse_core::error::StorageError::NotFound(_)),
    )
    .await;
    match lookup {
        Ok(Some(state)) => DurableTurnStateLookup::Found(state),
        Ok(None) => DurableTurnStateLookup::Missing,
        Err(_) => DurableTurnStateLookup::Shutdown,
    }
}

/// Commits the turn to execution. Returns the guard that marks its origin as
/// running, or `None` when a stop condition refused the turn.
async fn begin_scheduled_turn<'a>(
    state: &'a TurnContext,
    prepared: &PreparedScheduledTurn,
    current_state: Option<TurnRunState>,
    config_snapshot: &ConfigSnapshot,
) -> Option<OriginExecution<'a>> {
    let turn = &prepared.turn;
    let valid_ids: Vec<&str> = config_snapshot
        .config
        .agents
        .keys()
        .map(|id| id.as_str())
        .collect();
    let chain_depth = turn.context.chain_depth;
    let agent_id = &turn.context.agent_id;

    let execution = if current_state == Some(TurnRunState::ToolsCompleted) {
        state.turn_tracker.try_resume_execution(&prepared.origin_id)
    } else {
        state.turn_tracker.try_begin_execution(
            &prepared.origin_id,
            chain_depth,
            agent_id,
            &valid_ids,
        )
    };

    match execution {
        Ok(execution) => Some(execution),
        Err(reason) => {
            tracing::warn!(
                agent_id = %agent_id,
                chain_depth,
                reason = ?reason,
                "scheduled turn rejected by stop condition evaluator"
            );
            if let Err(error) = persist_origin_terminal_reason(
                state,
                turn.context.scope,
                &prepared.origin_id,
                reason.clone(),
            )
            .await
            {
                tracing::error!(
                    error = %error,
                    origin_id = %prepared.origin_id,
                    turn_id = %turn.turn_id,
                    "durable terminal reason persist failed; leaving turn blocked"
                );
                return None;
            }
            if let Err(error) = persist_turn_rejection(
                state,
                turn.context.scope,
                &turn.turn_id,
                &reason.to_string(),
                &format!("turn rejected by stop condition: {reason:?}"),
            )
            .await
            {
                tracing::error!(
                    error = %error,
                    turn_id = %turn.turn_id,
                    "durable stop rejection failed; leaving turn blocked"
                );
                return None;
            }

            let reason_text = format!("{reason:?}");
            state.runtime_status.push_error(
                &turn.context.trace_id,
                "stop_condition",
                agent_id,
                &turn.context.channel,
                &reason_text,
            );
            metrics::inc_turn_errors_total("stop_condition", agent_id);
            if let Some(log_chat_id) = turn.context.channel_log_chat_id {
                let reason_for_event = reason.clone();
                if let Err(error) = call_blocking(state.db_for(turn.context.scope), move |db| {
                    db.store_system_event(log_chat_id, &reason_for_event)
                })
                .await
                {
                    tracing::warn!(error = %error, "failed to store system event for stop condition");
                }
            }
            drain_next_queued_turn(state, &prepared.session_key).await;
            None
        }
    }
}

/// Why the Turn's final message stopped early, when it did.
async fn truncated_finish_reason(
    state: &TurnContext,
    turn: &ScheduledTurn,
) -> Option<egopulse_core::messages::TruncationReason> {
    let turn_id = turn.turn_id.clone();
    call_blocking(state.db_for(turn.context.scope), move |db| {
        db.get_turn_final_finish_reason(&turn_id)
    })
    .await
    .ok()
    .flatten()
    .as_deref()
    .and_then(egopulse_core::messages::TruncationReason::from_stored)
}

fn observer_key(turn: &ScheduledTurn) -> Option<&str> {
    matches!(&turn.response_delivery, ResponseDelivery::ClientOwned)
        .then_some(turn.context.request_key.as_str())
        .filter(|request_key| !request_key.is_empty())
}

async fn retain_observer_for_staged_follow_up(
    state: &TurnContext,
    turn: &ScheduledTurn,
) -> Result<bool, EgoPulseError> {
    let Some(request_key) = observer_key(turn) else {
        return Ok(false);
    };
    if !state.turn_observers.has_live_observer(request_key) {
        return Ok(false);
    }

    let turn_id = turn.turn_id.clone();
    let messages = call_blocking(state.db_for(turn.context.scope), move |db| {
        db.list_staged_user_messages(&turn_id)
    })
    .await?;
    Ok(!messages.is_empty())
}

/// Runs the turn and delivers its outcome. Returns `false` when the outcome
/// could not be recorded durably, in which case the session must stay blocked.
async fn execute_and_publish_scheduled_turn(
    state: &TurnContext,
    prepared: &PreparedScheduledTurn,
    current_state: Option<TurnRunState>,
    config_snapshot: Arc<ConfigSnapshot>,
) -> bool {
    let turn = &prepared.turn;
    let origin_id = &prepared.origin_id;
    let observer_key = observer_key(turn);
    let adapter = if observer_key.is_none() {
        state.channels.get(&turn.context.channel)
    } else {
        None
    };
    let external_chat_id = turn.context.session_key();
    let _activity = match adapter.as_ref() {
        Some(adapter) => match adapter.begin_turn_activity(&external_chat_id).await {
            Ok(activity) => Some(activity),
            Err(error) => {
                tracing::warn!(
                    agent_id = %turn.context.agent_id,
                    error = %error,
                    "scheduled turn: failed to begin channel activity"
                );
                None
            }
        },
        None => None,
    };
    if let Some(observer_key) = observer_key {
        state.turn_observers.emit_initial_event(observer_key);
    }

    let started_at = chrono::Utc::now().to_rfc3339();
    let started = std::time::Instant::now();
    let runtime = state.turn_services();
    let turn_result = match current_state {
        Some(TurnRunState::InputCommitted) => {
            resume_input_committed_turn(
                &runtime,
                turn.context.scope,
                &turn.turn_id,
                Arc::clone(&config_snapshot),
            )
            .await
        }
        Some(TurnRunState::ToolsCompleted) => {
            resume_tools_completed_turn(
                &runtime,
                turn.context.scope,
                &turn.turn_id,
                Arc::clone(&config_snapshot),
            )
            .await
        }
        _ => {
            execute_turn_with_progress_and_snapshot(
                state,
                &turn.context,
                &turn.input,
                turn.input_kind,
                config_snapshot,
                turn.received_at.clone(),
                observer_key,
            )
            .await
        }
    };
    let duration = started.elapsed().as_secs_f64();
    let is_concurrency_conflict = turn_result
        .as_ref()
        .err()
        .is_some_and(|error| matches!(error, EgoPulseError::TurnConcurrencyConflict));
    if !is_concurrency_conflict {
        record_turn_observation(
            &state.runtime_status,
            &turn.context,
            &started_at,
            duration,
            &turn_result,
        );
    }

    match turn_result {
        Ok(response) => {
            if let Some(observer_key) = observer_key {
                state
                    .turn_observers
                    .finish(observer_key, &turn.turn_id, TurnOutcome::Completed);
            } else if let Some(adapter) = adapter.as_ref() {
                let delivery = match truncated_finish_reason(state, turn).await {
                    Some(reason) => format!("{response}\n\n{}", reason.notice()),
                    None => response.clone(),
                };
                if let Err(error) = adapter.send_text(&external_chat_id, &delivery).await {
                    tracing::warn!(
                        agent_id = %turn.context.agent_id,
                        error = %error,
                        "scheduled turn: failed to send response to channel"
                    );
                    state.runtime_status.push_error(
                        &turn.context.trace_id,
                        "channel_send",
                        &turn.context.agent_id,
                        &turn.context.channel,
                        &error.to_string(),
                    );
                    metrics::inc_turn_errors_total("channel_send", &turn.context.agent_id);
                }
            }
            store_scheduled_turn_response(state, turn, &response).await;
        }
        Err(error) => {
            if is_concurrency_conflict {
                return true;
            }
            tracing::warn!(
                agent_id = %turn.context.agent_id,
                error = %error,
                "scheduled turn: process_turn failed"
            );
            state
                .turn_tracker
                .set_terminal_reason(origin_id, StopReason::LlmFailure);
            if let Err(persist_err) = persist_origin_terminal_reason(
                state,
                turn.context.scope,
                origin_id,
                StopReason::LlmFailure,
            )
            .await
            {
                tracing::error!(
                    error = %persist_err,
                    origin_id,
                    turn_id = %turn.turn_id,
                    "durable terminal reason persist failed; leaving turn blocked"
                );
                return false;
            }
            if let Some(log_chat_id) = turn.context.channel_log_chat_id {
                let reason = StopReason::LlmFailure;
                if let Err(db_err) = call_blocking(state.db_for(turn.context.scope), move |db| {
                    db.store_system_event(log_chat_id, &reason)
                })
                .await
                {
                    tracing::warn!(error = %db_err, "failed to store LLM failure system event");
                }
            }
            let failure_text = failure_text_for_delivery(state, turn).await;
            if observer_key.is_some() {
                let error_message = failure_text;
                let retain_observer = match retain_observer_for_staged_follow_up(state, turn).await
                {
                    Ok(retain_observer) => retain_observer,
                    Err(db_error) => {
                        tracing::warn!(
                            error = %db_error,
                            turn_id = %turn.turn_id,
                            "failed to inspect staged follow-up; keeping client observer for retry"
                        );
                        true
                    }
                };
                if retain_observer {
                    tracing::info!(
                        turn_id = %turn.turn_id,
                        request_key = %turn.context.request_key,
                        "keeping client observer for terminal staged follow-up"
                    );
                    if let Some(observer_key) = observer_key {
                        state.turn_observers.emit(
                            observer_key,
                            crate::agent_loop::event::AgentEvent::Error {
                                turn_id: turn.turn_id.clone(),
                                message: error_message,
                                terminal: false,
                            },
                        );
                    }
                } else {
                    finish_observer(state, turn, error_message);
                }
            } else if turn.context.channel.as_str() != "web" {
                // Web delivers failures through the persisted conversation
                // entry, which `GET /api/history` serves after a reload.
                send_turn_failure_to_channel(adapter.as_deref(), &external_chat_id, &failure_text)
                    .await;
            }
            // Input staged during this turn's Tool phase can no longer join it
            // and waits for the dispatcher to promote it.
            state.dispatcher_wake.notify_one();
        }
    }
    true
}

fn record_turn_observation(
    status: &RuntimeStatus,
    context: &SurfaceContext,
    started_at: &str,
    duration_secs: f64,
    result: &Result<String, EgoPulseError>,
) {
    status.push_turn(
        &context.trace_id,
        &context.agent_id,
        &context.channel,
        started_at,
        duration_secs,
        result.is_ok(),
    );
    if let Err(error) = result {
        status.push_error(
            &context.trace_id,
            "turn_failure",
            &context.agent_id,
            &context.channel,
            &error.to_string(),
        );
        metrics::inc_turn_errors_total("turn_failure", &context.agent_id);
    }
}

async fn store_scheduled_turn_response(state: &TurnContext, turn: &ScheduledTurn, response: &str) {
    if response.is_empty() {
        return;
    }
    let Some(log_chat_id) = turn.context.channel_log_chat_id else {
        return;
    };

    let db = state.db_for(turn.context.scope);
    let agent_id = turn.context.agent_id.clone();
    let response = response.to_owned();
    if let Err(error) = call_blocking(db, move |db| {
        db.store_channel_log_bot_response(log_chat_id, &agent_id, &response)
    })
    .await
    {
        tracing::warn!(error = %error, "failed to store bot response in Channel Log");
    }
}

/// Drains the next queued turn for a session after the current turn completes.
///
/// During shutdown (`accepting_inputs == false`) the next queued turn is **not**
/// started: its origin reservation is released and the chain stops, so the
/// in-flight turn task can complete and be reaped by the supervisor drain.
/// This is the single point that enforces "no new turn starts after shutdown
/// begins" for turns already buffered in the in-memory scheduler.
async fn drain_next_queued_turn(state: &TurnContext, session_key: &str) {
    let next = state.turn_scheduler.on_turn_completed(session_key);
    if state.turn_scheduler.take_deferred() {
        state.dispatcher_wake.notify_one();
    }
    if let Some(next) = next {
        if state.supervisor.is_shutting_down() {
            state.turn_tracker.release(&next.origin_id);
            tracing::info!(
                origin_id = %next.origin_id,
                "shutdown in progress: not starting next queued turn"
            );
            return;
        }
        execute_scheduled_turn(state, next).await;
    }
}

/// Executes one agent turn while recording runtime activity and telemetry.
///
/// The crate-visible helper accepts the shared [`TurnContext`], a
/// [`egopulse_core::conversation::SurfaceContext`], and the user `input`, returning the
/// generated response as `Result<String, EgoPulseError>`. It touches channel
/// activity, records the completed turn, and records an error plus the
/// `turn_failure` metric when execution fails.
///
/// # Errors
///
/// Propagates any [`EgoPulseError`] returned by the single turn execution.
/// Such failures are also recorded through `runtime_status.push_error`.
pub async fn execute_observed_turn(
    state: &TurnContext,
    context: &SurfaceContext,
    input: &str,
) -> Result<String, EgoPulseError> {
    state
        .runtime_status
        .touch_channel_activity(&context.channel);
    let started_at = chrono::Utc::now().to_rfc3339();
    let started = std::time::Instant::now();
    let runtime = state.turn_services();
    let result =
        crate::agent_loop::process_turn_with_events(&runtime, context, input, |_| {}).await;
    let duration = started.elapsed().as_secs_f64();
    record_turn_observation(
        &state.runtime_status,
        context,
        &started_at,
        duration,
        &result,
    );
    result
}

async fn execute_turn_with_progress_and_snapshot(
    state: &TurnContext,
    context: &SurfaceContext,
    input: &str,
    input_kind: TurnInputKind,
    config_snapshot: Arc<ConfigSnapshot>,
    received_at: Option<String>,
    observer_key: Option<&str>,
) -> Result<String, EgoPulseError> {
    let adapter = observer_key
        .is_none()
        .then(|| state.channels.get(&context.channel))
        .flatten();
    let external_chat_id = context.session_key();
    let sink = adapter
        .and_then(|adapter| adapter.tool_progress_sink())
        .filter(|_| tool_progress_enabled(&config_snapshot.config, context));

    let (evt_tx, evt_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::agent_loop::event::AgentEvent>();
    let coordinator = ToolProgressCoordinator::new(sink, external_chat_id.clone());
    let coordinator_handle = tokio::spawn(coordinator.run(evt_rx));
    // timeout 枝でタスクを確実に停止できるよう abort handle を保持する。
    let coordinator_abort = coordinator_handle.abort_handle();

    let event_sender = evt_tx.clone();
    let observer_registry = Arc::clone(&state.turn_observers);
    let observer_key = observer_key.map(str::to_owned);
    let runtime = state.turn_services();
    let result = crate::agent_loop::process_turn_with_events_and_snapshot_and_received_at(
        &runtime,
        context,
        input,
        input_kind,
        move |event| {
            let _ = event_sender.send(event.clone());
            if let Some(observer_key) = observer_key.as_deref() {
                observer_registry.emit(observer_key, event);
            }
        },
        config_snapshot,
        received_at,
    )
    .await;

    if result
        .as_ref()
        .is_err_and(|error| error.is_codex_auth_error())
    {
        tracing::warn!("codex 401 detected, refreshing token for a later turn");
        crate::llm::force_refresh_codex_token().await;
    }

    // `evt_tx` を全て drop してから await する（さもないと coordinator が EOF を検出できずハングする）。
    drop(evt_tx);
    match tokio::time::timeout(TOOL_PROGRESS_FLUSH_TIMEOUT, coordinator_handle).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(
            error = %error,
            "tool progress coordinator task failed"
        ),
        Err(_) => {
            coordinator_abort.abort();
            tracing::warn!("tool progress coordinator did not finish within timeout; aborted");
        }
    }
    result
}

fn finish_observer(state: &TurnContext, turn: &ScheduledTurn, message: String) {
    if let Some(request_key) = observer_key(turn) {
        state
            .turn_observers
            .finish(request_key, &turn.turn_id, TurnOutcome::Failed { message });
    }
}

/// 当該チャネルで進捗表示が有効かを設定からルックアップする。
fn tool_progress_enabled(config: &egopulse_core::config::Config, context: &SurfaceContext) -> bool {
    let channel_config = config.channels.get(context.channel.as_str());
    match context.channel.as_str() {
        "discord" => channel_config
            .and_then(|c| c.discord_channels.as_ref())
            .and_then(|channels| {
                context
                    .surface_thread
                    .parse::<u64>()
                    .ok()
                    .and_then(|id| channels.get(&id))
            })
            .is_some_and(|c| c.tool_progress),
        "telegram" => channel_config
            .and_then(|c| c.telegram_channels.as_ref())
            .and_then(|channels| {
                context
                    .surface_thread
                    .parse::<i64>()
                    .ok()
                    .and_then(|id| channels.get(&id))
            })
            .is_some_and(|c| c.tool_progress),
        _ => false,
    }
}

/// Returns the text to deliver for this Turn's failure.
///
/// The persisted conversation entry is the source of truth: the Web UI reads it
/// through history, and every push channel sends the same wording. Deriving the
/// text twice would let the two disagree about whether a retry is safe.
///
/// When the entry cannot be read the terminal state is unknown, so the fallback
/// is the text that asks about the result. Falling back to the error summary
/// could invite a retry of a Turn that already changed something.
async fn failure_text_for_delivery(state: &TurnContext, turn: &ScheduledTurn) -> String {
    persisted_failure_message(state, turn)
        .await
        .unwrap_or_else(|| egopulse_core::error::TURN_UNCERTAIN_PUBLIC_MESSAGE.to_string())
}

/// Reads the conversation entry the failure was recorded as.
async fn persisted_failure_message(state: &TurnContext, turn: &ScheduledTurn) -> Option<String> {
    let message_id = egopulse_storage::storage::turn_failure_message_id(&turn.turn_id);
    call_blocking(state.db_for(turn.context.scope), move |db| {
        db.get_message_content(&message_id)
    })
    .await
    .ok()
    .flatten()
}

async fn send_turn_failure_to_channel(
    adapter: Option<&dyn egopulse_core::ports::channel::ChannelAdapter>,
    external_chat_id: &str,
    summary: &str,
) {
    let Some(adapter) = adapter else { return };
    let message = format!("⚠️ {summary}");
    if let Err(send_err) = adapter.send_text(external_chat_id, &message).await {
        tracing::warn!(
            error = %send_err,
            "failed to send turn failure message to channel"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;
    use crate::agent_loop::test_support::RecordingProvider;
    use tracing_subscriber::layer::SubscriberExt;

    fn final_provider() -> RecordingProvider {
        final_provider_for(1)
    }

    fn final_provider_for(count: usize) -> RecordingProvider {
        RecordingProvider::new(
            (0..count)
                .map(|_| {
                    Ok(crate::llm::MessagesResponse {
                        content: "ok".to_string(),
                        reasoning_content: None,
                        tool_calls: Vec::new(),
                        usage: None,
                    })
                })
                .collect(),
            vec![0; count],
        )
    }

    #[derive(Debug, PartialEq, Eq)]
    enum DeliveredEvent {
        Input(String, String),
        Response(String, bool, String, String),
        Error(String, bool, String),
    }

    async fn run_terminal_staged_follow_up_case(
        first_succeeds: bool,
        second_succeeds: bool,
    ) -> (Vec<DeliveredEvent>, Vec<String>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let responses = [first_succeeds, second_succeeds]
            .into_iter()
            .enumerate()
            .map(|(index, succeeds)| {
                if succeeds {
                    Ok(crate::llm::MessagesResponse {
                        content: "ok".to_string(),
                        reasoning_content: None,
                        tool_calls: Vec::new(),
                        usage: None,
                    })
                } else {
                    Err(egopulse_core::error::LlmError::InvalidResponse(format!(
                        "follow-up {index} failed"
                    )))
                }
            })
            .collect();
        let provider = RecordingProvider::new(responses, vec![0, 0]);
        let provider_observer = provider.clone();
        let state = Arc::new(crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(provider),
        ));
        let mut context = egopulse_core::test_support::cli_context("terminal-follow-up-events");
        context.request_key = "terminal-follow-up-client".to_string();
        let chat_id = crate::agent_loop::resolve_chat_id(&state.turn_services(), &context)
            .await
            .expect("resolve chat");
        let scheduled = ScheduledTurn {
            turn_id: String::new(),
            context: context.clone(),
            input: "original input".to_string(),
            input_kind: TurnInputKind::Direct,
            origin_id: "original-origin".to_string(),
            config_snapshot: None,
            received_at: Some("2026-08-28T12:00:00Z".to_string()),
            response_delivery: ResponseDelivery::ClientOwned,
        };
        let observer = state
            .turn_observers
            .register_if_absent(context.request_key.clone())
            .expect("observer should be registered");
        let mut events = observer.events;
        let completion = observer.completion;
        let scheduled_json = egopulse_core::turn_contract::serialize_scheduled_turn(&scheduled)
            .expect("serialize route");
        let target_turn_id = call_blocking(Arc::clone(&state.db), {
            let scheduled_json = scheduled_json.clone();
            move |db| match db.accept_or_get_turn(egopulse_storage::storage::AcceptTurnParams {
                chat_id,
                request_key: "original-request",
                config_revision: 1,
                config_fingerprint: Some("fingerprint"),
                request_payload_hash: "original-payload",
                origin_id: Some("original-origin"),
                scheduled_request_json: Some(&scheduled_json),
            })? {
                egopulse_storage::storage::AcceptOutcome::Created(run) => Ok(run.turn_id),
                egopulse_storage::storage::AcceptOutcome::Existing(_) => {
                    Err(egopulse_core::error::StorageError::Conflict(
                        "expected target Turn to be new".to_string(),
                    ))
                }
            }
        })
        .await
        .expect("accept target turn");
        call_blocking(Arc::clone(&state.db), {
            let target_turn_id = target_turn_id.clone();
            move |db| {
                egopulse_storage::test_support::connection(db)?.execute(
                    "UPDATE turn_runs SET state = 'tools_pending' WHERE turn_id = ?1",
                    rusqlite::params![&target_turn_id],
                )?;
                db.stage_tool_followup(
                    chat_id,
                    "cli:staged-follow-up-1",
                    "staged-follow-up-hash-1",
                    "user-b",
                    "recovered follow-up 1",
                    "2026-08-28T12:34:56Z",
                )?;
                db.stage_tool_followup(
                    chat_id,
                    "cli:staged-follow-up-2",
                    "staged-follow-up-hash-2",
                    "user-c",
                    "recovered follow-up 2",
                    "2026-08-28T12:34:57Z",
                )?;
                egopulse_storage::test_support::connection(db)?.execute(
                    "UPDATE turn_runs SET state = 'failed' WHERE turn_id = ?1",
                    rusqlite::params![&target_turn_id],
                )?;
                Ok::<(), egopulse_core::error::StorageError>(())
            }
        })
        .await
        .expect("seed terminal staged rows");

        let mut terminal_turn =
            egopulse_core::turn_contract::deserialize_scheduled_turn(&scheduled_json)
                .expect("decode");
        terminal_turn.turn_id = target_turn_id;
        assert!(
            retain_observer_for_staged_follow_up(&state, &terminal_turn)
                .await
                .expect("inspect staged follow-ups")
        );

        promote_terminal_staged_messages(&state, ConversationScope::Normal, Arc::clone(&state.db))
            .await
            .expect("promote staged rows");
        tokio::time::timeout(Duration::from_secs(5), completion)
            .await
            .expect("promoted follow-up completion timeout")
            .expect("promoted follow-up observer completion");

        let mut delivered = Vec::new();
        while let Ok(event) = events.try_recv() {
            match event {
                crate::agent_loop::event::AgentEvent::UserInputInjected {
                    message_id,
                    text,
                    ..
                } => {
                    delivered.push(DeliveredEvent::Input(message_id, text));
                }
                crate::agent_loop::event::AgentEvent::FinalResponse {
                    text,
                    terminal,
                    turn_id,
                    assistant_message_id,
                    ..
                } => {
                    delivered.push(DeliveredEvent::Response(
                        text,
                        terminal,
                        turn_id,
                        assistant_message_id,
                    ));
                }
                crate::agent_loop::event::AgentEvent::Error {
                    message,
                    terminal,
                    turn_id,
                    ..
                } => {
                    delivered.push(DeliveredEvent::Error(message, terminal, turn_id));
                }
                _ => {}
            }
        }
        assert_eq!(
            provider_observer.seen_messages().len(),
            2,
            "first_succeeds={first_succeeds}, second_succeeds={second_succeeds}, events={delivered:?}"
        );
        let child_ids = ["cli:staged-follow-up-1", "cli:staged-follow-up-2"]
            .iter()
            .map(|request_key| {
                egopulse_storage::test_support::connection(&state.db)
                    .expect("conn")
                    .query_row(
                        "SELECT turn_id FROM turn_runs WHERE request_key = ?1",
                        rusqlite::params![request_key],
                        |row| row.get::<_, String>(0),
                    )
                    .expect("child turn id")
            })
            .collect::<Vec<_>>();
        // Each child persists its input under the staged row's id — the
        // canonical client-issued message id — so the initial event, the
        // input stamp, and the persisted row agree by construction in every
        // outcome combination: children persist input before the model step,
        // so failed children qualify too.
        for (child_id, (staged_key, expected_text)) in child_ids.iter().zip([
            ("cli:staged-follow-up-1", "recovered follow-up 1"),
            ("cli:staged-follow-up-2", "recovered follow-up 2"),
        ]) {
            let conn = egopulse_storage::test_support::connection(&state.db).expect("conn");
            let stamped: Option<String> = conn
                .query_row(
                    "SELECT input_message_id FROM turn_runs WHERE turn_id = ?1",
                    rusqlite::params![child_id],
                    |row| row.get(0),
                )
                .expect("input stamp");
            assert_eq!(stamped.as_deref(), Some(staged_key));
            let (persisted_id, persisted_text): (String, String) = conn
                .query_row(
                    "SELECT id, content FROM messages WHERE id = ?1",
                    rusqlite::params![staged_key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("persisted child input");
            assert_eq!(persisted_id, staged_key);
            assert_eq!(persisted_text, expected_text);
        }
        (delivered, child_ids)
    }

    #[derive(Clone)]
    struct TraceCapture {
        trace_ids: Arc<Mutex<Vec<String>>>,
    }

    impl TraceCapture {
        fn new() -> Self {
            Self {
                trace_ids: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn trace_ids(&self) -> Vec<String> {
            self.trace_ids.lock().expect("trace ids").clone()
        }
    }

    struct TraceIdVisitor {
        trace_id: Option<String>,
    }

    impl tracing::field::Visit for TraceIdVisitor {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "trace_id" {
                self.trace_id = Some(format!("{value:?}"));
            }
        }
    }

    impl<S> tracing_subscriber::Layer<S> for TraceCapture
    where
        S: tracing::Subscriber,
    {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _id: &tracing::Id,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if attrs.metadata().name() != "agent_turn" {
                return;
            }
            let mut visitor = TraceIdVisitor { trace_id: None };
            attrs.record(&mut visitor);
            if let Some(trace_id) = visitor.trace_id {
                self.trace_ids.lock().expect("trace ids").push(trace_id);
            }
        }
    }

    #[test]
    fn record_turn_observation_uses_surface_trace_id_for_failures() {
        // Arrange
        let status = RuntimeStatus::new();
        let mut context = egopulse_core::test_support::cli_context("trace-id");
        context.trace_id = "trace-123".to_string();
        let result = Err(EgoPulseError::Internal("turn failed".to_string()));

        // Act
        record_turn_observation(&status, &context, "2026-08-09T00:00:00Z", 0.5, &result);

        // Assert
        let error = status.recent_errors().pop().expect("recorded error");
        assert_eq!(error.trace_id, "trace-123");
        assert_eq!(error.error_kind, "turn_failure");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn execute_scheduled_turn_generates_trace_id() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(final_provider()),
        );
        let context = egopulse_core::test_support::cli_context("sched-trace");
        assert!(context.trace_id.is_empty());
        let capture = TraceCapture::new();
        let _guard =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
        let turn = egopulse_core::turn_contract::ScheduledTurn {
            turn_id: "turn-1".to_string(),
            context,
            input: "scheduled turn".to_string(),
            input_kind: TurnInputKind::Direct,
            origin_id: uuid::Uuid::new_v4().to_string(),
            config_snapshot: None,
            received_at: None,
            response_delivery: ResponseDelivery::Channel,
        };

        // Act
        execute_scheduled_turn(&state, turn).await;

        // Assert
        let trace_ids = capture.trace_ids();
        assert_eq!(trace_ids.len(), 1, "one agent_turn span should be created");
        assert!(!trace_ids[0].is_empty(), "trace_id must be generated");
    }

    #[test]
    fn tool_progress_enabled_reads_channel_config_flag() {
        use egopulse_core::config::{ChannelConfig, ChannelName, DiscordChannelConfig};
        use egopulse_core::conversation::SurfaceContext;
        use std::collections::HashMap;

        // Arrange: discord channel 123 has tool_progress on, 456 off
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config =
            egopulse_core::test_support::test_config(dir.path().to_str().expect("utf8"));
        let mut discord_channels = HashMap::new();
        discord_channels.insert(
            123u64,
            DiscordChannelConfig {
                tool_progress: true,
                ..Default::default()
            },
        );
        discord_channels.insert(
            456u64,
            DiscordChannelConfig {
                tool_progress: false,
                ..Default::default()
            },
        );
        config.channels.insert(
            ChannelName::new("discord"),
            ChannelConfig {
                discord_channels: Some(discord_channels),
                ..Default::default()
            },
        );

        let ctx = |thread: &str| {
            SurfaceContext::new(
                "discord".to_string(),
                "user".to_string(),
                thread.to_string(),
                "discord".to_string(),
                "lyre".to_string(),
            )
        };

        // Act + Assert
        assert!(
            tool_progress_enabled(&config, &ctx("123")),
            "channel 123 enabled"
        );
        assert!(
            !tool_progress_enabled(&config, &ctx("456")),
            "channel 456 disabled"
        );
        assert!(
            !tool_progress_enabled(&config, &ctx("999")),
            "unknown channel disabled"
        );
        let web_ctx = SurfaceContext::new(
            "web".to_string(),
            "user".to_string(),
            "session".to_string(),
            "web".to_string(),
            "lyre".to_string(),
        );
        assert!(
            !tool_progress_enabled(&config, &web_ctx),
            "web never enabled"
        );
    }

    #[tokio::test]
    async fn execute_turn_with_progress_terminates_on_success_and_failure() {
        // A coordinator without a sink must terminate for both result paths;
        // the failure path is important because it must also close the event
        // stream.
        let success_dir = tempfile::tempdir().expect("tempdir");
        let success_state = crate::test_support::build_state_with_provider(
            success_dir.path().to_str().expect("utf8"),
            Box::new(final_provider()),
        );
        let success_context = egopulse_core::test_support::cli_context("progress-success");
        let success_result = tokio::time::timeout(
            Duration::from_secs(10),
            execute_turn_with_progress_and_snapshot(
                &success_state,
                &success_context,
                "hello",
                TurnInputKind::Direct,
                success_state.config_manager.current_blocking(),
                None,
                None,
            ),
        )
        .await;
        assert!(success_result.is_ok(), "success path must not hang");
        assert_eq!(success_result.unwrap().expect("turn ok"), "ok");

        let failure_dir = tempfile::tempdir().expect("tempdir");
        let failure_provider = RecordingProvider::new(
            vec![Err(egopulse_core::error::LlmError::InvalidResponse(
                "stub failure".to_string(),
            ))],
            vec![0],
        );
        let failure_state = crate::test_support::build_state_with_provider(
            failure_dir.path().to_str().expect("utf8"),
            Box::new(failure_provider),
        );
        let failure_context = egopulse_core::test_support::cli_context("progress-failure");
        let failure_result = tokio::time::timeout(
            Duration::from_secs(10),
            execute_turn_with_progress_and_snapshot(
                &failure_state,
                &failure_context,
                "hello",
                TurnInputKind::Direct,
                failure_state.config_manager.current_blocking(),
                None,
                None,
            ),
        )
        .await;
        assert!(failure_result.is_ok(), "failure path must not hang");
        assert!(failure_result.unwrap().is_err(), "turn should fail");
    }

    #[tokio::test]
    async fn retryable_llm_failure_executes_one_turn_and_persists_one_input() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let retry_count = crate::llm::MAX_ATTEMPTS;
        let retry_provider = RecordingProvider::new(
            (0..retry_count)
                .map(|_| {
                    Err(egopulse_core::error::LlmError::ApiError {
                        status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                        body_preview: "test failure".to_string(),
                        retry_after_secs: None,
                    })
                })
                .collect(),
            vec![0; retry_count],
        );
        let retry_observer = retry_provider.clone();
        let state = crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(retry_provider),
        );
        let context = egopulse_core::test_support::cli_context("retryable-failure");

        // Act
        let result = execute_turn_with_progress_and_snapshot(
            &state,
            &context,
            "hello",
            TurnInputKind::Direct,
            state.config_manager.current_blocking(),
            None,
            None,
        )
        .await;

        // Assert: the same model iteration is retried up to
        // `MAX_ATTEMPTS` before surfacing the error, but still executes a
        // single Turn with a single persisted input.
        assert!(result.is_err(), "retryable failure must reach the caller");
        assert_eq!(
            retry_observer.seen_systems().len(),
            retry_count,
            "LLM must be retried up to MAX_ATTEMPTS within the same iteration"
        );
        let conn = egopulse_storage::test_support::connection(&state.db).expect("connection");
        let user_messages: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE sender_kind = 'user'",
                [],
                |row| row.get(0),
            )
            .expect("count user messages");
        assert_eq!(user_messages, 1, "input must be persisted once");
    }

    /// What a failed Turn left in the database.
    struct FailureFacts {
        turn_state: String,
        diagnostic: String,
        content: String,
        turn_id: String,
    }

    /// Reads the terminal state, the operator diagnostic, and the conversation
    /// entry a failed Turn recorded.
    fn read_failure(state: &TurnContext) -> FailureFacts {
        let conn = egopulse_storage::test_support::connection(&state.db).expect("connection");
        let (turn_state, diagnostic): (String, String) = conn
            .query_row("SELECT state, error_message FROM turn_runs", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .expect("turn run");
        let (content, turn_id): (String, String) = conn
            .query_row(
                "SELECT content, turn_id FROM messages WHERE message_kind = 'turn_failure'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("failure entry must be persisted");
        FailureFacts {
            turn_state,
            diagnostic,
            content,
            turn_id,
        }
    }

    /// Runs one web Turn whose LLM calls always fail, publishing a delta first
    /// when `publish_delta` is set.
    async fn run_failing_web_turn(
        request_key: &str,
        publish_delta: bool,
    ) -> (tempfile::TempDir, TurnContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let retry_count = crate::llm::MAX_ATTEMPTS;
        let provider = RecordingProvider::new(
            (0..retry_count)
                .map(|_| {
                    Err(egopulse_core::error::LlmError::ApiError {
                        status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                        body_preview: "test failure".to_string(),
                        retry_after_secs: None,
                    })
                })
                .collect(),
            vec![0; retry_count],
        );
        let provider = if publish_delta {
            provider.with_streaming_delta("partial output")
        } else {
            provider
        };
        let state = crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(provider),
        );
        let mut context = egopulse_core::test_support::cli_context(request_key);
        context.channel = "web".to_string();
        context.chat_type = "web".to_string();

        let result = execute_turn_with_progress_and_snapshot(
            &state,
            &context,
            "hello",
            TurnInputKind::Direct,
            state.config_manager.current_blocking(),
            None,
            None,
        )
        .await;
        assert!(result.is_err(), "failure must reach the caller");
        (dir, state)
    }

    /// Accepts a Turn for `context` and records `failure` as its outcome.
    async fn seed_failed_turn(
        state: &TurnContext,
        context: &SurfaceContext,
        failure: TurnFailure,
    ) -> ScheduledTurn {
        let chat_id = state
            .db
            .resolve_or_create_chat_id(
                &context.channel,
                &context.session_key(),
                &context.chat_type,
                &context.agent_id,
            )
            .expect("chat");
        let request_key = context.request_key.clone();
        let run = match state
            .db
            .accept_or_get_turn(egopulse_storage::storage::AcceptTurnParams {
                chat_id,
                request_key: &request_key,
                config_revision: 1,
                config_fingerprint: Some("fp"),
                request_payload_hash: "hash",
                origin_id: None,
                scheduled_request_json: None,
            })
            .expect("accept")
        {
            egopulse_storage::storage::AcceptOutcome::Created(run)
            | egopulse_storage::storage::AcceptOutcome::Existing(run) => run,
        };
        let turn_id = run.turn_id.clone();
        state
            .db
            .fail_turn(&turn_id, TurnRunState::Uncertain, failure)
            .expect("fail");
        ScheduledTurn {
            turn_id,
            context: context.clone(),
            input: "hello".to_string(),
            input_kind: TurnInputKind::Direct,
            origin_id: uuid::Uuid::new_v4().to_string(),
            config_snapshot: None,
            received_at: None,
            response_delivery: ResponseDelivery::Channel,
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn delivery_text_prefers_the_entry_and_falls_back_neutral() {
        // Arrange: a failed Turn whose conversation entry already exists.
        let dir = tempfile::tempdir().expect("tempdir");
        let state = crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(final_provider()),
        );
        let context = egopulse_core::test_support::cli_context("delivery-text");
        let turn = seed_failed_turn(
            &state,
            &context,
            TurnFailure::with_public("llm", "internal diagnostic", "public text"),
        )
        .await;

        // Act + Assert: push channels reuse the conversation wording.
        assert_eq!(
            failure_text_for_delivery(&state, &turn).await,
            "public text"
        );

        // Act: the entry cannot be read, so the terminal state is unknown.
        let missing = ScheduledTurn {
            turn_id: "turn-without-entry".to_string(),
            ..turn
        };
        let fallback = failure_text_for_delivery(&state, &missing).await;

        // Assert: an unknown outcome must not invite a retry.
        assert_eq!(
            fallback,
            egopulse_core::error::TURN_UNCERTAIN_PUBLIC_MESSAGE
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_web_turn_persists_a_visible_failure_entry() {
        // Arrange: every attempt fails, so the Turn never produces output.
        let (_dir, state) = run_failing_web_turn("web-failure-entry", false).await;

        // Assert: the Web UI reads failures from history only, so the failure
        // must exist as a conversation entry. A transient failure also tells
        // the user that a recovery is scheduled.
        let failure = read_failure(&state);
        assert_eq!(failure.turn_state, "failed");
        assert_eq!(
            failure.content,
            format!(
                "{}\nEgoPulse will try to continue automatically in about 5 minutes.",
                failure.diagnostic
            )
        );
        assert!(!failure.turn_id.is_empty(), "entry must name its Turn");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn uncertain_turn_does_not_invite_a_plain_retry() {
        // Arrange: output is published, then every attempt fails. The Turn can
        // no longer be retried safely because a response and possibly Tool side
        // effects already left EgoPulse.
        let (_dir, state) = run_failing_web_turn("uncertain-public-text", true).await;

        // Assert: the operator keeps the error summary, while the conversation
        // warns about the side effects instead of telling the user to retry.
        let failure = read_failure(&state);
        assert_eq!(failure.turn_state, "uncertain");
        assert_eq!(
            failure.diagnostic,
            "LLM API server error. Please try again later."
        );
        assert_eq!(
            failure.content,
            format!(
                "{}\nEgoPulse will try to continue automatically in about 5 minutes.",
                egopulse_core::error::TURN_UNCERTAIN_PUBLIC_MESSAGE
            )
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn scheduled_turn_logs_route_by_conversation_scope() {
        use crate::llm::MessagesResponse;
        use egopulse_core::turn_contract::ScheduledTurn;
        use egopulse_storage::storage::call_blocking;

        // Arrange: state with secret DB + recording provider
        let dir = tempfile::tempdir().expect("tempdir");
        let provider = RecordingProvider::new(
            vec![Ok(MessagesResponse {
                content: "secret scheduled reply".to_string(),
                reasoning_content: None,
                tool_calls: Vec::new(),
                usage: None,
            })],
            vec![0],
        );
        let mut state = crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(provider),
        );
        let secret_path = dir.path().join("runtime").join("secret.db");
        state.secret_db = Some(Arc::new(
            egopulse_storage::test_support::open_secret_database(&secret_path).expect("secret db"),
        ));

        let log_chat_id: i64 = 9999;
        let mut context = egopulse_core::test_support::cli_context("scheduled-secret-routing");
        context.scope = ConversationScope::Secret;
        context.channel_log_chat_id = Some(log_chat_id);

        let turn = ScheduledTurn {
            turn_id: "turn-1".to_string(),
            context,
            input: "scheduled secret input".to_string(),
            input_kind: TurnInputKind::Direct,
            origin_id: uuid::Uuid::new_v4().to_string(),
            config_snapshot: None,
            received_at: None,
            response_delivery: ResponseDelivery::Channel,
        };

        // Act: execute the scheduled turn
        execute_scheduled_turn(&state, turn).await;

        // Assert: secret DB has the bot response
        let secret_messages = call_blocking(
            Arc::clone(state.secret_db.as_ref().expect("secret db")),
            move |db| db.get_recent_messages(log_chat_id, 10),
        )
        .await
        .expect("read secret channel log");
        let secret_has_reply = secret_messages
            .iter()
            .any(|m| m.content.contains("secret scheduled reply"));
        assert!(
            secret_has_reply,
            "secret DB should contain the bot response"
        );

        // Assert: normal DB has no entries from this turn
        let normal_messages = call_blocking(Arc::clone(&state.db), move |db| {
            db.get_recent_messages(log_chat_id, 10)
        })
        .await
        .expect("read normal channel log");
        let normal_has_reply = normal_messages
            .iter()
            .any(|m| m.content.contains("secret scheduled reply"));
        assert!(
            !normal_has_reply,
            "normal DB should not contain the secret bot response"
        );
    }

    #[tokio::test]
    async fn recover_durable_state_fails_closed_on_storage_error() {
        use egopulse_core::conversation::ConversationScope;

        let dir = tempfile::tempdir().expect("tempdir");
        let state = Arc::new(crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(final_provider()),
        ));
        // Inject a permanent storage fault so every recovery read fails.
        egopulse_storage::test_support::fault_inject_next_get_conn(
            state.db_for(ConversationScope::Normal).as_ref(),
            u32::MAX,
        );
        let result = recover_durable_state(&state).await;
        assert!(
            result.is_err(),
            "startup recovery must abort (fail-closed) on storage failure"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn dispatcher_rejection_does_not_invite_a_retry_after_execution_started() {
        // Arrange: a Turn that already began its model iteration, so a response
        // or Tool side effect may exist.
        use egopulse_core::conversation::ConversationScope;

        let dir = tempfile::tempdir().expect("tempdir");
        let state = crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(final_provider()),
        );
        let chat_id = state
            .db
            .resolve_or_create_chat_id("cli", "cli:rejection-text", "cli", "default")
            .expect("chat");
        let run = match state
            .db
            .accept_or_get_turn(egopulse_storage::storage::AcceptTurnParams {
                chat_id,
                request_key: "rejection-text",
                config_revision: 1,
                config_fingerprint: Some("fp"),
                request_payload_hash: "hash",
                origin_id: None,
                scheduled_request_json: None,
            })
            .expect("accept")
        {
            egopulse_storage::storage::AcceptOutcome::Created(run)
            | egopulse_storage::storage::AcceptOutcome::Existing(run) => run,
        };
        let mut input = egopulse_storage::storage::StoredMessage::user(
            chat_id,
            "user".to_string(),
            "hello".to_string(),
        );
        input.turn_id = Some(run.turn_id.clone());
        state
            .db
            .commit_turn_input_with_conversation(&input, "[]", None, &run.turn_id, 1, Some("fp"))
            .expect("commit input");
        state
            .db
            .begin_turn_model_iteration(&run.turn_id, 1, "hash")
            .expect("begin model");

        let mut notifications = state.notification_events.subscribe();

        // Act
        persist_turn_rejection(
            &state,
            ConversationScope::Normal,
            &run.turn_id,
            "chain_depth_exceeded",
            "origin chain terminated",
        )
        .await
        .expect("reject");

        // Assert: the operator keeps the stop reason, while the conversation
        // asks the user to check the result instead of retrying.
        let (turn_state, error_message): (String, String) =
            egopulse_storage::test_support::connection(&state.db)
                .expect("connection")
                .query_row(
                    "SELECT state, error_message FROM turn_runs WHERE turn_id = ?1",
                    rusqlite::params![run.turn_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("turn run");
        assert_eq!(turn_state, "uncertain");
        assert_eq!(error_message, "origin chain terminated");
        let content: String = egopulse_storage::test_support::connection(&state.db)
            .expect("connection")
            .query_row(
                "SELECT content FROM messages WHERE message_kind = 'turn_failure'",
                [],
                |row| row.get(0),
            )
            .expect("failure entry must be persisted");
        assert_eq!(content, egopulse_core::error::TURN_UNCERTAIN_PUBLIC_MESSAGE);
        assert_eq!(
            notifications.try_recv().expect("notification"),
            egopulse_core::conversation::NotificationEvent {
                kind: egopulse_core::conversation::NotificationKind::TurnFailed,
                scope: ConversationScope::Normal,
                chat_id: run.chat_id,
                message_id: egopulse_storage::storage::turn_failure_message_id(&run.turn_id),
            }
        );
        assert!(
            notifications.try_recv().is_err(),
            "one rejection must emit exactly one notification"
        );
    }

    #[tokio::test]
    async fn persist_turn_rejection_cancel_and_terminal_branches_emit_no_notification() {
        use egopulse_core::conversation::ConversationScope;

        // Arrange: one queued turn that will be cancelled and one already
        // terminal turn, in the same state.
        let dir = tempfile::tempdir().expect("tempdir");
        let state = crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(final_provider()),
        );
        let chat_id = state
            .db
            .resolve_or_create_chat_id("cli", "cli:rejection-no-notify", "cli", "default")
            .expect("chat");
        let accept = |key: &str| match state
            .db
            .accept_or_get_turn(egopulse_storage::storage::AcceptTurnParams {
                chat_id,
                request_key: key,
                config_revision: 1,
                config_fingerprint: Some("fp"),
                request_payload_hash: "hash",
                origin_id: None,
                scheduled_request_json: None,
            })
            .expect("accept")
        {
            egopulse_storage::storage::AcceptOutcome::Created(run)
            | egopulse_storage::storage::AcceptOutcome::Existing(run) => run,
        };
        let cancelled = accept("cancel-no-notify");
        let terminal = accept("terminal-no-notify");
        state
            .db
            .fail_turn(
                &terminal.turn_id,
                egopulse_storage::storage::TurnRunState::Failed,
                egopulse_storage::storage::TurnFailure::shared("existing", "already failed"),
            )
            .expect("mark terminal");
        let mut notifications = state.notification_events.subscribe();

        // Act
        persist_turn_rejection(
            &state,
            ConversationScope::Normal,
            &cancelled.turn_id,
            "turn_count_exceeded",
            "cancel queued turn",
        )
        .await
        .expect("cancel rejection");
        persist_turn_rejection(
            &state,
            ConversationScope::Normal,
            &terminal.turn_id,
            "turn_count_exceeded",
            "terminal turn",
        )
        .await
        .expect("terminal rejection");

        // Assert
        assert!(
            matches!(
                notifications.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "cancelled and terminal turns must not emit notifications"
        );
        assert_eq!(
            state
                .db
                .get_turn_run(&cancelled.turn_id)
                .expect("get cancelled")
                .state,
            egopulse_storage::storage::TurnRunState::Cancelled
        );
    }

    #[tokio::test]
    async fn persist_turn_rejection_retries_until_db_recovers() {
        use egopulse_core::conversation::ConversationScope;

        let dir = tempfile::tempdir().expect("tempdir");
        let state = crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(final_provider()),
        );
        // Two transient failures, then recovery. The retry loop must keep
        // trying until the DB heals, then succeed.
        egopulse_storage::test_support::fault_inject_next_get_conn(
            state.db_for(ConversationScope::Normal).as_ref(),
            2,
        );
        let result = persist_turn_rejection(
            &state,
            ConversationScope::Normal,
            "turn-fix3",
            "turn_count_exceeded",
            "test cancellation",
        )
        .await;
        assert!(
            result.is_ok(),
            "cancellation must succeed after DB recovers (retry with backoff)"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn db_failure_during_dispatch_retries_and_preserves_turn_order() {
        use crate::llm::MessagesResponse;
        use egopulse_core::conversation::ConversationScope;
        use egopulse_core::turn_contract::ScheduleResult;
        use egopulse_core::turn_contract::ScheduledTurn;

        let dir = tempfile::tempdir().expect("tempdir");
        let provider = RecordingProvider::new(
            vec![
                Ok(MessagesResponse {
                    content: "reply-a".to_string(),
                    reasoning_content: None,
                    tool_calls: Vec::new(),
                    usage: None,
                }),
                Ok(MessagesResponse {
                    content: "reply-b".to_string(),
                    reasoning_content: None,
                    tool_calls: Vec::new(),
                    usage: None,
                }),
            ],
            vec![0, 0],
        );
        let state = Arc::new(crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(provider.clone()),
        ));

        // Two turns for the same session: A first, B queued behind it.
        let mut ctx = egopulse_core::test_support::cli_context("fix1-session");
        ctx.origin_id = uuid::Uuid::new_v4().to_string();
        let turn_a = ScheduledTurn {
            turn_id: "A".to_string(),
            context: ctx.clone(),
            input: "a".to_string(),
            input_kind: TurnInputKind::Direct,
            origin_id: ctx.origin_id.clone(),
            config_snapshot: None,
            received_at: None,
            response_delivery: ResponseDelivery::Channel,
        };
        let turn_b = ScheduledTurn {
            turn_id: "B".to_string(),
            context: ctx.clone(),
            input: "b".to_string(),
            input_kind: TurnInputKind::Direct,
            origin_id: ctx.origin_id.clone(),
            config_snapshot: None,
            received_at: None,
            response_delivery: ResponseDelivery::Channel,
        };
        assert!(
            matches!(
                state.turn_scheduler.submit(turn_a.clone()),
                ScheduleResult::Started(_)
            ),
            "A must start immediately"
        );
        assert!(
            matches!(
                state.turn_scheduler.submit(turn_b.clone()),
                ScheduleResult::Enqueued
            ),
            "B must be queued behind A"
        );

        // Three transient failures during the state lookup, then recovery.
        // The retry loop must keep retrying until the DB heals; B must NOT
        // start while A is blocked.
        egopulse_storage::test_support::fault_inject_next_get_conn(
            state.db_for(ConversationScope::Normal).as_ref(),
            3,
        );

        execute_scheduled_turn(&state, turn_a).await;

        // After DB recovery, A executed and then B was drained and executed —
        // in order. Both turns ran (2 send_message calls), and A's input was
        // seen first.
        let seen = provider.seen_messages();
        assert_eq!(seen.len(), 2, "both A and B must execute after DB recovery");
        assert_eq!(
            state.turn_scheduler.global_queued(),
            0,
            "turn B must have been drained after A completed"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn dispatch_re_scans_capacity_rejected_turn_after_capacity_frees() {
        use egopulse_core::conversation::ConversationScope;
        use egopulse_core::turn_contract::ScheduledTurn;
        use egopulse_core::turn_contract::SubmitOutcome;
        use egopulse_storage::storage::call_blocking;

        let dir = tempfile::tempdir().expect("tempdir");
        let state = Arc::new(crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(final_provider()),
        ));
        state.supervisor.start_accepting();

        let session_key = "cli:session-blk1:agent:default";
        let max_queued = egopulse_core::turn_contract::MAX_QUEUED_TURNS_PER_SESSION;
        // Fill the per-session queue: 1 started + max_queued queued.
        for i in 0..=max_queued {
            let mut ctx = egopulse_core::test_support::cli_context("session-blk1");
            ctx.origin_id = format!("fill-{i}");
            let turn = ScheduledTurn {
                turn_id: format!("fill-{i}"),
                context: ctx,
                input: format!("fill-{i}"),
                input_kind: TurnInputKind::Direct,
                origin_id: format!("fill-{i}"),
                config_snapshot: None,
                received_at: None,
                response_delivery: ResponseDelivery::Channel,
            };
            let _ = state.turn_scheduler.submit(turn);
        }
        assert_eq!(
            state.turn_scheduler.global_queued(),
            max_queued,
            "pre-fill queue"
        );

        // Durably accept turn A for the same (full) session: the scheduler
        // rejects it (SessionQueueFull) and it stays `accepted` in the DB.
        let mut ctx_a = egopulse_core::test_support::cli_context("session-blk1");
        ctx_a.origin_id = "origin-blk1".to_string();
        let turn_a = ScheduledTurn {
            turn_id: String::new(),
            context: ctx_a,
            input: "blk1-input".to_string(),
            input_kind: TurnInputKind::Direct,
            origin_id: "origin-blk1".to_string(),
            config_snapshot: None,
            received_at: None,
            response_delivery: ResponseDelivery::Channel,
        };
        let outcome = submit_scheduled_turn(&state, turn_a).await;
        assert!(
            matches!(outcome, SubmitOutcome::Queued),
            "turn A must be deferred (session queue full)"
        );

        // Tick 1: dispatch scans A but the scheduler still rejects it.
        dispatch_durable_turns(&state)
            .await
            .expect("dispatch tick 1");
        let count = call_blocking(state.db_for(ConversationScope::Normal), |db| {
            db.count_durable_pending()
        })
        .await
        .expect("count");
        assert_eq!(
            count, 1,
            "turn A must still be durable-pending after tick 1"
        );
        assert_eq!(
            state.turn_scheduler.global_queued(),
            max_queued,
            "scheduler queue must be unchanged (A was rejected again)"
        );

        // Free all capacity: drain the pre-filled turns.
        for _ in 0..=max_queued {
            let _ = state.turn_scheduler.on_turn_completed(session_key);
        }

        // Tick 2: dispatch scans from the head and re-dispatches A. The session
        // is now idle so A is Started and execution proceeds.
        dispatch_durable_turns(&state)
            .await
            .expect("dispatch tick 2");
        let count = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let count = call_blocking(state.db_for(ConversationScope::Normal), |db| {
                    db.count_durable_pending()
                })
                .await
                .expect("count");
                if count == 0 {
                    break count;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("turn A must finish within timeout");
        assert_eq!(
            count, 0,
            "turn A must have been dispatched and executed on tick 2"
        );
    }

    fn cli_turn(session: &str, id: &str) -> ScheduledTurn {
        let mut context = egopulse_core::test_support::cli_context(session);
        context.origin_id = format!("origin-{id}");
        ScheduledTurn {
            turn_id: id.to_string(),
            origin_id: context.origin_id.clone(),
            context,
            input: id.to_string(),
            input_kind: TurnInputKind::Direct,
            config_snapshot: None,
            received_at: None,
            response_delivery: ResponseDelivery::Channel,
        }
    }

    /// Consumes a pending dispatcher wake-up, if there is one.
    fn take_dispatcher_wake(state: &TurnContext) -> bool {
        use futures_util::FutureExt;

        state.dispatcher_wake.notified().now_or_never().is_some()
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn woken_dispatcher_starts_durable_turns_before_the_next_poll() {
        // Arrange: the first turn completing shows that the startup scan ran.
        let dir = tempfile::tempdir().expect("tempdir");
        let provider = final_provider_for(2);
        let state = Arc::new(crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(provider.clone()),
        ));
        state.supervisor.start_accepting();
        let accept = async |id: &str| {
            accept_scheduled_turn(&state, cli_turn(id, id))
                .await
                .unwrap_or_else(|reason| panic!("accept {id}: {reason}"));
        };
        let wait_for_requests = async |count: usize| {
            while provider.seen_messages().len() < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        accept("first").await;
        let shutdown = CancellationToken::new();
        let dispatcher = tokio::spawn(run_turn_dispatcher(Arc::clone(&state), shutdown.clone()));
        wait_for_requests(1).await;

        // Act
        accept("second").await;
        state.dispatcher_wake.notify_one();
        let started =
            tokio::time::timeout(DISPATCHER_POLL_INTERVAL / 2, wait_for_requests(2)).await;

        // Assert
        shutdown.cancel();
        dispatcher.await.expect("join").expect("dispatcher");
        assert!(started.is_ok(), "the wake-up must not wait for the poll");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn freed_capacity_wakes_the_dispatcher_only_for_deferred_turns() {
        // Arrange: one busy session per agent fills the global queue, and two
        // more sessions are busy without a queue.
        let dir = tempfile::tempdir().expect("tempdir");
        let state = crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(final_provider()),
        );
        let per_session = egopulse_core::turn_contract::MAX_QUEUED_TURNS_PER_SESSION;
        for session in 0..MAX_GLOBAL_QUEUED_TURNS / per_session {
            for i in 0..=per_session {
                let _ = state.turn_scheduler.submit(cli_turn(
                    &format!("full-{session}"),
                    &format!("{session}-{i}"),
                ));
            }
        }
        let quiet = cli_turn("quiet", "quiet");
        let blocked = cli_turn("blocked", "blocked");
        let _ = state.turn_scheduler.submit(quiet.clone());
        let _ = state.turn_scheduler.submit(blocked.clone());

        // Act
        drain_next_queued_turn(&state, &quiet.session_key()).await;
        let woken_without_deferral = take_dispatcher_wake(&state);
        let deferred = state.turn_scheduler.submit(cli_turn("blocked", "deferred"));
        drain_next_queued_turn(&state, &blocked.session_key()).await;
        let woken_after_deferral = take_dispatcher_wake(&state);

        // Assert
        assert!(matches!(deferred, ScheduleResult::DeferredCapacity));
        assert!(!woken_without_deferral);
        assert!(woken_after_deferral);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_turn_wakes_the_dispatcher_for_staged_follow_ups() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let provider = RecordingProvider::new(
            vec![Err(egopulse_core::error::LlmError::InvalidResponse(
                "test failure".to_string(),
            ))],
            vec![0],
        );
        let state = crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(provider),
        );

        // Act
        execute_scheduled_turn(&state, cli_turn("failing", "failing")).await;

        // Assert
        assert!(take_dispatcher_wake(&state));
    }

    #[tokio::test]
    async fn persist_origin_terminal_reason_retries_until_db_recovers() {
        use egopulse_core::conversation::ConversationScope;
        use egopulse_core::turn_contract::StopReason;

        let dir = tempfile::tempdir().expect("tempdir");
        let state = Arc::new(crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(final_provider()),
        ));
        egopulse_storage::test_support::fault_inject_next_get_conn(
            state.db_for(ConversationScope::Normal).as_ref(),
            2,
        );
        let result = persist_origin_terminal_reason(
            &state,
            ConversationScope::Normal,
            "origin-blk2",
            StopReason::LlmFailure,
        )
        .await;
        assert!(
            result.is_ok(),
            "terminal reason persist must succeed after DB recovers"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn permanent_db_failure_keeps_session_blocked() {
        use egopulse_core::conversation::ConversationScope;
        use egopulse_core::turn_contract::ScheduleResult;
        use egopulse_core::turn_contract::ScheduledTurn;

        let dir = tempfile::tempdir().expect("tempdir");
        let provider = crate::agent_loop::test_support::RecordingProvider::new(
            vec![Ok(crate::llm::MessagesResponse {
                content: "never".to_string(),
                reasoning_content: None,
                tool_calls: Vec::new(),
                usage: None,
            })],
            vec![0],
        );
        let state = crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(provider.clone()),
        );

        let mut ctx = egopulse_core::test_support::cli_context("major-session");
        ctx.origin_id = uuid::Uuid::new_v4().to_string();
        let turn_a = ScheduledTurn {
            turn_id: "A".to_string(),
            context: ctx.clone(),
            input: "a".to_string(),
            input_kind: TurnInputKind::Direct,
            origin_id: ctx.origin_id.clone(),
            config_snapshot: None,
            received_at: None,
            response_delivery: ResponseDelivery::Channel,
        };
        let turn_b = ScheduledTurn {
            turn_id: "B".to_string(),
            context: ctx.clone(),
            input: "b".to_string(),
            input_kind: TurnInputKind::Direct,
            origin_id: ctx.origin_id.clone(),
            config_snapshot: None,
            received_at: None,
            response_delivery: ResponseDelivery::Channel,
        };
        assert!(matches!(
            state.turn_scheduler.submit(turn_a.clone()),
            ScheduleResult::Started(_)
        ));
        assert!(matches!(
            state.turn_scheduler.submit(turn_b.clone()),
            ScheduleResult::Enqueued
        ));

        // Permanent DB failure: the retry loop must keep the session blocked.
        // B must NOT be drained.
        egopulse_storage::test_support::fault_inject_next_get_conn(
            state.db_for(ConversationScope::Normal).as_ref(),
            u32::MAX,
        );

        let timed_out = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            execute_scheduled_turn(&state, turn_a),
        )
        .await;
        assert!(
            timed_out.is_err(),
            "turn A must stay blocked under permanent DB failure"
        );
        assert!(
            provider.seen_messages().is_empty(),
            "no turn must execute under permanent DB failure"
        );
        assert_eq!(
            state.turn_scheduler.global_queued(),
            1,
            "turn B must remain queued (session blocked)"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn dispatch_invalid_durable_payloads_terminalizes_without_execution() {
        use crate::llm::MessagesResponse;
        use egopulse_storage::storage::{AcceptOutcome, AcceptTurnParams};

        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let provider = RecordingProvider::new(
            vec![Ok(MessagesResponse {
                content: "must not run".to_string(),
                reasoning_content: None,
                tool_calls: Vec::new(),
                usage: None,
            })],
            vec![0],
        );
        let state = Arc::new(crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(provider.clone()),
        ));
        let chat_id = call_blocking(Arc::clone(&state.db), |db| {
            db.resolve_or_create_chat_id("cli", "invalid-payloads", "cli", "default")
        })
        .await
        .expect("create chat");
        let rows = call_blocking(Arc::clone(&state.db), move |db| {
            let mut turn_ids = Vec::new();
            for (request_key, payload, origin_id) in [
                ("malformed", "{malformed", Some("invalid-origin-malformed")),
                (
                    "unsupported",
                    r#"{"version":999}"#,
                    Some("invalid-origin-version"),
                ),
            ] {
                let run = match db.accept_or_get_turn(AcceptTurnParams {
                    chat_id,
                    request_key,
                    config_revision: 1,
                    config_fingerprint: Some("fp"),
                    request_payload_hash: "hash",
                    origin_id,
                    scheduled_request_json: Some(payload),
                })? {
                    AcceptOutcome::Created(run) => run,
                    AcceptOutcome::Existing(_) => panic!("expected created"),
                };
                turn_ids.push(run.turn_id);
            }
            Ok(turn_ids)
        })
        .await
        .expect("accept invalid turns");

        // Act
        dispatch_durable_turns(&state)
            .await
            .expect("dispatch invalid turns");

        // Assert
        for turn_id in rows {
            let run = call_blocking(Arc::clone(&state.db), move |db| db.get_turn_run(&turn_id))
                .await
                .expect("get failed turn");
            assert_eq!(run.state, TurnRunState::Failed);
            assert_eq!(
                run.error_kind.as_deref(),
                Some(DURABLE_PAYLOAD_INVALID_ERROR_KIND)
            );
            assert_eq!(
                run.error_message.as_deref(),
                Some("scheduled durable turn payload is invalid")
            );
            assert!(
                !run.error_message
                    .as_deref()
                    .unwrap_or_default()
                    .contains("malformed")
            );
        }
        let pending = call_blocking(Arc::clone(&state.db), |db| db.count_durable_pending())
            .await
            .expect("count pending");
        assert_eq!(pending, 0);
        assert!(provider.seen_messages().is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_staged_follow_up_is_promoted_with_original_timestamp() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let provider = final_provider_for(2);
        let provider_observer = provider.clone();
        let state = Arc::new(crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(provider),
        ));
        let mut context = egopulse_core::test_support::cli_context("terminal-follow-up");
        context.request_key = "original-client-request".to_string();
        let chat_id = crate::agent_loop::resolve_chat_id(&state.turn_services(), &context)
            .await
            .expect("resolve chat");
        let scheduled = ScheduledTurn {
            turn_id: String::new(),
            context: context.clone(),
            input: "original input".to_string(),
            input_kind: TurnInputKind::Direct,
            origin_id: "original-origin".to_string(),
            config_snapshot: None,
            received_at: Some("2026-08-28T12:00:00Z".to_string()),
            response_delivery: ResponseDelivery::ClientOwned,
        };
        let observer = state
            .turn_observers
            .register_if_absent(context.request_key.clone())
            .expect("observer should be registered");
        let mut events = observer.events;
        let completion = observer.completion;
        let scheduled_json = egopulse_core::turn_contract::serialize_scheduled_turn(&scheduled)
            .expect("serialize route");
        let target_turn_id = call_blocking(Arc::clone(&state.db), {
            let scheduled_json = scheduled_json.clone();
            move |db| match db.accept_or_get_turn(egopulse_storage::storage::AcceptTurnParams {
                chat_id,
                request_key: "original-request",
                config_revision: 1,
                config_fingerprint: Some("fingerprint"),
                request_payload_hash: "original-payload",
                origin_id: Some("original-origin"),
                scheduled_request_json: Some(&scheduled_json),
            })? {
                egopulse_storage::storage::AcceptOutcome::Created(run) => Ok(run.turn_id),
                egopulse_storage::storage::AcceptOutcome::Existing(_) => {
                    Err(egopulse_core::error::StorageError::Conflict(
                        "expected target Turn to be new".to_string(),
                    ))
                }
            }
        })
        .await
        .expect("accept target turn");
        call_blocking(Arc::clone(&state.db), {
            let target_turn_id = target_turn_id.clone();
            move |db| {
                egopulse_storage::test_support::connection(db)?.execute(
                    "UPDATE turn_runs SET state = 'tools_pending' WHERE turn_id = ?1",
                    rusqlite::params![&target_turn_id],
                )?;
                db.stage_tool_followup(
                    chat_id,
                    "staged-after-crash-1",
                    "staged-after-crash-hash-1",
                    "user-b",
                    "recovered follow-up 1",
                    "2026-08-28T12:34:56Z",
                )?;
                db.stage_tool_followup(
                    chat_id,
                    "staged-after-crash-2",
                    "staged-after-crash-hash-2",
                    "user-c",
                    "recovered follow-up 2",
                    "2026-08-28T12:34:57Z",
                )?;
                egopulse_storage::test_support::connection(db)?.execute(
                    "UPDATE turn_runs SET state = 'failed' WHERE turn_id = ?1",
                    rusqlite::params![&target_turn_id],
                )?;
                Ok::<(), egopulse_core::error::StorageError>(())
            }
        })
        .await
        .expect("seed terminal staged row");

        let mut terminal_turn =
            egopulse_core::turn_contract::deserialize_scheduled_turn(&scheduled_json)
                .expect("decode");
        terminal_turn.turn_id = target_turn_id.clone();
        assert!(
            retain_observer_for_staged_follow_up(&state, &terminal_turn)
                .await
                .expect("inspect staged follow-ups"),
            "a live client observer must stay open while a staged follow-up is promoted"
        );

        // Act
        promote_terminal_staged_messages(&state, ConversationScope::Normal, Arc::clone(&state.db))
            .await
            .expect("promote staged row");
        tokio::time::timeout(Duration::from_secs(5), completion)
            .await
            .expect("promoted follow-up completion timeout")
            .expect("promoted follow-up observer completion");

        // Assert
        let mut injected = Vec::new();
        let mut turn_boundaries = Vec::new();
        while let Ok(event) = events.try_recv() {
            match event {
                crate::agent_loop::event::AgentEvent::UserInputInjected {
                    sender_id, text, ..
                } => {
                    injected.push((sender_id, text));
                    turn_boundaries.push("input");
                }
                crate::agent_loop::event::AgentEvent::FinalResponse { .. } => {
                    turn_boundaries.push("response");
                }
                _ => {}
            }
        }
        assert_eq!(
            injected,
            vec![
                ("user-b".to_string(), "recovered follow-up 1".to_string()),
                ("user-c".to_string(), "recovered follow-up 2".to_string()),
            ]
        );
        assert_eq!(turn_boundaries, ["input", "response", "input", "response"]);
        assert_eq!(provider_observer.seen_messages().len(), 2);
        let promoted = call_blocking(Arc::clone(&state.db), move |db| {
            let conn = egopulse_storage::test_support::connection(db)?;
            let mut statement = conn.prepare(
                "SELECT t.turn_id, t.request_key, m.content, m.sender_id, m.timestamp
                 FROM turn_runs t
                 JOIN messages m ON m.turn_id = t.turn_id
                 WHERE t.request_key LIKE 'staged-after-crash-%'
                   AND m.content LIKE 'recovered follow-up %'
                 ORDER BY t.request_key",
            )?;
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })?
                .collect::<Result<Vec<(String, String, String, String, String)>, _>>()?;
            Ok::<Vec<(String, String, String, String, String)>, egopulse_core::error::StorageError>(
                rows,
            )
        })
        .await
        .expect("promoted Turns and messages");
        assert_eq!(promoted.len(), 2);
        assert!(promoted.iter().all(|row| row.0 != target_turn_id));
        assert_eq!(
            promoted
                .iter()
                .map(|row| (
                    row.1.as_str(),
                    row.2.as_str(),
                    row.3.as_str(),
                    row.4.as_str()
                ))
                .collect::<Vec<_>>(),
            vec![
                (
                    "staged-after-crash-1",
                    "recovered follow-up 1",
                    "user-b",
                    "2026-08-28T12:34:56Z",
                ),
                (
                    "staged-after-crash-2",
                    "recovered follow-up 2",
                    "user-c",
                    "2026-08-28T12:34:57Z",
                ),
            ]
        );
        assert!(
            !state
                .turn_observers
                .has_live_observer("staged-after-crash-1")
        );
        assert!(
            !state
                .turn_observers
                .has_live_observer("staged-after-crash-2")
        );
        let remaining = call_blocking(Arc::clone(&state.db), |db| {
            db.list_terminal_staged_user_messages(10)
        })
        .await
        .expect("staged rows");
        assert!(remaining.is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn promoted_follow_up_outcomes_are_delivered_per_turn() {
        for (first_succeeds, second_succeeds) in
            [(true, true), (false, true), (true, false), (false, false)]
        {
            // Arrange / Act
            let (events, child_ids) =
                run_terminal_staged_follow_up_case(first_succeeds, second_succeeds).await;

            // Assert: the initial events name the staged rows' own ids —
            // the canonical client message ids — and each Turn reports its
            // own stable final id. Error events carry no identity: partial
            // output keeps the id it streamed under.
            assert_eq!(events.len(), 4, "events={events:?}");
            assert_eq!(
                events[0],
                DeliveredEvent::Input(
                    "cli:staged-follow-up-1".to_string(),
                    "recovered follow-up 1".to_string(),
                )
            );
            assert_eq!(
                events[2],
                DeliveredEvent::Input(
                    "cli:staged-follow-up-2".to_string(),
                    "recovered follow-up 2".to_string(),
                )
            );
            match (first_succeeds, &events[1]) {
                (true, DeliveredEvent::Response(text, terminal, turn_id, message_id)) => {
                    assert_eq!(text, "ok");
                    assert!(!terminal, "the first child must not end the interaction");
                    assert_eq!(turn_id, &child_ids[0]);
                    assert_eq!(message_id, &format!("turn:{}:assistant:1", child_ids[0]));
                }
                (false, DeliveredEvent::Error(message, terminal, turn_id)) => {
                    // The client sees the user-facing summary, never the raw
                    // provider text; the Turn id is what identifies the child.
                    assert_eq!(
                        message,
                        "LLM returned an invalid response.\nEgoPulse will try to continue automatically in about 5 minutes."
                    );
                    assert!(
                        !terminal,
                        "the first child error must not end the interaction"
                    );
                    assert_eq!(turn_id, &child_ids[0]);
                }
                (succeeds, event) => {
                    panic!("unexpected first child outcome: succeeds={succeeds}, event={event:?}")
                }
            }
            match (second_succeeds, &events[3]) {
                (true, DeliveredEvent::Response(text, terminal, turn_id, message_id)) => {
                    assert_eq!(text, "ok");
                    assert!(terminal, "the last child must end the interaction");
                    assert_eq!(turn_id, &child_ids[1]);
                    assert_eq!(message_id, &format!("turn:{}:assistant:1", child_ids[1]));
                }
                (false, DeliveredEvent::Error(message, terminal, turn_id)) => {
                    assert_eq!(
                        message,
                        "LLM returned an invalid response.\nEgoPulse will try to continue automatically in about 5 minutes."
                    );
                    assert!(terminal, "the last child error must end the interaction");
                    assert_eq!(turn_id, &child_ids[1]);
                }
                (succeeds, event) => {
                    panic!("unexpected second child outcome: succeeds={succeeds}, event={event:?}")
                }
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn staged_follow_up_read_failure_keeps_client_observer_for_retry() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = Arc::new(crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(final_provider()),
        ));
        let mut context = egopulse_core::test_support::cli_context("staged-read-failure");
        context.request_key = "staged-read-failure-client".to_string();
        let _observer = state
            .turn_observers
            .register_if_absent(context.request_key.clone())
            .expect("observer should be registered");
        let turn = ScheduledTurn {
            turn_id: "staged-read-failure-turn".to_string(),
            context,
            input: "input".to_string(),
            input_kind: TurnInputKind::Direct,
            origin_id: "origin".to_string(),
            received_at: None,
            config_snapshot: None,
            response_delivery: ResponseDelivery::ClientOwned,
        };
        egopulse_storage::test_support::fault_inject_next_get_conn(&state.db, 1);

        // Act
        let result = retain_observer_for_staged_follow_up(&state, &turn).await;

        // Assert
        assert!(result.is_err(), "the staged-message state is unknown");
        assert!(
            state
                .turn_observers
                .has_live_observer("staged-read-failure-client")
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn dispatch_retries_invalid_payload_after_storage_read_failure() {
        use egopulse_storage::storage::{AcceptOutcome, AcceptTurnParams};

        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = Arc::new(crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(final_provider()),
        ));
        let turn_id = call_blocking(Arc::clone(&state.db), |db| {
            let chat_id =
                db.resolve_or_create_chat_id("cli", "invalid-payload-retry", "cli", "default")?;
            match db.accept_or_get_turn(AcceptTurnParams {
                chat_id,
                request_key: "invalid-retry",
                config_revision: 1,
                config_fingerprint: Some("fp"),
                request_payload_hash: "hash",
                origin_id: None,
                scheduled_request_json: Some("not-json"),
            })? {
                AcceptOutcome::Created(run) => Ok(run.turn_id),
                AcceptOutcome::Existing(_) => panic!("expected created"),
            }
        })
        .await
        .expect("accept invalid turn");
        // The dispatcher performs a terminal-staged promotion scan before
        // reading the durable turn backlog. Make that first read fail; the
        // pending turn must remain untouched and be retried on the next tick.
        egopulse_storage::test_support::fault_inject_next_get_conn(&state.db, 1);

        // Act: the first tick cannot read the database; the next tick retries
        // the still-pending row and can terminalize it.
        let first = dispatch_durable_turns(&state).await;
        assert!(first.is_err(), "storage read failure must reach dispatcher");
        let pending_after_failure = call_blocking(Arc::clone(&state.db), {
            let turn_id = turn_id.clone();
            move |db| db.get_turn_run(&turn_id).map(|run| run.state)
        })
        .await
        .expect("get pending turn");
        assert_eq!(pending_after_failure, TurnRunState::Accepted);
        dispatch_durable_turns(&state)
            .await
            .expect("retry invalid turn");

        // Assert
        let failed = call_blocking(Arc::clone(&state.db), move |db| db.get_turn_run(&turn_id))
            .await
            .expect("get failed turn");
        assert_eq!(failed.state, TurnRunState::Failed);
        assert_eq!(
            failed.error_kind.as_deref(),
            Some(DURABLE_PAYLOAD_INVALID_ERROR_KIND)
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn resume_input_committed_turn_restarts_model_loop() {
        use crate::agent_loop::resume_input_committed_turn;
        use crate::llm::MessagesResponse;
        use egopulse_core::turn_contract::ScheduledTurn;
        use egopulse_core::turn_contract::serialize_scheduled_turn;
        use egopulse_storage::storage::{AcceptOutcome, StoredMessage, TurnRunState};

        let dir = tempfile::tempdir().expect("tempdir");
        let provider = RecordingProvider::new(
            vec![Ok(MessagesResponse {
                content: "resumed reply".to_string(),
                reasoning_content: None,
                tool_calls: Vec::new(),
                usage: None,
            })],
            vec![0],
        );
        let state = crate::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            Box::new(provider),
        );
        let runtime = state.turn_services();

        let mut context = egopulse_core::test_support::cli_context("resume-input-committed");
        context.scope = ConversationScope::Normal;
        let chat_id = crate::agent_loop::resolve_chat_id(&runtime, &context)
            .await
            .expect("resolve chat");

        let input = "resume input".to_string();
        let scheduled = ScheduledTurn {
            turn_id: String::new(),
            context: context.clone(),
            input: input.clone(),
            input_kind: TurnInputKind::Direct,
            origin_id: uuid::Uuid::new_v4().to_string(),
            config_snapshot: None,
            received_at: None,
            response_delivery: ResponseDelivery::Channel,
        };
        let scheduled_json = serialize_scheduled_turn(&scheduled).expect("serialize");

        let accepted = call_blocking(state.db_for(ConversationScope::Normal), {
            let scheduled_json = scheduled_json.clone();
            move |db| {
                db.accept_or_get_turn(egopulse_storage::storage::AcceptTurnParams {
                    chat_id,
                    request_key: "resume-k",
                    config_revision: 1,
                    config_fingerprint: None,
                    request_payload_hash: "h",
                    origin_id: None,
                    scheduled_request_json: Some(&scheduled_json),
                })
            }
        })
        .await
        .expect("accept");
        let turn_id = match accepted {
            AcceptOutcome::Created(run) => run.turn_id,
            _ => panic!("expected created"),
        };

        // Drive the turn to input_committed with the request key as the
        // input message id, the way the Turn pipeline persists it.
        let mut msg = StoredMessage::user(chat_id, "sender".to_string(), input.clone());
        msg.id = "resume-k".to_string();
        msg.turn_id = Some(turn_id.clone());
        call_blocking(state.db_for(ConversationScope::Normal), {
            let msg = msg.clone();
            let turn_id = turn_id.clone();
            move |db| {
                db.commit_turn_input_with_conversation(
                    &msg,
                    &egopulse_storage::test_support::session_envelope("[]"),
                    None,
                    &turn_id,
                    0,
                    None,
                )
            }
        })
        .await
        .expect("commit input");

        assert_eq!(
            call_blocking(state.db_for(ConversationScope::Normal), {
                let turn_id = turn_id.clone();
                move |db| db.get_turn_run(&turn_id).map(|r| r.state)
            })
            .await
            .expect("get state"),
            TurnRunState::InputCommitted
        );

        // Act: resume the input_committed turn.
        let result = resume_input_committed_turn(
            &runtime,
            ConversationScope::Normal,
            &turn_id,
            state.config_manager.current_blocking(),
        )
        .await;
        assert!(result.is_ok(), "resume should succeed: {result:?}");

        // Assert: the model loop ran to completion and the turn is terminal.
        assert_eq!(
            call_blocking(state.db_for(ConversationScope::Normal), {
                let turn_id = turn_id.clone();
                move |db| db.get_turn_run(&turn_id).map(|r| r.state)
            })
            .await
            .expect("get final state"),
            TurnRunState::Completed
        );
    }

    mod failed_turn_recovery {

        use std::time::Duration;

        use super::super::*;
        use crate::agent_loop::test_support::RecordingProvider;
        use crate::llm::MessagesResponse;
        use egopulse_core::error::LlmError;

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
            egopulse_storage::test_support::connection(db)
                .expect("conn")
                .execute(
                    "UPDATE recoveries SET due_at = '2000-01-01T00:00:00+00:00'",
                    [],
                )
                .expect("make due");
        }

        fn recovery_row(db: &Database) -> (String, Option<String>, Option<String>) {
            egopulse_storage::test_support::connection(db)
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
                    == egopulse_storage::storage::TurnRunState::Completed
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
            let state = Arc::new(crate::test_support::build_state_with_provider(
                dir.path().to_str().expect("utf8"),
                Box::new(provider.clone()),
            ));
            let context = egopulse_core::test_support::cli_context("recovery-continues");
            crate::agent_loop::process_turn(&state.turn_services(), &context, "summarize it")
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
            let state = Arc::new(crate::test_support::build_state_with_provider(
                dir.path().to_str().expect("utf8"),
                Box::new(provider),
            ));
            let context = egopulse_core::test_support::cli_context("recovery-superseded");
            let runtime = state.turn_services();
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
            let recovery_turns: i64 = egopulse_storage::test_support::connection(&state.db)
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
            let state = Arc::new(crate::test_support::build_state_with_provider(
                dir.path().to_str().expect("utf8"),
                Box::new(failing_then(&[])),
            ));
            let context = egopulse_core::test_support::cli_context("recovery-not-due");
            crate::agent_loop::process_turn(&state.turn_services(), &context, "first")
                .await
                .expect_err("the first turn fails");

            // Act
            recover_failed_turns(&state).await;

            // Assert
            assert_eq!(recovery_row(&state.db), ("pending".to_string(), None, None));
        }
    }
}
