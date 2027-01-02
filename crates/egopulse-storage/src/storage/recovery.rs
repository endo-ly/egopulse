//! Recovery ledger (`recoveries`) and the recovery policy it enforces.
//!
//! A failed Turn or Pulse run is not resumed. Its recovery is a new run in the
//! same conversation, planned in the transaction that records the failure, so a
//! failed run can never be left without the recovery the policy asks for.
//! Like the Turn state machine, the policy lives with the ledger because it is
//! applied inside that transaction.

use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};

use egopulse_core::conversation::SystemEventKind;
use egopulse_core::error::{FailureClass, StorageError};

use super::{Database, MessageKind, RecoverySource, RecoveryState, StoredMessage, rfc3339_column};

/// Delay before each recovery attempt, indexed by the attempt that failed.
///
/// A provider outage or rate limit usually outlasts the retries inside a run,
/// so the first delay leaves it minutes to clear and the second a longer one.
const BACKOFF: [Duration; 2] = [Duration::from_secs(5 * 60), Duration::from_secs(15 * 60)];

/// Total runs of a chain that fails for a transient reason. Waiting can clear
/// the cause, so it is worth more than one recovery.
const TRANSIENT_MAX_ATTEMPTS: u32 = 3;

/// Total runs of a chain that fails on a malformed response or an interruption.
/// A second failure suggests the run itself triggers it, which waiting does not
/// cure.
const NON_TRANSIENT_MAX_ATTEMPTS: u32 = 2;

const _: () = {
    assert!(
        BACKOFF.len() == TRANSIENT_MAX_ATTEMPTS as usize - 1,
        "every recovery attempt needs its own backoff"
    );
    assert!(NON_TRANSIENT_MAX_ATTEMPTS <= TRANSIENT_MAX_ATTEMPTS);
};

/// Column list matching the positions [`row_to_recovery`] reads.
const RECOVERY_COLUMNS: &str = "recovery_id, failed_run_id, attempt, failure_class, due_at";

/// One row of the recovery ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovery {
    pub recovery_id: String,
    /// Run whose failure this recovery continues.
    pub failed_run_id: String,
    /// Attempt number of the recovery run (the original run is attempt 1).
    pub attempt: u32,
    pub failure_class: FailureClass,
    /// Earliest time the recovery run may start.
    pub due_at: DateTime<Utc>,
}

impl Recovery {
    /// Returns `true` once the recovery run may start.
    pub fn is_due(&self, now: DateTime<Utc>) -> bool {
        self.due_at <= now
    }
}

/// A recovery decided for a failed run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryPlan {
    /// Attempt number of the recovery run (the original run is attempt 1).
    pub attempt: u32,
    /// Earliest time the recovery run may start.
    pub due_at: DateTime<Utc>,
}

/// The conversation entry of a failed run.
///
/// The user reads `text`; the agent reads the same text as a system event of
/// kind `event` in its session snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureEntry {
    pub chat_id: i64,
    pub message_id: String,
    pub turn_id: Option<String>,
    pub text: String,
    pub event: SystemEventKind,
}

/// What [`record_failure_locked`] wrote.
pub(super) struct RecordedFailure {
    pub(super) plan: Option<RecoveryPlan>,
    /// Entry text as stored, including the recovery notice.
    pub(super) entry_text: Option<String>,
}

/// Total number of runs allowed for one failure chain, including the original
/// run. `None` means the failure is not recovered.
fn max_attempts(class: FailureClass) -> Option<u32> {
    match class {
        FailureClass::Transient => Some(TRANSIENT_MAX_ATTEMPTS),
        FailureClass::Malformed | FailureClass::Interrupted => Some(NON_TRANSIENT_MAX_ATTEMPTS),
        FailureClass::Permanent => None,
    }
}

/// Decides whether a failed run is recovered and when. `failed_attempt` is the
/// attempt number of the run that failed.
fn plan(class: FailureClass, failed_attempt: u32, now: DateTime<Utc>) -> Option<RecoveryPlan> {
    if failed_attempt >= max_attempts(class)? {
        return None;
    }
    let backoff = BACKOFF[failed_attempt.saturating_sub(1) as usize];
    Some(RecoveryPlan {
        attempt: failed_attempt + 1,
        due_at: now + backoff,
    })
}

/// User-facing sentence announcing a planned recovery.
fn scheduled_notice(plan: &RecoveryPlan, now: DateTime<Utc>) -> String {
    let seconds = (plan.due_at - now).num_seconds().max(0);
    let minutes = ((seconds + 59) / 60).max(1);
    format!("EgoPulse will try to continue automatically in about {minutes} minutes.")
}

