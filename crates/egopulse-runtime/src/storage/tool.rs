use std::str::FromStr;

use rusqlite::{OptionalExtension, params};

use sha2::{Digest, Sha256};

use crate::error::StorageError;

use super::{Database, IdempotencyClass, ToolCall, ToolState};

impl Database {
    /// Loads persisted tool calls for a chat, ordered by execution time.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on database connection or query failures.
    pub(crate) fn get_tool_calls_for_chat(
        &self,
        chat_id: i64,
    ) -> Result<Vec<ToolCall>, StorageError> {
        let conn = self.get_conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT id, message_id, tool_name, tool_input, tool_output, timestamp,
                    started_at, finished_at, state, error_kind, error_message
             FROM tool_calls WHERE chat_id = ?1 ORDER BY timestamp",
        )?;
        let calls = stmt
            .query_map(params![chat_id], |row| {
                Ok(ToolCall {
                    id: row.get(0)?,
                    message_id: row.get(1)?,
                    tool_name: row.get(2)?,
                    tool_input: row.get(3)?,
                    tool_output: row.get(4)?,
                    timestamp: row.get(5)?,
                    started_at: row.get(6)?,
                    finished_at: row.get(7)?,
                    state: parse_row_enum!(row, 8, ToolState)?,
                    error_kind: row.get(9)?,
                    error_message: row.get(10)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(calls)
    }

    /// Loads persisted tool calls attached to the given messages.
    ///
    /// History pages are bounded by message ids, so this avoids reading the
    /// chat's whole tool ledger for every page.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on database connection or query failures.
    pub fn get_tool_calls_for_messages(
        &self,
        chat_id: i64,
        message_ids: &[String],
    ) -> Result<Vec<ToolCall>, StorageError> {
        if message_ids.is_empty() {
            return Ok(Vec::new());
        }

        let placeholders = std::iter::repeat_n("?", message_ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT id, message_id, tool_name, tool_input, tool_output, timestamp,
                    started_at, finished_at, state, error_kind, error_message
             FROM tool_calls
             WHERE chat_id = ?1 AND message_id IN ({placeholders})
             ORDER BY timestamp"
        );

        let conn = self.get_conn()?;
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut values = Vec::with_capacity(message_ids.len() + 1);
        values.push(rusqlite::types::Value::Integer(chat_id));
        values.extend(
            message_ids
                .iter()
                .map(|id| rusqlite::types::Value::Text(id.clone())),
        );
        let calls = stmt
            .query_map(rusqlite::params_from_iter(values), |row| {
                Ok(ToolCall {
                    id: row.get(0)?,
                    message_id: row.get(1)?,
                    tool_name: row.get(2)?,
                    tool_input: row.get(3)?,
                    tool_output: row.get(4)?,
                    timestamp: row.get(5)?,
                    started_at: row.get(6)?,
                    finished_at: row.get(7)?,
                    state: parse_row_enum!(row, 8, ToolState)?,
                    error_kind: row.get(9)?,
                    error_message: row.get(10)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(calls)
    }
}

// ---------------------------------------------------------------------------
// Tool execution ledger (`tool_calls`)
//
// Every Tool execution routes through these `Database` methods so that:
//
// * a Tool call is **claimed** (created or re-evaluated) before execution,
// * the **input hash** guards against input drift on re-claim,
// * a **succeeded** Tool returns its stored output instead of re-executing,
// * a **running** Tool left by a crash becomes **uncertain** on recovery,
// * an **uncertain** Tool is never retried (the owning Turn is not resumed),
// * result and state are written in one transaction (no partial commit).
//
// Reads (e.g. `get_tool_calls_for_chat`) stay on `Database`; only state-mutating
// writes live here.
// ---------------------------------------------------------------------------

/// Parameters for claiming a Tool execution slot.
///
/// `tool_input` is the sanitized JSON arguments persisted for history and
/// display. `input_hash` is the SHA-256 hex digest of the original canonical
/// Tool name + arguments (see [`canonical_tool_input`]); the caller computes
/// it before sanitizing the persisted representation.
pub(crate) struct ClaimParams<'a> {
    pub turn_id: &'a str,
    pub chat_id: i64,
    pub message_id: &'a str,
    pub tool_call_id: &'a str,
    pub tool_name: &'a str,
    /// Sanitized JSON arguments for history display.
    pub tool_input: &'a str,
    pub input_hash: &'a str,
    pub idempotency_class: IdempotencyClass,
    pub idempotency_key: Option<&'a str>,
}

/// One completed read-only Tool execution to append to the ledger.
#[derive(Clone)]
pub(crate) struct ReadOnlyToolOutcome {
    pub turn_id: String,
    pub chat_id: i64,
    pub message_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    /// Sanitized JSON arguments; the hash corresponds to the original input.
    pub tool_input: String,
    pub input_hash: String,
    /// Sanitized result payload; `None` when the call failed.
    pub tool_output: Option<String>,
    pub succeeded: bool,
    /// Ledger failure kind (`ToolErrorKind::as_ledger_str`).
    pub error_kind: Option<String>,
    pub error_message: Option<String>,
    /// RFC3339 execution start timestamp recorded before invoking the Tool.
    pub started_at: String,
    /// RFC3339 execution completion timestamp recorded after the Tool returned.
    pub finished_at: String,
}

/// Outcome of [`Database::claim_tool_execution`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClaimOutcome {
    /// The slot is freshly acquired and the Tool may execute. The ledger row
    /// advanced to `running` with `started_at` set.
    Acquired,
    /// A prior execution already succeeded. The caller returns the stored
    /// `tool_output` without re-executing the Tool.
    Reused { tool_output: String },
    /// The Tool is in a non-executable state (`failed`, `uncertain`, or
    /// already `running`). The caller must not execute and surfaces the state.
    Blocked { state: ToolState },
}

/// One row transitioned by [`Database::recover_running_tools`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecoveredToolCall {
    pub turn_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    /// The state the row was moved to. Always [`ToolState::Uncertain`]: a
    /// `running` Tool whose result is unverifiable is never reset to `pending`,
    /// since the owning Turn is not resumed.
    pub recovered_to: ToolState,
}

/// Persisted columns read back during a claim re-evaluation.
struct ExistingToolRow {
    state: String,
    input_hash: Option<String>,
    tool_output: Option<String>,
    idempotency_class: Option<String>,
}

impl ExistingToolRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            state: row.get(0)?,
            input_hash: row.get(1)?,
            tool_output: row.get(2)?,
            idempotency_class: row.get(3)?,
        })
    }
}

