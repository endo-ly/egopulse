//! Recovery ledger (`recoveries`).
//!
//! A recovery is planned in the same transaction that records a run's failure,
//! so a failed run can never be left without the recovery its policy asks for.

use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};

use crate::error::StorageError;
use crate::recovery::{FailureClass, RecoveryPlan};

use super::{Database, Recovery, RecoverySource, RecoveryState};

/// Column list matching the positions [`row_to_recovery`] reads.
const RECOVERY_COLUMNS: &str =
    "recovery_id, source_kind, failed_run_id, attempt, failure_class, state, due_at";

fn row_to_recovery(row: &rusqlite::Row<'_>) -> rusqlite::Result<Recovery> {
    use std::str::FromStr;

    Ok(Recovery {
        recovery_id: row.get(0)?,
        source: parse_row_enum!(row, 1, RecoverySource)?,
        failed_run_id: row.get(2)?,
        attempt: row.get(3)?,
        failure_class: parse_row_enum!(row, 4, FailureClass)?,
        state: parse_row_enum!(row, 5, RecoveryState)?,
        due_at: row.get(6)?,
    })
}

/// Plans a recovery for a failed run inside the failure transaction.
///
/// The failed run continues the chain of the recovery that started it, so the
/// attempt limit applies to the whole chain rather than to each run. Returns
/// the plan when a recovery row was recorded, or `None` when the policy does
/// not recover this failure.
pub(super) fn plan_recovery_locked(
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

    let Some(plan) = crate::recovery::plan(class, failed_attempt, now) else {
        return Ok(None);
    };

    let now_text = now.to_rfc3339();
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
            now_text,
        ],
    )?;
    Ok((inserted == 1).then_some(plan))
}

/// Returns the recovery planned for `failed_run_id`, if any.
pub(super) fn recovery_for_failed_run(
    conn: &rusqlite::Connection,
    source: RecoverySource,
    failed_run_id: &str,
) -> Result<Option<Recovery>, StorageError> {
    conn.query_row(
        &format!(
            "SELECT {RECOVERY_COLUMNS} FROM recoveries
             WHERE source_kind = ?1 AND failed_run_id = ?2"
        ),
        params![source.to_string(), failed_run_id],
        row_to_recovery,
    )
    .optional()
    .map_err(Into::into)
}

impl Database {
    /// Returns pending recoveries of `source` whose `due_at` has passed,
    /// oldest first.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on database connection or query failures.
    pub(crate) fn list_due_recoveries(
        &self,
        source: RecoverySource,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Recovery>, StorageError> {
        let conn = self.get_conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {RECOVERY_COLUMNS} FROM recoveries
             WHERE state = ?1 AND source_kind = ?2 AND due_at <= ?3
             ORDER BY due_at ASC
             LIMIT ?4"
        ))?;
        let rows = stmt
            .query_map(
                params![
                    RecoveryState::Pending.to_string(),
                    source.to_string(),
                    now.to_rfc3339(),
                    limit as i64
                ],
                row_to_recovery,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Records the run started for a pending recovery.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Conflict`] when the recovery is no longer
    /// pending, or other [`StorageError`] variants on database failures.
    pub(crate) fn mark_recovery_dispatched(
        &self,
        recovery_id: &str,
        recovery_run_id: &str,
    ) -> Result<(), StorageError> {
        let conn = self.get_conn()?;
        mark_recovery_dispatched_locked(&conn, recovery_id, recovery_run_id)
    }

    /// Closes a pending recovery that will not run.
    ///
    /// `state` must be [`RecoveryState::Superseded`] or
    /// [`RecoveryState::Abandoned`]; `reason` says why.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Conflict`] when the recovery is no longer
    /// pending or `state` is not a closing state, or other [`StorageError`]
    /// variants on database failures.
    pub(crate) fn close_recovery(
        &self,
        recovery_id: &str,
        state: RecoveryState,
        reason: &str,
    ) -> Result<(), StorageError> {
        if !matches!(state, RecoveryState::Superseded | RecoveryState::Abandoned) {
            return Err(StorageError::Conflict(format!(
                "recovery cannot be closed as {state}"
            )));
        }
        let conn = self.get_conn()?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Database;

    fn test_db() -> (Database, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::new(&dir.path().join("test.db")).expect("db");
        (db, dir)
    }

    fn plan_in_tx(
        db: &Database,
        failed_run_id: &str,
        class: FailureClass,
        now: DateTime<Utc>,
    ) -> Option<RecoveryPlan> {
        let mut conn = db.get_conn().expect("conn");
        let tx = conn.transaction().expect("tx");
        let plan = plan_recovery_locked(&tx, RecoverySource::Turn, failed_run_id, class, now)
            .expect("plan");
        tx.commit().expect("commit");
        plan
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
    fn first_failure_starts_a_chain_at_attempt_two() {
        // Arrange
        let (db, _dir) = test_db();
        let now = Utc::now();

        // Act
        let plan = plan_in_tx(&db, "turn-1", FailureClass::Transient, now).expect("planned");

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
        let now = Utc::now();
        plan_in_tx(&db, "turn-1", FailureClass::Transient, now).expect("first");
        mark_dispatched(&db, "turn-1", "turn-2");

        // Act
        let second = plan_in_tx(&db, "turn-2", FailureClass::Transient, now).expect("second");
        mark_dispatched(&db, "turn-2", "turn-3");
        let third = plan_in_tx(&db, "turn-3", FailureClass::Transient, now);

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
        let plan = plan_in_tx(&db, "turn-1", FailureClass::Permanent, Utc::now());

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
        let now = Utc::now();
        plan_in_tx(&db, "turn-1", FailureClass::Transient, now).expect("first");

        // Act
        let again = plan_in_tx(&db, "turn-1", FailureClass::Transient, now);

        // Assert
        assert_eq!(again, None);
    }
}
