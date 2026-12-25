//! スキーマ定義・マイグレーション。

use rusqlite::{Connection, OptionalExtension, params};

use egopulse_core::error::StorageError;

/// 現在のスキーマバージョン。
///
/// スキーマを変更する際はこの値をインクリメントし、
/// `run_migrations` に対応する `if version < N` ブロックを追加する。
pub(super) const SCHEMA_VERSION: i64 = 30;

/// `db_meta` に格納されたスキーマバージョンを読み取る。
///
/// テーブルが存在しない場合またはバージョン未設定なら `0` を返す。この読み取りは
/// forward-version guard より前にDDL/DMLを実行しない。
fn schema_version(conn: &Connection) -> Result<i64, StorageError> {
    let has_db_meta: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'db_meta')",
        [],
        |row| row.get(0),
    )?;
    if !has_db_meta {
        return Ok(0);
    }
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM db_meta WHERE key = 'schema_version'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw.and_then(|s| s.parse::<i64>().ok()).unwrap_or(0))
}

/// Creates the schema metadata table after the forward-version guard has run.
fn ensure_schema_meta(conn: &Connection) -> Result<(), StorageError> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS db_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        )",
        [],
    )?;
    Ok(())
}

/// スキーマバージョンを更新し、`schema_migrations` に適用履歴を記録する。
fn set_schema_version(conn: &Connection, version: i64, note: &str) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO db_meta(key, value) VALUES('schema_version', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![version.to_string()],
    )?;
    conn.execute(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            applied_at TEXT NOT NULL,
            note TEXT
        )",
        [],
    )?;
    conn.execute(
        "INSERT OR REPLACE INTO schema_migrations(version, applied_at, note)
         VALUES(?1, ?2, ?3)",
        params![version, chrono::Utc::now().to_rfc3339(), note],
    )?;
    Ok(())
}

/// Transaction 内でスキーマバージョンを更新する。
fn set_schema_version_in_tx(
    tx: &rusqlite::Transaction,
    version: i64,
    note: &str,
) -> Result<(), StorageError> {
    tx.execute(
        "INSERT INTO db_meta(key, value) VALUES('schema_version', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![version.to_string()],
    )?;
    tx.execute(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            applied_at TEXT NOT NULL,
            note TEXT
        )",
        [],
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO schema_migrations(version, applied_at, note)
         VALUES(?1, ?2, ?3)",
        params![version, chrono::Utc::now().to_rfc3339(), note],
    )?;
    Ok(())
}

/// Adds a column to `table` only when it is not already present.
///
/// Migrations must be safe to re-run after a version rollback (the test
/// suite does this), so every `ALTER TABLE ADD COLUMN` is guarded by a
/// `pragma_table_info` existence check.
fn add_column_if_missing(
    conn: &Connection,
    table: &str,
    column: &str,
    type_def: &str,
) -> Result<(), StorageError> {
    let exists: bool = {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let names: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?;
        names.iter().any(|name| name == column)
    };
    if !exists {
        conn.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {type_def}"
        ))?
    }
    Ok(())
}

/// Recovery ledger shared by the primary and secret databases.
///
/// One row per failed run that was planned for recovery. The failed result
/// itself stays in its own ledger (`turn_runs` / `pulse_runs`); this table
/// records only the recovery decision and what became of it.
const RECOVERIES_DDL: &str = "
    CREATE TABLE IF NOT EXISTS recoveries (
        recovery_id TEXT PRIMARY KEY,
        source_kind TEXT NOT NULL CHECK (source_kind IN ('turn', 'pulse')),
        failed_run_id TEXT NOT NULL,
        chain_id TEXT NOT NULL,
        attempt INTEGER NOT NULL CHECK (attempt >= 2),
        failure_class TEXT NOT NULL
            CHECK (failure_class IN ('transient', 'malformed', 'interrupted')),
        state TEXT NOT NULL
            CHECK (state IN ('pending', 'dispatched', 'superseded', 'abandoned')),
        due_at TEXT NOT NULL,
        recovery_run_id TEXT,
        closed_reason TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        UNIQUE (source_kind, failed_run_id),
        UNIQUE (source_kind, recovery_run_id),
        CHECK ((state = 'dispatched') = (recovery_run_id IS NOT NULL)),
        CHECK ((state IN ('superseded', 'abandoned')) = (closed_reason IS NOT NULL))
    );
    CREATE INDEX IF NOT EXISTS idx_recoveries_pending
        ON recoveries(due_at) WHERE state = 'pending';
    CREATE INDEX IF NOT EXISTS idx_recoveries_chain
        ON recoveries(chain_id);
";

/// External-content FTS5 index and sync triggers for the memory tables.
const EPISODE_FTS_DDL: &str = "
    CREATE VIRTUAL TABLE IF NOT EXISTS episode_events_fts USING fts5(
        title,
        body_md,
        content='episode_events',
        content_rowid='rowid',
        tokenize='trigram'
    );

    CREATE TRIGGER IF NOT EXISTS episode_events_ai AFTER INSERT ON episode_events BEGIN
        INSERT INTO episode_events_fts(rowid, title, body_md)
        VALUES (new.rowid, new.title, new.body_md);
    END;

    CREATE TRIGGER IF NOT EXISTS episode_events_ad AFTER DELETE ON episode_events BEGIN
        INSERT INTO episode_events_fts(episode_events_fts, rowid, title, body_md)
        VALUES ('delete', old.rowid, old.title, old.body_md);
    END;

    CREATE TRIGGER IF NOT EXISTS episode_events_au
    AFTER UPDATE OF title, body_md ON episode_events BEGIN
        INSERT INTO episode_events_fts(episode_events_fts, rowid, title, body_md)
        VALUES ('delete', old.rowid, old.title, old.body_md);
        INSERT INTO episode_events_fts(rowid, title, body_md)
        VALUES (new.rowid, new.title, new.body_md);
    END;

    INSERT INTO episode_events_fts(episode_events_fts) VALUES('rebuild');

    CREATE VIRTUAL TABLE IF NOT EXISTS episode_rollups_fts USING fts5(
        summary_md,
        content='episode_rollups',
        content_rowid='rowid',
        tokenize='trigram'
    );

    CREATE TRIGGER IF NOT EXISTS episode_rollups_ai AFTER INSERT ON episode_rollups BEGIN
        INSERT INTO episode_rollups_fts(rowid, summary_md)
        VALUES (new.rowid, new.summary_md);
    END;

    CREATE TRIGGER IF NOT EXISTS episode_rollups_ad AFTER DELETE ON episode_rollups BEGIN
        INSERT INTO episode_rollups_fts(episode_rollups_fts, rowid, summary_md)
        VALUES ('delete', old.rowid, old.summary_md);
    END;

    CREATE TRIGGER IF NOT EXISTS episode_rollups_au
    AFTER UPDATE OF summary_md ON episode_rollups BEGIN
        INSERT INTO episode_rollups_fts(episode_rollups_fts, rowid, summary_md)
        VALUES ('delete', old.rowid, old.summary_md);
        INSERT INTO episode_rollups_fts(rowid, summary_md)
        VALUES (new.rowid, new.summary_md);
    END;

    INSERT INTO episode_rollups_fts(episode_rollups_fts) VALUES('rebuild');
";

/// External-content FTS5 index and sync triggers for conversation messages.
///
/// Shared by both databases. Only conversational rows are indexed; system
/// events, tool payloads, and agent-to-agent traffic stay out of the index.
/// Tool results are stored as assistant messages and are told apart only by
/// their `parent_message_id`.
/// Updates use one trigger because SQLite does not define the firing order of
/// separate triggers, and the old entry must be removed before the new one is
/// added.
const MESSAGES_FTS_DDL: &str = "
    CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
        content,
        content='messages',
        content_rowid='rowid',
        tokenize='trigram'
    );

    CREATE TRIGGER IF NOT EXISTS messages_ai
    AFTER INSERT ON messages
    WHEN new.message_kind = 'message' AND new.sender_kind IN ('user', 'assistant')
        AND new.parent_message_id IS NULL
    BEGIN
        INSERT INTO messages_fts(rowid, content) VALUES (new.rowid, new.content);
    END;

    CREATE TRIGGER IF NOT EXISTS messages_ad
    AFTER DELETE ON messages
    WHEN old.message_kind = 'message' AND old.sender_kind IN ('user', 'assistant')
        AND old.parent_message_id IS NULL
    BEGIN
        INSERT INTO messages_fts(messages_fts, rowid, content)
        VALUES ('delete', old.rowid, old.content);
    END;

    CREATE TRIGGER IF NOT EXISTS messages_au
    AFTER UPDATE OF content, message_kind, sender_kind, parent_message_id ON messages
    BEGIN
        INSERT INTO messages_fts(messages_fts, rowid, content)
        SELECT 'delete', old.rowid, old.content
        WHERE old.message_kind = 'message' AND old.sender_kind IN ('user', 'assistant')
          AND old.parent_message_id IS NULL;
        INSERT INTO messages_fts(rowid, content)
        SELECT new.rowid, new.content
        WHERE new.message_kind = 'message' AND new.sender_kind IN ('user', 'assistant')
          AND new.parent_message_id IS NULL;
    END;

    INSERT INTO messages_fts(messages_fts) VALUES('delete-all');
    INSERT INTO messages_fts(rowid, content)
    SELECT rowid, content FROM messages
    WHERE message_kind = 'message' AND sender_kind IN ('user', 'assistant')
      AND parent_message_id IS NULL;
";

