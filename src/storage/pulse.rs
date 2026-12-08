use rusqlite::params;

use crate::error::StorageError;

use super::{ChatInfo, Database, PulseOutputKind, PulseRunStatus, status_filter_sql};

/// Column list matching the positions [`row_to_pulse_run`] reads.
const PULSE_RUN_COLUMNS: &str = "id, agent_id, intention_id, due_key, chat_id, message_id,
     status, started_at, finished_at, output_kind, output_text, error_message,
     attention_snapshot, attempt, next_retry_at, retry_of";

/// Parses a `pulse_runs` row into [`super::PulseRun`].
fn row_to_pulse_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<super::PulseRun> {
    use super::PulseRun;
    use std::str::FromStr;

    let status = parse_row_enum!(row, 6, PulseRunStatus)?;
    let output_kind: Option<PulseOutputKind> = row
        .get::<_, Option<String>>(9)?
        .map(|s| PulseOutputKind::from_str(&s))
        .transpose()
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                9,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
            )
        })?;

    Ok(PulseRun {
        id: row.get(0)?,
        agent_id: row.get(1)?,
        intention_id: row.get(2)?,
        due_key: row.get(3)?,
        chat_id: row.get(4)?,
        message_id: row.get(5)?,
        status,
        started_at: row.get(7)?,
        finished_at: row.get(8)?,
        output_kind,
        output_text: row.get(10)?,
        error_message: row.get(11)?,
        attention_snapshot: row.get(12)?,
        attempt: row.get(13)?,
        next_retry_at: row.get(14)?,
        retry_of: row.get(15)?,
    })
}

// ---------------------------------------------------------------------------
// Pulse runs
// ---------------------------------------------------------------------------