impl Database {
    /// Atomically claims a Tool execution slot.
    ///
    /// Lookup is by `(turn_id, tool_call_id)` — the durable ledger identity.
    /// * No row → create `pending` with the input hash, then advance to
    ///   `running` and set `started_at`. Returns [`ClaimOutcome::Acquired`].
    /// * Existing row with a **different** input hash →
    ///   [`StorageError::ToolInputConflict`] (never execute, never guess).
    /// * `succeeded` → [`ClaimOutcome::Reused`] with the stored output.
    /// * `pending` with matching hash → advance to `running`. `Acquired`.
    /// * `running`, `failed`, or `uncertain` → [`ClaimOutcome::Blocked`].
    ///   An interrupted Turn is not resumed, so an `uncertain` Tool is never
    ///   retried here.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::ToolInputConflict`] when the same
    /// `(turn_id, tool_call_id)` is claimed with a different input hash.
    pub(crate) fn claim_tool_execution(
        &self,
        params: ClaimParams<'_>,
    ) -> Result<ClaimOutcome, StorageError> {
        let mut conn = self.get_conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let outcome = claim_locked(&tx, params)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Records a successful Tool execution in one transaction.
    ///
    /// Sets `state = succeeded`, stores the sanitized `tool_output`, stamps
    /// `finished_at`, and clears any prior error fields. The current state
    /// must be `running`; any other state is rejected so a stale or already
    /// completed row is never partially overwritten.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NotFound`] when no row exists for
    /// `(turn_id, tool_call_id)`, or [`StorageError::Conflict`] when the row
    /// is not in the `running` state.
    pub(crate) fn record_tool_success(
        &self,
        turn_id: &str,
        tool_call_id: &str,
        tool_output: &str,
    ) -> Result<(), StorageError> {
        let mut conn = self.get_conn()?;
        let tx = conn.transaction()?;
        let now = chrono::Utc::now().to_rfc3339();
        require_state(&tx, turn_id, tool_call_id, ToolState::Running)?;
        tx.execute(
            "UPDATE tool_calls
             SET state = 'succeeded',
                 tool_output = ?3,
                 finished_at = ?4,
                 error_kind = NULL,
                 error_message = NULL
             WHERE turn_id = ?1 AND id = ?2",
            params![turn_id, tool_call_id, tool_output, &now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Records a failed Tool execution in one transaction.
    ///
    /// Sets `state = failed`, stores the sanitized `error_kind` /
    /// `error_message`, and stamps `finished_at`. The current state must be
    /// `running`. Output is left untouched (a partial result is never
    /// promoted to a success).
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NotFound`] when no row exists for
    /// `(turn_id, tool_call_id)`, or [`StorageError::Conflict`] when the row
    /// is not in the `running` state.
    pub(crate) fn record_tool_failure(
        &self,
        turn_id: &str,
        tool_call_id: &str,
        error_kind: &str,
        error_message: &str,
    ) -> Result<(), StorageError> {
        let mut conn = self.get_conn()?;
        let tx = conn.transaction()?;
        let now = chrono::Utc::now().to_rfc3339();
        require_state(&tx, turn_id, tool_call_id, ToolState::Running)?;
        tx.execute(
            "UPDATE tool_calls
             SET state = 'failed',
                 error_kind = ?3,
                 error_message = ?4,
                 finished_at = ?5
             WHERE turn_id = ?1 AND id = ?2",
            params![turn_id, tool_call_id, error_kind, error_message, &now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Appends completed read-only Tool executions to the ledger in one transaction.
    ///
    /// Read-only Tools skip claim-before-execute (no side effects, safe to
    /// retry, avoids SQLite write contention during parallel execution), so
    /// the caller records the finished parallel block here instead. Rows
    /// are written directly in a terminal state (`succeeded` / `failed`)
    /// with `idempotency_class = read_only`; they never pass through
    /// `pending` / `running`, which keeps crash-recovery state scans
    /// unaffected. A duplicate `(turn_id, id)` is ignored only after its
    /// input hash, Tool name, and read-only classification are verified.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::ToolInputConflict`] when the same call ID has a
    /// different input hash, or [`StorageError::Conflict`] when its Tool name
    /// or idempotency class changed. Other database errors are returned as-is.
    pub(crate) fn record_read_only_tool_outcomes(
        &self,
        outcomes: Vec<ReadOnlyToolOutcome>,
    ) -> Result<(), StorageError> {
        if outcomes.is_empty() {
            return Ok(());
        }
        let mut conn = self.get_conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = chrono::Utc::now().to_rfc3339();
        for outcome in &outcomes {
            let existing: Option<(Option<String>, String, Option<String>)> = tx
                .query_row(
                    "SELECT input_hash, tool_name, idempotency_class
                     FROM tool_calls WHERE turn_id = ?1 AND id = ?2",
                    params![&outcome.turn_id, &outcome.tool_call_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            if let Some((stored_hash, stored_name, stored_class)) = existing {
                let stored_hash = stored_hash.unwrap_or_default();
                if stored_hash != outcome.input_hash {
                    return Err(StorageError::ToolInputConflict {
                        tool_call_id: outcome.tool_call_id.clone(),
                        stored_hash,
                        requested_hash: outcome.input_hash.clone(),
                    });
                }
                if stored_name != outcome.tool_name {
                    return Err(StorageError::Conflict(format!(
                        "tool_calls tool_name changed for call {}: stored {} but requested {}",
                        outcome.tool_call_id, stored_name, outcome.tool_name
                    )));
                }
                if stored_class.as_deref() != Some("read_only") {
                    return Err(StorageError::Conflict(format!(
                        "tool_calls idempotency_class changed for call {}: stored {:?} but requested read_only",
                        outcome.tool_call_id, stored_class
                    )));
                }
                continue;
            }

            let (state, tool_output, error_kind, error_message) = if outcome.succeeded {
                ("succeeded", outcome.tool_output.clone(), None, None)
            } else {
                (
                    "failed",
                    None,
                    Some(
                        outcome
                            .error_kind
                            .clone()
                            .unwrap_or_else(|| "tool_error".to_string()),
                    ),
                    outcome.error_message.clone(),
                )
            };
            tx.execute(
                "INSERT INTO tool_calls
                     (id, chat_id, message_id, tool_name, tool_input, tool_output, timestamp,
                      turn_id, state, input_hash, idempotency_class, started_at, finished_at,
                      error_kind, error_message)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'read_only', ?11, ?12,
                         ?13, ?14)",
                params![
                    &outcome.tool_call_id,
                    outcome.chat_id,
                    &outcome.message_id,
                    &outcome.tool_name,
                    &outcome.tool_input,
                    tool_output,
                    &now,
                    &outcome.turn_id,
                    state,
                    &outcome.input_hash,
                    &outcome.started_at,
                    &outcome.finished_at,
                    error_kind,
                    error_message,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Transitions every `running` Tool to `uncertain`.
    ///
    /// An interrupted Turn is never resumed, so a `running` Tool whose result
    /// is unverifiable can never be re-claimed by that Turn. Resetting it to
    /// `pending` would leave an executable-looking row orphaned behind a
    /// stopped Turn. Every `running` Tool is moved to `uncertain` so the
    /// ledger state agrees with the owning Turn's terminal state.
    ///
    /// Returns the transitioned rows so the caller can log them. `pending`
    /// rows (never started) are left untouched.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the underlying SQLite writes fail.
    pub(crate) fn recover_running_tools(&self) -> Result<Vec<RecoveredToolCall>, StorageError> {
        let mut conn = self.get_conn()?;
        let tx = conn.transaction()?;

        let running: Vec<(String, String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT turn_id, id, tool_name
                 FROM tool_calls
                 WHERE state = 'running'",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        let mut recovered = Vec::with_capacity(running.len());
        for (turn_id, tool_call_id, tool_name) in running {
            tx.execute(
                "UPDATE tool_calls
                 SET state = 'uncertain'
                 WHERE turn_id = ?1 AND id = ?2",
                params![&turn_id, &tool_call_id],
            )?;
            recovered.push(RecoveredToolCall {
                turn_id,
                tool_call_id,
                tool_name,
                recovered_to: ToolState::Uncertain,
            });
        }

        tx.commit()?;
        Ok(recovered)
    }
}

fn claim_locked(
    tx: &rusqlite::Transaction<'_>,
    params: ClaimParams<'_>,
) -> Result<ClaimOutcome, StorageError> {
    let now = chrono::Utc::now().to_rfc3339();
    // Load the persisted classification alongside the execution state so the
    // stored idempotency class is trusted over the incoming params. A caller
    // must not relax a stored `non_idempotent` Tool into `read_only`.
    let existing = tx
        .query_row(
            "SELECT state, input_hash, tool_output, idempotency_class
             FROM tool_calls
             WHERE turn_id = ?1 AND id = ?2",
            params![params.turn_id, params.tool_call_id],
            ExistingToolRow::from_row,
        )
        .optional()?;

    let Some(row) = existing else {
        // Fresh claim: create pending, then advance to running.
        tx.execute(
            "INSERT INTO tool_calls
                 (id, chat_id, message_id, tool_name, tool_input, timestamp,
                  turn_id, state, input_hash, idempotency_class, idempotency_key)
              VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?9, ?10)",
            params![
                params.tool_call_id,
                params.chat_id,
                params.message_id,
                params.tool_name,
                params.tool_input,
                &now,
                params.turn_id,
                params.input_hash,
                params.idempotency_class.to_string(),
                params.idempotency_key,
            ],
        )?;
        advance_to_running(tx, params.turn_id, params.tool_call_id, &now)?;
        return Ok(ClaimOutcome::Acquired);
    };

    let stored_hash = row.input_hash.unwrap_or_default();
    if stored_hash != params.input_hash {
        return Err(StorageError::ToolInputConflict {
            tool_call_id: params.tool_call_id.to_string(),
            stored_hash,
            requested_hash: params.input_hash.to_string(),
        });
    }

    // The idempotency classification is immutable for a given execution slot.
    // A mismatch between stored and incoming classification is a conflict:
    // the contract recorded at first claim must stay stable across re-claims.
    let stored_class: IdempotencyClass = row
        .idempotency_class
        .as_deref()
        .and_then(|s| s.parse().ok())
        .unwrap_or(IdempotencyClass::NonIdempotent);
    if stored_class != params.idempotency_class {
        return Err(StorageError::Conflict(format!(
            "tool_calls idempotency_class changed: stored {stored_class} but requested {}",
            params.idempotency_class
        )));
    }

    let state: ToolState = row
        .state
        .parse()
        .map_err(|e| StorageError::Conflict(format!("invalid tool_calls.state: {e}")))?;

    let outcome = match state {
        ToolState::Succeeded => ClaimOutcome::Reused {
            tool_output: row.tool_output.unwrap_or_default(),
        },
        ToolState::Pending => {
            advance_to_running(tx, params.turn_id, params.tool_call_id, &now)?;
            ClaimOutcome::Acquired
        }
        other => ClaimOutcome::Blocked { state: other },
    };
    Ok(outcome)
}

fn advance_to_running(
    tx: &rusqlite::Transaction<'_>,
    turn_id: &str,
    tool_call_id: &str,
    now: &str,
) -> Result<(), StorageError> {
    tx.execute(
        "UPDATE tool_calls
         SET state = 'running', started_at = ?3
         WHERE turn_id = ?1 AND id = ?2",
        params![turn_id, tool_call_id, now],
    )?;
    Ok(())
}

fn require_state(
    tx: &rusqlite::Transaction<'_>,
    turn_id: &str,
    tool_call_id: &str,
    expected: ToolState,
) -> Result<(), StorageError> {
    let state_str: Option<String> = tx
        .query_row(
            "SELECT state FROM tool_calls WHERE turn_id = ?1 AND id = ?2",
            params![turn_id, tool_call_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(state_str) = state_str else {
        return Err(StorageError::NotFound(format!(
            "tool_call:{turn_id}:{tool_call_id}"
        )));
    };
    let state: ToolState = state_str
        .parse()
        .map_err(|e| StorageError::Conflict(format!("invalid tool_calls.state: {e}")))?;
    if state != expected {
        return Err(StorageError::Conflict(format!(
            "tool state transition rejected: expected {expected} but was {state}"
        )));
    }
    Ok(())
}

/// Deterministic serialization of a Tool call's identity and arguments.
///
/// The Tool name prefixes the arguments so the same arguments dispatched to
/// different Tools produce distinct hashes. `serde_json` serializes object
/// keys in sorted order by default (no `preserve_order` feature), so the
/// result is stable regardless of insertion order.
pub(crate) fn canonical_tool_input(tool_name: &str, arguments: &serde_json::Value) -> String {
    format!("{tool_name}:{arguments}")
}

/// SHA-256 hex digest of the canonical input, used as the retry-identity token.
pub(crate) fn input_hash(canonical: &str) -> String {
    let digest = Sha256::digest(canonical.as_bytes());
    format!("{digest:x}")
}

#[cfg(any(test, feature = "test-support"))]
impl Database {
    /// Inserts a `tool_calls` row with the legacy composite identity
    /// `(id, chat_id, message_id)`. Used by tests that need to seed ledger
    /// rows for read-path assertions without exercising the full claim flow.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_tool_call_for_test(
        &self,
        id: &str,
        chat_id: i64,
        message_id: &str,
        tool_name: &str,
        tool_input: &str,
        tool_output: Option<&str>,
        timestamp: &str,
    ) -> Result<(), StorageError> {
        let conn = self.get_conn()?;
        conn.execute(
            "INSERT INTO tool_calls
                 (id, chat_id, message_id, tool_name, tool_input, tool_output, timestamp, state)
              VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'succeeded')",
            params![
                id,
                chat_id,
                message_id,
                tool_name,
                tool_input,
                tool_output,
                timestamp
            ],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Database;

    /// Test DB without any seeded chat (suitable for read-path tests that
    /// resolve their own chat id).
    fn test_db() -> (Database, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = Database::new(&db_path).expect("db");
        (db, dir)
    }

    /// Test DB with a seeded chat (`cli:tool-ledger` -> chat_id 1) so claim
    /// inserts satisfy the `tool_calls.chat_id` FK to `chats.chat_id`.
    fn ledger_test_db() -> (Database, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = Database::new(&db_path).expect("db");
        let chat_id = db
            .resolve_or_create_chat_id("cli", "cli:tool-ledger", "private", "default")
            .expect("create chat");
        assert_eq!(chat_id, 1, "expected the seeded chat to be chat_id 1");
        (db, dir)
    }

    fn claim_params<'a>(
        turn_id: &'a str,
        tool_call_id: &'a str,
        input_hash: &'a str,
        class: IdempotencyClass,
        key: Option<&'a str>,
    ) -> ClaimParams<'a> {
        ClaimParams {
            turn_id,
            chat_id: 1,
            message_id: "m-1",
            tool_call_id,
            tool_name: "shell",
            tool_input: "{}",
            input_hash,
            idempotency_class: class,
            idempotency_key: key,
        }
    }

    fn row_state(db: &Database, turn_id: &str, tool_call_id: &str) -> ToolState {
        let conn = db.get_conn().expect("conn");
        let state: String = conn
            .query_row(
                "SELECT state FROM tool_calls WHERE turn_id = ?1 AND id = ?2",
                params![turn_id, tool_call_id],
                |row| row.get(0),
            )
            .expect("row");
        state.parse().expect("valid state")
    }

    fn row_output(db: &Database, turn_id: &str, tool_call_id: &str) -> Option<String> {
        let conn = db.get_conn().expect("conn");
        conn.query_row(
            "SELECT tool_output FROM tool_calls WHERE turn_id = ?1 AND id = ?2",
            params![turn_id, tool_call_id],
            |row| row.get(0),
        )
        .ok()
    }

    fn read_only_outcome(
        tool_call_id: &str,
        tool_name: &str,
        tool_input: &str,
        input_hash: &str,
    ) -> ReadOnlyToolOutcome {
        ReadOnlyToolOutcome {
            turn_id: "turn-1".to_string(),
            chat_id: 1,
            message_id: "m-1".to_string(),
            tool_call_id: tool_call_id.to_string(),
            tool_name: tool_name.to_string(),
            tool_input: tool_input.to_string(),
            input_hash: input_hash.to_string(),
            tool_output: Some("output".to_string()),
            succeeded: true,
            error_kind: None,
            error_message: None,
            started_at: "2024-01-01T00:00:00.000Z".to_string(),
            finished_at: "2024-01-01T00:00:00.042Z".to_string(),
        }
    }

    #[test]
    fn get_tool_calls_for_chat_returns_persisted_calls_in_timestamp_order() {
        let (db, _dir) = test_db();
        let chat_id = db
            .resolve_or_create_chat_id("web", "web:message-1", "web", "default")
            .expect("create chat");

        // Two tool calls on different assistant messages; the same provider
        // call id is reused across messages (scoped by the composite PK).
        db.insert_tool_call_for_test(
            "tool-1",
            chat_id,
            "message-1",
            "read",
            r#"{"path":"a.txt"}"#,
            Some(r#"{"result":"ok"}"#),
            "2024-01-01T00:00:00Z",
        )
        .expect("insert first");
        db.insert_tool_call_for_test(
            "tool-1",
            chat_id,
            "message-2",
            "read",
            r#"{"path":"b.txt"}"#,
            None,
            "2024-01-01T00:00:01Z",
        )
        .expect("insert second");
        db.get_conn()
            .expect("conn")
            .execute(
                "UPDATE tool_calls
                 SET state = 'failed', error_kind = 'tool_error', error_message = 'denied'
                 WHERE id = 'tool-1' AND chat_id = ?1 AND message_id = 'message-2'",
                params![chat_id],
            )
            .expect("mark second failed");

        let calls = db.get_tool_calls_for_chat(chat_id).expect("tool calls");
        assert_eq!(calls.len(), 2, "composite PK scopes by message");
        assert_eq!(calls[0].message_id, "message-1");
        assert_eq!(calls[1].message_id, "message-2");
        assert_eq!(calls[0].tool_output.as_deref(), Some(r#"{"result":"ok"}"#));
        assert!(calls[1].tool_output.is_none());
        assert_eq!(calls[1].state, ToolState::Failed);
        assert_eq!(calls[1].error_kind.as_deref(), Some("tool_error"));
        assert_eq!(calls[1].error_message.as_deref(), Some("denied"));
    }

    #[test]
    fn get_tool_calls_for_messages_scopes_to_requested_ids() {
        // Arrange
        let (db, _dir) = test_db();
        let chat_id = db
            .resolve_or_create_chat_id("web", "web:message-page", "web", "default")
            .expect("create chat");
        for (id, message_id, timestamp) in [
            ("tool-page-1", "message-1", "2024-01-01T00:00:00Z"),
            ("tool-page-2", "message-2", "2024-01-01T00:00:01Z"),
            ("tool-orphan", "deleted-message", "2024-01-01T00:00:02Z"),
        ] {
            db.insert_tool_call_for_test(
                id,
                chat_id,
                message_id,
                "read",
                r#"{"path":"a.txt"}"#,
                Some(r#"{"result":"ok"}"#),
                timestamp,
            )
            .expect("insert tool call");
        }

        // Act
        let calls = db
            .get_tool_calls_for_messages(chat_id, &["message-1".to_string()])
            .expect("page tool calls");

        // Assert
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "tool-page-1");
        assert_eq!(calls[0].message_id, "message-1");
        assert!(
            db.get_tool_calls_for_messages(chat_id, &[])
                .expect("empty ids")
                .is_empty()
        );
    }

    #[test]
    fn claim_creates_running_row_for_new_tool_call() {
        // Arrange
        let (db, _dir) = ledger_test_db();

        // Act
        let outcome = db
            .claim_tool_execution(claim_params(
                "turn-1",
                "call-1",
                "hash-1",
                IdempotencyClass::NonIdempotent,
                None,
            ))
            .expect("claim");

        // Assert
        assert_eq!(outcome, ClaimOutcome::Acquired);
        assert_eq!(row_state(&db, "turn-1", "call-1"), ToolState::Running);
    }

    #[test]
    fn claim_does_not_duplicate_same_turn_and_call_id() {
        // Arrange
        let (db, _dir) = ledger_test_db();
        db.claim_tool_execution(claim_params(
            "turn-1",
            "call-1",
            "hash-1",
            IdempotencyClass::NonIdempotent,
            None,
        ))
        .expect("first claim");

        // Act: re-claim the same slot (e.g. retry within the turn).
        let outcome = db
            .claim_tool_execution(claim_params(
                "turn-1",
                "call-1",
                "hash-1",
                IdempotencyClass::NonIdempotent,
                None,
            ))
            .expect("second claim");

        // Assert: no second row, and the running slot is blocked (already in flight).
        assert_eq!(
            outcome,
            ClaimOutcome::Blocked {
                state: ToolState::Running
            }
        );
        let conn = db.get_conn().expect("conn");
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM tool_calls WHERE turn_id = ?1 AND id = ?2",
                params!["turn-1", "call-1"],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(count, 1, "no duplicate ledger row");
    }

    #[test]
    fn claim_rejects_different_input_hash_for_same_call_id() {
        // Arrange
        let (db, _dir) = ledger_test_db();
        db.claim_tool_execution(claim_params(
            "turn-1",
            "call-1",
            "hash-1",
            IdempotencyClass::NonIdempotent,
            None,
        ))
        .expect("first claim");

        // Act: same slot, different input.
        let error = db
            .claim_tool_execution(claim_params(
                "turn-1",
                "call-1",
                "hash-2",
                IdempotencyClass::NonIdempotent,
                None,
            ))
            .expect_err("conflict expected");

        // Assert
        assert!(matches!(
            error,
            StorageError::ToolInputConflict {
                tool_call_id,
                stored_hash,
                requested_hash,
            } if tool_call_id == "call-1" && stored_hash == "hash-1" && requested_hash == "hash-2"
        ));
    }

    #[test]
    fn claim_reuses_succeeded_tool_output_without_reexecuting() {
        // Arrange
        let (db, _dir) = ledger_test_db();
        db.claim_tool_execution(claim_params(
            "turn-1",
            "call-1",
            "hash-1",
            IdempotencyClass::NonIdempotent,
            None,
        ))
        .expect("claim");
        db.record_tool_success("turn-1", "call-1", "result-payload")
            .expect("record success");

        // Act: re-claim the completed slot.
        let outcome = db
            .claim_tool_execution(claim_params(
                "turn-1",
                "call-1",
                "hash-1",
                IdempotencyClass::NonIdempotent,
                None,
            ))
            .expect("re-claim");

        // Assert
        assert_eq!(
            outcome,
            ClaimOutcome::Reused {
                tool_output: "result-payload".to_string()
            }
        );
        assert_eq!(row_state(&db, "turn-1", "call-1"), ToolState::Succeeded);
    }

    #[test]
    fn record_read_only_outcomes_is_idempotent_on_replay() {
        // Arrange
        let (db, _dir) = ledger_test_db();
        let outcomes = vec![
            ReadOnlyToolOutcome {
                turn_id: "turn-1".to_string(),
                chat_id: 1,
                message_id: "m-1".to_string(),
                tool_call_id: "call-read-1".to_string(),
                tool_name: "read".to_string(),
                tool_input: r#"{"path":"notes.txt"}"#.to_string(),
                input_hash: "hash-read-1".to_string(),
                tool_output: Some("file-content".to_string()),
                succeeded: true,
                error_kind: None,
                error_message: None,
                started_at: "2024-01-01T00:00:01.000Z".to_string(),
                finished_at: "2024-01-01T00:00:01.035Z".to_string(),
            },
            ReadOnlyToolOutcome {
                turn_id: "turn-1".to_string(),
                chat_id: 1,
                message_id: "m-1".to_string(),
                tool_call_id: "call-grep-1".to_string(),
                tool_name: "grep".to_string(),
                tool_input: r#"{"pattern":"x"}"#.to_string(),
                input_hash: "hash-grep-1".to_string(),
                tool_output: None,
                succeeded: false,
                error_kind: Some("not_found".to_string()),
                error_message: Some("File not found: x".to_string()),
                started_at: "2024-01-01T00:00:01.000Z".to_string(),
                finished_at: "2024-01-01T00:00:01.012Z".to_string(),
            },
        ];

        // Act: replay matching identities with changed results. The original
        // rows should remain the durable outcome of the first execution.
        db.record_read_only_tool_outcomes(outcomes.clone())
            .expect("record");
        let mut replay = outcomes;
        replay[0].tool_output = Some("replayed output must be ignored".to_string());
        replay[1].error_message = Some("replayed error must be ignored".to_string());
        db.record_read_only_tool_outcomes(replay)
            .expect("re-record");

        // Assert: the replay did not duplicate rows.
        let calls = db.get_tool_calls_for_chat(1).expect("calls");
        assert_eq!(calls.len(), 2);
        let read_call = calls
            .iter()
            .find(|call| call.tool_name == "read")
            .expect("read row");
        assert_eq!(read_call.state, ToolState::Succeeded);
        assert_eq!(read_call.tool_output.as_deref(), Some("file-content"));
        assert_eq!(
            read_call.started_at.as_deref(),
            Some("2024-01-01T00:00:01.000Z")
        );
        assert_eq!(
            read_call.finished_at.as_deref(),
            Some("2024-01-01T00:00:01.035Z")
        );
        let grep_call = calls
            .iter()
            .find(|call| call.tool_name == "grep")
            .expect("grep row");
        assert_eq!(grep_call.state, ToolState::Failed);
        assert_eq!(grep_call.error_kind.as_deref(), Some("not_found"));
        assert_eq!(
            grep_call.started_at.as_deref(),
            Some("2024-01-01T00:00:01.000Z")
        );
        assert_eq!(
            grep_call.finished_at.as_deref(),
            Some("2024-01-01T00:00:01.012Z")
        );
        assert_eq!(
            grep_call.error_message.as_deref(),
            Some("File not found: x")
        );
        let class: String = db
            .get_conn()
            .expect("conn")
            .query_row(
                "SELECT idempotency_class FROM tool_calls WHERE turn_id = 'turn-1' AND id = 'call-read-1'",
                [],
                |row| row.get(0),
            )
            .expect("class");
        assert_eq!(class, "read_only");
    }

    #[test]
    fn read_only_replay_rejects_input_hash_mismatch_and_rolls_back_batch() {
        // Arrange
        let (db, _dir) = ledger_test_db();
        db.record_read_only_tool_outcomes(vec![read_only_outcome(
            "call-1",
            "read",
            r#"{"path":"a.txt"}"#,
            "hash-a",
        )])
        .expect("first record");

        // Act: the first fresh row in this batch must roll back when the
        // following duplicate call ID carries a different original input.
        let error = db
            .record_read_only_tool_outcomes(vec![
                read_only_outcome("call-new", "read", "{}", "hash-new"),
                read_only_outcome("call-1", "read", "{}", "hash-b"),
            ])
            .expect_err("mismatched replay must conflict");

        // Assert
        assert!(matches!(error, StorageError::ToolInputConflict { .. }));
        let conn = db.get_conn().expect("conn");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM tool_calls", [], |row| row.get(0))
            .expect("count");
        assert_eq!(count, 1, "the whole block must roll back");
    }

    #[test]
    fn read_only_replay_rejects_tool_name_mismatch() {
        // Arrange
        let (db, _dir) = ledger_test_db();
        db.record_read_only_tool_outcomes(vec![read_only_outcome(
            "call-1", "read", "{}", "hash-1",
        )])
        .expect("first record");

        // Act
        let error = db
            .record_read_only_tool_outcomes(vec![read_only_outcome(
                "call-1", "grep", "{}", "hash-1",
            )])
            .expect_err("tool name change must conflict");

        // Assert
        assert!(matches!(error, StorageError::Conflict(_)));
    }

    #[test]
    fn read_only_replay_rejects_non_read_only_existing_class() {
        // Arrange
        let (db, _dir) = ledger_test_db();
        db.record_read_only_tool_outcomes(vec![read_only_outcome(
            "call-1", "read", "{}", "hash-1",
        )])
        .expect("first record");
        db.get_conn()
            .expect("conn")
            .execute(
                "UPDATE tool_calls SET idempotency_class = 'idempotent' WHERE turn_id = 'turn-1' AND id = 'call-1'",
                [],
            )
            .expect("change class");

        // Act
        let error = db
            .record_read_only_tool_outcomes(vec![read_only_outcome(
                "call-1", "read", "{}", "hash-1",
            )])
            .expect_err("idempotency class change must conflict");

        // Assert
        assert!(matches!(error, StorageError::Conflict(_)));
    }

    #[test]
    fn claim_blocks_failed_tool_call() {
        // Arrange
        let (db, _dir) = ledger_test_db();
        db.claim_tool_execution(claim_params(
            "turn-1",
            "call-1",
            "hash-1",
            IdempotencyClass::NonIdempotent,
            None,
        ))
        .expect("claim");
        db.record_tool_failure("turn-1", "call-1", "tool_error", "boom")
            .expect("record failure");

        // Act
        let outcome = db
            .claim_tool_execution(claim_params(
                "turn-1",
                "call-1",
                "hash-1",
                IdempotencyClass::NonIdempotent,
                None,
            ))
            .expect("re-claim");

        // Assert: failed Tools are never auto-retried.
        assert_eq!(
            outcome,
            ClaimOutcome::Blocked {
                state: ToolState::Failed
            }
        );
    }

    #[test]
    fn record_success_rejects_non_running_state() {
        // Arrange
        let (db, _dir) = ledger_test_db();
        db.claim_tool_execution(claim_params(
            "turn-1",
            "call-1",
            "hash-1",
            IdempotencyClass::NonIdempotent,
            None,
        ))
        .expect("claim");
        db.record_tool_success("turn-1", "call-1", "first")
            .expect("first success");

        // Act: a second success on an already-succeeded row is rejected.
        let error = db
            .record_tool_success("turn-1", "call-1", "second")
            .expect_err("transition rejected");

        // Assert: no partial commit — the stored output stays as the first.
        assert!(matches!(error, StorageError::Conflict(_)));
        assert_eq!(
            row_output(&db, "turn-1", "call-1").as_deref(),
            Some("first")
        );
    }

    #[test]
    fn record_failure_clears_error_fields_on_subsequent_success_path() {
        // Asserts that `record_tool_success` clears any stale `error_kind` /
        // `error_message`. A claimed `running` row has stale error fields
        // forced in, then a success is recorded.
        // Arrange
        let (db, _dir) = ledger_test_db();
        db.claim_tool_execution(claim_params(
            "turn-1",
            "call-1",
            "hash-1",
            IdempotencyClass::ReadOnly,
            None,
        ))
        .expect("claim");
        // Force stale error fields while the row is still `running`.
        {
            let conn = db.get_conn().expect("conn");
            conn.execute(
                "UPDATE tool_calls SET error_kind = 'stale', error_message = 'stale-msg' WHERE turn_id = ?1 AND id = ?2",
                params!["turn-1", "call-1"],
            )
            .expect("force error fields");
        }

        // Act: record success from the running state.
        db.record_tool_success("turn-1", "call-1", "ok")
            .expect("success");

        // Assert: error fields cleared.
        let conn = db.get_conn().expect("conn");
        let (error_kind, error_message): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT error_kind, error_message FROM tool_calls WHERE turn_id = ?1 AND id = ?2",
                params!["turn-1", "call-1"],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("row");
        assert!(error_kind.is_none());
        assert!(error_message.is_none());
    }

    #[test]
    fn recover_running_marks_non_idempotent_tool_uncertain() {
        // Arrange
        let (db, _dir) = ledger_test_db();
        db.claim_tool_execution(claim_params(
            "turn-1",
            "call-1",
            "hash-1",
            IdempotencyClass::NonIdempotent,
            None,
        ))
        .expect("claim");
        // Row is now running (crash mid-execution).

        // Act
        let recovered = db.recover_running_tools().expect("recover");

        // Assert
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].recovered_to, ToolState::Uncertain);
        assert_eq!(row_state(&db, "turn-1", "call-1"), ToolState::Uncertain);
    }

    #[test]
    fn recover_running_marks_read_only_tool_uncertain() {
        // Arrange: a read-only Tool crashed mid-execution.
        let (db, _dir) = ledger_test_db();
        db.claim_tool_execution(claim_params(
            "turn-1",
            "call-1",
            "hash-1",
            IdempotencyClass::ReadOnly,
            None,
        ))
        .expect("claim");

        // Act
        let recovered = db.recover_running_tools().expect("recover");

        // Assert: a read-only Tool is uncertain because its owning Turn is not
        // resumed.
        assert_eq!(recovered[0].recovered_to, ToolState::Uncertain);
        assert_eq!(row_state(&db, "turn-1", "call-1"), ToolState::Uncertain);
    }

    #[test]
    fn recover_running_marks_idempotent_tool_with_key_uncertain() {
        // Arrange: an idempotent Tool with a dedup key crashed mid-execution.
        let (db, _dir) = ledger_test_db();
        db.claim_tool_execution(claim_params(
            "turn-1",
            "call-1",
            "hash-1",
            IdempotencyClass::Idempotent,
            Some("key-1"),
        ))
        .expect("claim");

        // Act
        let recovered = db.recover_running_tools().expect("recover");

        // Assert: idempotent classification does not reset to pending because the
        // owning Turn is not resumed.
        assert_eq!(recovered[0].recovered_to, ToolState::Uncertain);
    }

    #[test]
    fn recover_running_marks_idempotent_tool_without_key_uncertain() {
        // Arrange: idempotent class but no key — cannot deduplicate, so stop.
        let (db, _dir) = ledger_test_db();
        db.claim_tool_execution(claim_params(
            "turn-1",
            "call-1",
            "hash-1",
            IdempotencyClass::Idempotent,
            None,
        ))
        .expect("claim");

        // Act
        let recovered = db.recover_running_tools().expect("recover");

        // Assert
        assert_eq!(recovered[0].recovered_to, ToolState::Uncertain);
    }

    #[test]
    fn claim_blocks_uncertain_read_only_tool() {
        // Arrange: crash left the read-only Tool uncertain.
        let (db, _dir) = ledger_test_db();
        db.claim_tool_execution(claim_params(
            "turn-1",
            "call-1",
            "hash-1",
            IdempotencyClass::ReadOnly,
            None,
        ))
        .expect("claim");
        db.recover_running_tools().expect("recover to uncertain");

        // Act: re-claim with the same input.
        let outcome = db
            .claim_tool_execution(claim_params(
                "turn-1",
                "call-1",
                "hash-1",
                IdempotencyClass::ReadOnly,
                None,
            ))
            .expect("re-claim");

        // Assert: blocked — an uncertain Tool is never retried since the owning
        // Turn is not resumed.
        assert_eq!(
            outcome,
            ClaimOutcome::Blocked {
                state: ToolState::Uncertain
            }
        );
    }

    #[test]
    fn claim_does_not_retry_uncertain_non_idempotent_tool() {
        // Arrange
        let (db, _dir) = ledger_test_db();
        db.claim_tool_execution(claim_params(
            "turn-1",
            "call-1",
            "hash-1",
            IdempotencyClass::NonIdempotent,
            None,
        ))
        .expect("claim");
        db.recover_running_tools().expect("recover to uncertain");

        // Act
        let outcome = db
            .claim_tool_execution(claim_params(
                "turn-1",
                "call-1",
                "hash-1",
                IdempotencyClass::NonIdempotent,
                None,
            ))
            .expect("re-claim");

        // Assert: blocked — non-idempotent Tools are never auto-retried.
        assert_eq!(
            outcome,
            ClaimOutcome::Blocked {
                state: ToolState::Uncertain
            }
        );
    }

    #[test]
    fn claim_rejects_idempotency_class_change_on_existing_row() {
        // Arrange: a non-idempotent Tool claimed and then left uncertain by
        // recovery.
        let (db, _dir) = ledger_test_db();
        db.claim_tool_execution(claim_params(
            "turn-1",
            "call-1",
            "hash-1",
            IdempotencyClass::NonIdempotent,
            None,
        ))
        .expect("initial claim");
        db.recover_running_tools().expect("recover to uncertain");

        // Act: re-claim relaxing the classification to read_only. The ledger
        // must reject this — a caller must not upgrade a non-idempotent Tool
        // into a retryable class to force a second execution.
        let result = db.claim_tool_execution(claim_params(
            "turn-1",
            "call-1",
            "hash-1",
            IdempotencyClass::ReadOnly,
            None,
        ));

        // Assert
        assert!(
            matches!(result, Err(StorageError::Conflict(_))),
            "class change must be rejected, got: {result:?}"
        );
    }

    #[test]
    fn claim_advances_pending_row_to_running() {
        // Arrange: a pending row left by a crash before execution started.
        let (db, _dir) = ledger_test_db();
        db.claim_tool_execution(claim_params(
            "turn-1",
            "call-1",
            "hash-1",
            IdempotencyClass::NonIdempotent,
            None,
        ))
        .expect("claim");
        {
            let conn = db.get_conn().expect("conn");
            conn.execute(
                "UPDATE tool_calls SET state = 'pending', started_at = NULL WHERE turn_id = ?1 AND id = ?2",
                params!["turn-1", "call-1"],
            )
            .expect("reset to pending");
        }

        // Act
        let outcome = db
            .claim_tool_execution(claim_params(
                "turn-1",
                "call-1",
                "hash-1",
                IdempotencyClass::NonIdempotent,
                None,
            ))
            .expect("re-claim");

        // Assert
        assert_eq!(outcome, ClaimOutcome::Acquired);
        assert_eq!(row_state(&db, "turn-1", "call-1"), ToolState::Running);
    }

    #[test]
    fn canonical_tool_input_includes_tool_name_and_sorted_arguments() {
        // Arrange: arguments with keys in non-sorted insertion order.
        let args = serde_json::json!({"b": 2, "a": 1});

        // Act
        let canonical = canonical_tool_input("shell", &args);

        // Assert: tool name prefixes; object keys are sorted by serde_json.
        assert_eq!(canonical, r#"shell:{"a":1,"b":2}"#);
    }

    #[test]
    fn input_hash_is_stable_for_equal_canonical_input() {
        // Arrange
        let left = canonical_tool_input("shell", &serde_json::json!({"a": 1, "b": 2}));
        let right = canonical_tool_input("shell", &serde_json::json!({"b": 2, "a": 1}));

        // Act & Assert: different insertion order, same hash.
        assert_eq!(input_hash(&left), input_hash(&right));
        assert_ne!(input_hash(&left), input_hash("shell:{}"));
    }

    #[test]
    fn unique_index_prevents_duplicate_turn_and_call_id_on_raw_insert() {
        // Arrange: the partial UNIQUE(turn_id, id) index is the DB-level guard
        // behind claim's deduplication. Verify it rejects a manual duplicate.
        let (db, _dir) = ledger_test_db();
        db.claim_tool_execution(claim_params(
            "turn-1",
            "call-1",
            "hash-1",
            IdempotencyClass::NonIdempotent,
            None,
        ))
        .expect("claim");

        // Act: bypass the ledger and insert a second row with the same key.
        let conn = db.get_conn().expect("conn");
        let result = conn.execute(
            "INSERT INTO tool_calls (id, chat_id, message_id, tool_name, tool_input, timestamp, turn_id, state)
             VALUES ('call-1', 1, 'm-1', 'shell', '{}', '2024-01-01T00:00:00Z', 'turn-1', 'pending')",
            [],
        );

        // Assert
        assert!(
            result.is_err(),
            "UNIQUE(turn_id, id) must reject the duplicate"
        );
    }
}