/// 未適用のマイグレーションを逐次実行する。
pub(super) fn run_migrations(conn: &Connection) -> Result<(), StorageError> {
    let mut version = schema_version(conn)?;

    if version > SCHEMA_VERSION {
        return Err(StorageError::UnsupportedSchemaVersion {
            database: "normal",
            found: version,
            supported: SCHEMA_VERSION,
        });
    }
    ensure_schema_meta(conn)?;

    if version < SCHEMA_VERSION {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS chats (
                chat_id INTEGER PRIMARY KEY,
                chat_title TEXT,
                chat_type TEXT NOT NULL DEFAULT 'private',
                last_message_time TEXT NOT NULL,
                channel TEXT,
                external_chat_id TEXT,
                agent_id TEXT NOT NULL DEFAULT 'default'
            );

            CREATE UNIQUE INDEX IF NOT EXISTS idx_chats_channel_external_chat_id
                ON chats(channel, external_chat_id);

            CREATE TABLE IF NOT EXISTS messages (
                id TEXT NOT NULL,
                chat_id INTEGER NOT NULL,
                sender_name TEXT NOT NULL,
                content TEXT NOT NULL,
                is_from_bot INTEGER NOT NULL DEFAULT 0,
                timestamp TEXT NOT NULL,
                message_kind TEXT NOT NULL DEFAULT 'message',
                sender_agent_id TEXT,
                recipient_agent_id TEXT,
                PRIMARY KEY (id, chat_id)
            );

            CREATE INDEX IF NOT EXISTS idx_messages_chat_timestamp
                ON messages(chat_id, timestamp);

            CREATE TABLE IF NOT EXISTS sessions (
                chat_id INTEGER PRIMARY KEY,
                messages_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS tool_calls (
                id TEXT NOT NULL,
                chat_id INTEGER NOT NULL,
                message_id TEXT NOT NULL,
                tool_name TEXT NOT NULL,
                tool_input TEXT NOT NULL,
                tool_output TEXT,
                timestamp TEXT NOT NULL,
                PRIMARY KEY (id, chat_id, message_id),
                FOREIGN KEY (chat_id) REFERENCES chats(chat_id)
            );

            CREATE INDEX IF NOT EXISTS idx_tool_calls_chat_id
                ON tool_calls(chat_id);

            CREATE INDEX IF NOT EXISTS idx_tool_calls_chat_message_id
                ON tool_calls(chat_id, message_id);

            CREATE TABLE IF NOT EXISTS llm_usage_logs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                chat_id INTEGER NOT NULL,
                caller_channel TEXT NOT NULL,
                provider TEXT NOT NULL,
                model TEXT NOT NULL,
                input_tokens INTEGER NOT NULL,
                output_tokens INTEGER NOT NULL,
                total_tokens INTEGER NOT NULL,
                request_kind TEXT NOT NULL DEFAULT 'agent_loop',
                created_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_llm_usage_chat_created
                ON llm_usage_logs(chat_id, created_at);

            CREATE INDEX IF NOT EXISTS idx_llm_usage_created
                ON llm_usage_logs(created_at);

            CREATE TABLE IF NOT EXISTS sleep_runs (
                id                  TEXT PRIMARY KEY,
                agent_id            TEXT NOT NULL,
                status              TEXT NOT NULL,
                trigger_type        TEXT NOT NULL,
                started_at          TEXT NOT NULL,
                finished_at         TEXT,
                source_chats_json   TEXT NOT NULL DEFAULT '[]',
                source_digest_md    TEXT,
                input_tokens        INTEGER NOT NULL DEFAULT 0,
                output_tokens       INTEGER NOT NULL DEFAULT 0,
                total_tokens        INTEGER NOT NULL DEFAULT 0,
                error_message       TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_sleep_runs_agent_started
                ON sleep_runs(agent_id, started_at);

            CREATE INDEX IF NOT EXISTS idx_sleep_runs_agent_status
                ON sleep_runs(agent_id, status);

            CREATE TABLE IF NOT EXISTS memory_snapshots (
                id              TEXT PRIMARY KEY,
                run_id          TEXT NOT NULL,
                agent_id        TEXT NOT NULL,
                file            TEXT NOT NULL,
                content_before  TEXT NOT NULL,
                content_after   TEXT NOT NULL,
                created_at      TEXT NOT NULL,
                UNIQUE (run_id, file),
                FOREIGN KEY (run_id) REFERENCES sleep_runs(id) ON DELETE CASCADE,
                CHECK (file IN ('episodic', 'semantic', 'prospective'))
            );

            CREATE INDEX IF NOT EXISTS idx_memory_snapshots_run_id
                ON memory_snapshots(run_id);

            CREATE INDEX IF NOT EXISTS idx_memory_snapshots_agent_created
                ON memory_snapshots(agent_id, created_at);

            CREATE TABLE IF NOT EXISTS pulse_runs (
                id            TEXT PRIMARY KEY,
                agent_id      TEXT NOT NULL,
                intention_id  TEXT NOT NULL,
                due_key       TEXT NOT NULL,
                chat_id       INTEGER,
                message_id    TEXT,
                status        TEXT NOT NULL,
                started_at    TEXT NOT NULL,
                finished_at   TEXT,
                output_kind   TEXT,
                output_text   TEXT,
                error_message TEXT
            );

            CREATE UNIQUE INDEX IF NOT EXISTS idx_pulse_runs_due
                ON pulse_runs(agent_id, intention_id, due_key);

            CREATE INDEX IF NOT EXISTS idx_pulse_runs_agent_started
                ON pulse_runs(agent_id, started_at);

            CREATE INDEX IF NOT EXISTS idx_pulse_runs_chat_id
                ON pulse_runs(chat_id);

            CREATE TABLE IF NOT EXISTS sleep_run_steps (
                sleep_run_id    TEXT NOT NULL,
                step_name       TEXT NOT NULL CHECK (step_name IN ('event_extraction', 'episodic_update', 'semantic_update', 'prospective_update')),
                status          TEXT NOT NULL CHECK (status IN ('pending', 'running', 'success', 'failed', 'skipped')),
                started_at      TEXT,
                finished_at     TEXT,
                input_tokens    INTEGER NOT NULL DEFAULT 0,
                output_tokens   INTEGER NOT NULL DEFAULT 0,
                error_message   TEXT,
                metadata_json   TEXT,
                PRIMARY KEY (sleep_run_id, step_name),
                FOREIGN KEY (sleep_run_id) REFERENCES sleep_runs(id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_sleep_run_steps_step_status
                ON sleep_run_steps(step_name, status, started_at);",
        )?;
        set_schema_version(
            conn,
            1,
            "full schema: chats, messages, sessions, tool_calls, llm_usage_logs, sleep_runs, memory_snapshots, pulse_runs",
        )?;
        version = 1;
    }

    if version < 2 {
        conn.execute_batch(
            "UPDATE chats
             SET external_chat_id = external_chat_id || ':agent:default'
             WHERE external_chat_id NOT LIKE '%:agent:%'
               AND channel NOT IN ('discord')
               AND chat_type != 'channel_log'",
        )?;
        set_schema_version(
            conn,
            2,
            "append :agent:default to session keys without :agent: segment",
        )?;
        version = 2;
    }

    if version < 3 {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS episode_events (
                id               TEXT PRIMARY KEY,
                agent_id         TEXT NOT NULL,
                experienced_at   TEXT NOT NULL,
                encoded_at       TEXT NOT NULL,
                kind             TEXT NOT NULL,
                title            TEXT NOT NULL,
                body_md          TEXT NOT NULL,
                ripple_strength  INTEGER NOT NULL DEFAULT 3,
                certainty        TEXT NOT NULL DEFAULT 'stated',
                sleep_run_id     TEXT NOT NULL,
                source_refs_json TEXT,
                created_at       TEXT NOT NULL,
                updated_at       TEXT NOT NULL,
                CHECK (kind IN (
                    'self', 'relationship', 'world', 'feat',
                    'anomaly', 'decision', 'insight', 'rhythm'
                )),
                CHECK (ripple_strength BETWEEN 1 AND 5),
                CHECK (certainty IN ('stated', 'derived', 'tentative'))
            );

            CREATE INDEX IF NOT EXISTS idx_episode_events_agent_experienced
                ON episode_events(agent_id, experienced_at);

            CREATE INDEX IF NOT EXISTS idx_episode_events_agent_kind_experienced
                ON episode_events(agent_id, kind, experienced_at);

            CREATE INDEX IF NOT EXISTS idx_episode_events_agent_ripple_experienced
                ON episode_events(agent_id, ripple_strength, experienced_at);

            CREATE INDEX IF NOT EXISTS idx_episode_events_sleep_run
                ON episode_events(sleep_run_id);",
        )?;
        set_schema_version(conn, 3, "add episode_events table")?;
        version = 3;
    }

    if version < 4 {
        let tx = conn.unchecked_transaction()?;
        // NOTE: we must NOT issue UPDATEs on the old table before recreating it,
        // because the existing CHECK constraint only allows
        // ('observed','inferred','uncertain').  Mapping happens in the SELECT below.
        tx.execute_batch(
            "CREATE TABLE episode_events_v4 (
                 id               TEXT PRIMARY KEY,
                 agent_id         TEXT NOT NULL,
                 experienced_at   TEXT NOT NULL,
                 encoded_at       TEXT NOT NULL,
                 kind             TEXT NOT NULL,
                 title            TEXT NOT NULL,
                 body_md          TEXT NOT NULL,
                 ripple_strength  INTEGER NOT NULL DEFAULT 3,
                 certainty        TEXT NOT NULL DEFAULT 'stated',
                 sleep_run_id     TEXT NOT NULL,
                 source_refs_json TEXT,
                 created_at       TEXT NOT NULL,
                 updated_at       TEXT NOT NULL,
                 CHECK (kind IN (
                     'self', 'relationship', 'world', 'feat',
                     'anomaly', 'decision', 'insight', 'rhythm'
                 )),
                 CHECK (ripple_strength BETWEEN 1 AND 5),
                 CHECK (certainty IN ('stated', 'derived', 'tentative'))
             );

             INSERT INTO episode_events_v4
                 SELECT
                     id,
                     agent_id,
                     experienced_at,
                     encoded_at,
                     kind,
                     title,
                     body_md,
                     ripple_strength,
                     CASE certainty
                         WHEN 'observed'  THEN 'stated'
                         WHEN 'inferred'  THEN 'derived'
                         WHEN 'uncertain' THEN 'tentative'
                         ELSE certainty
                     END,
                     sleep_run_id,
                     source_refs_json,
                     created_at,
                     updated_at
                 FROM episode_events;

             DROP TABLE episode_events;
             ALTER TABLE episode_events_v4 RENAME TO episode_events;

             CREATE INDEX IF NOT EXISTS idx_episode_events_agent_experienced
                 ON episode_events(agent_id, experienced_at);
             CREATE INDEX IF NOT EXISTS idx_episode_events_agent_kind_experienced
                 ON episode_events(agent_id, kind, experienced_at);
             CREATE INDEX IF NOT EXISTS idx_episode_events_agent_ripple_experienced
                 ON episode_events(agent_id, ripple_strength, experienced_at);
             CREATE INDEX IF NOT EXISTS idx_episode_events_sleep_run
                 ON episode_events(sleep_run_id);",
        )?;
        set_schema_version_in_tx(
            &tx,
            4,
            "rename certainty values: observed→stated, inferred→derived, uncertain→tentative",
        )?;
        tx.commit()?;
        version = 4;
    }

    if version < 5 {
        let tx = conn.unchecked_transaction()?;

        let needs_migration: bool = tx
            .query_row(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('messages') WHERE name = 'is_from_bot'",
                [],
                |row| row.get(0),
            )
            .unwrap_or(false);

        if needs_migration {
            tx.execute_batch(
                "CREATE TABLE messages_v5 (
                    id TEXT NOT NULL,
                    chat_id INTEGER NOT NULL,
                    sender_id TEXT NOT NULL,
                    content TEXT NOT NULL,
                    sender_kind TEXT NOT NULL,
                    timestamp TEXT NOT NULL,
                    message_kind TEXT NOT NULL DEFAULT 'message',
                    recipient_agent_id TEXT,
                    PRIMARY KEY (id, chat_id)
                );",
            )?;

            {
                struct V4Row {
                    id: String,
                    chat_id: i64,
                    sender_name: String,
                    content: String,
                    is_from_bot: i32,
                    timestamp: String,
                    message_kind: String,
                    sender_agent_id: Option<String>,
                    recipient_agent_id: Option<String>,
                }

                let mut stmt = tx.prepare(
                    "SELECT id, chat_id, sender_name, content, is_from_bot,
                            timestamp, message_kind, sender_agent_id, recipient_agent_id
                     FROM messages",
                )?;
                let rows: Vec<V4Row> = stmt
                    .query_map([], |row| {
                        Ok(V4Row {
                            id: row.get::<_, String>(0)?,
                            chat_id: row.get::<_, i64>(1)?,
                            sender_name: row.get::<_, String>(2)?,
                            content: row.get::<_, String>(3)?,
                            is_from_bot: row.get::<_, i32>(4)?,
                            timestamp: row.get::<_, String>(5)?,
                            message_kind: row.get::<_, String>(6)?,
                            sender_agent_id: row.get::<_, Option<String>>(7)?,
                            recipient_agent_id: row.get::<_, Option<String>>(8)?,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?;

                for row in &rows {
                    let (sender_id, sender_kind) =
                        if row.is_from_bot != 0 && row.message_kind == "system_event" {
                            ("system".to_string(), "system")
                        } else if row.is_from_bot != 0 && row.message_kind == "agent_send" {
                            (
                                row.sender_agent_id
                                    .clone()
                                    .unwrap_or_else(|| row.sender_name.clone()),
                                "tool",
                            )
                        } else if row.is_from_bot != 0 && row.sender_agent_id.is_some() {
                            (row.sender_agent_id.clone().unwrap(), "assistant")
                        } else if row.is_from_bot != 0 {
                            (row.sender_name.clone(), "assistant")
                        } else {
                            (row.sender_name.clone(), "user")
                        };

                    tx.execute(
                        "INSERT INTO messages_v5
                            (id, chat_id, sender_id, content, sender_kind,
                             timestamp, message_kind, recipient_agent_id)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        params![
                            row.id,
                            row.chat_id,
                            sender_id,
                            row.content,
                            sender_kind,
                            row.timestamp,
                            row.message_kind,
                            row.recipient_agent_id,
                        ],
                    )?;
                }
            }

            tx.execute_batch("DROP TABLE messages;")?;
            tx.execute_batch("ALTER TABLE messages_v5 RENAME TO messages;")?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_messages_chat_timestamp
                    ON messages(chat_id, timestamp);",
            )?;
        }

        set_schema_version_in_tx(
            &tx,
            5,
            "replace sender_name/is_from_bot/sender_agent_id with sender_id/sender_kind",
        )?;
        tx.commit()?;
        version = 5;
    }

    if version < 6 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS episode_rollups (
                id                   TEXT PRIMARY KEY,
                agent_id             TEXT NOT NULL,
                granularity          TEXT NOT NULL,
                period_key           TEXT NOT NULL,
                period_start         TEXT NOT NULL,
                period_end_exclusive TEXT NOT NULL,
                summary_md           TEXT NOT NULL,
                max_ripple           INTEGER NOT NULL DEFAULT 3,
                event_count          INTEGER NOT NULL DEFAULT 0,
                generated_run_id     TEXT NOT NULL,
                created_at           TEXT NOT NULL,
                updated_at           TEXT NOT NULL,
                CHECK (granularity IN ('week', 'month')),
                CHECK (max_ripple BETWEEN 1 AND 5),
                UNIQUE(agent_id, granularity, period_key)
            );

            CREATE INDEX IF NOT EXISTS idx_episode_rollups_agent_period
                ON episode_rollups(agent_id, granularity, period_start);

            CREATE INDEX IF NOT EXISTS idx_episode_rollups_agent_ripple
                ON episode_rollups(agent_id, granularity, max_ripple, period_start);",
        )?;
        set_schema_version_in_tx(&tx, 6, "add episode_rollups table")?;
        tx.commit()?;
        version = 6;
    }

    if version < 7 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS sleep_run_steps (
                sleep_run_id    TEXT NOT NULL,
                step_name       TEXT NOT NULL CHECK (step_name IN ('event_extraction', 'episodic_update', 'semantic_update', 'prospective_update')),
                status          TEXT NOT NULL CHECK (status IN ('pending', 'running', 'success', 'failed', 'skipped')),
                started_at      TEXT,
                finished_at     TEXT,
                input_tokens    INTEGER NOT NULL DEFAULT 0,
                output_tokens   INTEGER NOT NULL DEFAULT 0,
                error_message   TEXT,
                metadata_json   TEXT,
                PRIMARY KEY (sleep_run_id, step_name),
                FOREIGN KEY (sleep_run_id) REFERENCES sleep_runs(id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_sleep_run_steps_step_status
                ON sleep_run_steps(step_name, status, started_at);",
        )?;
        set_schema_version_in_tx(
            &tx,
            7,
            "add sleep_run_steps table for per-step execution log",
        )?;
        tx.commit()?;
        version = 7;
    }

    if version < 8 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS sleep_step_checkpoints (
                agent_id     TEXT NOT NULL,
                step_name    TEXT NOT NULL,
                source_kind  TEXT NOT NULL,
                source_id    TEXT NOT NULL,
                cursor_at    TEXT NOT NULL,
                cursor_id    TEXT NOT NULL,
                updated_at   TEXT NOT NULL,
                PRIMARY KEY (agent_id, step_name, source_kind, source_id),
                CHECK (step_name IN ('event_extraction', 'semantic_update', 'prospective_update')),
                CHECK (source_kind IN ('messages', 'episode_events')),
                CHECK (
                    (step_name IN ('event_extraction', 'prospective_update') AND source_kind = 'messages')
                    OR (step_name = 'semantic_update' AND source_kind = 'episode_events')
                )
            );",
        )?;
        set_schema_version_in_tx(
            &tx,
            8,
            "add sleep_step_checkpoints for per-step cursor tracking",
        )?;
        tx.commit()?;
        version = 8;
    }

    if version < 9 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "CREATE TABLE memory_snapshots_v9 (
                id              TEXT PRIMARY KEY,
                run_id          TEXT NOT NULL,
                agent_id        TEXT NOT NULL,
                file            TEXT NOT NULL,
                content_before  TEXT NOT NULL,
                content_after   TEXT NOT NULL,
                created_at      TEXT NOT NULL,
                UNIQUE (run_id, file),
                FOREIGN KEY (run_id) REFERENCES sleep_runs(id) ON DELETE CASCADE,
                CHECK (file IN ('episodic', 'semantic', 'prospective'))
            );

            INSERT INTO memory_snapshots_v9
                SELECT
                    ms.id,
                    ms.run_id,
                    ms.agent_id,
                    ms.file,
                    ms.content_before,
                    ms.content_after,
                    ms.created_at
                FROM memory_snapshots ms
                JOIN sleep_runs sr ON sr.id = ms.run_id
                WHERE ms.file IN ('episodic', 'semantic', 'prospective')
                  AND NOT EXISTS (
                      SELECT 1
                      FROM memory_snapshots newer
                      WHERE newer.run_id = ms.run_id
                        AND newer.file = ms.file
                        AND (
                            newer.created_at > ms.created_at
                            OR (
                                newer.created_at = ms.created_at
                                AND newer.id > ms.id
                            )
                        )
                  );

            DROP TABLE memory_snapshots;
            ALTER TABLE memory_snapshots_v9 RENAME TO memory_snapshots;

            CREATE INDEX IF NOT EXISTS idx_memory_snapshots_run_id
                ON memory_snapshots(run_id);
            CREATE INDEX IF NOT EXISTS idx_memory_snapshots_agent_created
                ON memory_snapshots(agent_id, created_at);",
        )?;
        set_schema_version_in_tx(
            &tx,
            9,
            "enforce memory_snapshot uniqueness, FK, and file CHECK",
        )?;
        tx.commit()?;
        version = 9;
    }

    if version < 10 {
        let tx = conn.unchecked_transaction()?;
        // Idempotent: rollback tests re-run migrations on an already-current
        // schema, so only add the columns when they are still missing.
        let needs_columns = {
            let mut stmt = tx.prepare("PRAGMA table_info(llm_usage_logs)")?;
            let names: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<Result<Vec<_>, _>>()?;
            !names.iter().any(|name| name == "estimated_tokens")
        };
        if needs_columns {
            // Existing rows keep DEFAULT 0 and are excluded from calibration
            // rebuild by the `estimated_tokens > 0` filter, preserving
            // usage/cost history.
            tx.execute_batch(
                "ALTER TABLE llm_usage_logs ADD COLUMN estimated_tokens INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE llm_usage_logs ADD COLUMN has_tools INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        set_schema_version_in_tx(
            &tx,
            10,
            "add estimated_tokens and has_tools to llm_usage_logs for calibration rebuild",
        )?;
        tx.commit()?;
        version = 10;
    }

    if version < 11 {
        conn.execute_batch("CREATE INDEX IF NOT EXISTS idx_chats_agent_id ON chats(agent_id)")?;
        set_schema_version(
            conn,
            11,
            "add index on chats(agent_id) for sleep pending-message queries",
        )?;
        version = 11;
    }

    if version < 12 {
        let tx = conn.unchecked_transaction()?;

        // --- chats: integer revision CAS + per-chat message sequence ------
        add_column_if_missing(&tx, "chats", "revision", "INTEGER NOT NULL DEFAULT 0")?;
        add_column_if_missing(
            &tx,
            "chats",
            "next_message_seq",
            "INTEGER NOT NULL DEFAULT 1",
        )?;

        // --- messages: causal seq, turn ownership, parent linkage -----------
        add_column_if_missing(&tx, "messages", "seq", "INTEGER")?;
        add_column_if_missing(&tx, "messages", "turn_id", "TEXT")?;
        add_column_if_missing(&tx, "messages", "parent_message_id", "TEXT")?;

        // --- sessions: how far the snapshot covers -------------------------
        add_column_if_missing(
            &tx,
            "sessions",
            "snapshot_through_seq",
            "INTEGER NOT NULL DEFAULT 0",
        )?;

        // --- tool_calls: execution ledger columns --------------------------
        add_column_if_missing(&tx, "tool_calls", "turn_id", "TEXT")?;
        add_column_if_missing(
            &tx,
            "tool_calls",
            "state",
            "TEXT NOT NULL DEFAULT 'pending'",
        )?;
        add_column_if_missing(&tx, "tool_calls", "input_hash", "TEXT")?;
        add_column_if_missing(&tx, "tool_calls", "idempotency_class", "TEXT")?;
        add_column_if_missing(&tx, "tool_calls", "idempotency_key", "TEXT")?;
        add_column_if_missing(&tx, "tool_calls", "started_at", "TEXT")?;
        add_column_if_missing(&tx, "tool_calls", "finished_at", "TEXT")?;
        add_column_if_missing(&tx, "tool_calls", "error_kind", "TEXT")?;
        add_column_if_missing(&tx, "tool_calls", "error_message", "TEXT")?;

        // --- turn_runs: durable Turn lifecycle -----------------------------
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS turn_runs (
                turn_id TEXT PRIMARY KEY,
                chat_id INTEGER NOT NULL,
                request_key TEXT NOT NULL,
                state TEXT NOT NULL CHECK (state IN (
                    'accepted',
                    'input_committed',
                    'model_pending',
                    'model_completed',
                    'tools_pending',
                    'tools_completed',
                    'completed',
                    'failed',
                    'cancelled',
                    'uncertain'
                )),
                current_iteration INTEGER NOT NULL DEFAULT 0,
                input_message_id TEXT,
                final_message_id TEXT,
                config_revision INTEGER NOT NULL DEFAULT 0,
                config_fingerprint TEXT,
                model_request_hash TEXT,
                model_attempt INTEGER NOT NULL DEFAULT 0,
                output_published INTEGER NOT NULL DEFAULT 0,
                error_kind TEXT,
                error_message TEXT,
                accepted_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                finished_at TEXT,
                request_payload_hash TEXT,
                scheduled_request_json TEXT,
                origin_id TEXT,
                UNIQUE(chat_id, request_key)
            );

            CREATE INDEX IF NOT EXISTS idx_turn_runs_chat ON turn_runs(chat_id);
            CREATE INDEX IF NOT EXISTS idx_turn_runs_state ON turn_runs(state);",
        )?;

        // --- backfill messages.seq per chat in stable (timestamp, id) order.
        // Only rows without an assigned seq are touched, so the statement is
        // safe to re-run after a version rollback.
        tx.execute_batch(
            "UPDATE messages
             SET seq = numbered.new_seq
             FROM (
                 SELECT rowid AS source_rowid,
                        ROW_NUMBER() OVER (
                            PARTITION BY chat_id
                            ORDER BY timestamp ASC, id ASC
                        ) AS new_seq
                 FROM messages
             ) AS numbered
             WHERE messages.rowid = numbered.source_rowid
               AND messages.seq IS NULL",
        )?;

        // Causal order uniqueness for assigned seqs. NULL seqs (unassigned
        // legacy messages) are excluded so they never collide.
        tx.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_messages_chat_seq
                ON messages(chat_id, seq)
                WHERE seq IS NOT NULL",
        )?;

        // --- backfill chats.revision / next_message_seq from messages.
        // revision starts at the message count (each legacy message is one
        // conversation change); next_message_seq continues after the last seq.
        tx.execute_batch(
            "UPDATE chats
             SET next_message_seq = COALESCE(
                     (SELECT MAX(seq) + 1 FROM messages WHERE messages.chat_id = chats.chat_id),
                     1
                 ),
                 revision = COALESCE(
                     (SELECT COUNT(*) FROM messages WHERE messages.chat_id = chats.chat_id),
                     0
                 )",
        )?;

        // --- backfill sessions.snapshot_through_seq from the chat's max seq.
        tx.execute_batch(
            "UPDATE sessions
             SET snapshot_through_seq = COALESCE(
                 (SELECT MAX(seq) FROM messages WHERE messages.chat_id = sessions.chat_id),
                 0
             )",
        )?;

        // --- backfill tool_calls.state. Existing rows with output are
        // treated as succeeded; rows without output cannot have their result
        // verified, so they become uncertain rather than auto-retried.
        tx.execute_batch(
            "UPDATE tool_calls
             SET state = CASE
                 WHEN tool_output IS NOT NULL THEN 'succeeded'
                 ELSE 'uncertain'
             END
             WHERE state = 'pending'",
        )?;

        // Causal identity for the Tool execution ledger: a Tool call is unique
        // within its Turn so `claim` can detect a re-claim of the same
        // (turn_id, tool_call_id) and reuse or block on the stored state.
        // Legacy rows with NULL turn_id are excluded (NULL ≠ NULL in SQLite).
        tx.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_tool_calls_turn_id
                ON tool_calls(turn_id, id)
                WHERE turn_id IS NOT NULL",
        )?;

        set_schema_version_in_tx(
            &tx,
            12,
            "add turn_runs; extend chats/messages/sessions/tool_calls with durable turn + integer seq/revision state",
        )?;
        tx.commit()?;
        version = 12;
    }

    if version < 13 {
        let tx = conn.unchecked_transaction()?;

        add_column_if_missing(&tx, "turn_runs", "request_payload_hash", "TEXT")?;

        set_schema_version_in_tx(
            &tx,
            13,
            "add turn_runs.request_payload_hash for ingress idempotency verification",
        )?;
        tx.commit()?;
        version = 13;
    }

    if version < 14 {
        let tx = conn.unchecked_transaction()?;

        // Durable scheduled turn columns: the serialized accepted
        // request (so a crashed runtime can rebuild the SurfaceContext) and the
        // origin chain id.
        add_column_if_missing(&tx, "turn_runs", "scheduled_request_json", "TEXT")?;
        add_column_if_missing(&tx, "turn_runs", "origin_id", "TEXT")?;

        // Dispatch scan index (accepted rows with a durable request) and the
        // origin-recovery index used at startup.
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_turn_runs_dispatch
                 ON turn_runs(state, accepted_at, turn_id)
                 WHERE scheduled_request_json IS NOT NULL;
             CREATE INDEX IF NOT EXISTS idx_turn_runs_origin
                 ON turn_runs(origin_id, accepted_at)
                 WHERE origin_id IS NOT NULL;",
        )?;

        set_schema_version_in_tx(
            &tx,
            14,
            "add turn_runs durable scheduled turn columns (scheduled_request_json, origin_id)",
        )?;
        tx.commit()?;
        version = 14;
    }

    if version < 15 {
        let tx = conn.unchecked_transaction()?;

        // Durable origin terminal stop reason. Each human-input chain (origin)
        // records its per-chain turn count and, once it terminates (LLM failure,
        // chain depth, turn count, invalid agent), the terminal reason. The
        // count is rehydrated on startup so the per-chain limit survives a crash;
        // the terminal reason is rehydrated so a terminated chain is not silently
        // resumed after a restart.
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS turn_origins (
                origin_id          TEXT PRIMARY KEY,
                executed_turn_count INTEGER NOT NULL DEFAULT 0,
                terminal_reason    TEXT,
                updated_at         TEXT NOT NULL
            );",
        )?;

        set_schema_version_in_tx(&tx, 15, "add turn_origins for durable terminal stop reason")?;
        tx.commit()?;
        version = 15;
    }

    if version < 16 {
        let tx = conn.unchecked_transaction()?;

        // Per-agent avatar image shown in the WebUI (sidebar agent list and
        // chat message avatars). The client resizes before upload, so the
        // stored BLOB stays small; no server-side image processing.
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS agent_avatars (
                agent_id     TEXT PRIMARY KEY,
                content_type TEXT NOT NULL,
                image        BLOB NOT NULL,
                updated_at   TEXT NOT NULL
            );",
        )?;

        set_schema_version_in_tx(&tx, 16, "add agent_avatars for webui agent icons")?;
        tx.commit()?;
        version = 16;
    }

    if version < 17 {
        let tx = conn.unchecked_transaction()?;

        // NULL = the provider did not report cached input tokens; 0 = reported
        // and nothing was served from the prompt cache.
        add_column_if_missing(&tx, "llm_usage_logs", "cached_input_tokens", "INTEGER")?;

        set_schema_version_in_tx(&tx, 17, "add llm_usage_logs.cached_input_tokens")?;
        tx.commit()?;
        version = 17;
    }

    if version < 18 {
        let tx = conn.unchecked_transaction()?;

        // Pulse persisted tool-result previews without a parent link, so
        // structured UIs rendered the text preview alongside the tool cards.
        // Link each preview to the nearest preceding Pulse assistant message;
        // run order comes from the per-chat `seq` assigned by the commit path.
        tx.execute(
            "UPDATE messages
             SET parent_message_id = (
                 SELECT assistant.id
                 FROM messages AS assistant
                 WHERE assistant.chat_id = messages.chat_id
                   AND assistant.id LIKE 'pulse-assistant-%'
                   AND assistant.seq < messages.seq
                 ORDER BY assistant.seq DESC
                 LIMIT 1
             )
             WHERE messages.id LIKE 'pulse-tools-%'
               AND messages.parent_message_id IS NULL
               AND EXISTS (
                   SELECT 1
                   FROM messages AS assistant
                   WHERE assistant.chat_id = messages.chat_id
                     AND assistant.id LIKE 'pulse-assistant-%'
                     AND assistant.seq < messages.seq
               )",
            [],
        )?;

        set_schema_version_in_tx(
            &tx,
            18,
            "link pulse tool result previews to their assistant message",
        )?;
        tx.commit()?;
        version = 18;
    }

    if version < 19 {
        let tx = conn.unchecked_transaction()?;

        // Session organization state for the Web UI. Neither flag carries a
        // timestamp: the list only needs "pinned first" and "archived away".
        add_column_if_missing(&tx, "chats", "archived", "INTEGER NOT NULL DEFAULT 0")?;
        add_column_if_missing(&tx, "chats", "pinned", "INTEGER NOT NULL DEFAULT 0")?;

        set_schema_version_in_tx(&tx, 19, "add chats.archived and chats.pinned")?;
        tx.commit()?;
        version = 19;
    }

    if version < 20 {
        let tx = conn.unchecked_transaction()?;

        // Chats used to be created with the raw surface thread as their title.
        // Titles are user-managed display names only, so seeded values are
        // cleared; display layers fall back to the derived surface thread.
        let candidates = {
            let mut stmt = tx.prepare(
                "SELECT chat_id, channel, external_chat_id, agent_id, chat_title
                 FROM chats
                 WHERE chat_title IS NOT NULL",
            )?;
            stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?
        };
        for (chat_id, channel, external_chat_id, agent_id, chat_title) in candidates {
            let surface_thread =
                egopulse_core::conversation::SurfaceContext::surface_thread_from_session_key(
                    &channel,
                    &external_chat_id,
                    &agent_id,
                );
            if chat_title == surface_thread {
                tx.execute(
                    "UPDATE chats SET chat_title = NULL WHERE chat_id = ?1",
                    params![chat_id],
                )?;
            }
        }

        set_schema_version_in_tx(&tx, 20, "clear chat titles seeded from surface threads")?;
        tx.commit()?;
        version = 20;
    }

    if version < 21 {
        let tx = conn.unchecked_transaction()?;

        // The attention text a Pulse run was activated with, kept so the run
        // stays auditable after PULSE.yaml changes. Older runs have none.
        add_column_if_missing(&tx, "pulse_runs", "attention_snapshot", "TEXT")?;

        set_schema_version_in_tx(&tx, 21, "add pulse_runs.attention_snapshot")?;
        tx.commit()?;
        version = 21;
    }

    if version < 22 {
        let tx = conn.unchecked_transaction()?;

        // Rebuild the sleep tables without the retired prospective memory.
        // The scratch tables are dropped first so a rollback re-run starts clean.
        for table in [
            "sleep_run_steps_v22",
            "sleep_step_checkpoints_v22",
            "memory_snapshots_v22",
        ] {
            tx.execute(&format!("DROP TABLE IF EXISTS {table}"), [])?;
        }

        tx.execute_batch(
            "CREATE TABLE sleep_run_steps_v22 (
                sleep_run_id    TEXT NOT NULL,
                step_name       TEXT NOT NULL CHECK (step_name IN ('event_extraction', 'episodic_update', 'semantic_update')),
                status          TEXT NOT NULL CHECK (status IN ('pending', 'running', 'success', 'failed', 'skipped')),
                started_at      TEXT,
                finished_at     TEXT,
                input_tokens    INTEGER NOT NULL DEFAULT 0,
                output_tokens   INTEGER NOT NULL DEFAULT 0,
                error_message   TEXT,
                metadata_json   TEXT,
                PRIMARY KEY (sleep_run_id, step_name),
                FOREIGN KEY (sleep_run_id) REFERENCES sleep_runs(id) ON DELETE CASCADE
            );

            INSERT INTO sleep_run_steps_v22
            SELECT sleep_run_id, step_name, status, started_at, finished_at,
                   input_tokens, output_tokens, error_message, metadata_json
            FROM sleep_run_steps
            WHERE step_name != 'prospective_update';

            DROP TABLE sleep_run_steps;
            ALTER TABLE sleep_run_steps_v22 RENAME TO sleep_run_steps;

            CREATE INDEX IF NOT EXISTS idx_sleep_run_steps_step_status
                ON sleep_run_steps(step_name, status, started_at);",
        )?;

        tx.execute_batch(
            "CREATE TABLE sleep_step_checkpoints_v22 (
                agent_id     TEXT NOT NULL,
                step_name    TEXT NOT NULL,
                source_kind  TEXT NOT NULL,
                source_id    TEXT NOT NULL,
                cursor_at    TEXT NOT NULL,
                cursor_id    TEXT NOT NULL,
                updated_at   TEXT NOT NULL,
                PRIMARY KEY (agent_id, step_name, source_kind, source_id),
                CHECK (step_name IN ('event_extraction', 'semantic_update')),
                CHECK (source_kind IN ('messages', 'episode_events')),
                CHECK (
                    (step_name = 'event_extraction' AND source_kind = 'messages')
                    OR (step_name = 'semantic_update' AND source_kind = 'episode_events')
                )
            );

            INSERT INTO sleep_step_checkpoints_v22
            SELECT agent_id, step_name, source_kind, source_id, cursor_at, cursor_id, updated_at
            FROM sleep_step_checkpoints
            WHERE step_name != 'prospective_update';

            DROP TABLE sleep_step_checkpoints;
            ALTER TABLE sleep_step_checkpoints_v22 RENAME TO sleep_step_checkpoints;",
        )?;

        tx.execute_batch(
            "CREATE TABLE memory_snapshots_v22 (
                id              TEXT PRIMARY KEY,
                run_id          TEXT NOT NULL,
                agent_id        TEXT NOT NULL,
                file            TEXT NOT NULL,
                content_before  TEXT NOT NULL,
                content_after   TEXT NOT NULL,
                created_at      TEXT NOT NULL,
                UNIQUE (run_id, file),
                FOREIGN KEY (run_id) REFERENCES sleep_runs(id) ON DELETE CASCADE,
                CHECK (file IN ('episodic', 'semantic'))
            );

            INSERT INTO memory_snapshots_v22
            SELECT id, run_id, agent_id, file, content_before, content_after, created_at
            FROM memory_snapshots
            WHERE file != 'prospective';

            DROP TABLE memory_snapshots;
            ALTER TABLE memory_snapshots_v22 RENAME TO memory_snapshots;

            CREATE INDEX IF NOT EXISTS idx_memory_snapshots_run_id
                ON memory_snapshots(run_id);
            CREATE INDEX IF NOT EXISTS idx_memory_snapshots_agent_created
                ON memory_snapshots(agent_id, created_at);",
        )?;

        set_schema_version_in_tx(&tx, 22, "drop prospective memory from sleep schema")?;
        tx.commit()?;
        version = 22;
    }

    if version < 23 {
        let tx = conn.unchecked_transaction()?;
        migrate_session_snapshots_to_envelope(&tx, "normal")?;
        set_schema_version_in_tx(&tx, 23, "wrap session snapshots in the context envelope")?;
        tx.commit()?;
        version = 23;
    }

    if version < 24 {
        let tx = conn.unchecked_transaction()?;
        // Why the model stopped, when it stopped at a limit. NULL for every
        // message that ended on its own and for rows written before this
        // column existed; the transcript and the Web history expose it so a
        // truncated answer is not indistinguishable from a complete one.
        add_column_if_missing(&tx, "messages", "finish_reason", "TEXT")?;
        set_schema_version_in_tx(&tx, 24, "record the model finish reason on messages")?;
        tx.commit()?;
        version = 24;
    }

    if version < 25 {
        let tx = conn.unchecked_transaction()?;
        // The override changes only the upstream assignment, not the
        // conversation identity or history.
        add_column_if_missing(&tx, "chats", "upstream_session_id", "TEXT")?;
        set_schema_version_in_tx(
            &tx,
            25,
            "add chats.upstream_session_id for upstream session rotation",
        )?;
        tx.commit()?;
        version = 25;
    }

    if version < 26 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(RECOVERIES_DDL)?;
        set_schema_version_in_tx(&tx, 26, "add recoveries ledger")?;
        tx.commit()?;
        version = 26;
    }

    if version < 27 {
        let tx = conn.unchecked_transaction()?;
        add_column_if_missing(&tx, "episode_rollups", "source_fingerprint", "TEXT")?;
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_episode_events_agent_exp_jd
                 ON episode_events(agent_id, julianday(experienced_at));",
        )?;
        set_schema_version_in_tx(
            &tx,
            27,
            "add rollup source fingerprints and instant event index",
        )?;
        tx.commit()?;
        version = 27;
    }

    if version < 28 {
        let tx = conn.unchecked_transaction()?;
        add_column_if_missing(
            &tx,
            "episode_events",
            "recall_count",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        add_column_if_missing(&tx, "episode_events", "last_recalled_at", "TEXT")?;
        tx.execute_batch(EPISODE_FTS_DDL)?;
        tx.execute_batch(MESSAGES_FTS_DDL)?;
        set_schema_version_in_tx(
            &tx,
            28,
            "add recall tracking and FTS5 indexes for events, rollups, and messages",
        )?;
        tx.commit()?;
        version = 28;
    }

    if version < 29 {
        let tx = conn.unchecked_transaction()?;
        // Normalize the persisted message taxonomy:
        // - agent_send rows use sender_kind=assistant (agent is the sender)
        // - legacy tool_call rows and parent-linked tool previews are previews
        // - assistant tool-call narration no longer carries the text marker
        tx.execute_batch(
            "UPDATE messages SET sender_kind = 'assistant' WHERE sender_kind = 'tool';
             UPDATE messages SET message_kind = 'tool_result_preview' WHERE message_kind = 'tool_call';
             UPDATE messages SET message_kind = 'tool_result_preview'
             WHERE message_kind = 'message' AND sender_kind = 'assistant'
               AND parent_message_id IS NOT NULL;
             UPDATE messages
             SET content = CASE
                 WHEN instr(content, ' [tool_call] ') > 0
                 THEN substr(content, 1, instr(content, ' [tool_call] ') - 1)
                 ELSE ''
             END
             WHERE message_kind = 'message' AND sender_kind = 'assistant'
               AND (substr(content, 1, 12) = '[tool_call] ' OR instr(content, ' [tool_call] ') > 0)
               AND EXISTS (
                   SELECT 1 FROM tool_calls t
                   WHERE t.chat_id = messages.chat_id AND t.message_id = messages.id
               );",
        )?;
        set_schema_version_in_tx(&tx, 29, "normalize persisted message taxonomy")?;
        tx.commit()?;
        version = 29;
    }

    if version < 30 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS push_subscriptions (
                id TEXT PRIMARY KEY,
                endpoint TEXT NOT NULL UNIQUE,
                p256dh TEXT NOT NULL,
                auth TEXT NOT NULL,
                user_agent TEXT NOT NULL,
                notify_turn_completed INTEGER NOT NULL DEFAULT 1
                    CHECK (notify_turn_completed IN (0, 1)),
                notify_turn_failed INTEGER NOT NULL DEFAULT 1
                    CHECK (notify_turn_failed IN (0, 1)),
                notify_pulse INTEGER NOT NULL DEFAULT 1
                    CHECK (notify_pulse IN (0, 1)),
                show_preview INTEGER NOT NULL DEFAULT 0
                    CHECK (show_preview IN (0, 1)),
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS vapid_keys (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                private_key TEXT NOT NULL,
                public_key TEXT NOT NULL,
                created_at TEXT NOT NULL
            );",
        )?;
        set_schema_version_in_tx(&tx, 30, "add push subscriptions and VAPID keys")?;
        tx.commit()?;
        version = 30;
    }

    debug_assert_eq!(version, SCHEMA_VERSION, "all migrations applied");
    Ok(())
}