fn row_to_recovery(row: &rusqlite::Row<'_>) -> rusqlite::Result<Recovery> {
    use std::str::FromStr;

    Ok(Recovery {
        recovery_id: row.get(0)?,
        failed_run_id: row.get(1)?,
        attempt: row.get(2)?,
        failure_class: parse_row_enum!(row, 3, FailureClass)?,
        due_at: rfc3339_column(row, 4)?,
    })
}

/// Records the failure of a run inside the failure transaction.
///
/// When `recovery` is the class of a run that may be recovered, plans its
/// recovery first: the run continues the chain of the recovery that started
/// it, so the attempt limit applies to the whole chain. `entry` is then written
/// into the run's conversation with the recovery announced, and appended to the
/// LLM session snapshot as a system event.
pub(super) fn record_failure_locked(
    tx: &rusqlite::Transaction<'_>,
    source: RecoverySource,
    failed_run_id: &str,
    recovery: Option<FailureClass>,
    entry: Option<&FailureEntry>,
) -> Result<RecordedFailure, StorageError> {
    let now = Utc::now();
    let plan = match recovery {
        Some(class) => plan_recovery_locked(tx, source, failed_run_id, class, now)?,
        None => None,
    };
    let entry_text = match entry {
        Some(entry) => {
            let text = match &plan {
                Some(plan) => format!("{}\n{}", entry.text, scheduled_notice(plan, now)),
                None => entry.text.clone(),
            };
            let mut message = StoredMessage::system(entry.chat_id, text.clone());
            message.id = entry.message_id.clone();
            message.message_kind = MessageKind::TurnFailure;
            message.turn_id = entry.turn_id.clone();
            super::chat::commit_message_with_session_note_locked(
                tx,
                &message,
                &entry.event.render(&text),
            )?;
            Some(text)
        }
        None => None,
    };
    Ok(RecordedFailure { plan, entry_text })
}

