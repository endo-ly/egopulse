//! Shared test fixtures for storage, recall, and pulse persistence tests.

use std::path::{Path, PathBuf};

use chrono::Utc;

use crate::storage::{BackupSettings, Database, SqliteConnectionManager};
use egopulse_core::error::StorageError;

/// Pooled connection type used by test code that needs raw SQL access.
pub type TestConnection = r2d2::PooledConnection<SqliteConnectionManager>;

fn disabled_backup_settings() -> BackupSettings {
    BackupSettings {
        enabled: false,
        dest_dir: PathBuf::new(),
        max_generations: 0,
        tz: "UTC".to_string(),
        now: Utc::now(),
    }
}

/// Opens a normal database through the production constructor with backup disabled.
pub fn open_database(db_path: &Path) -> Result<Database, StorageError> {
    Database::new_with_backup(db_path, &disabled_backup_settings())
}

/// Opens a secret database through the production constructor with backup disabled.
pub fn open_secret_database(db_path: &Path) -> Result<Database, StorageError> {
    Database::new_secret_with_backup(db_path, &disabled_backup_settings())
}

/// Acquires a pooled connection for test setup and read-path assertions.
pub fn connection(db: &Database) -> Result<TestConnection, StorageError> {
    db.get_conn()
}

/// Forces the next `n` connection acquisitions to fail transiently.
pub fn fault_inject_next_get_conn(db: &Database, n: u32) {
    let mut fault = db.fault.lock().expect("fault lock");
    fault.fail_next_get_conn = n;
}
pub fn session_envelope(messages: &str) -> String {
    format!(r#"{{"version":1,"messages":{messages}}}"#)
}

/// Shared storage fixtures for the recall engine and recall storage tests.
pub mod recall_fixture {
    use std::sync::Arc;

    use rusqlite::params;

    use super::open_database;
    use crate::storage::{
        Database, EpisodeEventCertainty, EpisodeEventKind, EpisodeRollup, MessageKind,
        RollupGranularity, SenderKind,
    };

    pub fn test_db() -> (Arc<Database>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = Arc::new(open_database(&db_path).expect("db"));
        (db, dir)
    }

    pub fn insert_chat(db: &Database, chat_id: i64, agent_id: &str, chat_type: &str) {
        let conn = super::connection(db).expect("conn");
        conn.execute(
            "INSERT INTO chats (chat_id, chat_title, chat_type, last_message_time, channel, external_chat_id, agent_id)
             VALUES (?1, NULL, ?2, '2026-01-01T00:00:00Z', 'web', ?3, ?4)",
            params![
                chat_id,
                chat_type,
                format!("ext-{chat_id}"),
                agent_id
            ],
        )
        .expect("insert chat");
    }

    pub struct MessageRow {
        pub id: String,
        pub chat_id: i64,
        pub seq: Option<i64>,
        pub sender_kind: SenderKind,
        pub message_kind: MessageKind,
        pub timestamp: String,
        pub content: String,
        pub parent_message_id: Option<String>,
    }

    impl Default for MessageRow {
        fn default() -> Self {
            Self {
                id: String::new(),
                chat_id: 1,
                seq: Some(1),
                sender_kind: SenderKind::User,
                message_kind: MessageKind::Message,
                timestamp: "2026-01-01T00:00:00Z".to_string(),
                content: String::new(),
                parent_message_id: None,
            }
        }
    }

    pub fn insert_message(db: &Database, row: MessageRow) {
        let conn = super::connection(db).expect("conn");
        conn.execute(
            "INSERT INTO messages
                 (id, chat_id, sender_id, content, sender_kind, timestamp, message_kind, seq,
                  parent_message_id)
             VALUES (?1, ?2, 'sender', ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                row.id,
                row.chat_id,
                row.content,
                row.sender_kind.to_string(),
                row.timestamp,
                row.message_kind.to_string(),
                row.seq,
                row.parent_message_id
            ],
        )
        .expect("insert message");
    }

    pub struct EventRow {
        pub id: String,
        pub agent_id: String,
        pub experienced_at: String,
        pub kind: EpisodeEventKind,
        pub title: String,
        pub body_md: String,
        pub ripple_strength: i64,
        pub certainty: EpisodeEventCertainty,
        pub source_refs_json: Option<String>,
    }

    impl Default for EventRow {
        fn default() -> Self {
            Self {
                id: String::new(),
                agent_id: "agent-a".to_string(),
                experienced_at: "2026-01-01T00:00:00Z".to_string(),
                kind: EpisodeEventKind::Insight,
                title: "title".to_string(),
                body_md: "body".to_string(),
                ripple_strength: 3,
                certainty: EpisodeEventCertainty::Stated,
                source_refs_json: None,
            }
        }
    }

    pub fn insert_event(db: &Database, row: EventRow) {
        let conn = super::connection(db).expect("conn");
        conn.execute(
            "INSERT INTO episode_events
                 (id, agent_id, experienced_at, encoded_at, kind, title, body_md,
                  ripple_strength, certainty, sleep_run_id, source_refs_json,
                  created_at, updated_at)
             VALUES (?1, ?2, ?3, '2026-01-01T00:00:00Z', ?4, ?5, ?6,
                     ?7, ?8, 'run-test', ?9, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            params![
                row.id,
                row.agent_id,
                row.experienced_at,
                row.kind.to_string(),
                row.title,
                row.body_md,
                row.ripple_strength,
                row.certainty.to_string(),
                row.source_refs_json
            ],
        )
        .expect("insert event");
    }

    pub struct RollupRow {
        pub id: String,
        pub agent_id: String,
        pub granularity: RollupGranularity,
        pub period_key: String,
        pub period_start: String,
        pub period_end_exclusive: String,
        pub summary_md: String,
        pub max_ripple: i64,
        pub event_count: i64,
    }

    impl Default for RollupRow {
        fn default() -> Self {
            Self {
                id: String::new(),
                agent_id: "agent-a".to_string(),
                granularity: RollupGranularity::Week,
                period_key: String::new(),
                period_start: "2026-01-01T00:00:00Z".to_string(),
                period_end_exclusive: "2026-01-08T00:00:00Z".to_string(),
                summary_md: "summary".to_string(),
                max_ripple: 3,
                event_count: 1,
            }
        }
    }

    pub fn insert_rollup(db: &Database, row: RollupRow) {
        let rollup = EpisodeRollup {
            id: row.id,
            agent_id: row.agent_id,
            granularity: row.granularity,
            period_key: row.period_key,
            period_start: row.period_start,
            period_end_exclusive: row.period_end_exclusive,
            summary_md: row.summary_md,
            max_ripple: row.max_ripple,
            event_count: row.event_count,
            source_fingerprint: None,
            generated_run_id: "run-test".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        };
        db.upsert_episode_rollup(&rollup).expect("insert rollup");
    }
}