impl Database {
    /// Inserts a new `pulse_run` row with status "running", recording the
    /// attention text the run is activated with.
    ///
    /// Returns `Err(StorageError::Conflict)` when the `(agent_id,
    /// intention_id, due_key)` unique index is already satisfied.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Conflict`] when the `(agent_id, intention_id, due_key)` unique index is already satisfied. Returns other [`StorageError`] variants on database connection or execution failures.
    pub(crate) fn try_create_pulse_run(
        &self,
        id: &str,
        agent_id: &str,
        intention_id: &str,
        due_key: &str,
        attention: &str,
    ) -> Result<(), StorageError> {
        let conn = self.get_conn()?;
        let status = PulseRunStatus::Running.to_string();
        let started_at = chrono::Utc::now().to_rfc3339();

        match conn.execute(
            "INSERT INTO pulse_runs
                 (id, agent_id, intention_id, due_key, chat_id, message_id,
                  status, started_at, finished_at, output_kind, output_text, error_message,
                  attention_snapshot)
             VALUES (?1, ?2, ?3, ?4, NULL, NULL, ?5, ?6, NULL, NULL, NULL, NULL, ?7)",
            params![
                id,
                agent_id,
                intention_id,
                due_key,
                status,
                started_at,
                attention
            ],
        ) {
            Ok(_) => Ok(()),
            Err(rusqlite::Error::SqliteFailure(err, Some(msg)))
                if err.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Err(StorageError::Conflict(format!(
                    "pulse_run due_key conflict: agent={agent_id} intention={intention_id} due={due_key}: {msg}"
                )))
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Creates a recovery attempt for a failed pulse run.
    ///
    /// The parent's retry marker is cleared in the same transaction, so a
    /// failed run is picked for at most one recovery attempt.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Conflict`] when the retry due key already exists
    /// or the parent is no longer failed. Returns other [`StorageError`]
    /// variants on database connection or execution failures.
    pub(crate) fn try_create_pulse_retry_run(
        &self,
        id: &str,
        parent: &super::PulseRun,
        due_key: &str,
        attention: &str,
    ) -> Result<(), StorageError> {
        let mut conn = self.get_conn()?;
        let tx = conn.transaction()?;
        let status = PulseRunStatus::Running.to_string();
        let started_at = chrono::Utc::now().to_rfc3339();
        let attempt = parent.attempt.saturating_add(1);
        let retry_of = parent.retry_of.clone().unwrap_or_else(|| parent.id.clone());
        let failed = PulseRunStatus::Failed.to_string();

        tx.execute(
            "INSERT INTO pulse_runs
                 (id, agent_id, intention_id, due_key, chat_id, message_id,
                  status, started_at, finished_at, output_kind, output_text, error_message,
                  attention_snapshot, attempt, next_retry_at, retry_of)
             VALUES (?1, ?2, ?3, ?4, NULL, NULL, ?5, ?6, NULL, NULL, NULL, NULL, ?7, ?8, NULL, ?9)",
            params![
                id,
                parent.agent_id,
                parent.intention_id,
                due_key,
                status,
                started_at,
                attention,
                attempt,
                retry_of
            ],
        )
        .map_err(|error| match error {
            rusqlite::Error::SqliteFailure(err, Some(msg))
                if err.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                StorageError::Conflict(format!(
                    "pulse_retry due_key conflict: agent={} intention={} due={due_key}: {msg}",
                    parent.agent_id, parent.intention_id
                ))
            }
            other => other.into(),
        })?;

        let cleared = tx.execute(
            "UPDATE pulse_runs SET next_retry_at = NULL
             WHERE id = ?1 AND status = ?2",
            params![parent.id, failed],
        )?;
        if cleared == 0 {
            return Err(StorageError::Conflict(format!(
                "pulse_run:{} is not a failed retry parent",
                parent.id
            )));
        }
        tx.commit()?;
        Ok(())
    }

    /// Schedules a failed run for recovery at `next_retry_at`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Conflict`] when the run is not in the `Failed`
    /// state. Returns other [`StorageError`] variants on database connection or
    /// execution failures.
    pub(crate) fn schedule_pulse_retry(
        &self,
        id: &str,
        next_retry_at: &str,
    ) -> Result<(), StorageError> {
        let conn = self.get_conn()?;
        let changed = conn.execute(
            "UPDATE pulse_runs SET next_retry_at = ?1
             WHERE id = ?2 AND status = ?3",
            params![next_retry_at, id, PulseRunStatus::Failed.to_string()],
        )?;
        if changed == 0 {
            return Err(StorageError::Conflict(format!(
                "pulse_run:{id} is not failed"
            )));
        }
        Ok(())
    }

    /// Clears a pending retry marker without starting a recovery.
    ///
    /// Used when the home surface or intention no longer exists.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on database connection or execution failures.
    pub(crate) fn clear_pulse_retry(&self, id: &str) -> Result<(), StorageError> {
        let conn = self.get_conn()?;
        conn.execute(
            "UPDATE pulse_runs SET next_retry_at = NULL
             WHERE id = ?1 AND status = ?2",
            params![id, PulseRunStatus::Failed.to_string()],
        )?;
        Ok(())
    }

    /// Returns the most recent failed run for an intention that is due for
    /// recovery at `now`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on database connection or query execution
    /// failures.
    pub(crate) fn get_pending_pulse_recovery(
        &self,
        agent_id: &str,
        intention_id: &str,
        now: &str,
    ) -> Result<Option<super::PulseRun>, StorageError> {
        use rusqlite::OptionalExtension;

        let conn = self.get_conn()?;
        let sql = format!(
            "SELECT {PULSE_RUN_COLUMNS} FROM pulse_runs
             WHERE agent_id = ?1 AND intention_id = ?2 AND status = ?3
               AND next_retry_at IS NOT NULL AND next_retry_at <= ?4
             ORDER BY next_retry_at ASC, started_at DESC
             LIMIT 1"
        );
        conn.query_row(
            &sql,
            params![
                agent_id,
                intention_id,
                PulseRunStatus::Failed.to_string(),
                now
            ],
            row_to_pulse_run,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Returns `true` while a failed run for the intention is waiting for
    /// recovery. The normal due scan must not start a second activation.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on database connection or query execution
    /// failures.
    pub(crate) fn has_pending_pulse_recovery(
        &self,
        agent_id: &str,
        intention_id: &str,
    ) -> Result<bool, StorageError> {
        let conn = self.get_conn()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pulse_runs
             WHERE agent_id = ?1 AND intention_id = ?2
               AND next_retry_at IS NOT NULL",
            params![agent_id, intention_id],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Marks a pulse run as successful and records the output details.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Conflict`] if the pulse run is not in the `Running` state.
    /// Returns other [`StorageError`] variants on database connection or execution failures.
    pub(crate) fn update_pulse_run_success(
        &self,
        id: &str,
        chat_id: Option<i64>,
        message_id: Option<&str>,
        output_kind: PulseOutputKind,
        output_text: &str,
    ) -> Result<(), StorageError> {
        let conn = self.get_conn()?;
        let finished_at = chrono::Utc::now().to_rfc3339();
        let status = PulseRunStatus::Success.to_string();
        let running = PulseRunStatus::Running.to_string();

        let changed = conn.execute(
            "UPDATE pulse_runs
             SET status = ?1, finished_at = ?2, chat_id = ?3, message_id = ?4,
                 output_kind = ?5, output_text = ?6
             WHERE id = ?7 AND status = ?8",
            params![
                status,
                finished_at,
                chat_id,
                message_id,
                output_kind.to_string(),
                output_text,
                id,
                running,
            ],
        )?;
        if changed == 0 {
            return Err(StorageError::Conflict(format!(
                "pulse_run:{id} is not running"
            )));
        }
        Ok(())
    }

    /// Marks a pulse run as failed with an error message.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Conflict`] if the pulse run is not in the `Running` state.
    /// Returns other [`StorageError`] variants on database connection or execution failures.
    pub(crate) fn update_pulse_run_failed(
        &self,
        id: &str,
        error_message: &str,
    ) -> Result<(), StorageError> {
        let conn = self.get_conn()?;
        let finished_at = chrono::Utc::now().to_rfc3339();
        let status = PulseRunStatus::Failed.to_string();
        let running = PulseRunStatus::Running.to_string();

        let changed = conn.execute(
            "UPDATE pulse_runs SET status = ?1, finished_at = ?2, error_message = ?3
             WHERE id = ?4 AND status = ?5",
            params![status, finished_at, error_message, id, running],
        )?;
        if changed == 0 {
            return Err(StorageError::Conflict(format!(
                "pulse_run:{id} is not running"
            )));
        }
        Ok(())
    }

    /// Marks a pulse run as failed and records the persisted failure message.
    ///
    /// A failed activation is part of the agent's conversation, so the run
    /// points at the session row that carries the failure reason.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Conflict`] if the pulse run is not in the `Running` state.
    /// Returns other [`StorageError`] variants on database connection or execution failures.
    pub(crate) fn update_pulse_run_failed_with_record(
        &self,
        id: &str,
        chat_id: Option<i64>,
        message_id: Option<&str>,
        output_text: Option<&str>,
        error_message: &str,
    ) -> Result<(), StorageError> {
        let conn = self.get_conn()?;
        let finished_at = chrono::Utc::now().to_rfc3339();
        let status = PulseRunStatus::Failed.to_string();
        let running = PulseRunStatus::Running.to_string();

        let changed = conn.execute(
            "UPDATE pulse_runs
             SET status = ?1, finished_at = ?2, chat_id = ?3, message_id = ?4,
                 output_text = ?5, error_message = ?6
             WHERE id = ?7 AND status = ?8",
            params![
                status,
                finished_at,
                chat_id,
                message_id,
                output_text,
                error_message,
                id,
                running
            ],
        )?;
        if changed == 0 {
            return Err(StorageError::Conflict(format!(
                "pulse_run:{id} is not running"
            )));
        }
        Ok(())
    }

    /// Marks a pulse run as skipped with a reason.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Conflict`] if the pulse run is not in the `Running` state.
    /// Returns other [`StorageError`] variants on database connection or execution failures.
    pub(crate) fn update_pulse_run_skipped(
        &self,
        id: &str,
        reason: &str,
    ) -> Result<(), StorageError> {
        let conn = self.get_conn()?;
        let finished_at = chrono::Utc::now().to_rfc3339();
        let status = PulseRunStatus::Skipped.to_string();
        let running = PulseRunStatus::Running.to_string();

        let changed = conn.execute(
            "UPDATE pulse_runs SET status = ?1, finished_at = ?2, error_message = ?3
             WHERE id = ?4 AND status = ?5",
            params![status, finished_at, reason, id, running],
        )?;
        if changed == 0 {
            return Err(StorageError::Conflict(format!(
                "pulse_run:{id} is not running"
            )));
        }
        Ok(())
    }

    /// Returns the `started_at` timestamp of the most recent `success` pulse
    /// run for `(agent_id, intention_id)`, or `None` when no successful run
    /// exists.
    ///
    /// Used by the Pulse scheduler to evaluate `interval` schedules relative
    /// to the last successful activation (see `docs/pulse.md` §4).
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on database connection or query execution
    /// failures.
    pub(crate) fn get_last_success_started_at(
        &self,
        agent_id: &str,
        intention_id: &str,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, StorageError> {
        use rusqlite::OptionalExtension;

        let conn = self.get_conn()?;
        let raw: Option<String> = conn
            .query_row(
                "SELECT started_at FROM pulse_runs
                 WHERE agent_id = ?1 AND intention_id = ?2 AND status = ?3
                 ORDER BY started_at DESC
                 LIMIT 1",
                params![agent_id, intention_id, PulseRunStatus::Success.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|s| {
            chrono::DateTime::parse_from_rfc3339(&s)
                .map(|dt| dt.with_timezone(&chrono::Utc))
                .map_err(|e| {
                    StorageError::InvalidAsset(format!(
                        "corrupt pulse_run started_at value {s:?}: {e}"
                    ))
                })
        })
        .transpose()
    }

    /// Returns `true` when any record exists for `(agent_id, intention_id,
    /// due_key)`, regardless of status.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on database connection or query execution failures.
    pub(crate) fn has_pulse_due_run(
        &self,
        agent_id: &str,
        intention_id: &str,
        due_key: &str,
    ) -> Result<bool, StorageError> {
        let conn = self.get_conn()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pulse_runs
             WHERE agent_id = ?1 AND intention_id = ?2 AND due_key = ?3",
            params![agent_id, intention_id, due_key],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Marks every `running` pulse run as `failed` with
    /// `error_message = "orphaned: process restarted"`. Called once at
    /// runtime startup to clean up rows left behind by a previous crash.
    ///
    /// Returns the number of rows reaped.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on database connection or execution failures.
    pub(crate) fn reap_orphaned_pulse_runs(&self) -> Result<usize, StorageError> {
        let conn = self.get_conn()?;
        let finished_at = chrono::Utc::now().to_rfc3339();
        let status = PulseRunStatus::Failed.to_string();
        let running = PulseRunStatus::Running.to_string();
        let error_message = "orphaned: process restarted";

        let changed = conn.execute(
            "UPDATE pulse_runs
             SET status = ?1, finished_at = ?2, error_message = ?3
             WHERE status = ?4",
            params![status, finished_at, error_message, running],
        )?;
        Ok(changed)
    }

    /// Returns a single pulse run by its primary key.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on database connection or query failures.
    pub(crate) fn get_pulse_run(&self, id: &str) -> Result<Option<super::PulseRun>, StorageError> {
        use rusqlite::OptionalExtension;

        let conn = self.get_conn()?;
        conn.query_row(
            &format!("SELECT {PULSE_RUN_COLUMNS} FROM pulse_runs WHERE id = ?1"),
            params![id],
            row_to_pulse_run,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Lists an agent's pulse runs, newest first. `intention_id` narrows the
    /// list to one intention, a non-empty `statuses` to those statuses, and
    /// `before` to runs below it in that order, so a caller can page back
    /// through the whole history.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on database connection or query failures.
    pub(crate) fn list_pulse_runs(
        &self,
        agent_id: &str,
        intention_id: Option<&str>,
        statuses: &[PulseRunStatus],
        before: Option<&super::RunCursor>,
        limit: usize,
    ) -> Result<Vec<super::PulseRun>, StorageError> {
        let conn = self.get_conn()?;
        let mut sql = format!("SELECT {PULSE_RUN_COLUMNS} FROM pulse_runs WHERE agent_id = ?");
        let mut values: Vec<rusqlite::types::Value> = vec![agent_id.to_string().into()];
        if let Some(intention_id) = intention_id {
            sql.push_str(" AND intention_id = ?");
            values.push(intention_id.to_string().into());
        }
        if !statuses.is_empty() {
            sql.push_str(&status_filter_sql(statuses.len()));
            values.extend(statuses.iter().map(|status| status.to_string().into()));
        }
        if let Some(before) = before {
            // The same keys as the ordering, so a page boundary never falls
            // inside a group of runs that share a `started_at`.
            sql.push_str(" AND (started_at, id) < (?, ?)");
            values.push(before.started_at.clone().into());
            values.push(before.id.clone().into());
        }
        sql.push_str(" ORDER BY started_at DESC, id DESC LIMIT ?");
        values.push(i64::try_from(limit).unwrap_or(i64::MAX).into());

        let mut stmt = conn.prepare(&sql)?;
        stmt.query_map(rusqlite::params_from_iter(values), row_to_pulse_run)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Returns agent chats matching the given channels, ordered by `last_message_time` descending.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on database connection or query execution failures.
    pub(crate) fn get_agent_chats_by_recent(
        &self,
        agent_id: &str,
        channels: &[&str],
    ) -> Result<Vec<ChatInfo>, StorageError> {
        let conn = self.get_conn()?;

        let placeholders: Vec<&str> = channels.iter().map(|_| "?").collect();
        let sql = format!(
            "SELECT chat_id, channel, external_chat_id, chat_type, agent_id
             FROM chats
             WHERE agent_id = ? AND channel IN ({})
             ORDER BY last_message_time DESC",
            placeholders.join(", ")
        );

        let mut stmt = conn.prepare_cached(&sql)?;
        let params: Vec<&dyn rusqlite::types::ToSql> = {
            let mut p: Vec<&dyn rusqlite::types::ToSql> = Vec::with_capacity(1 + channels.len());
            p.push(&agent_id);
            for ch in channels {
                p.push(ch);
            }
            p
        };
        stmt.query_map(params.as_slice(), |row| {
            Ok(ChatInfo {
                chat_id: row.get(0)?,
                channel: row.get(1)?,
                external_chat_id: row.get(2)?,
                chat_type: row.get(3)?,
                agent_id: row.get(4)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_db() -> (Database, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = Database::new(&db_path).expect("db");
        (db, dir)
    }

    fn create_test_pulse_run(
        db: &Database,
        id: &str,
        agent_id: &str,
        intention_id: &str,
        due_key: &str,
    ) {
        db.try_create_pulse_run(id, agent_id, intention_id, due_key, "attention")
            .expect("create pulse run");
    }

    /// Inserts a pulse run row with an explicit `started_at` and terminal
    /// `status`, bypassing the `Running` lifecycle. Used to verify
    /// `get_last_success_started_at` ordering deterministically.
    fn insert_terminal_pulse_run(
        db: &Database,
        id: &str,
        agent_id: &str,
        intention_id: &str,
        due_key: &str,
        started_at: &str,
        status: PulseRunStatus,
    ) {
        let conn = db.get_conn().expect("conn");
        conn.execute(
            "INSERT INTO pulse_runs
                 (id, agent_id, intention_id, due_key, chat_id, message_id,
                  status, started_at, finished_at, output_kind, output_text, error_message)
             VALUES (?1, ?2, ?3, ?4, NULL, NULL, ?5, ?6, ?6, NULL, NULL, NULL)",
            params![
                id,
                agent_id,
                intention_id,
                due_key,
                status.to_string(),
                started_at
            ],
        )
        .expect("insert terminal pulse run");
    }

    #[test]
    fn pulse_run_try_create_enforces_due_key_unique() {
        let (db, _dir) = test_db();

        // Arrange: create first run with a given due_key
        create_test_pulse_run(&db, "run-1", "agent-a", "int-1", "2025-01-01");

        // Act: attempt to create a second run with the same (agent_id, intention_id, due_key)
        let result =
            db.try_create_pulse_run("run-2", "agent-a", "int-1", "2025-01-01", "attention");

        // Assert: second insert should fail with Conflict
        assert!(matches!(result, Err(StorageError::Conflict(_))));
    }

    #[test]
    fn pulse_run_update_success_notify_records_message() {
        let (db, _dir) = test_db();

        // Arrange
        create_test_pulse_run(&db, "run-1", "agent-a", "int-1", "2025-01-01");

        // Act: update to success with Notify output kind
        db.update_pulse_run_success(
            "run-1",
            Some(42),
            Some("msg-abc"),
            PulseOutputKind::Notify,
            "notification text",
        )
        .expect("update success");

        // Assert: read back and verify all fields
        let run = db.get_pulse_run("run-1").expect("get").expect("exists");
        assert_eq!(run.status, PulseRunStatus::Success);
        assert_eq!(run.chat_id, Some(42));
        assert_eq!(run.message_id.as_deref(), Some("msg-abc"));
        assert_eq!(run.output_kind, Some(PulseOutputKind::Notify));
        assert_eq!(run.output_text.as_deref(), Some("notification text"));
        assert!(run.finished_at.is_some());
    }

    #[test]
    fn pulse_run_update_success_silent_records_pulse_ok() {
        let (db, _dir) = test_db();

        // Arrange
        create_test_pulse_run(&db, "run-1", "agent-a", "int-1", "2025-01-01");

        // Act
        db.update_pulse_run_success("run-1", None, None, PulseOutputKind::Silent, "PULSE_OK")
            .expect("update success");

        // Assert
        let run = db.get_pulse_run("run-1").expect("get").expect("exists");
        assert_eq!(run.status, PulseRunStatus::Success);
        assert_eq!(run.output_kind, Some(PulseOutputKind::Silent));
        assert_eq!(run.output_text.as_deref(), Some("PULSE_OK"));
        assert!(run.chat_id.is_none());
        assert!(run.message_id.is_none());
    }

    #[test]
    fn pulse_run_update_failed_records_error() {
        let (db, _dir) = test_db();

        // Arrange
        create_test_pulse_run(&db, "run-1", "agent-a", "int-1", "2025-01-01");

        // Act
        db.update_pulse_run_failed("run-1", "LLM timeout")
            .expect("update failed");

        // Assert
        let run = db.get_pulse_run("run-1").expect("get").expect("exists");
        assert_eq!(run.status, PulseRunStatus::Failed);
        assert_eq!(run.error_message.as_deref(), Some("LLM timeout"));
        assert!(run.finished_at.is_some());
    }

    #[test]
    fn pulse_run_update_failed_with_record_stores_session_identity() {
        // Arrange
        let (db, _dir) = test_db();
        create_test_pulse_run(&db, "run-1", "agent-a", "int-1", "2025-01-01");

        // Act
        db.update_pulse_run_failed_with_record(
            "run-1",
            Some(42),
            Some("pulse:run-1:output"),
            Some("[Pulse: int-1] failed."),
            "LLM timeout",
        )
        .expect("update failed with record");

        // Assert
        let run = db.get_pulse_run("run-1").expect("get").expect("exists");
        assert_eq!(run.status, PulseRunStatus::Failed);
        assert_eq!(run.chat_id, Some(42));
        assert_eq!(run.message_id.as_deref(), Some("pulse:run-1:output"));
        assert_eq!(run.output_text.as_deref(), Some("[Pulse: int-1] failed."));
        assert_eq!(run.error_message.as_deref(), Some("LLM timeout"));
        assert!(run.finished_at.is_some());
    }

    #[test]
    fn pulse_retry_roundtrip_clears_parent_and_creates_next_attempt() {
        // Arrange
        let (db, _dir) = test_db();
        create_test_pulse_run(&db, "run-1", "agent-a", "int-1", "2025-01-01");
        db.update_pulse_run_failed_with_record("run-1", None, None, None, "timeout")
            .expect("fail run");
        db.schedule_pulse_retry("run-1", "2025-01-01T00:05:00+00:00")
            .expect("schedule retry");

        // Act
        let parent = db
            .get_pending_pulse_recovery("agent-a", "int-1", "2025-01-01T00:05:00+00:00")
            .expect("pending")
            .expect("due");
        db.try_create_pulse_retry_run("run-2", &parent, "2025-01-01:recovery:2", "retry attention")
            .expect("create retry");

        // Assert
        let parent = db.get_pulse_run("run-1").expect("parent").expect("exists");
        assert_eq!(parent.next_retry_at, None);
        assert!(
            !db.has_pending_pulse_recovery("agent-a", "int-1")
                .expect("pending")
        );
        let retry = db.get_pulse_run("run-2").expect("retry").expect("exists");
        assert_eq!(retry.status, PulseRunStatus::Running);
        assert_eq!(retry.attempt, 2);
        assert_eq!(retry.retry_of.as_deref(), Some("run-1"));
        assert_eq!(retry.due_key, "2025-01-01:recovery:2");
        assert_eq!(retry.attention_snapshot.as_deref(), Some("retry attention"));
    }

    #[test]
    fn pulse_run_update_skipped_records_reason() {
        let (db, _dir) = test_db();

        // Arrange
        create_test_pulse_run(&db, "run-1", "agent-a", "int-1", "2025-01-01");

        // Act
        db.update_pulse_run_skipped("run-1", "no new messages")
            .expect("update skipped");

        // Assert
        let run = db.get_pulse_run("run-1").expect("get").expect("exists");
        assert_eq!(run.status, PulseRunStatus::Skipped);
        assert_eq!(run.error_message.as_deref(), Some("no new messages"));
        assert!(run.finished_at.is_some());
    }

    #[test]
    fn pulse_run_has_due_run_detects_terminal_or_running_record() {
        let (db, _dir) = test_db();

        // Arrange & Act & Assert: no record initially
        assert!(
            !db.has_pulse_due_run("agent-a", "int-1", "2025-01-01")
                .expect("has")
        );

        // Create a running run
        create_test_pulse_run(&db, "run-1", "agent-a", "int-1", "2025-01-01");
        assert!(
            db.has_pulse_due_run("agent-a", "int-1", "2025-01-01")
                .expect("has running")
        );

        // Update to success — still returns true
        db.update_pulse_run_success("run-1", None, None, PulseOutputKind::Silent, "PULSE_OK")
            .expect("success");
        assert!(
            db.has_pulse_due_run("agent-a", "int-1", "2025-01-01")
                .expect("has success")
        );

        // Different due_key should not match
        assert!(
            !db.has_pulse_due_run("agent-a", "int-1", "2025-01-02")
                .expect("has other")
        );
    }

    #[test]
    fn pulse_run_failed_consumes_due_key_without_retry() {
        let (db, _dir) = test_db();

        // Arrange: create and fail a run
        create_test_pulse_run(&db, "run-1", "agent-a", "int-1", "2025-01-01");
        db.update_pulse_run_failed("run-1", "error")
            .expect("failed");

        // Act & Assert: has_pulse_due_run still returns true (due_key consumed)
        assert!(
            db.has_pulse_due_run("agent-a", "int-1", "2025-01-01")
                .expect("has")
        );

        // Attempting to create a second run with same due_key should conflict
        let result =
            db.try_create_pulse_run("run-2", "agent-a", "int-1", "2025-01-01", "attention");
        assert!(matches!(result, Err(StorageError::Conflict(_))));
    }

    #[test]
    fn reap_orphaned_pulse_runs_marks_running_as_failed() {
        let (db, _dir) = test_db();

        // Arrange: 2 running + 1 success
        create_test_pulse_run(&db, "run-1", "agent-a", "int-1", "2025-01-01");
        create_test_pulse_run(&db, "run-2", "agent-b", "int-2", "2025-01-02");
        create_test_pulse_run(&db, "run-3", "agent-c", "int-3", "2025-01-03");
        db.update_pulse_run_success("run-3", None, None, PulseOutputKind::Silent, "ok")
            .expect("success");

        // Act
        let reaped = db.reap_orphaned_pulse_runs().expect("reap");

        // Assert
        assert_eq!(reaped, 2, "should reap exactly the 2 running rows");

        let r1 = db.get_pulse_run("run-1").expect("get").expect("exists");
        assert_eq!(r1.status, PulseRunStatus::Failed);
        assert!(r1.finished_at.is_some());
        assert!(
            r1.error_message
                .as_deref()
                .is_some_and(|m| m.contains("orphaned")),
            "error_message should mention orphaned, got {:?}",
            r1.error_message
        );

        let r2 = db.get_pulse_run("run-2").expect("get").expect("exists");
        assert_eq!(r2.status, PulseRunStatus::Failed);
        assert!(r2.finished_at.is_some());
        assert!(
            r2.error_message
                .as_deref()
                .is_some_and(|m| m.contains("orphaned"))
        );

        let r3 = db.get_pulse_run("run-3").expect("get").expect("exists");
        assert_eq!(
            r3.status,
            PulseRunStatus::Success,
            "success row should be untouched"
        );
    }

    #[test]
    fn reap_orphaned_pulse_runs_preserves_terminal_status() {
        let (db, _dir) = test_db();

        // Arrange: one each of success/failed/skipped, no running
        create_test_pulse_run(&db, "run-s", "agent-a", "int-x", "2025-01-01");
        db.update_pulse_run_success("run-s", None, None, PulseOutputKind::Silent, "ok")
            .expect("success");

        create_test_pulse_run(&db, "run-f", "agent-a", "int-x", "2025-01-02");
        db.update_pulse_run_failed("run-f", "err").expect("failed");

        create_test_pulse_run(&db, "run-k", "agent-a", "int-x", "2025-01-03");
        db.update_pulse_run_skipped("run-k", "skip")
            .expect("skipped");

        // Act
        let reaped = db.reap_orphaned_pulse_runs().expect("reap");

        // Assert
        assert_eq!(reaped, 0, "no running rows should be reaped");

        let s = db.get_pulse_run("run-s").expect("get").expect("exists");
        assert_eq!(s.status, PulseRunStatus::Success);
        assert!(s.error_message.is_none());

        let f = db.get_pulse_run("run-f").expect("get").expect("exists");
        assert_eq!(f.status, PulseRunStatus::Failed);
        assert_eq!(f.error_message.as_deref(), Some("err"));

        let k = db.get_pulse_run("run-k").expect("get").expect("exists");
        assert_eq!(k.status, PulseRunStatus::Skipped);
        assert_eq!(k.error_message.as_deref(), Some("skip"));
    }

    #[test]
    fn reap_orphaned_pulse_runs_returns_zero_on_empty() {
        let (db, _dir) = test_db();

        // Act
        let reaped = db.reap_orphaned_pulse_runs().expect("reap");

        // Assert
        assert_eq!(reaped, 0, "empty DB should return 0");
    }

    // -----------------------------------------------------------------------
    // get_last_success_started_at
    // -----------------------------------------------------------------------

    #[test]
    fn get_last_success_started_at_returns_none_when_no_runs() {
        let (db, _dir) = test_db();

        let result = db
            .get_last_success_started_at("agent-a", "int-1")
            .expect("query");

        assert!(result.is_none());
    }

    #[test]
    fn get_last_success_started_at_ignores_non_success_rows() {
        let (db, _dir) = test_db();

        // Arrange: only running / failed / skipped rows exist
        create_test_pulse_run(&db, "run-r", "agent-a", "int-1", "2025-01-01");
        insert_terminal_pulse_run(
            &db,
            "run-f",
            "agent-a",
            "int-1",
            "2025-01-02",
            "2025-01-02T00:00:00Z",
            PulseRunStatus::Failed,
        );
        insert_terminal_pulse_run(
            &db,
            "run-k",
            "agent-a",
            "int-1",
            "2025-01-03",
            "2025-01-03T00:00:00Z",
            PulseRunStatus::Skipped,
        );

        let result = db
            .get_last_success_started_at("agent-a", "int-1")
            .expect("query");

        assert!(result.is_none(), "non-success rows must not be considered");
    }

    #[test]
    fn get_last_success_started_at_returns_latest_success_started_at() {
        let (db, _dir) = test_db();

        // Arrange: two success runs, the later one must win
        insert_terminal_pulse_run(
            &db,
            "run-old",
            "agent-a",
            "int-1",
            "2025-01-01",
            "2025-01-01T09:00:00Z",
            PulseRunStatus::Success,
        );
        insert_terminal_pulse_run(
            &db,
            "run-new",
            "agent-a",
            "int-1",
            "2025-01-05",
            "2025-01-05T09:00:00Z",
            PulseRunStatus::Success,
        );
        // A newer failed run must NOT shadow the older success
        insert_terminal_pulse_run(
            &db,
            "run-failed",
            "agent-a",
            "int-1",
            "2025-01-06",
            "2025-01-06T09:00:00Z",
            PulseRunStatus::Failed,
        );

        let result = db
            .get_last_success_started_at("agent-a", "int-1")
            .expect("query");

        let expected = chrono::DateTime::parse_from_rfc3339("2025-01-05T09:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(result, Some(expected));
    }

    #[test]
    fn get_last_success_started_at_scopes_to_agent_and_intention() {
        let (db, _dir) = test_db();

        insert_terminal_pulse_run(
            &db,
            "run-a",
            "agent-a",
            "int-1",
            "2025-01-01",
            "2025-01-01T09:00:00Z",
            PulseRunStatus::Success,
        );
        insert_terminal_pulse_run(
            &db,
            "run-b",
            "agent-b",
            "int-1",
            "2025-01-02",
            "2025-01-02T09:00:00Z",
            PulseRunStatus::Success,
        );
        insert_terminal_pulse_run(
            &db,
            "run-c",
            "agent-a",
            "int-2",
            "2025-01-03",
            "2025-01-03T09:00:00Z",
            PulseRunStatus::Success,
        );

        assert_eq!(
            db.get_last_success_started_at("agent-a", "int-1")
                .expect("query"),
            Some(
                chrono::DateTime::parse_from_rfc3339("2025-01-01T09:00:00Z")
                    .unwrap()
                    .with_timezone(&chrono::Utc)
            )
        );
        assert_eq!(
            db.get_last_success_started_at("agent-b", "int-1")
                .expect("query"),
            Some(
                chrono::DateTime::parse_from_rfc3339("2025-01-02T09:00:00Z")
                    .unwrap()
                    .with_timezone(&chrono::Utc)
            )
        );
        assert!(
            db.get_last_success_started_at("agent-a", "int-9")
                .expect("query")
                .is_none()
        );
    }

    #[test]
    fn get_last_success_started_at_surfaces_corrupt_timestamp_as_error() {
        let (db, _dir) = test_db();

        // Arrange: a success row whose started_at is not a valid RFC3339 value.
        // Must not be silently coerced to None, because interval schedules
        // would then treat the intention as "never succeeded" and fire
        // immediately (duplicate / unintended activation).
        insert_terminal_pulse_run(
            &db,
            "run-corrupt",
            "agent-a",
            "int-1",
            "2025-01-01",
            "not-a-valid-timestamp",
            PulseRunStatus::Success,
        );

        let result = db.get_last_success_started_at("agent-a", "int-1");

        assert!(
            matches!(result, Err(StorageError::InvalidAsset(_))),
            "corrupt started_at should surface as InvalidAsset, got: {result:?}"
        );
    }

    #[test]
    fn pulse_run_records_attention_snapshot() {
        // Arrange
        let (db, _dir) = test_db();

        // Act
        db.try_create_pulse_run(
            "run-1",
            "agent-a",
            "int-1",
            "2025-01-01",
            "check the calendar",
        )
        .expect("create pulse run");

        // Assert
        let run = db.get_pulse_run("run-1").expect("query").expect("run");
        assert_eq!(
            run.attention_snapshot.as_deref(),
            Some("check the calendar")
        );
    }

    #[test]
    fn list_pulse_runs_filters_by_agent_intention_and_status_newest_first() {
        // Arrange
        let (db, _dir) = test_db();
        for (id, agent, intention, started_at, status) in [
            (
                "a-old",
                "agent-a",
                "morning",
                "2025-01-01T09:00:00Z",
                PulseRunStatus::Success,
            ),
            (
                "a-new",
                "agent-a",
                "morning",
                "2025-01-03T09:00:00Z",
                PulseRunStatus::Failed,
            ),
            (
                "a-other",
                "agent-a",
                "evening",
                "2025-01-02T21:00:00Z",
                PulseRunStatus::Skipped,
            ),
            (
                "b-run",
                "agent-b",
                "morning",
                "2025-01-04T09:00:00Z",
                PulseRunStatus::Success,
            ),
        ] {
            insert_terminal_pulse_run(&db, id, agent, intention, id, started_at, status);
        }
        let ids = |runs: Vec<super::super::PulseRun>| -> Vec<String> {
            runs.into_iter().map(|run| run.id).collect()
        };

        // Act
        let all = db
            .list_pulse_runs("agent-a", None, &[], None, 10)
            .expect("all");
        let morning = db
            .list_pulse_runs("agent-a", Some("morning"), &[], None, 10)
            .expect("morning");
        let failed_or_skipped = db
            .list_pulse_runs(
                "agent-a",
                None,
                &[PulseRunStatus::Failed, PulseRunStatus::Skipped],
                None,
                10,
            )
            .expect("filtered");
        let limited = db
            .list_pulse_runs("agent-a", None, &[], None, 1)
            .expect("limited");
        let older = db
            .list_pulse_runs(
                "agent-a",
                None,
                &[],
                Some(&super::super::RunCursor {
                    started_at: "2025-01-03T09:00:00+00:00".to_string(),
                    id: "a-new".to_string(),
                }),
                10,
            )
            .expect("older");

        // Assert
        assert_eq!(ids(all), ["a-new", "a-other", "a-old"]);
        assert_eq!(ids(morning), ["a-new", "a-old"]);
        assert_eq!(ids(failed_or_skipped), ["a-new", "a-other"]);
        assert_eq!(ids(limited), ["a-new"]);
        // The cursor is exclusive, so pages never overlap.
        assert_eq!(ids(older), ["a-other", "a-old"]);
    }

    #[test]
    fn list_pulse_runs_pages_through_runs_that_share_a_started_at() {
        // Arrange: two runs of the same instant, one per page.
        let (db, _dir) = test_db();
        for id in ["same-a", "same-b"] {
            insert_terminal_pulse_run(
                &db,
                id,
                "agent-a",
                "morning",
                id,
                "2025-01-03T09:00:00+00:00",
                PulseRunStatus::Success,
            );
        }
        let ids = |runs: Vec<super::super::PulseRun>| -> Vec<String> {
            runs.into_iter().map(|run| run.id).collect()
        };

        // Act
        let first_page = db
            .list_pulse_runs("agent-a", None, &[], None, 1)
            .expect("first page");
        let next_page = db
            .list_pulse_runs(
                "agent-a",
                None,
                &[],
                Some(&super::super::RunCursor {
                    started_at: "2025-01-03T09:00:00+00:00".to_string(),
                    id: "same-b".to_string(),
                }),
                1,
            )
            .expect("next page");

        // Assert: the tie is broken by id, so the second run is still reachable.
        assert_eq!(ids(first_page), ["same-b"]);
        assert_eq!(ids(next_page), ["same-a"]);
    }

    // ---------------------------------------------------------------------------
    // Episode event tests
    // ---------------------------------------------------------------------------
}