/// Wraps every legacy `sessions.messages_json` array in the context snapshot
/// envelope.
///
/// The legacy payload is moved verbatim into `messages`. A compaction summary
/// that was previously stored as a synthetic user message stays in the message
/// list; it becomes a real checkpoint only after the next compaction. Re-running
/// the migration is idempotent: envelopes are objects, legacy payloads are
/// arrays.
fn migrate_session_snapshots_to_envelope(
    tx: &rusqlite::Transaction,
    database: &str,
) -> Result<(), StorageError> {
    let rows = {
        let mut stmt = tx.prepare("SELECT chat_id, messages_json FROM sessions")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    for (chat_id, json) in rows {
        let value: serde_json::Value = serde_json::from_str(&json).map_err(|error| {
            StorageError::InvalidSnapshot(format!(
                "{database} chat {chat_id} has an unreadable session snapshot: {error}"
            ))
        })?;
        let messages = match value {
            serde_json::Value::Object(_) => continue,
            serde_json::Value::Array(messages) => messages,
            other => {
                return Err(StorageError::InvalidSnapshot(format!(
                    "{database} chat {chat_id} session snapshot is neither a message array nor an envelope: {other}"
                )));
            }
        };
        let envelope = serde_json::json!({
            "version": 1,
            "messages": messages,
        });
        tx.execute(
            "UPDATE sessions SET messages_json = ?2 WHERE chat_id = ?1",
            params![chat_id, envelope.to_string()],
        )?;
    }

    Ok(())
}

/// Secret DB のスキーマバージョン。
///
/// `egopulse.db` とは独立して管理する。
pub(super) const SECRET_SCHEMA_VERSION: i64 = 14;

/// Secret DB のマイグレーションを実行する。
///
/// `egopulse.db` と同等の分離スキーマを作成する（chats, messages, sessions,
/// tool_calls, llm_usage_logs, db_meta, schema_migrations）。Secret スコープの
/// Turn が発行する非読み取り専用 Tool の台帳も secret.db 側の `tool_calls` に
/// 書かれるため、通常 DB へのデータ漏れを防ぐ。
pub(super) fn run_secret_migrations(conn: &Connection) -> Result<(), StorageError> {
    let mut version = schema_version(conn)?;

    if version > SECRET_SCHEMA_VERSION {
        return Err(StorageError::UnsupportedSchemaVersion {
            database: "secret",
            found: version,
            supported: SECRET_SCHEMA_VERSION,
        });
    }
    ensure_schema_meta(conn)?;

    if version < 1 {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS chats (
                chat_id INTEGER PRIMARY KEY,
                chat_title TEXT,
                chat_type TEXT NOT NULL DEFAULT 'private',
                last_message_time TEXT NOT NULL,
                channel TEXT,
                external_chat_id TEXT,
                agent_id TEXT NOT NULL DEFAULT 'default'
            );

            CREATE UNIQUE INDEX IF NOT EXISTS idx_chats_channel_external_chat_id
                ON chats(channel, external_chat_id);

            CREATE TABLE IF NOT EXISTS messages (
                id TEXT NOT NULL,
                chat_id INTEGER NOT NULL,
                sender_id TEXT NOT NULL,
                content TEXT NOT NULL,
                sender_kind TEXT NOT NULL,
                timestamp TEXT NOT NULL,
                message_kind TEXT NOT NULL DEFAULT 'message',
                recipient_agent_id TEXT,
                PRIMARY KEY (id, chat_id)
            );

            CREATE INDEX IF NOT EXISTS idx_messages_chat_timestamp
                ON messages(chat_id, timestamp);

            CREATE TABLE IF NOT EXISTS sessions (
                chat_id INTEGER PRIMARY KEY,
                messages_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS llm_usage_logs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                chat_id INTEGER NOT NULL,
                caller_channel TEXT NOT NULL,
                provider TEXT NOT NULL,
                model TEXT NOT NULL,
                input_tokens INTEGER NOT NULL,
                output_tokens INTEGER NOT NULL,
                total_tokens INTEGER NOT NULL,
                request_kind TEXT NOT NULL DEFAULT 'agent_loop',
                created_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_llm_usage_chat_created
                ON llm_usage_logs(chat_id, created_at);

            CREATE INDEX IF NOT EXISTS idx_llm_usage_created
                ON llm_usage_logs(created_at);",
        )?;
        set_schema_version(
            conn,
            1,
            "initial secret schema: chats, messages, sessions, llm_usage_logs",
        )?;
        version = 1;
    }

    if version < 2 {
        // Idempotent: rollback tests re-run migrations on an already-current
        // schema, so only add the columns when they are still missing.
        let needs_columns = {
            let mut stmt = conn.prepare("PRAGMA table_info(llm_usage_logs)")?;
            let names: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<Result<Vec<_>, _>>()?;
            !names.iter().any(|name| name == "estimated_tokens")
        };
        if needs_columns {
            // Existing rows keep DEFAULT 0 and are excluded from calibration
            // rebuild by the `estimated_tokens > 0` filter, preserving
            // usage/cost history.
            conn.execute_batch(
                "ALTER TABLE llm_usage_logs ADD COLUMN estimated_tokens INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE llm_usage_logs ADD COLUMN has_tools INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        set_schema_version(
            conn,
            2,
            "add estimated_tokens and has_tools to llm_usage_logs for calibration rebuild",
        )?;
        version = 2;
    }

    if version < 3 {
        let tx = conn.unchecked_transaction()?;

        // Mirror the conversation + turn extensions on the secret DB.
        // tool_calls is absent from the secret DB (secret mode skips tool
        // persistence), so only the chat/message/session columns and turn_runs
        // are added here.
        add_column_if_missing(&tx, "chats", "revision", "INTEGER NOT NULL DEFAULT 0")?;
        add_column_if_missing(
            &tx,
            "chats",
            "next_message_seq",
            "INTEGER NOT NULL DEFAULT 1",
        )?;
        add_column_if_missing(&tx, "messages", "seq", "INTEGER")?;
        add_column_if_missing(&tx, "messages", "turn_id", "TEXT")?;
        add_column_if_missing(&tx, "messages", "parent_message_id", "TEXT")?;
        add_column_if_missing(
            &tx,
            "sessions",
            "snapshot_through_seq",
            "INTEGER NOT NULL DEFAULT 0",
        )?;

        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS turn_runs (
                turn_id TEXT PRIMARY KEY,
                chat_id INTEGER NOT NULL,
                request_key TEXT NOT NULL,
                state TEXT NOT NULL CHECK (state IN (
                    'accepted',
                    'input_committed',
                    'model_pending',
                    'model_completed',
                    'tools_pending',
                    'tools_completed',
                    'completed',
                    'failed',
                    'cancelled',
                    'uncertain'
                )),
                current_iteration INTEGER NOT NULL DEFAULT 0,
                input_message_id TEXT,
                final_message_id TEXT,
                config_revision INTEGER NOT NULL DEFAULT 0,
                config_fingerprint TEXT,
                model_request_hash TEXT,
                model_attempt INTEGER NOT NULL DEFAULT 0,
                output_published INTEGER NOT NULL DEFAULT 0,
                error_kind TEXT,
                error_message TEXT,
                accepted_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                finished_at TEXT,
                request_payload_hash TEXT,
                scheduled_request_json TEXT,
                origin_id TEXT,
                UNIQUE(chat_id, request_key)
            );

            CREATE INDEX IF NOT EXISTS idx_turn_runs_chat ON turn_runs(chat_id);
            CREATE INDEX IF NOT EXISTS idx_turn_runs_state ON turn_runs(state);",
        )?;

        tx.execute_batch(
            "UPDATE messages
             SET seq = numbered.new_seq
             FROM (
                 SELECT rowid AS source_rowid,
                        ROW_NUMBER() OVER (
                            PARTITION BY chat_id
                            ORDER BY timestamp ASC, id ASC
                        ) AS new_seq
                 FROM messages
             ) AS numbered
             WHERE messages.rowid = numbered.source_rowid
               AND messages.seq IS NULL",
        )?;
        tx.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_messages_chat_seq
                ON messages(chat_id, seq)
                WHERE seq IS NOT NULL",
        )?;
        tx.execute_batch(
            "UPDATE chats
             SET next_message_seq = COALESCE(
                     (SELECT MAX(seq) + 1 FROM messages WHERE messages.chat_id = chats.chat_id),
                     1
                 ),
                 revision = COALESCE(
                     (SELECT COUNT(*) FROM messages WHERE messages.chat_id = chats.chat_id),
                     0
                 )",
        )?;
        tx.execute_batch(
            "UPDATE sessions
             SET snapshot_through_seq = COALESCE(
                 (SELECT MAX(seq) FROM messages WHERE messages.chat_id = sessions.chat_id),
                 0
             )",
        )?;

        set_schema_version_in_tx(
            &tx,
            3,
            "add turn_runs; extend chats/messages/sessions with durable turn + integer seq/revision state",
        )?;
        tx.commit()?;
        version = 3;
    }

    if version < 4 {
        let tx = conn.unchecked_transaction()?;

        add_column_if_missing(&tx, "turn_runs", "request_payload_hash", "TEXT")?;

        // Tool execution ledger. Secret conversations now own a private
        // `tool_calls` table so claim-before-execute, result reuse, and
        // non-idempotent Tool dedup apply uniformly to both scopes. Secret
        // Tool input/output stays inside the secret DB and never reaches the
        // normal DB.
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS tool_calls (
                id TEXT NOT NULL,
                chat_id INTEGER NOT NULL,
                message_id TEXT NOT NULL,
                tool_name TEXT NOT NULL,
                tool_input TEXT NOT NULL,
                tool_output TEXT,
                timestamp TEXT NOT NULL,
                turn_id TEXT,
                state TEXT NOT NULL DEFAULT 'pending',
                input_hash TEXT,
                idempotency_class TEXT,
                idempotency_key TEXT,
                started_at TEXT,
                finished_at TEXT,
                error_kind TEXT,
                error_message TEXT,
                PRIMARY KEY (id, chat_id, message_id),
                FOREIGN KEY (chat_id) REFERENCES chats(chat_id)
            );

            CREATE INDEX IF NOT EXISTS idx_tool_calls_chat_id
                ON tool_calls(chat_id);

            CREATE INDEX IF NOT EXISTS idx_tool_calls_chat_message_id
                ON tool_calls(chat_id, message_id);

            CREATE UNIQUE INDEX IF NOT EXISTS idx_tool_calls_turn_id
                ON tool_calls(turn_id, id)
                WHERE turn_id IS NOT NULL",
        )?;

        set_schema_version_in_tx(
            &tx,
            4,
            "add turn_runs.request_payload_hash and tool_calls ledger",
        )?;
        tx.commit()?;
        version = 4;
    }

    if version < 5 {
        let tx = conn.unchecked_transaction()?;

        // Durable scheduled turn columns, mirrored from the primary DB.
        add_column_if_missing(&tx, "turn_runs", "scheduled_request_json", "TEXT")?;
        add_column_if_missing(&tx, "turn_runs", "origin_id", "TEXT")?;

        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_turn_runs_dispatch
                 ON turn_runs(state, accepted_at, turn_id)
                 WHERE scheduled_request_json IS NOT NULL;
             CREATE INDEX IF NOT EXISTS idx_turn_runs_origin
                 ON turn_runs(origin_id, accepted_at)
                 WHERE origin_id IS NOT NULL;",
        )?;

        set_schema_version_in_tx(
            &tx,
            5,
            "add turn_runs durable scheduled turn columns (secret db)",
        )?;
        tx.commit()?;
        version = 5;
    }

    if version < 6 {
        let tx = conn.unchecked_transaction()?;

        // Durable origin terminal stop reason (mirrored from the primary DB).
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS turn_origins (
                origin_id          TEXT PRIMARY KEY,
                executed_turn_count INTEGER NOT NULL DEFAULT 0,
                terminal_reason    TEXT,
                updated_at         TEXT NOT NULL
            );",
        )?;

        set_schema_version_in_tx(
            &tx,
            6,
            "add turn_origins for durable terminal stop reason (secret db)",
        )?;
        tx.commit()?;
        version = 6;
    }

    if version < 7 {
        let tx = conn.unchecked_transaction()?;

        // Mirrored from the primary DB.
        add_column_if_missing(&tx, "llm_usage_logs", "cached_input_tokens", "INTEGER")?;

        set_schema_version_in_tx(&tx, 7, "add llm_usage_logs.cached_input_tokens (secret db)")?;
        tx.commit()?;
        version = 7;
    }

    if version < 8 {
        let tx = conn.unchecked_transaction()?;

        // Mirrored from the primary DB so `Database` methods stay scope agnostic.
        add_column_if_missing(&tx, "chats", "archived", "INTEGER NOT NULL DEFAULT 0")?;
        add_column_if_missing(&tx, "chats", "pinned", "INTEGER NOT NULL DEFAULT 0")?;

        set_schema_version_in_tx(&tx, 8, "add chats.archived and chats.pinned (secret db)")?;
        tx.commit()?;
        version = 8;
    }

    if version < 9 {
        let tx = conn.unchecked_transaction()?;
        migrate_session_snapshots_to_envelope(&tx, "secret")?;
        set_schema_version_in_tx(
            &tx,
            9,
            "wrap session snapshots in the context envelope (secret db)",
        )?;
        tx.commit()?;
        version = 9;
    }

    if version < 10 {
        let tx = conn.unchecked_transaction()?;
        // Mirrored from the primary DB so history stays scope agnostic.
        add_column_if_missing(&tx, "messages", "finish_reason", "TEXT")?;
        set_schema_version_in_tx(
            &tx,
            10,
            "record the model finish reason on messages (secret db)",
        )?;
        tx.commit()?;
        version = 10;
    }

    if version < 11 {
        let tx = conn.unchecked_transaction()?;
        // Mirrored from the primary DB for scope-agnostic storage.
        add_column_if_missing(&tx, "chats", "upstream_session_id", "TEXT")?;
        set_schema_version_in_tx(&tx, 11, "add chats.upstream_session_id (secret db)")?;
        tx.commit()?;
        version = 11;
    }

    if version < 12 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(RECOVERIES_DDL)?;
        set_schema_version_in_tx(&tx, 12, "add recoveries ledger (secret db)")?;
        tx.commit()?;
        version = 12;
    }

    if version < 13 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(MESSAGES_FTS_DDL)?;
        set_schema_version_in_tx(&tx, 13, "add messages FTS5 index (secret db)")?;
        tx.commit()?;
        version = 13;
    }

    if version < 14 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "UPDATE messages SET sender_kind = 'assistant' WHERE sender_kind = 'tool';
             UPDATE messages SET message_kind = 'tool_result_preview' WHERE message_kind = 'tool_call';
             UPDATE messages SET message_kind = 'tool_result_preview'
             WHERE message_kind = 'message' AND sender_kind = 'assistant'
               AND parent_message_id IS NOT NULL;
             UPDATE messages
             SET content = CASE
                 WHEN instr(content, ' [tool_call] ') > 0
                 THEN substr(content, 1, instr(content, ' [tool_call] ') - 1)
                 ELSE ''
             END
             WHERE message_kind = 'message' AND sender_kind = 'assistant'
               AND (substr(content, 1, 12) = '[tool_call] ' OR instr(content, ' [tool_call] ') > 0)
               AND EXISTS (
                   SELECT 1 FROM tool_calls t
                   WHERE t.chat_id = messages.chat_id AND t.message_id = messages.id
               );",
        )?;
        set_schema_version_in_tx(&tx, 14, "normalize persisted message taxonomy (secret db)")?;
        tx.commit()?;
        version = 14;
    }

    debug_assert_eq!(version, SECRET_SCHEMA_VERSION);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::storage::SqliteConnectionManager;

    fn new_unchecked_for_test(db_path: &Path) -> crate::storage::Database {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        super::super::initialize_database_file(db_path).expect("initialize database");
        let manager = SqliteConnectionManager::new(db_path.to_path_buf());
        let pool = r2d2::Pool::builder()
            .max_size(4)
            .build(manager)
            .expect("build pool");
        crate::storage::Database::from_pool(pool)
    }

    fn set_future_schema_version(conn: &rusqlite::Connection, version: i64) {
        conn.execute(
            "UPDATE db_meta SET value = ?1 WHERE key = 'schema_version'",
            [version.to_string()],
        )
        .expect("set future schema version");
    }

    fn schema_version(conn: &rusqlite::Connection) -> i64 {
        conn.query_row(
            "SELECT value FROM db_meta WHERE key = 'schema_version'",
            [],
            |row| row.get::<_, String>(0),
        )
        .expect("schema version")
        .parse()
        .expect("schema version is an integer")
    }

    #[test]
    fn normal_future_schema_is_rejected_without_writes() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = crate::test_support::open_database(&db_path).expect("current db");
        let conn = db.get_conn().expect("connection");
        let future_version = super::SCHEMA_VERSION + 1;
        set_future_schema_version(&conn, future_version);
        conn.execute(
            "INSERT INTO chats (chat_id, chat_type, last_message_time, agent_id)
             VALUES (9001, 'test', '2026-01-01T00:00:00Z', 'agent')",
            [],
        )
        .expect("insert preserved data");

        // Act
        let error = super::run_migrations(&conn).expect_err("future schema must fail");

        // Assert
        assert!(matches!(
            error,
            egopulse_core::error::StorageError::UnsupportedSchemaVersion {
                database: "normal",
                found,
                supported: super::SCHEMA_VERSION,
            } if found == future_version
        ));
        assert_eq!(schema_version(&conn), future_version);
        let chats: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chats WHERE chat_id = 9001",
                [],
                |row| row.get(0),
            )
            .expect("count preserved data");
        assert_eq!(chats, 1);
    }

    #[test]
    fn secret_future_schema_is_rejected_without_writes() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("secret.db");
        let db = crate::test_support::open_secret_database(&db_path).expect("current secret db");
        let conn = db.get_conn().expect("connection");
        let future_version = super::SECRET_SCHEMA_VERSION + 1;
        set_future_schema_version(&conn, future_version);
        conn.execute(
            "INSERT INTO chats (chat_id, chat_type, last_message_time, agent_id)
             VALUES (9001, 'test', '2026-01-01T00:00:00Z', 'agent')",
            [],
        )
        .expect("insert preserved data");

        // Act
        let error = super::run_secret_migrations(&conn).expect_err("future schema must fail");

        // Assert
        assert!(matches!(
            error,
            egopulse_core::error::StorageError::UnsupportedSchemaVersion {
                database: "secret",
                found,
                supported: super::SECRET_SCHEMA_VERSION,
            } if found == future_version
        ));
        assert_eq!(schema_version(&conn), future_version);
        let chats: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chats WHERE chat_id = 9001",
                [],
                |row| row.get(0),
            )
            .expect("count preserved data");
        assert_eq!(chats, 1);
    }

    #[test]
    fn fresh_db_applies_all_migrations() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = crate::test_support::open_database(&db_path).expect("all migrations succeed");

        let conn = db.get_conn().expect("pool");

        let expected_tables = [
            "chats",
            "messages",
            "sessions",
            "tool_calls",
            "llm_usage_logs",
            "sleep_runs",
            "memory_snapshots",
            "pulse_runs",
            "episode_events",
            "episode_rollups",
            "sleep_run_steps",
            "sleep_step_checkpoints",
            "turn_runs",
        ];
        for name in &expected_tables {
            let exists: bool = conn
                .query_row(
                    "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name = ?1",
                    [name],
                    |row| row.get(0),
                )
                .expect("check table");
            assert!(exists, "expected table {name}");
        }

        let version: String = conn
            .query_row(
                "SELECT value FROM db_meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .expect("schema version");
        assert_eq!(version.parse::<i64>().unwrap(), super::SCHEMA_VERSION);
    }

    #[test]
    fn migration_v2_appends_agent_default_to_session_keys() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = crate::test_support::open_database(&db_path).expect("migrations");
        let conn = db.get_conn().expect("pool");

        // Insert old-format session keys
        conn.execute(
            "INSERT INTO chats (chat_title, chat_type, last_message_time, channel, external_chat_id, agent_id)
             VALUES ('tg-chat', 'group', '2025-01-01T00:00:00Z', 'telegram', 'telegram:-100123', 'default')",
            [],
        ).expect("insert telegram");
        conn.execute(
            "INSERT INTO chats (chat_title, chat_type, last_message_time, channel, external_chat_id, agent_id)
             VALUES ('cli-chat', 'private', '2025-01-01T00:00:00Z', 'cli', 'cli:mysession', 'default')",
            [],
        ).expect("insert cli");
        conn.execute(
            "INSERT INTO chats (chat_title, chat_type, last_message_time, channel, external_chat_id, agent_id)
             VALUES ('tui-chat', 'private', '2025-01-01T00:00:00Z', 'tui', 'tui:local-abc', 'default')",
            [],
        ).expect("insert tui");
        conn.execute(
            "INSERT INTO chats (chat_title, chat_type, last_message_time, channel, external_chat_id, agent_id)
             VALUES ('web-chat', 'private', '2025-01-01T00:00:00Z', 'web', 'web:s1', 'default')",
            [],
        ).expect("insert web");
        // Discord already has :agent: — should be untouched
        conn.execute(
            "INSERT INTO chats (chat_title, chat_type, last_message_time, channel, external_chat_id, agent_id)
             VALUES ('dc-chat', 'guild', '2025-01-01T00:00:00Z', 'discord', 'discord:123:agent:alice', 'alice')",
            [],
        ).expect("insert discord");

        // Roll back schema version to 1 so v2 migration runs
        conn.execute(
            "UPDATE db_meta SET value = '1' WHERE key = 'schema_version'",
            [],
        )
        .expect("rollback version");

        drop(conn);

        // Re-run migrations (v2 will apply)
        {
            let conn = db.get_conn().expect("pool");
            super::run_migrations(&conn).expect("re-run migrations");
        }

        let conn = db.get_conn().expect("pool");

        // Telegram renamed
        let key = conn
            .query_row(
                "SELECT external_chat_id FROM chats WHERE channel = 'telegram'",
                [],
                |row| row.get::<_, String>(0),
            )
            .expect("telegram key");
        assert_eq!(key, "telegram:-100123:agent:default");

        // CLI renamed
        let key = conn
            .query_row(
                "SELECT external_chat_id FROM chats WHERE channel = 'cli'",
                [],
                |row| row.get::<_, String>(0),
            )
            .expect("cli key");
        assert_eq!(key, "cli:mysession:agent:default");

        // TUI renamed
        let key = conn
            .query_row(
                "SELECT external_chat_id FROM chats WHERE channel = 'tui'",
                [],
                |row| row.get::<_, String>(0),
            )
            .expect("tui key");
        assert_eq!(key, "tui:local-abc:agent:default");

        // Web renamed
        let key = conn
            .query_row(
                "SELECT external_chat_id FROM chats WHERE channel = 'web'",
                [],
                |row| row.get::<_, String>(0),
            )
            .expect("web key");
        assert_eq!(key, "web:s1:agent:default");

        // Discord untouched
        let key = conn
            .query_row(
                "SELECT external_chat_id FROM chats WHERE channel = 'discord'",
                [],
                |row| row.get::<_, String>(0),
            )
            .expect("discord key");
        assert_eq!(key, "discord:123:agent:alice");
    }

    #[test]
    fn migration_v2_is_idempotent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = crate::test_support::open_database(&db_path).expect("migrations");

        // Run migration twice
        {
            let conn = db.get_conn().expect("pool");
            super::run_migrations(&conn).expect("first run");
            super::run_migrations(&conn).expect("second run");
        }

        let conn = db.get_conn().expect("pool");
        let version: String = conn
            .query_row(
                "SELECT value FROM db_meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .expect("version");
        assert_eq!(version.parse::<i64>().unwrap(), super::SCHEMA_VERSION);
    }

    // --- v3: episode_events ---------------------------------------------------

    // --- v5: messages sender_id / sender_kind ---------------------------------

    fn seed_v4_messages(conn: &rusqlite::Connection) {
        // Bot message (no agent id)
        conn.execute(
            "INSERT INTO messages (id, chat_id, sender_name, content, is_from_bot, timestamp, message_kind, sender_agent_id, recipient_agent_id)
             VALUES ('m1', 1, 'egopulse', 'bot hello', 1, '2024-01-01T00:00:00Z', 'message', NULL, NULL)",
            [],
        ).unwrap();
        // Agent message (has sender_agent_id)
        conn.execute(
            "INSERT INTO messages (id, chat_id, sender_name, content, is_from_bot, timestamp, message_kind, sender_agent_id, recipient_agent_id)
             VALUES ('m2', 1, 'lyre', 'agent reply', 1, '2024-01-01T00:00:01Z', 'message', 'lyre', NULL)",
            [],
        ).unwrap();
        // User message
        conn.execute(
            "INSERT INTO messages (id, chat_id, sender_name, content, is_from_bot, timestamp, message_kind, sender_agent_id, recipient_agent_id)
             VALUES ('m3', 1, 'alice', 'user hello', 0, '2024-01-01T00:00:02Z', 'message', NULL, NULL)",
            [],
        ).unwrap();
        // System event
        conn.execute(
            "INSERT INTO messages (id, chat_id, sender_name, content, is_from_bot, timestamp, message_kind, sender_agent_id, recipient_agent_id)
             VALUES ('m4', 1, 'system', '{\"reason\":\"TurnCountExceeded\"}', 1, '2024-01-01T00:00:03Z', 'system_event', NULL, NULL)",
            [],
        ).unwrap();
        // Agent message with recipient
        conn.execute(
            "INSERT INTO messages (id, chat_id, sender_name, content, is_from_bot, timestamp, message_kind, sender_agent_id, recipient_agent_id)
             VALUES ('m5', 1, 'lyre', 'agent send', 1, '2024-01-01T00:00:04Z', 'agent_send', 'lyre', 'bob')",
            [],
        ).unwrap();
    }

    /// Creates a Database with v4 schema (old messages columns) for testing v5 migration.
    fn create_v4_db(dir: &tempfile::TempDir) -> super::super::Database {
        let db_path = dir.path().join("runtime").join("egopulse.db");
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
            conn.busy_timeout(std::time::Duration::from_secs(5))
                .unwrap();

            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS chats (
                    chat_id INTEGER PRIMARY KEY,
                    chat_title TEXT,
                    chat_type TEXT NOT NULL DEFAULT 'private',
                    last_message_time TEXT NOT NULL,
                    channel TEXT,
                    external_chat_id TEXT,
                    agent_id TEXT NOT NULL DEFAULT 'default'
                );

                CREATE TABLE IF NOT EXISTS messages (
                    id TEXT NOT NULL,
                    chat_id INTEGER NOT NULL,
                    sender_name TEXT NOT NULL,
                    content TEXT NOT NULL,
                    is_from_bot INTEGER NOT NULL DEFAULT 0,
                    timestamp TEXT NOT NULL,
                    message_kind TEXT NOT NULL DEFAULT 'message',
                    sender_agent_id TEXT,
                    recipient_agent_id TEXT,
                    PRIMARY KEY (id, chat_id)
                );

                CREATE INDEX IF NOT EXISTS idx_messages_chat_timestamp
                    ON messages(chat_id, timestamp);",
            )
            .unwrap();

            conn.execute(
                "CREATE TABLE IF NOT EXISTS db_meta (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                )",
                [],
            )
            .unwrap();

            super::set_schema_version(&conn, 4, "test v4 baseline").unwrap();
        }

        new_unchecked_for_test(&db_path)
    }

    #[test]
    fn migration_v4_to_v5_preserves_message_identity_and_data() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = create_v4_db(&dir);

        {
            let conn = db.get_conn().expect("pool");
            seed_v4_messages(&conn);
        }

        {
            let conn = db.get_conn().expect("pool");
            super::run_migrations(&conn).expect("run migrations");
        }

        let conn = db.get_conn().expect("pool");
        let rows: Vec<(String, String, String, String, String, Option<String>)> = conn
            .prepare(
                "SELECT id, sender_id, sender_kind, content, message_kind, recipient_agent_id
                 FROM messages ORDER BY id",
            )
            .expect("prepare")
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect");

        assert_eq!(
            rows,
            vec![
                (
                    "m1".to_string(),
                    "egopulse".to_string(),
                    "assistant".to_string(),
                    "bot hello".to_string(),
                    "message".to_string(),
                    None,
                ),
                (
                    "m2".to_string(),
                    "lyre".to_string(),
                    "assistant".to_string(),
                    "agent reply".to_string(),
                    "message".to_string(),
                    None,
                ),
                (
                    "m3".to_string(),
                    "alice".to_string(),
                    "user".to_string(),
                    "user hello".to_string(),
                    "message".to_string(),
                    None,
                ),
                (
                    "m4".to_string(),
                    "system".to_string(),
                    "system".to_string(),
                    "{\"reason\":\"TurnCountExceeded\"}".to_string(),
                    "system_event".to_string(),
                    None,
                ),
                (
                    "m5".to_string(),
                    "lyre".to_string(),
                    "assistant".to_string(),
                    "agent send".to_string(),
                    "agent_send".to_string(),
                    Some("bob".to_string()),
                ),
            ]
        );
    }

    // --- v7: sleep_run_steps ---------------------------------------------------

    /// Creates a Database with v6 schema (all tables through episode_rollups) for testing v7 migration.
    fn create_v6_db(dir: &tempfile::TempDir) -> super::super::Database {
        let db_path = dir.path().join("runtime").join("egopulse.db");
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
            conn.busy_timeout(std::time::Duration::from_secs(5))
                .unwrap();

            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS chats (
                    chat_id INTEGER PRIMARY KEY,
                    chat_title TEXT,
                    chat_type TEXT NOT NULL DEFAULT 'private',
                    last_message_time TEXT NOT NULL,
                    channel TEXT,
                    external_chat_id TEXT,
                    agent_id TEXT NOT NULL DEFAULT 'default'
                );

                CREATE UNIQUE INDEX IF NOT EXISTS idx_chats_channel_external_chat_id
                    ON chats(channel, external_chat_id);

                CREATE TABLE IF NOT EXISTS messages (
                    id TEXT NOT NULL,
                    chat_id INTEGER NOT NULL,
                    sender_id TEXT NOT NULL,
                    content TEXT NOT NULL,
                    sender_kind TEXT NOT NULL,
                    timestamp TEXT NOT NULL,
                    message_kind TEXT NOT NULL DEFAULT 'message',
                    recipient_agent_id TEXT,
                    PRIMARY KEY (id, chat_id)
                );

                CREATE INDEX IF NOT EXISTS idx_messages_chat_timestamp
                    ON messages(chat_id, timestamp);

                CREATE TABLE IF NOT EXISTS sessions (
                    chat_id INTEGER PRIMARY KEY,
                    messages_json TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS tool_calls (
                    id TEXT NOT NULL,
                    chat_id INTEGER NOT NULL,
                    message_id TEXT NOT NULL,
                    tool_name TEXT NOT NULL,
                    tool_input TEXT NOT NULL,
                    tool_output TEXT,
                    timestamp TEXT NOT NULL,
                    PRIMARY KEY (id, chat_id, message_id),
                    FOREIGN KEY (chat_id) REFERENCES chats(chat_id)
                );

                CREATE INDEX IF NOT EXISTS idx_tool_calls_chat_id
                    ON tool_calls(chat_id);

                CREATE INDEX IF NOT EXISTS idx_tool_calls_chat_message_id
                    ON tool_calls(chat_id, message_id);

                CREATE TABLE IF NOT EXISTS llm_usage_logs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    chat_id INTEGER NOT NULL,
                    caller_channel TEXT NOT NULL,
                    provider TEXT NOT NULL,
                    model TEXT NOT NULL,
                    input_tokens INTEGER NOT NULL,
                    output_tokens INTEGER NOT NULL,
                    total_tokens INTEGER NOT NULL,
                    request_kind TEXT NOT NULL DEFAULT 'agent_loop',
                    created_at TEXT NOT NULL
                );

                CREATE INDEX IF NOT EXISTS idx_llm_usage_chat_created
                    ON llm_usage_logs(chat_id, created_at);

                CREATE INDEX IF NOT EXISTS idx_llm_usage_created
                    ON llm_usage_logs(created_at);

                CREATE TABLE IF NOT EXISTS sleep_runs (
                    id                  TEXT PRIMARY KEY,
                    agent_id            TEXT NOT NULL,
                    status              TEXT NOT NULL,
                    trigger_type        TEXT NOT NULL,
                    started_at          TEXT NOT NULL,
                    finished_at         TEXT,
                    source_chats_json   TEXT NOT NULL DEFAULT '[]',
                    source_digest_md    TEXT,
                    input_tokens        INTEGER NOT NULL DEFAULT 0,
                    output_tokens       INTEGER NOT NULL DEFAULT 0,
                    total_tokens        INTEGER NOT NULL DEFAULT 0,
                    error_message       TEXT
                );

                CREATE INDEX IF NOT EXISTS idx_sleep_runs_agent_started
                    ON sleep_runs(agent_id, started_at);

                CREATE INDEX IF NOT EXISTS idx_sleep_runs_agent_status
                    ON sleep_runs(agent_id, status);

                CREATE TABLE IF NOT EXISTS memory_snapshots (
                    id              TEXT PRIMARY KEY,
                    run_id          TEXT NOT NULL,
                    agent_id        TEXT NOT NULL,
                    file            TEXT NOT NULL,
                    content_before  TEXT NOT NULL,
                    content_after   TEXT NOT NULL,
                    created_at      TEXT NOT NULL
                );

                CREATE INDEX IF NOT EXISTS idx_memory_snapshots_run_id
                    ON memory_snapshots(run_id);

                CREATE INDEX IF NOT EXISTS idx_memory_snapshots_agent_created
                    ON memory_snapshots(agent_id, created_at);

                CREATE TABLE IF NOT EXISTS pulse_runs (
                    id            TEXT PRIMARY KEY,
                    agent_id      TEXT NOT NULL,
                    intention_id  TEXT NOT NULL,
                    due_key       TEXT NOT NULL,
                    chat_id       INTEGER,
                    message_id    TEXT,
                    status        TEXT NOT NULL,
                    started_at    TEXT NOT NULL,
                    finished_at   TEXT,
                    output_kind   TEXT,
                    output_text   TEXT,
                    error_message TEXT
                );

                CREATE UNIQUE INDEX IF NOT EXISTS idx_pulse_runs_due
                    ON pulse_runs(agent_id, intention_id, due_key);

                CREATE INDEX IF NOT EXISTS idx_pulse_runs_agent_started
                    ON pulse_runs(agent_id, started_at);

                CREATE INDEX IF NOT EXISTS idx_pulse_runs_chat_id
                    ON pulse_runs(chat_id);

                CREATE TABLE IF NOT EXISTS episode_events (
                    id               TEXT PRIMARY KEY,
                    agent_id         TEXT NOT NULL,
                    experienced_at   TEXT NOT NULL,
                    encoded_at       TEXT NOT NULL,
                    kind             TEXT NOT NULL,
                    title            TEXT NOT NULL,
                    body_md          TEXT NOT NULL,
                    ripple_strength  INTEGER NOT NULL DEFAULT 3,
                    certainty        TEXT NOT NULL DEFAULT 'stated',
                    sleep_run_id     TEXT NOT NULL,
                    source_refs_json TEXT,
                    created_at       TEXT NOT NULL,
                    updated_at       TEXT NOT NULL,
                    CHECK (kind IN (
                        'self', 'relationship', 'world', 'feat',
                        'anomaly', 'decision', 'insight', 'rhythm'
                    )),
                    CHECK (ripple_strength BETWEEN 1 AND 5),
                    CHECK (certainty IN ('stated', 'derived', 'tentative'))
                );

                CREATE INDEX IF NOT EXISTS idx_episode_events_agent_experienced
                    ON episode_events(agent_id, experienced_at);

                CREATE INDEX IF NOT EXISTS idx_episode_events_agent_kind_experienced
                    ON episode_events(agent_id, kind, experienced_at);

                CREATE INDEX IF NOT EXISTS idx_episode_events_agent_ripple_experienced
                    ON episode_events(agent_id, ripple_strength, experienced_at);

                CREATE INDEX IF NOT EXISTS idx_episode_events_sleep_run
                    ON episode_events(sleep_run_id);

                CREATE TABLE IF NOT EXISTS episode_rollups (
                    id                   TEXT PRIMARY KEY,
                    agent_id             TEXT NOT NULL,
                    granularity          TEXT NOT NULL,
                    period_key           TEXT NOT NULL,
                    period_start         TEXT NOT NULL,
                    period_end_exclusive TEXT NOT NULL,
                    summary_md           TEXT NOT NULL,
                    max_ripple           INTEGER NOT NULL DEFAULT 3,
                    event_count          INTEGER NOT NULL DEFAULT 0,
                    generated_run_id     TEXT NOT NULL,
                    created_at           TEXT NOT NULL,
                    updated_at           TEXT NOT NULL,
                    CHECK (granularity IN ('week', 'month')),
                    CHECK (max_ripple BETWEEN 1 AND 5),
                    UNIQUE(agent_id, granularity, period_key)
                );

                CREATE INDEX IF NOT EXISTS idx_episode_rollups_agent_period
                    ON episode_rollups(agent_id, granularity, period_start);

                CREATE INDEX IF NOT EXISTS idx_episode_rollups_agent_ripple
                    ON episode_rollups(agent_id, granularity, max_ripple, period_start);",
            )
            .unwrap();

            conn.execute(
                "CREATE TABLE IF NOT EXISTS db_meta (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                )",
                [],
            )
            .unwrap();

            super::set_schema_version(&conn, 6, "test v6 baseline").unwrap();
        }

        new_unchecked_for_test(&db_path)
    }

    fn run_v7_migration(db: &super::super::Database) {
        let conn = db.get_conn().expect("pool");
        super::run_migrations(&conn).expect("re-run migrations");
    }

    #[test]
    fn migration_v6_to_v7_creates_sleep_run_steps() {
        // Arrange: v6 DB with an existing sleep run
        let dir = tempfile::tempdir().expect("tempdir");
        let db = create_v6_db(&dir);
        {
            let conn = db.get_conn().expect("pool");
            conn.execute(
                "INSERT INTO sleep_runs (id, agent_id, status, trigger_type, started_at)
                 VALUES ('existing-run-1', 'agent-a', 'success', 'manual', '2024-01-01T00:00:00Z')",
                [],
            )
            .expect("insert existing run");
        }

        // Act: run v7 migration
        run_v7_migration(&db);

        // Assert: schema version advanced past v7
        let conn = db.get_conn().expect("pool");
        let version: String = conn
            .query_row(
                "SELECT value FROM db_meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .expect("schema version");
        assert!(
            version.parse::<i64>().unwrap() >= 7,
            "schema version should be at least 7"
        );

        // Assert: sleep_run_steps table exists
        let exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='sleep_run_steps'",
                [],
                |row| row.get(0),
            )
            .expect("check table");
        assert!(
            exists,
            "sleep_run_steps table should exist after v7 migration"
        );

        // Assert: all expected columns exist
        let mut stmt = conn
            .prepare("PRAGMA table_info(sleep_run_steps)")
            .expect("prepare pragma");
        let columns: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .expect("query")
            .map(|r| r.expect("col"))
            .collect();
        for expected in &[
            "sleep_run_id",
            "step_name",
            "status",
            "started_at",
            "finished_at",
            "input_tokens",
            "output_tokens",
            "error_message",
            "metadata_json",
        ] {
            assert!(
                columns.iter().any(|c| c == *expected),
                "missing column: {expected}"
            );
        }

        // Assert: CHECK constraint rejects invalid step_name
        let invalid_step = conn.execute(
            "INSERT INTO sleep_run_steps (sleep_run_id, step_name, status)
             VALUES ('existing-run-1', 'invalid_step', 'pending')",
            [],
        );
        assert!(invalid_step.is_err(), "should reject invalid step_name");

        // Assert: CHECK constraint rejects invalid status
        let invalid_status = conn.execute(
            "INSERT INTO sleep_run_steps (sleep_run_id, step_name, status)
             VALUES ('existing-run-1', 'event_extraction', 'invalid_status')",
            [],
        );
        assert!(invalid_status.is_err(), "should reject invalid status");

        // Assert: valid step rows can be inserted
        conn.execute(
            "INSERT INTO sleep_run_steps (sleep_run_id, step_name, status)
             VALUES ('existing-run-1', 'event_extraction', 'pending')",
            [],
        )
        .expect("insert valid step");

        // Assert: composite PK prevents duplicate (sleep_run_id, step_name)
        let duplicate = conn.execute(
            "INSERT INTO sleep_run_steps (sleep_run_id, step_name, status)
             VALUES ('existing-run-1', 'event_extraction', 'running')",
            [],
        );
        assert!(duplicate.is_err(), "should reject duplicate composite PK");

        // Assert: FK cascade — deleting sleep_run deletes its steps
        conn.execute("DELETE FROM sleep_runs WHERE id = 'existing-run-1'", [])
            .expect("delete run");
        let step_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sleep_run_steps WHERE sleep_run_id = 'existing-run-1'",
                [],
                |row| row.get(0),
            )
            .expect("count steps");
        assert_eq!(step_count, 0, "FK cascade should delete child steps");

        // Assert: search index exists
        let index_exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='index' AND name='idx_sleep_run_steps_step_status'",
                [],
                |row| row.get(0),
            )
            .expect("check index");
        assert!(
            index_exists,
            "idx_sleep_run_steps_step_status index should exist"
        );
    }

    // --- v8: sleep_step_checkpoints -------------------------------------------

    fn create_v7_db(dir: &tempfile::TempDir) -> super::super::Database {
        let db_path = dir.path().join("runtime").join("egopulse.db");
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
            conn.busy_timeout(std::time::Duration::from_secs(5))
                .unwrap();

            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS chats (
                    chat_id INTEGER PRIMARY KEY,
                    chat_title TEXT,
                    chat_type TEXT NOT NULL DEFAULT 'private',
                    last_message_time TEXT NOT NULL,
                    channel TEXT,
                    external_chat_id TEXT,
                    agent_id TEXT NOT NULL DEFAULT 'default'
                );
                CREATE UNIQUE INDEX IF NOT EXISTS idx_chats_channel_external_chat_id
                    ON chats(channel, external_chat_id);
                CREATE TABLE IF NOT EXISTS messages (
                    id TEXT NOT NULL, chat_id INTEGER NOT NULL,
                    sender_id TEXT NOT NULL, content TEXT NOT NULL,
                    sender_kind TEXT NOT NULL, timestamp TEXT NOT NULL,
                    message_kind TEXT NOT NULL DEFAULT 'message',
                    recipient_agent_id TEXT,
                    PRIMARY KEY (id, chat_id)
                );
                CREATE INDEX IF NOT EXISTS idx_messages_chat_timestamp ON messages(chat_id, timestamp);
                CREATE TABLE IF NOT EXISTS sessions (
                    chat_id INTEGER PRIMARY KEY, messages_json TEXT NOT NULL, updated_at TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS tool_calls (
                    id TEXT NOT NULL, chat_id INTEGER NOT NULL, message_id TEXT NOT NULL,
                    tool_name TEXT NOT NULL, tool_input TEXT NOT NULL, tool_output TEXT,
                    timestamp TEXT NOT NULL,
                    PRIMARY KEY (id, chat_id, message_id),
                    FOREIGN KEY (chat_id) REFERENCES chats(chat_id)
                );
                CREATE INDEX IF NOT EXISTS idx_tool_calls_chat_id ON tool_calls(chat_id);
                CREATE INDEX IF NOT EXISTS idx_tool_calls_chat_message_id ON tool_calls(chat_id, message_id);
                CREATE TABLE IF NOT EXISTS llm_usage_logs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, chat_id INTEGER NOT NULL,
                    caller_channel TEXT NOT NULL, provider TEXT NOT NULL, model TEXT NOT NULL,
                    input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL,
                    total_tokens INTEGER NOT NULL, request_kind TEXT NOT NULL DEFAULT 'agent_loop',
                    created_at TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_llm_usage_chat_created ON llm_usage_logs(chat_id, created_at);
                CREATE INDEX IF NOT EXISTS idx_llm_usage_created ON llm_usage_logs(created_at);
                CREATE TABLE IF NOT EXISTS sleep_runs (
                    id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, status TEXT NOT NULL,
                    trigger_type TEXT NOT NULL, started_at TEXT NOT NULL, finished_at TEXT,
                    source_chats_json TEXT NOT NULL DEFAULT '[]', source_digest_md TEXT,
                    input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0,
                    total_tokens INTEGER NOT NULL DEFAULT 0, error_message TEXT
                );
                CREATE INDEX IF NOT EXISTS idx_sleep_runs_agent_started ON sleep_runs(agent_id, started_at);
                CREATE INDEX IF NOT EXISTS idx_sleep_runs_agent_status ON sleep_runs(agent_id, status);
                CREATE TABLE IF NOT EXISTS memory_snapshots (
                    id TEXT PRIMARY KEY, run_id TEXT NOT NULL, agent_id TEXT NOT NULL,
                    file TEXT NOT NULL, content_before TEXT NOT NULL, content_after TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_memory_snapshots_run_id ON memory_snapshots(run_id);
                CREATE INDEX IF NOT EXISTS idx_memory_snapshots_agent_created ON memory_snapshots(agent_id, created_at);
                CREATE TABLE IF NOT EXISTS pulse_runs (
                    id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, intention_id TEXT NOT NULL,
                    due_key TEXT NOT NULL, chat_id INTEGER, message_id TEXT, status TEXT NOT NULL,
                    started_at TEXT NOT NULL, finished_at TEXT, output_kind TEXT, output_text TEXT,
                    error_message TEXT
                );
                CREATE UNIQUE INDEX IF NOT EXISTS idx_pulse_runs_due ON pulse_runs(agent_id, intention_id, due_key);
                CREATE INDEX IF NOT EXISTS idx_pulse_runs_agent_started ON pulse_runs(agent_id, started_at);
                CREATE INDEX IF NOT EXISTS idx_pulse_runs_chat_id ON pulse_runs(chat_id);
                CREATE TABLE IF NOT EXISTS episode_events (
                    id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, experienced_at TEXT NOT NULL,
                    encoded_at TEXT NOT NULL, kind TEXT NOT NULL, title TEXT NOT NULL,
                    body_md TEXT NOT NULL, ripple_strength INTEGER NOT NULL DEFAULT 3,
                    certainty TEXT NOT NULL DEFAULT 'stated', sleep_run_id TEXT NOT NULL,
                    source_refs_json TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                    CHECK (kind IN ('self', 'relationship', 'world', 'feat', 'anomaly', 'decision', 'insight', 'rhythm')),
                    CHECK (ripple_strength BETWEEN 1 AND 5),
                    CHECK (certainty IN ('stated', 'derived', 'tentative'))
                );
                CREATE INDEX IF NOT EXISTS idx_episode_events_agent_experienced ON episode_events(agent_id, experienced_at);
                CREATE INDEX IF NOT EXISTS idx_episode_events_agent_kind_experienced ON episode_events(agent_id, kind, experienced_at);
                CREATE INDEX IF NOT EXISTS idx_episode_events_agent_ripple_experienced ON episode_events(agent_id, ripple_strength, experienced_at);
                CREATE INDEX IF NOT EXISTS idx_episode_events_sleep_run ON episode_events(sleep_run_id);
                CREATE TABLE IF NOT EXISTS episode_rollups (
                    id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, granularity TEXT NOT NULL,
                    period_key TEXT NOT NULL, period_start TEXT NOT NULL, period_end_exclusive TEXT NOT NULL,
                    summary_md TEXT NOT NULL, max_ripple INTEGER NOT NULL DEFAULT 3,
                    event_count INTEGER NOT NULL DEFAULT 0, generated_run_id TEXT NOT NULL,
                    created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                    CHECK (granularity IN ('week', 'month')),
                    CHECK (max_ripple BETWEEN 1 AND 5),
                    UNIQUE(agent_id, granularity, period_key)
                );
                CREATE INDEX IF NOT EXISTS idx_episode_rollups_agent_period ON episode_rollups(agent_id, granularity, period_start);
                CREATE INDEX IF NOT EXISTS idx_episode_rollups_agent_ripple ON episode_rollups(agent_id, granularity, max_ripple, period_start);
                CREATE TABLE IF NOT EXISTS sleep_run_steps (
                    sleep_run_id TEXT NOT NULL,
                    step_name TEXT NOT NULL CHECK (step_name IN ('event_extraction', 'episodic_update', 'semantic_update', 'prospective_update')),
                    status TEXT NOT NULL CHECK (status IN ('pending', 'running', 'success', 'failed', 'skipped')),
                    started_at TEXT, finished_at TEXT,
                    input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0,
                    error_message TEXT, metadata_json TEXT,
                    PRIMARY KEY (sleep_run_id, step_name),
                    FOREIGN KEY (sleep_run_id) REFERENCES sleep_runs(id) ON DELETE CASCADE
                );
            CREATE INDEX IF NOT EXISTS idx_sleep_run_steps_step_status
                ON sleep_run_steps(step_name, status, started_at);",
            )
            .unwrap();

            conn.execute(
                "CREATE TABLE IF NOT EXISTS db_meta (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                )",
                [],
            )
            .unwrap();

            super::set_schema_version(&conn, 7, "test v7 baseline").unwrap();
        }

        new_unchecked_for_test(&db_path)
    }

    #[test]
    fn migration_v7_to_v8_creates_validated_sleep_checkpoints() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let db = create_v7_db(&dir);

        // Act
        let conn = db.get_conn().expect("pool");
        super::run_migrations(&conn).expect("re-run migrations");

        // Assert: schema version advanced past v8
        let version: String = conn
            .query_row(
                "SELECT value FROM db_meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .expect("schema version");
        assert!(
            version.parse::<i64>().unwrap() >= 8,
            "schema version should be at least 8"
        );

        // Assert: table exists
        let exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='sleep_step_checkpoints'",
                [],
                |row| row.get(0),
            )
            .expect("check table");
        assert!(exists, "sleep_step_checkpoints should exist");

        // Assert: valid rows can be inserted
        conn.execute(
            "INSERT INTO sleep_step_checkpoints
                (agent_id, step_name, source_kind, source_id, cursor_at, cursor_id, updated_at)
             VALUES ('agent-a', 'event_extraction', 'messages', 'chat-1', '2024-01-01T00:00:00Z', 'msg-1', '2024-01-01T00:00:00Z')",
            [],
        ).expect("insert valid checkpoint");

        // Assert: episodic_update is rejected (no checkpoint for derived step)
        let rejected = conn.execute(
            "INSERT INTO sleep_step_checkpoints
                (agent_id, step_name, source_kind, source_id, cursor_at, cursor_id, updated_at)
             VALUES ('agent-a', 'episodic_update', 'messages', 'chat-1', '2024-01-01T00:00:00Z', 'msg-1', '2024-01-01T00:00:00Z')",
            [],
        );
        assert!(
            rejected.is_err(),
            "should reject episodic_update checkpoint"
        );

        // Assert: semantic_update + messages is rejected (wrong source_kind)
        let rejected = conn.execute(
            "INSERT INTO sleep_step_checkpoints
                (agent_id, step_name, source_kind, source_id, cursor_at, cursor_id, updated_at)
             VALUES ('agent-a', 'semantic_update', 'messages', 'chat-1', '2024-01-01T00:00:00Z', 'msg-1', '2024-01-01T00:00:00Z')",
            [],
        );
        assert!(
            rejected.is_err(),
            "should reject semantic_update + messages"
        );
    }

    #[test]
    fn sleep_checkpoint_schema_rejects_invalid_step_source_pairs() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let db = create_v7_db(&dir);
        let conn = db.get_conn().expect("pool");
        super::run_migrations(&conn).expect("migrations");

        // Assert: prospective_update + episode_events is rejected
        let rejected = conn.execute(
            "INSERT INTO sleep_step_checkpoints
                (agent_id, step_name, source_kind, source_id, cursor_at, cursor_id, updated_at)
             VALUES ('agent-a', 'prospective_update', 'episode_events', 'agent-a', '2024-01-01T00:00:00Z', 'evt-1', '2024-01-01T00:00:00Z')",
            [],
        );
        assert!(
            rejected.is_err(),
            "should reject prospective_update + episode_events"
        );

        // Assert: event_extraction + episode_events is rejected
        let rejected = conn.execute(
            "INSERT INTO sleep_step_checkpoints
                (agent_id, step_name, source_kind, source_id, cursor_at, cursor_id, updated_at)
             VALUES ('agent-a', 'event_extraction', 'episode_events', 'agent-a', '2024-01-01T00:00:00Z', 'evt-1', '2024-01-01T00:00:00Z')",
            [],
        );
        assert!(
            rejected.is_err(),
            "should reject event_extraction + episode_events"
        );

        // Assert: semantic_update + episode_events is valid
        conn.execute(
            "INSERT INTO sleep_step_checkpoints
                (agent_id, step_name, source_kind, source_id, cursor_at, cursor_id, updated_at)
             VALUES ('agent-a', 'semantic_update', 'episode_events', 'agent-a', '2024-01-01T00:00:00Z', 'evt-1', '2024-01-01T00:00:00Z')",
            [],
        )
        .expect("semantic_update + episode_events should be valid");
    }

    // --- v22: drop prospective memory ----------------------------------------

    /// Creates a v22 database, then restores the v21 sleep tables (old CHECK
    /// constraints) and seeds one row of each prospective shape.
    fn create_v21_sleep_state(dir: &tempfile::TempDir) -> super::super::Database {
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = crate::test_support::open_database(&db_path).expect("db");
        {
            let conn = db.get_conn().expect("conn");
            conn.execute_batch(
                "DROP TABLE sleep_run_steps;
                 DROP TABLE sleep_step_checkpoints;
                 DROP TABLE memory_snapshots;

                 CREATE TABLE sleep_run_steps (
                    sleep_run_id    TEXT NOT NULL,
                    step_name       TEXT NOT NULL CHECK (step_name IN ('event_extraction', 'episodic_update', 'semantic_update', 'prospective_update')),
                    status          TEXT NOT NULL CHECK (status IN ('pending', 'running', 'success', 'failed', 'skipped')),
                    started_at      TEXT,
                    finished_at     TEXT,
                    input_tokens    INTEGER NOT NULL DEFAULT 0,
                    output_tokens   INTEGER NOT NULL DEFAULT 0,
                    error_message   TEXT,
                    metadata_json   TEXT,
                    PRIMARY KEY (sleep_run_id, step_name),
                    FOREIGN KEY (sleep_run_id) REFERENCES sleep_runs(id) ON DELETE CASCADE
                 );
                 CREATE INDEX idx_sleep_run_steps_step_status
                    ON sleep_run_steps(step_name, status, started_at);

                 CREATE TABLE sleep_step_checkpoints (
                    agent_id     TEXT NOT NULL,
                    step_name    TEXT NOT NULL,
                    source_kind  TEXT NOT NULL,
                    source_id    TEXT NOT NULL,
                    cursor_at    TEXT NOT NULL,
                    cursor_id    TEXT NOT NULL,
                    updated_at   TEXT NOT NULL,
                    PRIMARY KEY (agent_id, step_name, source_kind, source_id),
                    CHECK (step_name IN ('event_extraction', 'semantic_update', 'prospective_update')),
                    CHECK (source_kind IN ('messages', 'episode_events')),
                    CHECK (
                        (step_name IN ('event_extraction', 'prospective_update') AND source_kind = 'messages')
                        OR (step_name = 'semantic_update' AND source_kind = 'episode_events')
                    )
                 );

                 CREATE TABLE memory_snapshots (
                    id              TEXT PRIMARY KEY,
                    run_id          TEXT NOT NULL,
                    agent_id        TEXT NOT NULL,
                    file            TEXT NOT NULL,
                    content_before  TEXT NOT NULL,
                    content_after   TEXT NOT NULL,
                    created_at      TEXT NOT NULL,
                    UNIQUE (run_id, file),
                    FOREIGN KEY (run_id) REFERENCES sleep_runs(id) ON DELETE CASCADE,
                    CHECK (file IN ('episodic', 'semantic', 'prospective'))
                 );
                 CREATE INDEX idx_memory_snapshots_run_id ON memory_snapshots(run_id);
                 CREATE INDEX idx_memory_snapshots_agent_created
                    ON memory_snapshots(agent_id, created_at);

                 INSERT INTO sleep_runs (id, agent_id, status, trigger_type, started_at)
                 VALUES ('run-1', 'agent-a', 'running', 'manual', '2026-01-01T00:00:00Z');

                 INSERT INTO sleep_run_steps (sleep_run_id, step_name, status) VALUES
                    ('run-1', 'event_extraction', 'success'),
                    ('run-1', 'episodic_update', 'success'),
                    ('run-1', 'semantic_update', 'success'),
                    ('run-1', 'prospective_update', 'success');

                 INSERT INTO sleep_step_checkpoints
                    (agent_id, step_name, source_kind, source_id, cursor_at, cursor_id, updated_at)
                 VALUES
                    ('agent-a', 'event_extraction', 'messages', '1', '2026-01-01T00:00:01Z', 'm-1', '2026-01-01T00:00:01Z'),
                    ('agent-a', 'prospective_update', 'messages', '1', '2026-01-01T00:00:01Z', 'm-1', '2026-01-01T00:00:01Z'),
                    ('agent-a', 'semantic_update', 'episode_events', 'agent-a', '2026-01-01T00:00:01Z', 'e-1', '2026-01-01T00:00:01Z');

                 INSERT INTO memory_snapshots
                    (id, run_id, agent_id, file, content_before, content_after, created_at)
                 VALUES
                    ('s-ep', 'run-1', 'agent-a', 'episodic', 'old', 'new', '2026-01-01T00:00:00Z'),
                    ('s-sem', 'run-1', 'agent-a', 'semantic', 'old', 'new', '2026-01-01T00:00:00Z'),
                    ('s-pro', 'run-1', 'agent-a', 'prospective', 'old', 'new', '2026-01-01T00:00:00Z');",
            )
            .expect("create v21 sleep state");
            super::set_schema_version(&conn, 21, "test v21 baseline").expect("set version");
        }
        db
    }

    fn schema_version_of(db: &super::super::Database) -> i64 {
        let conn = db.get_conn().expect("conn");
        conn.query_row(
            "SELECT value FROM db_meta WHERE key = 'schema_version'",
            [],
            |row| row.get::<_, String>(0),
        )
        .expect("schema version")
        .parse()
        .expect("numeric version")
    }

    #[test]
    fn migration_v22_drops_prospective_rows_and_constraints() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let db = create_v21_sleep_state(&dir);

        // Act
        {
            let conn = db.get_conn().expect("conn");
            super::run_migrations(&conn).expect("migrate to v22");
        }

        // Assert: prospective rows are gone, the rest remain.
        let conn = db.get_conn().expect("conn");
        let steps: Vec<String> = conn
            .prepare("SELECT step_name FROM sleep_run_steps ORDER BY step_name")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect");
        assert_eq!(
            steps,
            vec!["episodic_update", "event_extraction", "semantic_update"]
        );
        let checkpoints: Vec<String> = conn
            .prepare("SELECT step_name FROM sleep_step_checkpoints ORDER BY step_name")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect");
        assert_eq!(checkpoints, vec!["event_extraction", "semantic_update"]);
        let snapshots: Vec<String> = conn
            .prepare("SELECT file FROM memory_snapshots ORDER BY file")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect");
        assert_eq!(snapshots, vec!["episodic", "semantic"]);

        // Assert: the retired values are rejected by the new CHECK constraints.
        assert!(
            conn.execute(
                "INSERT INTO sleep_run_steps (sleep_run_id, step_name, status)
                 VALUES ('run-1', 'prospective_update', 'pending')",
                [],
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "INSERT INTO sleep_step_checkpoints
                    (agent_id, step_name, source_kind, source_id, cursor_at, cursor_id, updated_at)
                 VALUES ('agent-a', 'prospective_update', 'messages', '1', '2026-01-01T00:00:02Z', 'm-2', '2026-01-01T00:00:02Z')",
                [],
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "INSERT INTO memory_snapshots
                    (id, run_id, agent_id, file, content_before, content_after, created_at)
                 VALUES ('s-pro-2', 'run-1', 'agent-a', 'prospective', 'a', 'b', '2026-01-01T00:00:02Z')",
                [],
            )
            .is_err()
        );

        assert_eq!(schema_version_of(&db), super::SCHEMA_VERSION);
    }

    #[test]
    fn migration_v22_is_idempotent_on_rerun() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let db = create_v21_sleep_state(&dir);
        {
            let conn = db.get_conn().expect("conn");
            super::run_migrations(&conn).expect("first migration");
        }

        // Act
        rollback_schema(&db, 21, "v22 rerun");

        // Assert: data survives and the schema stays at v22.
        let conn = db.get_conn().expect("conn");
        let step_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM sleep_run_steps", [], |row| row.get(0))
            .expect("count steps");
        assert_eq!(step_count, 3);
        let checkpoint_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM sleep_step_checkpoints", [], |row| {
                row.get(0)
            })
            .expect("count checkpoints");
        assert_eq!(checkpoint_count, 2);
        let snapshot_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM memory_snapshots", [], |row| {
                row.get(0)
            })
            .expect("count snapshots");
        assert_eq!(snapshot_count, 2);
        assert_eq!(schema_version_of(&db), super::SCHEMA_VERSION);
    }

    // --- v9: memory_snapshots constraints -------------------------------------

    fn create_v8_db(dir: &tempfile::TempDir) -> super::super::Database {
        let db_path = dir.path().join("runtime").join("egopulse.db");
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
            conn.busy_timeout(std::time::Duration::from_secs(5))
                .unwrap();

            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS chats (
                    chat_id INTEGER PRIMARY KEY, chat_title TEXT,
                    chat_type TEXT NOT NULL DEFAULT 'private', last_message_time TEXT NOT NULL,
                    channel TEXT, external_chat_id TEXT, agent_id TEXT NOT NULL DEFAULT 'default'
                );
                CREATE UNIQUE INDEX IF NOT EXISTS idx_chats_channel_external_chat_id ON chats(channel, external_chat_id);
                CREATE TABLE IF NOT EXISTS messages (
                    id TEXT NOT NULL, chat_id INTEGER NOT NULL, sender_id TEXT NOT NULL,
                    content TEXT NOT NULL, sender_kind TEXT NOT NULL, timestamp TEXT NOT NULL,
                    message_kind TEXT NOT NULL DEFAULT 'message', recipient_agent_id TEXT,
                    PRIMARY KEY (id, chat_id)
                );
                CREATE INDEX IF NOT EXISTS idx_messages_chat_timestamp ON messages(chat_id, timestamp);
                CREATE TABLE IF NOT EXISTS sessions (
                    chat_id INTEGER PRIMARY KEY, messages_json TEXT NOT NULL, updated_at TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS tool_calls (
                    id TEXT NOT NULL, chat_id INTEGER NOT NULL, message_id TEXT NOT NULL,
                    tool_name TEXT NOT NULL, tool_input TEXT NOT NULL, tool_output TEXT,
                    timestamp TEXT NOT NULL, PRIMARY KEY (id, chat_id, message_id),
                    FOREIGN KEY (chat_id) REFERENCES chats(chat_id)
                );
                CREATE INDEX IF NOT EXISTS idx_tool_calls_chat_id ON tool_calls(chat_id);
                CREATE INDEX IF NOT EXISTS idx_tool_calls_chat_message_id ON tool_calls(chat_id, message_id);
                CREATE TABLE IF NOT EXISTS llm_usage_logs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, chat_id INTEGER NOT NULL,
                    caller_channel TEXT NOT NULL, provider TEXT NOT NULL, model TEXT NOT NULL,
                    input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL,
                    total_tokens INTEGER NOT NULL, request_kind TEXT NOT NULL DEFAULT 'agent_loop',
                    created_at TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_llm_usage_chat_created ON llm_usage_logs(chat_id, created_at);
                CREATE INDEX IF NOT EXISTS idx_llm_usage_created ON llm_usage_logs(created_at);
                CREATE TABLE IF NOT EXISTS sleep_runs (
                    id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, status TEXT NOT NULL,
                    trigger_type TEXT NOT NULL, started_at TEXT NOT NULL, finished_at TEXT,
                    source_chats_json TEXT NOT NULL DEFAULT '[]', source_digest_md TEXT,
                    input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0,
                    total_tokens INTEGER NOT NULL DEFAULT 0, error_message TEXT
                );
                CREATE INDEX IF NOT EXISTS idx_sleep_runs_agent_started ON sleep_runs(agent_id, started_at);
                CREATE INDEX IF NOT EXISTS idx_sleep_runs_agent_status ON sleep_runs(agent_id, status);
                CREATE TABLE IF NOT EXISTS memory_snapshots (
                    id TEXT PRIMARY KEY, run_id TEXT NOT NULL, agent_id TEXT NOT NULL,
                    file TEXT NOT NULL, content_before TEXT NOT NULL, content_after TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_memory_snapshots_run_id ON memory_snapshots(run_id);
                CREATE INDEX IF NOT EXISTS idx_memory_snapshots_agent_created ON memory_snapshots(agent_id, created_at);
                CREATE TABLE IF NOT EXISTS pulse_runs (
                    id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, intention_id TEXT NOT NULL,
                    due_key TEXT NOT NULL, chat_id INTEGER, message_id TEXT, status TEXT NOT NULL,
                    started_at TEXT NOT NULL, finished_at TEXT, output_kind TEXT, output_text TEXT,
                    error_message TEXT
                );
                CREATE UNIQUE INDEX IF NOT EXISTS idx_pulse_runs_due ON pulse_runs(agent_id, intention_id, due_key);
                CREATE INDEX IF NOT EXISTS idx_pulse_runs_agent_started ON pulse_runs(agent_id, started_at);
                CREATE INDEX IF NOT EXISTS idx_pulse_runs_chat_id ON pulse_runs(chat_id);
                CREATE TABLE IF NOT EXISTS episode_events (
                    id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, experienced_at TEXT NOT NULL,
                    encoded_at TEXT NOT NULL, kind TEXT NOT NULL, title TEXT NOT NULL,
                    body_md TEXT NOT NULL, ripple_strength INTEGER NOT NULL DEFAULT 3,
                    certainty TEXT NOT NULL DEFAULT 'stated', sleep_run_id TEXT NOT NULL,
                    source_refs_json TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                    CHECK (kind IN ('self', 'relationship', 'world', 'feat', 'anomaly', 'decision', 'insight', 'rhythm')),
                    CHECK (ripple_strength BETWEEN 1 AND 5),
                    CHECK (certainty IN ('stated', 'derived', 'tentative'))
                );
                CREATE INDEX IF NOT EXISTS idx_episode_events_agent_experienced ON episode_events(agent_id, experienced_at);
                CREATE INDEX IF NOT EXISTS idx_episode_events_agent_kind_experienced ON episode_events(agent_id, kind, experienced_at);
                CREATE INDEX IF NOT EXISTS idx_episode_events_agent_ripple_experienced ON episode_events(agent_id, ripple_strength, experienced_at);
                CREATE INDEX IF NOT EXISTS idx_episode_events_sleep_run ON episode_events(sleep_run_id);
                CREATE TABLE IF NOT EXISTS episode_rollups (
                    id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, granularity TEXT NOT NULL,
                    period_key TEXT NOT NULL, period_start TEXT NOT NULL, period_end_exclusive TEXT NOT NULL,
                    summary_md TEXT NOT NULL, max_ripple INTEGER NOT NULL DEFAULT 3,
                    event_count INTEGER NOT NULL DEFAULT 0, generated_run_id TEXT NOT NULL,
                    created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                    CHECK (granularity IN ('week', 'month')), CHECK (max_ripple BETWEEN 1 AND 5),
                    UNIQUE(agent_id, granularity, period_key)
                );
                CREATE INDEX IF NOT EXISTS idx_episode_rollups_agent_period ON episode_rollups(agent_id, granularity, period_start);
                CREATE INDEX IF NOT EXISTS idx_episode_rollups_agent_ripple ON episode_rollups(agent_id, granularity, max_ripple, period_start);
                CREATE TABLE IF NOT EXISTS sleep_run_steps (
                    sleep_run_id TEXT NOT NULL,
                    step_name TEXT NOT NULL CHECK (step_name IN ('event_extraction', 'episodic_update', 'semantic_update', 'prospective_update')),
                    status TEXT NOT NULL CHECK (status IN ('pending', 'running', 'success', 'failed', 'skipped')),
                    started_at TEXT, finished_at TEXT,
                    input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0,
                    error_message TEXT, metadata_json TEXT,
                    PRIMARY KEY (sleep_run_id, step_name),
                    FOREIGN KEY (sleep_run_id) REFERENCES sleep_runs(id) ON DELETE CASCADE
                );
                CREATE INDEX IF NOT EXISTS idx_sleep_run_steps_step_status ON sleep_run_steps(step_name, status, started_at);
                CREATE TABLE IF NOT EXISTS sleep_step_checkpoints (
                    agent_id TEXT NOT NULL, step_name TEXT NOT NULL, source_kind TEXT NOT NULL,
                    source_id TEXT NOT NULL, cursor_at TEXT NOT NULL, cursor_id TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    PRIMARY KEY (agent_id, step_name, source_kind, source_id),
                    CHECK (step_name IN ('event_extraction', 'semantic_update', 'prospective_update')),
                    CHECK (source_kind IN ('messages', 'episode_events')),
                    CHECK (
                        (step_name IN ('event_extraction', 'prospective_update') AND source_kind = 'messages')
                        OR (step_name = 'semantic_update' AND source_kind = 'episode_events')
                    )
                );",
            )
            .unwrap();

            conn.execute(
                "CREATE TABLE IF NOT EXISTS db_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
                [],
            )
            .unwrap();

            super::set_schema_version(&conn, 8, "test v8 baseline").unwrap();
        }

        new_unchecked_for_test(&db_path)
    }

    #[test]
    fn migration_v8_to_v9_rebuilds_memory_snapshots_with_constraints() {
        // Arrange: v8 DB with existing snapshots
        let dir = tempfile::tempdir().expect("tempdir");
        let db = create_v8_db(&dir);
        {
            let conn = db.get_conn().expect("pool");
            conn.execute(
                "INSERT INTO sleep_runs (id, agent_id, status, trigger_type, started_at)
                 VALUES ('run-1', 'agent-a', 'success', 'manual', '2024-01-01T00:00:00Z')",
                [],
            )
            .expect("insert run");
            conn.execute(
                "INSERT INTO memory_snapshots (id, run_id, agent_id, file, content_before, content_after, created_at)
                 VALUES ('snap-1', 'run-1', 'agent-a', 'episodic', 'before', 'after', '2024-01-01T00:00:00Z')",
                [],
            )
            .expect("insert snapshot");
        }

        // Act: run v9 migration
        let conn = db.get_conn().expect("pool");
        super::run_migrations(&conn).expect("migrations");

        // Assert: schema version advanced
        let version: String = conn
            .query_row(
                "SELECT value FROM db_meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .expect("version");
        assert_eq!(version.parse::<i64>().unwrap(), super::SCHEMA_VERSION);

        // Assert: existing snapshot preserved
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM memory_snapshots", [], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(count, 1, "existing snapshot should be preserved");

        // Assert: UNIQUE constraint rejects duplicate (run_id, file)
        let duplicate = conn.execute(
            "INSERT INTO memory_snapshots (id, run_id, agent_id, file, content_before, content_after, created_at)
             VALUES ('snap-2', 'run-1', 'agent-a', 'episodic', 'b2', 'a2', '2024-01-01T00:00:01Z')",
            [],
        );
        assert!(duplicate.is_err(), "should reject duplicate run_id+file");

        // Assert: CHECK constraint rejects invalid file
        let invalid_file = conn.execute(
            "INSERT INTO memory_snapshots (id, run_id, agent_id, file, content_before, content_after, created_at)
             VALUES ('snap-3', 'run-1', 'agent-a', 'invalid_file', 'b', 'a', '2024-01-01T00:00:00Z')",
            [],
        );
        assert!(invalid_file.is_err(), "should reject invalid file value");

        // Assert: FK constraint rejects non-existent run
        let invalid_run = conn.execute(
            "INSERT INTO memory_snapshots (id, run_id, agent_id, file, content_before, content_after, created_at)
             VALUES ('snap-4', 'nonexistent-run', 'agent-a', 'semantic', 'b', 'a', '2024-01-01T00:00:00Z')",
            [],
        );
        assert!(invalid_run.is_err(), "should reject non-existent run_id");
    }

    // --- v23: session snapshot envelope ---------------------------------------

    #[test]
    fn migration_v23_wraps_legacy_session_snapshots() {
        // Arrange: a current DB with a legacy array snapshot and an empty one.
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = crate::test_support::open_database(&db_path).expect("db");
        let legacy = db
            .resolve_or_create_chat_id("cli", "cli:v23-legacy", "private", "default")
            .expect("legacy chat");
        let empty = db
            .resolve_or_create_chat_id("cli", "cli:v23-empty", "private", "default")
            .expect("empty chat");
        let legacy_json =
            r#"[{"role":"user","content":"hi"},{"role":"assistant","content":"hello"}]"#;
        db.replace_session_snapshot(legacy, legacy_json, None)
            .expect("legacy session");
        db.replace_session_snapshot(empty, "[]", None)
            .expect("empty session");
        rollback_schema(&db, 22, "v23 wrap");

        // Assert: both snapshots are envelopes and the messages are verbatim.
        let conn = db.get_conn().expect("conn");
        let legacy_after: String = conn
            .query_row(
                "SELECT messages_json FROM sessions WHERE chat_id = ?1",
                rusqlite::params![legacy],
                |row| row.get(0),
            )
            .expect("legacy snapshot");
        let legacy_value: serde_json::Value =
            serde_json::from_str(&legacy_after).expect("envelope");
        assert_eq!(legacy_value["version"], 1);
        assert_eq!(
            legacy_value["messages"],
            serde_json::from_str::<serde_json::Value>(legacy_json).expect("legacy messages")
        );
        assert!(legacy_value["checkpoint"].is_null());
        assert!(legacy_value["last_usage"].is_null());

        let empty_after: String = conn
            .query_row(
                "SELECT messages_json FROM sessions WHERE chat_id = ?1",
                rusqlite::params![empty],
                |row| row.get(0),
            )
            .expect("empty snapshot");
        let empty_value: serde_json::Value = serde_json::from_str(&empty_after).expect("envelope");
        assert_eq!(empty_value["version"], 1);
        assert_eq!(
            empty_value["messages"].as_array().expect("messages").len(),
            0
        );

        // Act: re-run the migration block on the already-migrated rows.
        rollback_schema(&db, 22, "v23 rerun");

        // Assert: envelopes are left byte-identical (idempotent).
        let legacy_again: String = conn
            .query_row(
                "SELECT messages_json FROM sessions WHERE chat_id = ?1",
                rusqlite::params![legacy],
                |row| row.get(0),
            )
            .expect("legacy snapshot");
        assert_eq!(legacy_after, legacy_again);
        assert_eq!(schema_version_of(&db), super::SCHEMA_VERSION);
    }

    #[test]
    fn migration_v23_rejects_a_corrupt_snapshot() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = crate::test_support::open_database(&db_path).expect("db");
        let chat = db
            .resolve_or_create_chat_id("cli", "cli:v23-corrupt", "private", "default")
            .expect("chat");
        db.replace_session_snapshot(chat, "{not-json", None)
            .expect("corrupt session");

        // Act
        let conn = db.get_conn().expect("conn");
        conn.execute(
            "UPDATE db_meta SET value = '22' WHERE key = 'schema_version'",
            [],
        )
        .expect("rollback version");
        let result = super::run_migrations(&conn);

        // Assert: the migration does not silently discard the row.
        assert!(matches!(
            result,
            Err(egopulse_core::error::StorageError::InvalidSnapshot(_))
        ));
    }

    // --- v12: durable turn + integer seq/revision -----------------------------

    fn rollback_schema(db: &super::super::Database, to_version: i64, label: &str) {
        let conn = db.get_conn().expect("conn");
        conn.execute(
            "UPDATE db_meta SET value = ?1 WHERE key = 'schema_version'",
            [to_version.to_string()],
        )
        .unwrap_or_else(|e| panic!("rollback {label}: {e}"));
        super::run_migrations(&conn).expect("re-run migrations");
    }

    #[test]
    fn migration_v12_backfills_durable_state_and_preserves_history() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = crate::test_support::open_database(&db_path).expect("db");
        let chat = db
            .resolve_or_create_chat_id("cli", "cli:v12-state", "private", "default")
            .expect("chat");
        let empty_chat = db
            .resolve_or_create_chat_id("cli", "cli:v12-empty", "private", "default")
            .expect("empty chat");
        let llm_context = r#"[{"role":"user","content":"hi"}]"#;
        db.replace_session_snapshot(chat, llm_context, None)
            .expect("session");

        {
            let conn = db.get_conn().expect("conn");
            // Insert out of id/timestamp order and include a same-timestamp pair.
            for (id, content, sender_kind, timestamp) in [
                ("m-b", "second", "assistant", "2024-01-01T00:00:01Z"),
                ("m-c", "third", "assistant", "2024-01-01T00:00:00Z"),
                ("m-a", "first", "user", "2024-01-01T00:00:00Z"),
            ] {
                conn.execute(
                    "INSERT INTO messages (id, chat_id, sender_id, content, sender_kind, timestamp, message_kind)
                     VALUES (?1, ?2, 'a', ?3, ?4, ?5, 'message')",
                    rusqlite::params![id, chat, content, sender_kind, timestamp],
                )
                .expect("insert message");
            }
            conn.execute(
                "INSERT INTO tool_calls (id, chat_id, message_id, tool_name, tool_input, tool_output, timestamp)
                 VALUES ('tc-done', ?1, 'm-a', 'shell', '{}', '{\"ok\":true}', '2024-01-01T00:00:00Z')",
                rusqlite::params![chat],
            )
            .expect("insert done tool call");
            conn.execute(
                "INSERT INTO tool_calls (id, chat_id, message_id, tool_name, tool_input, tool_output, timestamp)
                 VALUES ('tc-pending', ?1, 'm-b', 'shell', '{}', NULL, '2024-01-01T00:00:01Z')",
                rusqlite::params![chat],
            )
            .expect("insert pending tool call");
        }

        let before: Vec<(String, String)> = {
            let conn = db.get_conn().expect("conn");
            conn.prepare(
                "SELECT id, content FROM messages WHERE chat_id = ?1 ORDER BY timestamp, id",
            )
            .expect("prepare")
            .query_map(rusqlite::params![chat], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect")
        };

        rollback_schema(&db, 11, "v12");

        let conn = db.get_conn().expect("conn");
        let rows: Vec<(String, i64)> = conn
            .prepare("SELECT id, seq FROM messages WHERE chat_id = ?1 ORDER BY seq")
            .expect("prepare")
            .query_map(rusqlite::params![chat], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect");
        assert_eq!(
            rows,
            vec![
                ("m-a".to_string(), 1),
                ("m-c".to_string(), 2),
                ("m-b".to_string(), 3),
            ],
            "seq must follow (timestamp, id) order"
        );

        let (revision, next_seq): (i64, i64) = conn
            .query_row(
                "SELECT revision, next_message_seq FROM chats WHERE chat_id = ?1",
                rusqlite::params![chat],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("chat state");
        assert_eq!((revision, next_seq), (3, 4));
        let empty_state: (i64, i64) = conn
            .query_row(
                "SELECT revision, next_message_seq FROM chats WHERE chat_id = ?1",
                rusqlite::params![empty_chat],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("empty chat state");
        assert_eq!(empty_state, (0, 1));

        let (snapshot_through, json): (i64, String) = conn
            .query_row(
                "SELECT snapshot_through_seq, messages_json FROM sessions WHERE chat_id = ?1",
                rusqlite::params![chat],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("session state");
        assert_eq!(snapshot_through, 3);
        let migrated: serde_json::Value = serde_json::from_str(&json).expect("envelope");
        assert_eq!(migrated["version"], 1);
        assert!(migrated["checkpoint"].is_null());
        assert!(migrated["last_usage"].is_null());
        assert_eq!(
            migrated["messages"],
            serde_json::from_str::<serde_json::Value>(llm_context).expect("legacy messages")
        );

        let tool_states: Vec<(String, String)> = conn
            .prepare("SELECT id, state FROM tool_calls ORDER BY id")
            .expect("prepare tool state")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query tool state")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect tool state");
        assert_eq!(
            tool_states,
            vec![
                ("tc-done".to_string(), "succeeded".to_string()),
                ("tc-pending".to_string(), "uncertain".to_string()),
            ]
        );

        let after = db.get_all_messages(chat).expect("messages after");
        assert_eq!(
            before,
            after
                .iter()
                .map(|message| (message.id.clone(), message.content.clone()))
                .collect::<Vec<_>>(),
            "message history must be unchanged by migration"
        );
    }

    #[test]
    fn migration_v12_is_idempotent_on_rerun() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = crate::test_support::open_database(&db_path).expect("db");
        let chat = db
            .resolve_or_create_chat_id("cli", "cli:v12-idem", "private", "default")
            .expect("chat");
        {
            let conn = db.get_conn().expect("conn");
            conn.execute(
                "INSERT INTO messages (id, chat_id, sender_id, content, sender_kind, timestamp, message_kind)
                 VALUES ('m-1', ?1, 'a', 'only', 'user', '2024-01-01T00:00:00Z', 'message')",
                rusqlite::params![chat],
            )
            .expect("insert");
        }

        // Act: roll back and re-run the v12 block twice.
        rollback_schema(&db, 11, "v12 first");
        rollback_schema(&db, 11, "v12 second");

        // Assert: no duplicated seq, no duplicate turn_runs, schema version is current.
        let conn = db.get_conn().expect("conn");
        let seqs: Vec<i64> = conn
            .prepare("SELECT seq FROM messages WHERE chat_id = ?1 ORDER BY seq")
            .expect("prepare")
            .query_map(rusqlite::params![chat], |row| row.get(0))
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect");
        assert_eq!(seqs, vec![1], "no duplicate events");
        let turn_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM turn_runs", [], |row| row.get(0))
            .expect("count");
        assert_eq!(turn_count, 0, "backfill creates no turns");
        let version: String = conn
            .query_row(
                "SELECT value FROM db_meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .expect("version");
        assert_eq!(version.parse::<i64>().unwrap(), super::SCHEMA_VERSION);
    }

    #[test]
    fn secret_migration_v3_backfills_conversation_extensions() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("secret.db");
        let db = crate::test_support::open_secret_database(&db_path).expect("secret db");
        let chat = db
            .resolve_or_create_chat_id("discord", "discord:9:agent:x", "private", "x")
            .expect("chat");
        {
            let conn = db.get_conn().expect("conn");
            conn.execute(
                "INSERT INTO messages (id, chat_id, sender_id, content, sender_kind, timestamp, message_kind)
                 VALUES ('s-1', ?1, 'u', 'secret hello', 'user', '2024-01-01T00:00:00Z', 'message')",
                rusqlite::params![chat],
            )
            .expect("insert");
            conn.execute(
                "UPDATE db_meta SET value = '2' WHERE key = 'schema_version'",
                [],
            )
            .expect("rollback to v2");
            super::run_secret_migrations(&conn).expect("re-run secret migrations");
        }

        // Assert
        let conn = db.get_conn().expect("conn");
        let seq: i64 = conn
            .query_row("SELECT seq FROM messages WHERE id = 's-1'", [], |row| {
                row.get(0)
            })
            .expect("seq");
        assert_eq!(seq, 1);
        let (revision, next_seq): (i64, i64) = conn
            .query_row(
                "SELECT revision, next_message_seq FROM chats WHERE chat_id = ?1",
                rusqlite::params![chat],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("chats");
        assert_eq!(revision, 1);
        assert_eq!(next_seq, 2);
        // turn_runs exists on secret DB too so secret conversations get the same lifecycle.
        let turn_table: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='turn_runs'",
                [],
                |row| row.get(0),
            )
            .expect("turn_runs presence");
        assert_eq!(turn_table, 1);
    }

    fn llm_usage_has_cached_input_tokens(conn: &rusqlite::Connection) -> bool {
        conn.prepare("PRAGMA table_info(llm_usage_logs)")
            .expect("table_info")
            .query_map([], |row| row.get::<_, String>(1))
            .expect("columns")
            .any(|name| name.expect("column name") == "cached_input_tokens")
    }

    #[test]
    fn migration_v17_adds_nullable_cached_input_tokens_and_keeps_rows() {
        // Arrange: a v16 database holding a usage row recorded before the column existed.
        let conn = rusqlite::Connection::open_in_memory().expect("conn");
        super::run_migrations(&conn).expect("fresh migrations");
        conn.execute_batch("ALTER TABLE llm_usage_logs DROP COLUMN cached_input_tokens")
            .expect("drop column");
        conn.execute(
            "INSERT INTO llm_usage_logs
                (chat_id, caller_channel, provider, model, input_tokens, output_tokens, total_tokens, created_at)
             VALUES (1, 'web', 'p', 'm', 10, 5, 15, '2026-10-01T00:00:00Z')",
            [],
        )
        .expect("legacy row");
        super::set_schema_version(&conn, 16, "test v16 baseline").expect("set v16");

        // Act
        super::run_migrations(&conn).expect("upgrade to v17");

        // Assert
        assert!(llm_usage_has_cached_input_tokens(&conn));
        let cached: Option<i64> = conn
            .query_row(
                "SELECT cached_input_tokens FROM llm_usage_logs",
                [],
                |row| row.get(0),
            )
            .expect("legacy row survives");
        assert_eq!(cached, None);
    }

    #[test]
    fn migration_v18_backfills_pulse_tool_preview_parent_links() {
        // Arrange: a v17 database holding two Pulse tool phases and an
        // ordinary answer that merely starts with the preview marker.
        let conn = rusqlite::Connection::open_in_memory().expect("conn");
        super::run_migrations(&conn).expect("fresh migrations");
        conn.execute(
            "INSERT INTO chats (chat_id, chat_type, last_message_time, agent_id)
             VALUES (1, 'private', '2026-10-23T17:37:00Z', 'lyre')",
            [],
        )
        .expect("insert chat");
        for (id, content, seq) in [
            ("pulse-assistant-1", "first [tool_call] read", 1),
            ("pulse-tools-1", "[tool_result]: first", 2),
            ("pulse-assistant-2", "second [tool_call] read", 3),
            ("pulse-tools-2", "[tool_result]: second", 4),
            ("ordinary-1", "[tool_result]: ただの説明文です", 5),
        ] {
            conn.execute(
                "INSERT INTO messages
                    (id, chat_id, sender_id, content, sender_kind, timestamp, message_kind, seq)
                 VALUES (?1, 1, 'lyre', ?2, 'assistant', '2026-10-23T17:37:00Z', 'message', ?3)",
                rusqlite::params![id, content, seq],
            )
            .expect("insert message");
        }
        super::set_schema_version(&conn, 17, "test v17 baseline").expect("set v17");

        // Act
        super::run_migrations(&conn).expect("upgrade to v18");

        // Assert
        let parent = |id: &str| -> Option<String> {
            conn.query_row(
                "SELECT parent_message_id FROM messages WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .expect("parent lookup")
        };
        assert_eq!(
            parent("pulse-tools-1").as_deref(),
            Some("pulse-assistant-1")
        );
        assert_eq!(
            parent("pulse-tools-2").as_deref(),
            Some("pulse-assistant-2")
        );
        assert_eq!(parent("ordinary-1"), None);
    }

    #[test]
    fn secret_migration_v7_adds_cached_input_tokens() {
        // Arrange
        let conn = rusqlite::Connection::open_in_memory().expect("conn");
        super::run_secret_migrations(&conn).expect("fresh migrations");
        conn.execute_batch("ALTER TABLE llm_usage_logs DROP COLUMN cached_input_tokens")
            .expect("drop column");
        super::set_schema_version(&conn, 6, "test v6 baseline").expect("set v6");

        // Act
        super::run_secret_migrations(&conn).expect("upgrade to v7");

        // Assert
        assert!(llm_usage_has_cached_input_tokens(&conn));
    }

    #[test]
    fn migration_v20_clears_titles_seeded_from_surface_threads() {
        // Arrange
        let conn = rusqlite::Connection::open_in_memory().expect("conn");
        super::run_migrations(&conn).expect("fresh migrations");
        conn.execute(
            "INSERT INTO chats (chat_title, chat_type, last_message_time, channel, external_chat_id, agent_id)
             VALUES ('session-1', 'web', '2025-01-01T00:00:00Z', 'web', 'web:session-1:agent:default', 'default')",
            [],
        )
        .expect("insert seeded chat");
        conn.execute(
            "INSERT INTO chats (chat_title, chat_type, last_message_time, channel, external_chat_id, agent_id)
             VALUES ('設計相談', 'web', '2025-01-01T00:00:00Z', 'web', 'web:session-2:agent:default', 'default')",
            [],
        )
        .expect("insert named chat");
        super::set_schema_version(&conn, 19, "test v19 baseline").expect("set v19");

        // Act
        super::run_migrations(&conn).expect("upgrade to v20");

        // Assert
        let seeded: Option<String> = conn
            .query_row(
                "SELECT chat_title FROM chats WHERE external_chat_id = 'web:session-1:agent:default'",
                [],
                |row| row.get(0),
            )
            .expect("seeded title");
        let named: Option<String> = conn
            .query_row(
                "SELECT chat_title FROM chats WHERE external_chat_id = 'web:session-2:agent:default'",
                [],
                |row| row.get(0),
            )
            .expect("named title");
        assert_eq!(seeded, None);
        assert_eq!(named.as_deref(), Some("設計相談"));
    }

    #[test]
    fn migration_v21_adds_pulse_attention_snapshot_keeping_existing_runs() {
        // Arrange
        let conn = rusqlite::Connection::open_in_memory().expect("conn");
        super::run_migrations(&conn).expect("fresh migrations");
        conn.execute_batch("ALTER TABLE pulse_runs DROP COLUMN attention_snapshot")
            .expect("drop column to emulate v20");
        conn.execute(
            "INSERT INTO pulse_runs (id, agent_id, intention_id, due_key, status, started_at)
             VALUES ('run-1', 'lyre', 'morning', 'lyre:morning:2026-10-30', 'success', '2026-10-30T00:00:00Z')",
            [],
        )
        .expect("insert v20 run");
        super::set_schema_version(&conn, 20, "test v20 baseline").expect("set v20");

        // Act
        super::run_migrations(&conn).expect("upgrade to v21");

        // Assert
        let snapshot: Option<String> = conn
            .query_row(
                "SELECT attention_snapshot FROM pulse_runs WHERE id = 'run-1'",
                [],
                |row| row.get(0),
            )
            .expect("existing run survives");
        assert_eq!(snapshot, None);
    }

    fn rollback_to_v27(conn: &rusqlite::Connection) {
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS episode_events_ai;
             DROP TRIGGER IF EXISTS episode_events_ad;
             DROP TRIGGER IF EXISTS episode_events_au;
             DROP TRIGGER IF EXISTS episode_rollups_ai;
             DROP TRIGGER IF EXISTS episode_rollups_ad;
             DROP TRIGGER IF EXISTS episode_rollups_au;
             DROP TRIGGER IF EXISTS messages_ai;
             DROP TRIGGER IF EXISTS messages_ad;
             DROP TRIGGER IF EXISTS messages_au;
             DROP TABLE IF EXISTS episode_events_fts;
             DROP TABLE IF EXISTS episode_rollups_fts;
             DROP TABLE IF EXISTS messages_fts;
             ALTER TABLE episode_events DROP COLUMN recall_count;
             ALTER TABLE episode_events DROP COLUMN last_recalled_at;
             UPDATE db_meta SET value = '27' WHERE key = 'schema_version';",
        )
        .expect("reset schema to v27");
    }

    fn rollback_secret_to_v12(conn: &rusqlite::Connection) {
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS messages_ai;
             DROP TRIGGER IF EXISTS messages_ad;
             DROP TRIGGER IF EXISTS messages_au;
             DROP TABLE IF EXISTS messages_fts;
             UPDATE db_meta SET value = '12' WHERE key = 'schema_version';",
        )
        .expect("reset secret schema to v12");
    }

    fn fts_event_ids(conn: &rusqlite::Connection, query: &str) -> Vec<String> {
        conn.prepare(
            "SELECT e.id
             FROM episode_events_fts
             JOIN episode_events e ON e.rowid = episode_events_fts.rowid
             WHERE episode_events_fts MATCH ?1
             ORDER BY e.id",
        )
        .expect("prepare event fts query")
        .query_map([query], |row| row.get(0))
        .expect("query event fts")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect event fts")
    }

    fn fts_rollup_ids(conn: &rusqlite::Connection, query: &str) -> Vec<String> {
        conn.prepare(
            "SELECT r.id
             FROM episode_rollups_fts
             JOIN episode_rollups r ON r.rowid = episode_rollups_fts.rowid
             WHERE episode_rollups_fts MATCH ?1
             ORDER BY r.id",
        )
        .expect("prepare rollup fts query")
        .query_map([query], |row| row.get(0))
        .expect("query rollup fts")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect rollup fts")
    }

    fn fts_message_ids(conn: &rusqlite::Connection, query: &str) -> Vec<String> {
        conn.prepare(
            "SELECT m.id
             FROM messages_fts
             JOIN messages m ON m.rowid = messages_fts.rowid
             WHERE messages_fts MATCH ?1
             ORDER BY m.id",
        )
        .expect("prepare message fts query")
        .query_map([query], |row| row.get(0))
        .expect("query message fts")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect message fts")
    }

    /// Rank 1 also compares the index with the content table. `messages_fts`
    /// indexes a subset of `messages`, so only its internal structure is checked.
    fn assert_all_fts_integrity(conn: &rusqlite::Connection) {
        conn.execute_batch(
            "INSERT INTO episode_events_fts(episode_events_fts, rank) VALUES('integrity-check', 1);
             INSERT INTO episode_rollups_fts(episode_rollups_fts, rank) VALUES('integrity-check', 1);
             INSERT INTO messages_fts(messages_fts) VALUES('integrity-check');",
        )
        .expect("fts integrity check");
    }

    #[test]
    fn migration_v27_to_v28_builds_fts_indexes_and_adds_recall_columns() {
        // Arrange: v27 database holding one event, one rollup, and messages
        // spanning every indexed and excluded shape.
        let conn = rusqlite::Connection::open_in_memory().expect("conn");
        super::run_migrations(&conn).expect("fresh migrations");
        rollback_to_v27(&conn);
        conn.execute(
            "INSERT INTO episode_events
                (id, agent_id, experienced_at, encoded_at, kind, title, body_md,
                 ripple_strength, certainty, sleep_run_id, source_refs_json,
                 created_at, updated_at)
             VALUES ('evt-v27', 'agent-a', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z',
                     'insight', 'eventv27marker title', 'eventv27marker body',
                     3, 'stated', 'run-1', NULL,
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .expect("insert v27 event");
        conn.execute(
            "INSERT INTO episode_rollups
                (id, agent_id, granularity, period_key, period_start, period_end_exclusive,
                 summary_md, max_ripple, event_count, generated_run_id, created_at, updated_at)
             VALUES ('rollup-v27', 'agent-a', 'week', '2026-W01',
                     '2025-12-29T00:00:00Z', '2026-01-05T00:00:00Z',
                     'rollupv27marker summary', 3, 1, 'run-1',
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .expect("insert v27 rollup");
        for (id, content, sender_kind, message_kind) in [
            ("msg-user", "v27marker usermsg", "user", "message"),
            (
                "msg-assistant",
                "v27marker assistantmsg",
                "assistant",
                "message",
            ),
            (
                "msg-tool",
                "toolcallnoise payload",
                "assistant",
                "tool_call",
            ),
            (
                "msg-system",
                "systemeventnoise payload",
                "system",
                "message",
            ),
            (
                "msg-agent-send",
                "agentsendnoise payload",
                "tool",
                "agent_send",
            ),
        ] {
            conn.execute(
                "INSERT INTO messages
                    (id, chat_id, sender_id, content, sender_kind, timestamp, message_kind)
                 VALUES (?1, 1, 'sender', ?2, ?3, '2026-01-01T00:00:00Z', ?4)",
                rusqlite::params![id, content, sender_kind, message_kind],
            )
            .expect("insert v27 message");
        }
        conn.execute(
            "INSERT INTO messages
                (id, chat_id, sender_id, content, sender_kind, timestamp, message_kind,
                 parent_message_id)
             VALUES ('msg-tool-result', 1, 'sender', 'toolresultnoise payload', 'assistant',
                     '2026-01-01T00:00:00Z', 'message', 'msg-assistant')",
            [],
        )
        .expect("insert v27 tool result");

        // Act
        super::run_migrations(&conn).expect("migrate v27 to v28");

        // Assert: existing events keep defaults for the new recall columns.
        assert_eq!(schema_version(&conn), super::SCHEMA_VERSION);
        let (legacy_kind, legacy_sender): (String, String) = conn
            .query_row(
                "SELECT message_kind, sender_kind FROM messages WHERE id = 'msg-tool'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("migrated legacy tool row");
        assert_eq!(legacy_kind, "tool_result_preview");
        assert_eq!(legacy_sender, "assistant");
        let (preview_kind, agent_sender): (String, String) = conn
            .query_row(
                "SELECT message_kind,
                        (SELECT sender_kind FROM messages WHERE id = 'msg-agent-send')
                 FROM messages WHERE id = 'msg-tool-result'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("migrated preview and agent_send rows");
        assert_eq!(preview_kind, "tool_result_preview");
        assert_eq!(agent_sender, "assistant");
        let (recall_count, last_recalled_at): (i64, Option<String>) = conn
            .query_row(
                "SELECT recall_count, last_recalled_at FROM episode_events WHERE id = 'evt-v27'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("recall columns on existing event");
        assert_eq!(recall_count, 0);
        assert_eq!(last_recalled_at, None);

        // Assert: all three tables are searchable through FTS and join back by rowid.
        assert_eq!(fts_event_ids(&conn, "eventv27marker"), vec!["evt-v27"]);
        assert_eq!(fts_rollup_ids(&conn, "rollupv27marker"), vec!["rollup-v27"]);
        assert_eq!(
            fts_message_ids(&conn, "v27marker"),
            vec!["msg-assistant", "msg-user"]
        );

        // Assert: excluded message rows are absent from messages_fts.
        for excluded in [
            "toolcallnoise",
            "toolresultnoise",
            "systemeventnoise",
            "agentsendnoise",
        ] {
            assert!(
                fts_message_ids(&conn, excluded).is_empty(),
                "{excluded} must not be indexed"
            );
        }
        assert_all_fts_integrity(&conn);
    }

    #[test]
    fn migration_v28_to_v29_normalizes_message_taxonomy() {
        // Arrange: v28 rows using every legacy representation.
        let conn = rusqlite::Connection::open_in_memory().expect("conn");
        super::run_migrations(&conn).expect("fresh migrations");
        conn.execute_batch(
            "INSERT INTO chats
                 (chat_id, chat_type, last_message_time, channel, external_chat_id, agent_id)
             VALUES (1, 'private', '2026-01-01T00:00:00Z', 'web', 'web:1', 'lyre');
             INSERT INTO messages
                 (id, chat_id, sender_id, content, sender_kind, timestamp, message_kind, parent_message_id)
             VALUES
                 ('agent-send', 1, 'lyre', 'hello', 'tool', '2026-01-01T00:00:00Z', 'agent_send', NULL),
                 ('legacy-tool', 1, 'lyre', '{}', 'assistant', '2026-01-01T00:00:01Z', 'tool_call', NULL),
                 ('preview', 1, 'lyre', '[tool_result]: ok', 'assistant', '2026-01-01T00:00:02Z', 'message', 'assistant-call'),
                 ('assistant-call', 1, 'lyre', '読みます [tool_call] read', 'assistant', '2026-01-01T00:00:03Z', 'message', NULL),
                 ('ordinary', 1, 'lyre', 'literal [tool_call] read', 'assistant', '2026-01-01T00:00:04Z', 'message', NULL);
             INSERT INTO tool_calls
                 (id, chat_id, message_id, tool_name, tool_input, timestamp, state)
             VALUES ('call-1', 1, 'assistant-call', 'read', '{}', '2026-01-01T00:00:03Z', 'succeeded');
             UPDATE db_meta SET value = '28' WHERE key = 'schema_version';",
        )
        .expect("seed v28 rows");

        // Act
        super::run_migrations(&conn).expect("migrate v28 to v29");

        // Assert
        assert_eq!(schema_version(&conn), super::SCHEMA_VERSION);
        let agent_send: (String, String) = conn
            .query_row(
                "SELECT sender_kind, message_kind FROM messages WHERE id = 'agent-send'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("agent_send row");
        assert_eq!(
            agent_send,
            ("assistant".to_string(), "agent_send".to_string())
        );
        for id in ["legacy-tool", "preview"] {
            let kind: String = conn
                .query_row(
                    "SELECT message_kind FROM messages WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .expect("preview row");
            assert_eq!(kind, "tool_result_preview", "{id}");
        }
        let assistant_content: String = conn
            .query_row(
                "SELECT content FROM messages WHERE id = 'assistant-call'",
                [],
                |row| row.get(0),
            )
            .expect("assistant row");
        assert_eq!(assistant_content, "読みます");
        let ordinary_content: String = conn
            .query_row(
                "SELECT content FROM messages WHERE id = 'ordinary'",
                [],
                |row| row.get(0),
            )
            .expect("ordinary row");
        assert_eq!(ordinary_content, "literal [tool_call] read");
    }

    #[test]
    fn migration_v29_to_v30_adds_push_tables_and_single_vapid_constraint() {
        // Arrange: a v29 database without the push tables.
        let conn = rusqlite::Connection::open_in_memory().expect("conn");
        super::run_migrations(&conn).expect("fresh migrations");
        conn.execute_batch(
            "DROP TABLE push_subscriptions;
             DROP TABLE vapid_keys;
             UPDATE db_meta SET value = '29' WHERE key = 'schema_version';",
        )
        .expect("seed v29");

        // Act
        super::run_migrations(&conn).expect("migrate v29 to v30");

        // Assert: both tables exist and the VAPID table accepts one row only.
        assert_eq!(schema_version(&conn), super::SCHEMA_VERSION);
        conn.execute(
            "INSERT INTO vapid_keys (id, private_key, public_key, created_at)
             VALUES (1, 'private', 'public', '2026-01-01T00:00:00Z')",
            [],
        )
        .expect("insert first vapid row");
        let second_vapid = conn.execute(
            "INSERT INTO vapid_keys (id, private_key, public_key, created_at)
             VALUES (2, 'private-2', 'public-2', '2026-01-01T00:00:00Z')",
            [],
        );
        assert!(second_vapid.is_err(), "vapid_keys must hold a single row");
        conn.execute(
            "INSERT INTO push_subscriptions
                 (id, endpoint, p256dh, auth, user_agent, created_at, updated_at)
             VALUES ('sub-1', 'https://push.example/a', 'key', 'auth', 'agent', 't', 't')",
            [],
        )
        .expect("insert push subscription");
        let duplicate_endpoint = conn.execute(
            "INSERT INTO push_subscriptions
                 (id, endpoint, p256dh, auth, user_agent, created_at, updated_at)
             VALUES ('sub-2', 'https://push.example/a', 'key', 'auth', 'agent', 't', 't')",
            [],
        );
        assert!(duplicate_endpoint.is_err(), "endpoint must be unique");

        // Assert: the secret database never gains web push storage.
        let secret = rusqlite::Connection::open_in_memory().expect("secret conn");
        super::run_secret_migrations(&secret).expect("secret migrations");
        let push_tables: i64 = secret
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE name IN ('push_subscriptions', 'vapid_keys')",
                [],
                |row| row.get(0),
            )
            .expect("secret push table count");
        assert_eq!(push_tables, 0);
    }

    #[test]
    fn secret_migration_v12_to_v13_indexes_messages_without_episode_tables() {
        // Arrange: v12 secret database with one eligible and two excluded messages.
        let conn = rusqlite::Connection::open_in_memory().expect("conn");
        super::run_secret_migrations(&conn).expect("fresh secret migrations");
        rollback_secret_to_v12(&conn);
        for (id, content, sender_kind, message_kind) in [
            ("s-user", "secretv12marker usermsg", "user", "message"),
            (
                "s-tool",
                "secrettoolnoise payload",
                "assistant",
                "tool_call",
            ),
            ("s-system", "secretsystemnoise payload", "system", "message"),
        ] {
            conn.execute(
                "INSERT INTO messages
                    (id, chat_id, sender_id, content, sender_kind, timestamp, message_kind)
                 VALUES (?1, 1, 'sender', ?2, ?3, '2026-01-01T00:00:00Z', ?4)",
                rusqlite::params![id, content, sender_kind, message_kind],
            )
            .expect("insert secret message");
        }
        conn.execute(
            "INSERT INTO messages
                (id, chat_id, sender_id, content, sender_kind, timestamp, message_kind,
                 parent_message_id)
             VALUES ('s-tool-result', 1, 'sender', 'secretresultnoise payload', 'assistant',
                     '2026-01-01T00:00:00Z', 'message', 's-user')",
            [],
        )
        .expect("insert secret tool result");

        // Act
        super::run_secret_migrations(&conn).expect("migrate secret v12 to v13");

        // Assert: existing eligible rows are searchable; exclusions stay out.
        assert_eq!(schema_version(&conn), 14);
        assert_eq!(fts_message_ids(&conn, "secretv12marker"), vec!["s-user"]);
        assert!(fts_message_ids(&conn, "secrettoolnoise").is_empty());
        assert!(fts_message_ids(&conn, "secretsystemnoise").is_empty());
        assert!(fts_message_ids(&conn, "secretresultnoise").is_empty());
        conn.execute_batch("INSERT INTO messages_fts(messages_fts) VALUES('integrity-check');")
            .expect("secret messages fts integrity check");

        // Assert: the secret DB never grows episode tables or indexes.
        let episode_tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'episode_%'",
                [],
                |row| row.get(0),
            )
            .expect("episode table count");
        assert_eq!(episode_tables, 0);
    }

    #[test]
    fn episode_event_fts_stays_in_sync_and_ignores_recall_metadata_updates() {
        // Arrange
        let conn = rusqlite::Connection::open_in_memory().expect("conn");
        super::run_migrations(&conn).expect("fresh migrations");
        conn.execute(
            "INSERT INTO episode_events
                (id, agent_id, experienced_at, encoded_at, kind, title, body_md,
                 ripple_strength, certainty, sleep_run_id, source_refs_json,
                 created_at, updated_at)
             VALUES ('evt-sync', 'agent-a', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z',
                     'insight', 'alphaevent title', 'alphaevent body',
                     3, 'stated', 'run-1', NULL,
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .expect("insert event");
        assert_eq!(fts_event_ids(&conn, "alphaevent"), vec!["evt-sync"]);

        // Act: update title/body, then update only recall metadata.
        conn.execute(
            "UPDATE episode_events
             SET title = 'betaevent title', body_md = 'betaevent body'
             WHERE id = 'evt-sync'",
            [],
        )
        .expect("update event text");
        assert!(fts_event_ids(&conn, "alphaevent").is_empty());
        assert_eq!(fts_event_ids(&conn, "betaevent"), vec!["evt-sync"]);

        conn.execute(
            "UPDATE episode_events
             SET recall_count = recall_count + 1,
                 last_recalled_at = '2026-02-01T00:00:00Z'
             WHERE id = 'evt-sync'",
            [],
        )
        .expect("update recall metadata");

        // Assert: recall metadata update leaves the FTS index intact.
        assert_eq!(fts_event_ids(&conn, "betaevent"), vec!["evt-sync"]);
        assert!(fts_event_ids(&conn, "alphaevent").is_empty());
        let (recall_count, last_recalled_at): (i64, Option<String>) = conn
            .query_row(
                "SELECT recall_count, last_recalled_at FROM episode_events WHERE id = 'evt-sync'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("recall metadata persisted");
        assert_eq!(recall_count, 1);
        assert_eq!(last_recalled_at.as_deref(), Some("2026-02-01T00:00:00Z"));
        assert_all_fts_integrity(&conn);

        // Act: delete the event.
        conn.execute("DELETE FROM episode_events WHERE id = 'evt-sync'", [])
            .expect("delete event");

        // Assert: the deleted event is no longer searchable.
        assert!(fts_event_ids(&conn, "betaevent").is_empty());
        assert_all_fts_integrity(&conn);
    }

    #[test]
    fn episode_rollup_fts_syncs_through_upsert_update_and_delete() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = crate::test_support::open_database(&db_path).expect("db");
        let mut rollup = crate::storage::EpisodeRollup {
            id: "rollup-sync".to_string(),
            agent_id: "agent-a".to_string(),
            granularity: crate::storage::RollupGranularity::Week,
            period_key: "2026-W01".to_string(),
            period_start: "2025-12-29T00:00:00Z".to_string(),
            period_end_exclusive: "2026-01-05T00:00:00Z".to_string(),
            summary_md: "alpharollup summary".to_string(),
            max_ripple: 3,
            event_count: 1,
            source_fingerprint: None,
            generated_run_id: "run-1".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        };
        db.upsert_episode_rollup(&rollup).expect("insert rollup");
        {
            let conn = db.get_conn().expect("conn");
            assert_eq!(fts_rollup_ids(&conn, "alpharollup"), vec!["rollup-sync"]);
        }

        // Act: upsert the same period with a new summary (ON CONFLICT DO UPDATE).
        rollup.summary_md = "betarollup summary".to_string();
        db.upsert_episode_rollup(&rollup).expect("upsert rollup");

        // Assert: old term is gone and new term hits the same row.
        {
            let conn = db.get_conn().expect("conn");
            assert!(fts_rollup_ids(&conn, "alpharollup").is_empty());
            assert_eq!(fts_rollup_ids(&conn, "betarollup"), vec!["rollup-sync"]);

            // Act: delete the rollup.
            conn.execute("DELETE FROM episode_rollups WHERE id = 'rollup-sync'", [])
                .expect("delete rollup");

            // Assert
            assert!(fts_rollup_ids(&conn, "betarollup").is_empty());
            assert_all_fts_integrity(&conn);
        }
    }

    #[test]
    fn messages_fts_tracks_content_and_index_membership_updates() {
        // Arrange
        let conn = rusqlite::Connection::open_in_memory().expect("conn");
        super::run_migrations(&conn).expect("fresh migrations");
        conn.execute(
            "INSERT INTO messages
                (id, chat_id, sender_id, content, sender_kind, timestamp, message_kind)
             VALUES ('m-user', 1, 'alice', 'alphamsg payload', 'user',
                     '2026-01-01T00:00:00Z', 'message')",
            [],
        )
        .expect("insert eligible message");
        conn.execute(
            "INSERT INTO messages
                (id, chat_id, sender_id, content, sender_kind, timestamp, message_kind)
             VALUES ('m-excluded', 1, 'sys', 'epsilonmsg payload', 'system',
                     '2026-01-01T00:00:00Z', 'message')",
            [],
        )
        .expect("insert excluded message");
        assert_eq!(fts_message_ids(&conn, "alphamsg"), vec!["m-user"]);
        assert!(fts_message_ids(&conn, "epsilonmsg").is_empty());

        // Act / Assert: content update reindexes the row.
        conn.execute(
            "UPDATE messages SET content = 'betamsg payload' WHERE id = 'm-user'",
            [],
        )
        .expect("update content");
        assert!(fts_message_ids(&conn, "alphamsg").is_empty());
        assert_eq!(fts_message_ids(&conn, "betamsg"), vec!["m-user"]);

        // Act / Assert: sender_kind change removes and restores index membership.
        conn.execute(
            "UPDATE messages SET sender_kind = 'system' WHERE id = 'm-user'",
            [],
        )
        .expect("exclude by sender_kind");
        assert!(fts_message_ids(&conn, "betamsg").is_empty());
        conn.execute(
            "UPDATE messages SET sender_kind = 'assistant' WHERE id = 'm-user'",
            [],
        )
        .expect("re-include by sender_kind");
        assert_eq!(fts_message_ids(&conn, "betamsg"), vec!["m-user"]);

        // Act / Assert: message_kind change removes and restores index membership.
        conn.execute(
            "UPDATE messages SET message_kind = 'tool_call' WHERE id = 'm-user'",
            [],
        )
        .expect("exclude by message_kind");
        assert!(fts_message_ids(&conn, "betamsg").is_empty());
        conn.execute(
            "UPDATE messages SET message_kind = 'message' WHERE id = 'm-user'",
            [],
        )
        .expect("re-include by message_kind");
        assert_eq!(fts_message_ids(&conn, "betamsg"), vec!["m-user"]);

        // Act / Assert: linking to a parent marks a tool result and removes it.
        conn.execute(
            "UPDATE messages SET parent_message_id = 'm-parent' WHERE id = 'm-user'",
            [],
        )
        .expect("exclude by parent_message_id");
        assert!(fts_message_ids(&conn, "betamsg").is_empty());
        conn.execute(
            "UPDATE messages SET parent_message_id = NULL WHERE id = 'm-user'",
            [],
        )
        .expect("re-include by parent_message_id");
        assert_eq!(fts_message_ids(&conn, "betamsg"), vec!["m-user"]);

        // Act / Assert: editing while excluded does not index, and re-inclusion
        // indexes the latest content.
        conn.execute(
            "UPDATE messages
             SET message_kind = 'system_event', content = 'gammamsg payload'
             WHERE id = 'm-user'",
            [],
        )
        .expect("edit while excluded");
        assert!(fts_message_ids(&conn, "betamsg").is_empty());
        assert!(fts_message_ids(&conn, "gammamsg").is_empty());
        conn.execute(
            "UPDATE messages SET message_kind = 'message' WHERE id = 'm-user'",
            [],
        )
        .expect("re-include after edit");
        assert!(fts_message_ids(&conn, "betamsg").is_empty());
        assert_eq!(fts_message_ids(&conn, "gammamsg"), vec!["m-user"]);

        // Act / Assert: a previously excluded row enters the index when it becomes eligible.
        conn.execute(
            "UPDATE messages SET sender_kind = 'user' WHERE id = 'm-excluded'",
            [],
        )
        .expect("include excluded message");
        assert_eq!(fts_message_ids(&conn, "epsilonmsg"), vec!["m-excluded"]);

        // Act / Assert: delete removes the row from the index.
        conn.execute("DELETE FROM messages WHERE id = 'm-user'", [])
            .expect("delete message");
        assert!(fts_message_ids(&conn, "gammamsg").is_empty());
        assert_all_fts_integrity(&conn);
    }
}