fn plan_recovery_locked(
    tx: &rusqlite::Transaction<'_>,
    source: RecoverySource,
    failed_run_id: &str,
    class: FailureClass,
    now: DateTime<Utc>,
) -> Result<Option<RecoveryPlan>, StorageError> {
    let started_by: Option<(String, u32)> = tx
        .query_row(
            "SELECT chain_id, attempt FROM recoveries
             WHERE source_kind = ?1 AND recovery_run_id = ?2",
            params![source.to_string(), failed_run_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (chain_id, failed_attempt) = started_by.unwrap_or_else(|| (failed_run_id.to_string(), 1));
    let Some(plan) = plan(class, failed_attempt, now) else {
        return Ok(None);
    };

    let inserted = tx.execute(
        "INSERT INTO recoveries
             (recovery_id, source_kind, failed_run_id, chain_id, attempt, failure_class,
              state, due_at, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
         ON CONFLICT(source_kind, failed_run_id) DO NOTHING",
        params![
            uuid::Uuid::new_v4().to_string(),
            source.to_string(),
            failed_run_id,
            chain_id,
            plan.attempt,
            class.to_string(),
            RecoveryState::Pending.to_string(),
            plan.due_at.to_rfc3339(),
            now.to_rfc3339(),
        ],
    )?;
    Ok((inserted == 1).then_some(plan))
}

/// Returns the pending recovery of `failed_run_id`, if any.
pub(super) fn pending_recovery_locked(
    conn: &rusqlite::Connection,
    source: RecoverySource,
    failed_run_id: &str,
) -> Result<Option<Recovery>, StorageError> {
    conn.query_row(
        &format!(
            "SELECT {RECOVERY_COLUMNS} FROM recoveries
             WHERE source_kind = ?1 AND failed_run_id = ?2 AND state = ?3"
        ),
        params![
            source.to_string(),
            failed_run_id,
            RecoveryState::Pending.to_string()
        ],
        row_to_recovery,
    )
    .optional()
    .map_err(Into::into)
}

/// Moves a pending recovery to `dispatched` with the run it started.
pub(super) fn mark_recovery_dispatched_locked(
    conn: &rusqlite::Connection,
    recovery_id: &str,
    recovery_run_id: &str,
) -> Result<(), StorageError> {
    let changed = conn.execute(
        "UPDATE recoveries
         SET state = ?2, recovery_run_id = ?3, updated_at = ?4
         WHERE recovery_id = ?1 AND state = ?5",
        params![
            recovery_id,
            RecoveryState::Dispatched.to_string(),
            recovery_run_id,
            Utc::now().to_rfc3339(),
            RecoveryState::Pending.to_string()
        ],
    )?;
    if changed == 0 {
        return Err(StorageError::Conflict(format!(
            "recovery:{recovery_id} is not pending"
        )));
    }
    Ok(())
}

/// Closes a pending recovery that will not run, as `superseded` or
/// `abandoned`.
pub(super) fn close_recovery_locked(
    conn: &rusqlite::Connection,
    recovery_id: &str,
    state: RecoveryState,
    reason: &str,
) -> Result<(), StorageError> {
    if !matches!(state, RecoveryState::Superseded | RecoveryState::Abandoned) {
        return Err(StorageError::Conflict(format!(
            "recovery cannot be closed as {state}"
        )));
    }
    let changed = conn.execute(
        "UPDATE recoveries
         SET state = ?2, closed_reason = ?3, updated_at = ?4
         WHERE recovery_id = ?1 AND state = ?5",
        params![
            recovery_id,
            state.to_string(),
            reason,
            Utc::now().to_rfc3339(),
            RecoveryState::Pending.to_string()
        ],
    )?;
    if changed == 0 {
        return Err(StorageError::Conflict(format!(
            "recovery:{recovery_id} is not pending"
        )));
    }
    Ok(())
}

impl Database {
    /// Returns pending recoveries of `source` that are due at `now`, oldest
    /// first.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on database connection or query failures.
    pub fn list_due_recoveries(
        &self,
        source: RecoverySource,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Recovery>, StorageError> {
        let conn = self.get_conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {RECOVERY_COLUMNS} FROM recoveries
             WHERE state = ?1 AND source_kind = ?2
             ORDER BY due_at ASC
             LIMIT ?3"
        ))?;
        let pending = stmt
            .query_map(
                params![
                    RecoveryState::Pending.to_string(),
                    source.to_string(),
                    limit as i64
                ],
                row_to_recovery,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(pending
            .into_iter()
            .filter(|recovery| recovery.is_due(now))
            .collect())
    }

    /// Records the run started for a pending recovery.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Conflict`] when the recovery is no longer
    /// pending, or other [`StorageError`] variants on database failures.
    pub fn mark_recovery_dispatched(
        &self,
        recovery_id: &str,
        recovery_run_id: &str,
    ) -> Result<(), StorageError> {
        let conn = self.get_conn()?;
        mark_recovery_dispatched_locked(&conn, recovery_id, recovery_run_id)
    }

    /// Closes a pending recovery that will not run. `state` must be
    /// [`RecoveryState::Superseded`] or [`RecoveryState::Abandoned`]; `reason`
    /// says why.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Conflict`] when the recovery is no longer
    /// pending or `state` is not a closing state, or other [`StorageError`]
    /// variants on database failures.
    pub fn close_recovery(
        &self,
        recovery_id: &str,
        state: RecoveryState,
        reason: &str,
    ) -> Result<(), StorageError> {
        let conn = self.get_conn()?;
        close_recovery_locked(&conn, recovery_id, state, reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(seconds, 0).expect("timestamp")
    }

    fn test_db() -> (Database, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = crate::test_support::open_database(&dir.path().join("test.db")).expect("db");
        (db, dir)
    }

    fn record(db: &Database, failed_run_id: &str, class: FailureClass) -> Option<RecoveryPlan> {
        let mut conn = db.get_conn().expect("conn");
        let tx = conn.transaction().expect("tx");
        let recorded =
            record_failure_locked(&tx, RecoverySource::Turn, failed_run_id, Some(class), None)
                .expect("record");
        tx.commit().expect("commit");
        recorded.plan
    }

    fn mark_dispatched(db: &Database, failed_run_id: &str, recovery_run_id: &str) {
        db.get_conn()
            .expect("conn")
            .execute(
                "UPDATE recoveries SET state = 'dispatched', recovery_run_id = ?2
                 WHERE failed_run_id = ?1",
                params![failed_run_id, recovery_run_id],
            )
            .expect("dispatch");
    }

    fn row(db: &Database, failed_run_id: &str) -> (String, u32, String, String) {
        db.get_conn()
            .expect("conn")
            .query_row(
                "SELECT chain_id, attempt, failure_class, state FROM recoveries
                 WHERE failed_run_id = ?1",
                params![failed_run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("recovery row")
    }

    #[test]
    fn transient_failures_are_retried_twice_with_growing_backoff() {
        // Arrange
        let now = at(1_000);

        // Act
        let first = plan(FailureClass::Transient, 1, now);
        let second = plan(FailureClass::Transient, 2, now);
        let third = plan(FailureClass::Transient, 3, now);

        // Assert
        assert_eq!(
            first,
            Some(RecoveryPlan {
                attempt: 2,
                due_at: at(1_000 + 5 * 60),
            })
        );
        assert_eq!(
            second,
            Some(RecoveryPlan {
                attempt: 3,
                due_at: at(1_000 + 15 * 60),
            })
        );
        assert_eq!(third, None);
    }

    #[test]
    fn malformed_and_interrupted_failures_are_retried_once() {
        for class in [FailureClass::Malformed, FailureClass::Interrupted] {
            assert_eq!(plan(class, 1, at(0)).map(|plan| plan.attempt), Some(2));
            assert_eq!(
                plan(class, 2, at(0)),
                None,
                "{class} must stop after one retry"
            );
        }
    }

    #[test]
    fn permanent_failures_are_never_planned() {
        assert_eq!(plan(FailureClass::Permanent, 1, at(0)), None);
    }

    #[test]
    fn scheduled_notice_rounds_up_to_whole_minutes() {
        // Arrange
        let plan = RecoveryPlan {
            attempt: 2,
            due_at: at(4 * 60 + 1),
        };

        // Act
        let notice = scheduled_notice(&plan, at(0));

        // Assert
        assert_eq!(
            notice,
            "EgoPulse will try to continue automatically in about 5 minutes."
        );
    }

    #[test]
    fn first_failure_starts_a_chain_at_attempt_two() {
        // Arrange
        let (db, _dir) = test_db();

        // Act
        let plan = record(&db, "turn-1", FailureClass::Transient).expect("planned");

        // Assert
        assert_eq!(plan.attempt, 2);
        assert_eq!(
            row(&db, "turn-1"),
            (
                "turn-1".to_string(),
                2,
                "transient".to_string(),
                "pending".to_string()
            )
        );
    }

    #[test]
    fn failure_of_a_recovery_run_continues_its_chain_until_the_limit() {
        // Arrange
        let (db, _dir) = test_db();
        record(&db, "turn-1", FailureClass::Transient).expect("first");
        mark_dispatched(&db, "turn-1", "turn-2");

        // Act
        let second = record(&db, "turn-2", FailureClass::Transient).expect("second");
        mark_dispatched(&db, "turn-2", "turn-3");
        let third = record(&db, "turn-3", FailureClass::Transient);

        // Assert
        assert_eq!(second.attempt, 3);
        assert_eq!(row(&db, "turn-2").0, "turn-1");
        assert_eq!(third, None, "the chain used all three attempts");
    }

    #[test]
    fn permanent_failures_leave_no_recovery_row() {
        // Arrange
        let (db, _dir) = test_db();

        // Act
        let plan = record(&db, "turn-1", FailureClass::Permanent);

        // Assert
        assert_eq!(plan, None);
        let count: i64 = db
            .get_conn()
            .expect("conn")
            .query_row("SELECT COUNT(*) FROM recoveries", [], |row| row.get(0))
            .expect("count");
        assert_eq!(count, 0);
    }

    #[test]
    fn the_same_failure_is_planned_once() {
        // Arrange
        let (db, _dir) = test_db();
        record(&db, "turn-1", FailureClass::Transient).expect("first");

        // Act
        let again = record(&db, "turn-1", FailureClass::Transient);

        // Assert
        assert_eq!(again, None);
    }

    #[test]
    fn list_due_recoveries_returns_only_due_pending_rows() {
        // Arrange
        let (db, _dir) = test_db();
        let planned = record(&db, "turn-1", FailureClass::Transient).expect("planned");

        // Act
        let before = db
            .list_due_recoveries(RecoverySource::Turn, Utc::now(), 10)
            .expect("before");
        let after = db
            .list_due_recoveries(RecoverySource::Turn, planned.due_at, 10)
            .expect("after");
        let other_source = db
            .list_due_recoveries(RecoverySource::Pulse, planned.due_at, 10)
            .expect("pulse");

        // Assert
        assert!(before.is_empty());
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].failed_run_id, "turn-1");
        assert!(other_source.is_empty());
    }

    #[test]
    fn a_closed_recovery_cannot_be_dispatched() {
        // Arrange
        let (db, _dir) = test_db();
        record(&db, "turn-1", FailureClass::Transient).expect("planned");
        let recovery_id: String = db
            .get_conn()
            .expect("conn")
            .query_row("SELECT recovery_id FROM recoveries", [], |row| row.get(0))
            .expect("id");
        db.close_recovery(
            &recovery_id,
            RecoveryState::Superseded,
            "conversation_moved_on",
        )
        .expect("close");

        // Act
        let dispatched = db.mark_recovery_dispatched(&recovery_id, "turn-2");
        let closed_again = db.close_recovery(
            &recovery_id,
            RecoveryState::Abandoned,
            "failed_turn_missing",
        );

        // Assert
        assert!(matches!(dispatched, Err(StorageError::Conflict(_))));
        assert!(matches!(closed_again, Err(StorageError::Conflict(_))));
    }
}
