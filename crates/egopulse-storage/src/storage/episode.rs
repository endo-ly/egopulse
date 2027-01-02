use std::str::FromStr;

use chrono::{DateTime, FixedOffset};
use rusqlite::{OptionalExtension, params};

use egopulse_core::error::StorageError;

use super::{
    Database, EpisodeEvent, EpisodeEventCertainty, EpisodeEventKind, EpisodeRollup,
    RollupGranularity, StoredMessage,
};

use super::chat::row_to_stored_message;

/// Weakest accepted ripple strength of an episode event.
pub const MIN_RIPPLE: i64 = 1;

/// Strongest accepted ripple strength of an episode event.
pub const MAX_RIPPLE: i64 = 5;

pub(super) const EPISODE_EVENT_COLUMNS: &str = "id, agent_id, experienced_at, encoded_at, kind, title, body_md, \
     ripple_strength, certainty, sleep_run_id, source_refs_json, created_at, updated_at, \
     recall_count, last_recalled_at";

pub(super) const EPISODE_ROLLUP_COLUMNS: &str = "id, agent_id, granularity, period_key, \
     period_start, period_end_exclusive, summary_md, max_ripple, event_count, \
     generated_run_id, created_at, updated_at, source_fingerprint";

pub(super) fn parse_experienced_at(value: &str) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(value).ok()
}

/// SQLite's `julianday()` is limited to millisecond precision. Query a small
/// superset around the boundaries, then filter and sort with chrono so the
/// event set matches the planner exactly.
pub(super) const RANGE_MARGIN_DAYS: f64 = 1.0 / 86_400.0;

pub(super) fn row_to_episode_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<EpisodeEvent> {
    let kind = parse_row_enum!(row, 4, EpisodeEventKind)?;
    let certainty = parse_row_enum!(row, 8, EpisodeEventCertainty)?;
    Ok(EpisodeEvent {
        id: row.get(0)?,
        agent_id: row.get(1)?,
        experienced_at: row.get(2)?,
        encoded_at: row.get(3)?,
        kind,
        title: row.get(5)?,
        body_md: row.get(6)?,
        ripple_strength: row.get(7)?,
        certainty,
        sleep_run_id: row.get(9)?,
        source_refs_json: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
        recall_count: row.get(13)?,
        last_recalled_at: row.get(14)?,
    })
}

pub(super) fn row_to_episode_rollup(row: &rusqlite::Row<'_>) -> rusqlite::Result<EpisodeRollup> {
    let granularity = parse_row_enum!(row, 2, RollupGranularity)?;
    Ok(EpisodeRollup {
        id: row.get(0)?,
        agent_id: row.get(1)?,
        granularity,
        period_key: row.get(3)?,
        period_start: row.get(4)?,
        period_end_exclusive: row.get(5)?,
        summary_md: row.get(6)?,
        max_ripple: row.get(7)?,
        event_count: row.get(8)?,
        source_fingerprint: row.get(12)?,
        generated_run_id: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
    })
}

impl Database {
    /// Lists events for an agent within a time range `[start, end)`, ordered by
    /// `experienced_at ASC`.
    pub fn list_episode_events_in_range(
        &self,
        agent_id: &str,
        start: &str,
        end_exclusive: &str,
    ) -> Result<Vec<EpisodeEvent>, StorageError> {
        let start_ts = parse_experienced_at(start).ok_or_else(|| {
            StorageError::InvalidInput(format!("range start '{start}' is not RFC3339"))
        })?;
        let end_ts = parse_experienced_at(end_exclusive).ok_or_else(|| {
            StorageError::InvalidInput(format!("range end '{end_exclusive}' is not RFC3339"))
        })?;

        let conn = self.get_conn()?;
        let sql = format!(
            "SELECT {EPISODE_EVENT_COLUMNS}
             FROM episode_events
             WHERE agent_id = ?1
               AND julianday(experienced_at) >= julianday(?2) - ?4
               AND julianday(experienced_at) < julianday(?3) + ?4"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt
            .query_map(
                params![agent_id, start, end_exclusive, RANGE_MARGIN_DAYS],
                row_to_episode_event,
            )?
            .collect::<Result<Vec<_>, _>>()?;

        let mut events: Vec<(DateTime<FixedOffset>, EpisodeEvent)> = rows
            .into_iter()
            .filter_map(|event| parse_experienced_at(&event.experienced_at).map(|ts| (ts, event)))
            .filter(|(ts, _)| ts >= &start_ts && ts < &end_ts)
            .collect();
        events.sort_by(|(a_ts, a), (b_ts, b)| a_ts.cmp(b_ts).then_with(|| a.id.cmp(&b.id)));
        Ok(events.into_iter().map(|(_, event)| event).collect())
    }

    pub fn get_messages_between(
        &self,
        chat_id: i64,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Vec<StoredMessage>, StorageError> {
        let conn = self.get_conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT id, chat_id, sender_id, content, sender_kind, timestamp,
                    message_kind, recipient_agent_id, seq, turn_id, parent_message_id,
                    finish_reason
             FROM messages
             WHERE chat_id = ?1
               AND seq IS NOT NULL
               AND (?2 IS NULL OR timestamp >= ?2)
               AND (?3 IS NULL OR timestamp < ?3)
             ORDER BY timestamp ASC",
        )?;
        stmt.query_map(params![chat_id, from, to], row_to_stored_message)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn get_messages_after_cursor(
        &self,
        chat_id: i64,
        cursor: Option<(&str, &str)>,
        upper_bound: (&str, &str),
    ) -> Result<Vec<StoredMessage>, StorageError> {
        let conn = self.get_conn()?;
        let (cursor_at, cursor_id) = cursor.unzip();
        let mut stmt = conn.prepare_cached(
            "SELECT id, chat_id, sender_id, content, sender_kind, timestamp,
                    message_kind, recipient_agent_id, seq, turn_id, parent_message_id,
                    finish_reason
             FROM messages
             WHERE chat_id = ?1
               AND seq IS NOT NULL
               AND (?2 IS NULL OR (timestamp, id) > (?2, ?3))
               AND (timestamp, id) <= (?4, ?5)
             ORDER BY timestamp ASC, id ASC",
        )?;
        stmt.query_map(
            params![chat_id, cursor_at, cursor_id, upper_bound.0, upper_bound.1],
            row_to_stored_message,
        )?
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
    }

    pub fn get_latest_message_cursor(
        &self,
        chat_id: i64,
    ) -> Result<Option<(String, String)>, StorageError> {
        let conn = self.get_conn()?;
        conn.query_row(
            "SELECT timestamp, id FROM messages
             WHERE chat_id = ?1
               AND seq IS NOT NULL
             ORDER BY timestamp DESC, id DESC
             LIMIT 1",
            params![chat_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn get_episode_events_after_cursor(
        &self,
        agent_id: &str,
        cursor: Option<(&str, &str)>,
        upper_bound: (&str, &str),
    ) -> Result<Vec<EpisodeEvent>, StorageError> {
        let conn = self.get_conn()?;
        let (cursor_at, cursor_id) = cursor.unzip();
        let sql = format!(
            "SELECT {EPISODE_EVENT_COLUMNS}
             FROM episode_events
             WHERE agent_id = ?1
               AND (?2 IS NULL OR (encoded_at, id) > (?2, ?3))
               AND (encoded_at, id) <= (?4, ?5)
             ORDER BY encoded_at ASC, id ASC"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        stmt.query_map(
            params![agent_id, cursor_at, cursor_id, upper_bound.0, upper_bound.1],
            row_to_episode_event,
        )?
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
    }

    pub fn get_latest_episode_event_cursor(
        &self,
        agent_id: &str,
    ) -> Result<Option<(String, String)>, StorageError> {
        let conn = self.get_conn()?;
        conn.query_row(
            "SELECT encoded_at, id FROM episode_events
             WHERE agent_id = ?1
             ORDER BY encoded_at DESC, id DESC
             LIMIT 1",
            params![agent_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn get_agent_chats_with_messages_between(
        &self,
        agent_id: &str,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Vec<(i64, String, String)>, StorageError> {
        let conn = self.get_conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT c.chat_id, c.channel, c.external_chat_id
             FROM chats c
             WHERE c.agent_id = ?1
               AND c.chat_type != 'channel_log'
               -- TODO(temp): exclude voice channel from sleep batch; remove when no longer needed
               AND c.chat_type != 'voice'
               AND EXISTS (
                   SELECT 1 FROM messages m
                   WHERE m.chat_id = c.chat_id
                     AND m.seq IS NOT NULL
                     AND (?2 IS NULL OR m.timestamp >= ?2)
                     AND (?3 IS NULL OR m.timestamp < ?3)
               )
             ORDER BY c.last_message_time ASC",
        )?;
        stmt.query_map(params![agent_id, from, to], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
    }

    pub fn replace_backfill_episode_events(
        &self,
        agent_id: &str,
        from: Option<&str>,
        to: Option<&str>,
        sleep_run_id: &str,
        events: &[EpisodeEvent],
    ) -> Result<(), StorageError> {
        let conn = self.get_conn()?;
        let tx = conn.unchecked_transaction()?;

        let is_backfill: Option<bool> = tx
            .query_row(
                "SELECT trigger_type = 'backfill' FROM sleep_runs WHERE id = ?1 AND agent_id = ?2",
                params![sleep_run_id, agent_id],
                |row| row.get(0),
            )
            .optional()?;
        if is_backfill != Some(true) {
            tx.rollback()?;
            return Err(StorageError::Conflict(format!(
                "sleep run '{sleep_run_id}' is not a backfill run"
            )));
        }

        let from_ts = from
            .map(|value| {
                parse_experienced_at(value).ok_or_else(|| {
                    StorageError::InvalidInput(format!("range start '{value}' is not RFC3339"))
                })
            })
            .transpose()?;
        let to_ts = to
            .map(|value| {
                parse_experienced_at(value).ok_or_else(|| {
                    StorageError::InvalidInput(format!("range end '{value}' is not RFC3339"))
                })
            })
            .transpose()?;

        let candidates: Vec<(String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT id, experienced_at FROM episode_events
                 WHERE agent_id = ?1
                   AND (?2 IS NULL OR julianday(experienced_at) >= julianday(?2) - ?4)
                   AND (?3 IS NULL OR julianday(experienced_at) < julianday(?3) + ?4)
                   AND sleep_run_id IN (
                       SELECT id FROM sleep_runs
                       WHERE agent_id = ?1
                         AND trigger_type = 'backfill'
                   )",
            )?;
            stmt.query_map(params![agent_id, from, to, RANGE_MARGIN_DAYS], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?
        };

        for (id, experienced_at) in candidates {
            let Some(ts) = parse_experienced_at(&experienced_at) else {
                continue;
            };
            if from_ts.as_ref().is_some_and(|start| ts < *start) {
                continue;
            }
            if to_ts.as_ref().is_some_and(|end| ts >= *end) {
                continue;
            }
            tx.execute("DELETE FROM episode_events WHERE id = ?1", params![id])?;
        }

        for event in events {
            if event.sleep_run_id != sleep_run_id {
                tx.rollback()?;
                return Err(StorageError::InvalidInput(format!(
                    "event sleep_run_id '{}' does not match expected '{sleep_run_id}'",
                    event.sleep_run_id,
                )));
            }
            if event.agent_id != agent_id {
                tx.rollback()?;
                return Err(StorageError::InvalidInput(format!(
                    "event agent_id '{}' does not match expected '{agent_id}'",
                    event.agent_id,
                )));
            }
            let event_ts = parse_experienced_at(&event.experienced_at).ok_or_else(|| {
                StorageError::InvalidInput(format!(
                    "event experienced_at '{}' is not RFC3339",
                    event.experienced_at,
                ))
            })?;
            if let Some(start) = from_ts.as_ref()
                && event_ts < *start
            {
                tx.rollback()?;
                return Err(StorageError::InvalidInput(format!(
                    "event experienced_at '{}' is before range start '{}'",
                    event.experienced_at,
                    from.unwrap_or_default(),
                )));
            }
            if let Some(end) = to_ts.as_ref()
                && event_ts >= *end
            {
                tx.rollback()?;
                return Err(StorageError::InvalidInput(format!(
                    "event experienced_at '{}' is at or beyond range end '{}'",
                    event.experienced_at,
                    to.unwrap_or_default(),
                )));
            }
            tx.execute(
                "INSERT INTO episode_events
                     (id, agent_id, experienced_at, encoded_at, kind, title, body_md,
                      ripple_strength, certainty, sleep_run_id, source_refs_json,
                      created_at, updated_at, recall_count, last_recalled_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                params![
                    event.id,
                    event.agent_id,
                    event.experienced_at,
                    event.encoded_at,
                    event.kind.to_string(),
                    event.title,
                    event.body_md,
                    event.ripple_strength,
                    event.certainty.to_string(),
                    event.sleep_run_id,
                    event.source_refs_json,
                    event.created_at,
                    event.updated_at,
                    event.recall_count,
                    event.last_recalled_at,
                ],
            )?;
        }

        tx.commit()?;
        Ok(())
    }
}

impl Database {
    pub fn upsert_episode_rollup(&self, rollup: &EpisodeRollup) -> Result<(), StorageError> {
        let conn = self.get_conn()?;
        conn.execute(
            "INSERT INTO episode_rollups
                 (id, agent_id, granularity, period_key, period_start, period_end_exclusive,
                  summary_md, max_ripple, event_count, source_fingerprint, generated_run_id,
                  created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(agent_id, granularity, period_key) DO UPDATE SET
                 period_start = excluded.period_start,
                 period_end_exclusive = excluded.period_end_exclusive,
                 summary_md = excluded.summary_md,
                 max_ripple = excluded.max_ripple,
                 event_count = excluded.event_count,
                 source_fingerprint = excluded.source_fingerprint,
                 generated_run_id = excluded.generated_run_id,
                 updated_at = excluded.updated_at",
            params![
                rollup.id,
                rollup.agent_id,
                rollup.granularity.to_string(),
                rollup.period_key,
                rollup.period_start,
                rollup.period_end_exclusive,
                rollup.summary_md,
                rollup.max_ripple,
                rollup.event_count,
                rollup.source_fingerprint,
                rollup.generated_run_id,
                rollup.created_at,
                rollup.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn list_episode_rollups(
        &self,
        agent_id: &str,
        granularity: RollupGranularity,
        limit: i64,
    ) -> Result<Vec<EpisodeRollup>, StorageError> {
        let conn = self.get_conn()?;
        let sql = format!(
            "SELECT {EPISODE_ROLLUP_COLUMNS}
             FROM episode_rollups
             WHERE agent_id = ?1 AND granularity = ?2
             ORDER BY period_start DESC
             LIMIT ?3"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        stmt.query_map(
            params![agent_id, granularity.to_string(), limit],
            row_to_episode_rollup,
        )?
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
    }

    pub fn list_background_episode_rollups(
        &self,
        agent_id: &str,
        min_ripple: i64,
        before_period_start: &str,
    ) -> Result<Vec<EpisodeRollup>, StorageError> {
        let conn = self.get_conn()?;
        let sql = format!(
            "SELECT {EPISODE_ROLLUP_COLUMNS}
             FROM episode_rollups
             WHERE agent_id = ?1 AND granularity = 'month' AND max_ripple >= ?2 AND period_start < ?3
             ORDER BY period_start DESC"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        stmt.query_map(
            params![agent_id, min_ripple, before_period_start],
            row_to_episode_rollup,
        )?
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::SleepRunTrigger;

    fn test_db() -> (Database, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = crate::test_support::open_database(&db_path).expect("db");
        (db, dir)
    }

    fn make_test_rollup(
        id: &str,
        agent_id: &str,
        granularity: RollupGranularity,
        period_key: &str,
        period_start: &str,
        period_end_exclusive: &str,
        max_ripple: i64,
    ) -> EpisodeRollup {
        EpisodeRollup {
            id: id.to_string(),
            agent_id: agent_id.to_string(),
            granularity,
            period_key: period_key.to_string(),
            period_start: period_start.to_string(),
            period_end_exclusive: period_end_exclusive.to_string(),
            summary_md: format!("summary for {period_key}"),
            max_ripple,
            event_count: 5,
            source_fingerprint: None,
            generated_run_id: "run-test".to_string(),
            created_at: "2025-01-15T00:00:00Z".to_string(),
            updated_at: "2025-01-15T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn test_migration_v6_creates_episode_rollups() {
        let (db, _dir) = test_db();
        let conn = db.get_conn().expect("pool");

        let exists: bool = conn
                .query_row(
                    "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='episode_rollups'",
                    [],
                    |row| row.get(0),
                )
                .expect("check table");
        assert!(exists, "episode_rollups table should exist after migration");

        let expected_columns = [
            "id",
            "agent_id",
            "granularity",
            "period_key",
            "period_start",
            "period_end_exclusive",
            "summary_md",
            "max_ripple",
            "event_count",
            "source_fingerprint",
            "generated_run_id",
            "created_at",
            "updated_at",
        ];

        let mut stmt = conn
            .prepare("PRAGMA table_info(episode_rollups)")
            .expect("prepare pragma");
        let columns: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .expect("query")
            .map(|r| r.expect("col"))
            .collect();

        for name in &expected_columns {
            assert!(columns.iter().any(|c| c == *name), "missing column: {name}");
        }

        let expected_indexes = [
            "idx_episode_rollups_agent_period",
            "idx_episode_rollups_agent_ripple",
        ];
        let mut stmt = conn
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type='index' AND name LIKE 'idx_episode_rollups%'",
                )
                .expect("prepare");
        let indexes: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query")
            .map(|r| r.expect("idx"))
            .collect();

        for name in &expected_indexes {
            assert!(indexes.iter().any(|i| i == *name), "missing index: {name}");
        }
    }

    #[test]
    fn test_list_episode_rollups_by_granularity() {
        let (db, _dir) = test_db();

        let week1 = make_test_rollup(
            "r-w1",
            "agent-a",
            RollupGranularity::Week,
            "2025-W01",
            "2024-12-30T00:00:00Z",
            "2025-01-06T00:00:00Z",
            3,
        );
        let week2 = make_test_rollup(
            "r-w2",
            "agent-a",
            RollupGranularity::Week,
            "2025-W02",
            "2025-01-06T00:00:00Z",
            "2025-01-13T00:00:00Z",
            4,
        );
        let month1 = make_test_rollup(
            "r-m1",
            "agent-a",
            RollupGranularity::Month,
            "2025-01",
            "2025-01-01T00:00:00Z",
            "2025-02-01T00:00:00Z",
            5,
        );

        db.upsert_episode_rollup(&week1).expect("insert w1");
        db.upsert_episode_rollup(&week2).expect("insert w2");
        db.upsert_episode_rollup(&month1).expect("insert m1");

        let weeks = db
            .list_episode_rollups("agent-a", RollupGranularity::Week, 10)
            .expect("list weeks");
        assert_eq!(weeks.len(), 2);
        assert_eq!(weeks[0].period_key, "2025-W02", "newest first");
        assert_eq!(weeks[1].period_key, "2025-W01");

        let months = db
            .list_episode_rollups("agent-a", RollupGranularity::Month, 10)
            .expect("list months");
        assert_eq!(months.len(), 1);
        assert_eq!(months[0].period_key, "2025-01");
    }

    #[test]
    fn test_list_episode_rollups_for_background() {
        let (db, _dir) = test_db();

        let m1 = make_test_rollup(
            "r-m1",
            "agent-a",
            RollupGranularity::Month,
            "2024-11",
            "2024-11-01T00:00:00Z",
            "2024-12-01T00:00:00Z",
            5,
        );
        let m2 = make_test_rollup(
            "r-m2",
            "agent-a",
            RollupGranularity::Month,
            "2024-12",
            "2024-12-01T00:00:00Z",
            "2025-01-01T00:00:00Z",
            3,
        );
        let m3 = make_test_rollup(
            "r-m3",
            "agent-a",
            RollupGranularity::Month,
            "2025-01",
            "2025-01-01T00:00:00Z",
            "2025-02-01T00:00:00Z",
            4,
        );
        let w1 = make_test_rollup(
            "r-w1",
            "agent-a",
            RollupGranularity::Week,
            "2025-W01",
            "2024-12-30T00:00:00Z",
            "2025-01-06T00:00:00Z",
            5,
        );

        db.upsert_episode_rollup(&m1).expect("insert m1");
        db.upsert_episode_rollup(&m2).expect("insert m2");
        db.upsert_episode_rollup(&m3).expect("insert m3");
        db.upsert_episode_rollup(&w1).expect("insert w1");

        let background = db
            .list_background_episode_rollups("agent-a", 4, "2025-02-01T00:00:00Z")
            .expect("background");

        assert_eq!(
            background.len(),
            2,
            "m1 (ripple=5) and m3 (ripple=4), both months, before Feb"
        );
        assert_eq!(background[0].period_key, "2025-01");
        assert_eq!(background[1].period_key, "2024-11");
    }

    fn insert_event_for_run(db: &Database, id: &str, experienced_at: &str, run_id: &str) {
        let conn = db.get_conn().expect("pool");
        conn.execute(
            "INSERT INTO episode_events
                 (id, agent_id, experienced_at, encoded_at, kind, title, body_md,
                  ripple_strength, certainty, sleep_run_id, source_refs_json,
                  created_at, updated_at)
             VALUES (?1, 'agent-a', ?2, '2026-01-01T00:00:00Z', 'decision', 'title', 'body',
                     3, 'stated', ?3, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            rusqlite::params![id, experienced_at, run_id],
        )
        .expect("insert event");
    }

    fn insert_event_for_range_test(db: &Database, id: &str, experienced_at: &str) {
        insert_event_for_run(db, id, experienced_at, "run-test");
    }

    fn make_event(id: &str, experienced_at: &str, run_id: &str) -> EpisodeEvent {
        EpisodeEvent {
            id: id.to_string(),
            agent_id: "agent-a".to_string(),
            experienced_at: experienced_at.to_string(),
            encoded_at: "2026-01-01T00:00:00Z".to_string(),
            kind: EpisodeEventKind::Decision,
            title: "new".to_string(),
            body_md: "body".to_string(),
            ripple_strength: 3,
            certainty: EpisodeEventCertainty::Stated,
            sleep_run_id: run_id.to_string(),
            source_refs_json: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            recall_count: 0,
            last_recalled_at: None,
        }
    }

    #[test]
    fn test_list_episode_events_in_range_uses_instants_not_strings() {
        let (db, _dir) = test_db();
        // W45 in JST is [2026-11-02T00:00:00+09:00, 2026-11-09T00:00:00+09:00).
        insert_event_for_range_test(&db, "evt_start_z", "2026-11-01T15:00:00Z");
        insert_event_for_range_test(
            &db,
            "evt_before_start",
            "2026-11-01T23:59:59.999999999+09:00",
        );
        insert_event_for_range_test(&db, "evt_mid_z", "2026-11-05T00:00:00Z");
        insert_event_for_range_test(&db, "evt_mid_jst", "2026-11-05T12:00:00+09:00");
        insert_event_for_range_test(&db, "evt_before_end", "2026-11-08T23:59:59.999999999+09:00");
        insert_event_for_range_test(&db, "evt_end_z", "2026-11-08T20:00:00Z");
        insert_event_for_range_test(&db, "evt_after_end", "2026-11-09T00:00:00.000000001+09:00");

        let events = db
            .list_episode_events_in_range(
                "agent-a",
                "2026-11-02T00:00:00+09:00",
                "2026-11-09T00:00:00+09:00",
            )
            .expect("events");
        let ids: Vec<&str> = events.iter().map(|event| event.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["evt_start_z", "evt_mid_z", "evt_mid_jst", "evt_before_end"]
        );
    }

    #[test]
    fn test_replace_backfill_deletes_exact_instant_range() {
        let (db, _dir) = test_db();
        let run_id = db
            .try_create_sleep_run("agent-a", SleepRunTrigger::Backfill)
            .expect("try create backfill run")
            .expect("backfill run");

        for (id, experienced_at) in [
            ("old_before_start", "2026-11-01T23:59:59.999999999+09:00"),
            ("old_start", "2026-11-02T00:00:00+09:00"),
            ("old_before_end", "2026-11-08T23:59:59.999999999+09:00"),
            ("old_after_end", "2026-11-09T00:00:00.000000001+09:00"),
        ] {
            insert_event_for_run(&db, id, experienced_at, &run_id);
        }

        let replacement = make_event("new_event", "2026-11-05T00:00:00+09:00", &run_id);
        db.replace_backfill_episode_events(
            "agent-a",
            Some("2026-11-02T00:00:00+09:00"),
            Some("2026-11-09T00:00:00+09:00"),
            &run_id,
            &[replacement],
        )
        .expect("replace backfill");

        let conn = db.get_conn().expect("pool");
        let ids: Vec<String> = conn
            .prepare("SELECT id FROM episode_events WHERE agent_id = 'agent-a' ORDER BY id")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows");
        assert_eq!(ids, vec!["new_event", "old_after_end", "old_before_start"]);
    }

    #[test]
    fn test_episode_rollup_source_fingerprint_roundtrip() {
        let (db, _dir) = test_db();
        let mut rollup = make_test_rollup(
            "r-fp",
            "agent-a",
            RollupGranularity::Week,
            "2025-W01",
            "2024-12-30T00:00:00Z",
            "2025-01-06T00:00:00Z",
            3,
        );
        rollup.source_fingerprint = Some("fingerprint-1".to_string());
        db.upsert_episode_rollup(&rollup).expect("insert");

        let loaded = db
            .list_episode_rollups("agent-a", RollupGranularity::Week, 10)
            .expect("list");
        assert_eq!(
            loaded[0].source_fingerprint.as_deref(),
            Some("fingerprint-1")
        );

        let mut legacy = rollup.clone();
        legacy.id = "r-legacy".to_string();
        legacy.period_key = "2025-W02".to_string();
        legacy.period_start = "2025-01-06T00:00:00Z".to_string();
        legacy.period_end_exclusive = "2025-01-13T00:00:00Z".to_string();
        legacy.source_fingerprint = None;
        db.upsert_episode_rollup(&legacy).expect("insert legacy");

        let loaded = db
            .list_episode_rollups("agent-a", RollupGranularity::Week, 10)
            .expect("list");
        let legacy = loaded
            .iter()
            .find(|rollup| rollup.period_key == "2025-W02")
            .expect("legacy rollup");
        assert!(legacy.source_fingerprint.is_none());
    }

    #[test]
    fn test_upsert_episode_rollup_updates_period_bounds() {
        let (db, _dir) = test_db();
        let original = make_test_rollup(
            "r-bounds",
            "agent-a",
            RollupGranularity::Week,
            "2025-W01",
            "2024-12-30T00:00:00Z",
            "2025-01-06T00:00:00Z",
            3,
        );
        db.upsert_episode_rollup(&original).expect("insert");

        let mut updated = original.clone();
        updated.id = "r-bounds-updated".to_string();
        updated.period_start = "2024-12-29T00:00:00Z".to_string();
        updated.period_end_exclusive = "2025-01-05T00:00:00Z".to_string();
        db.upsert_episode_rollup(&updated).expect("update");

        let loaded = db
            .list_episode_rollups("agent-a", RollupGranularity::Week, 10)
            .expect("list");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].period_start, "2024-12-29T00:00:00Z");
        assert_eq!(loaded[0].period_end_exclusive, "2025-01-05T00:00:00Z");
    }

    #[test]
    fn test_replace_backfill_rejects_missing_sleep_run_without_deleting() {
        let (db, _dir) = test_db();
        let run_id = db
            .try_create_sleep_run("agent-a", SleepRunTrigger::Backfill)
            .expect("try create backfill run")
            .expect("backfill run");
        insert_event_for_run(&db, "existing", "2026-11-05T00:00:00Z", &run_id);

        let error = db
            .replace_backfill_episode_events(
                "agent-a",
                Some("2026-11-02T00:00:00Z"),
                Some("2026-11-09T00:00:00Z"),
                "missing-run",
                &[],
            )
            .expect_err("missing run must be rejected");

        assert!(matches!(error, StorageError::Conflict(_)), "{error:?}");
        let conn = db.get_conn().expect("pool");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM episode_events", [], |row| row.get(0))
            .expect("count events");
        assert_eq!(count, 1);
    }

    #[test]
    fn test_replace_backfill_rejects_non_backfill_run() {
        let (db, _dir) = test_db();
        let run_id = db
            .try_create_sleep_run("agent-b", SleepRunTrigger::Manual)
            .expect("try create manual run")
            .expect("manual run");

        let error = db
            .replace_backfill_episode_events("agent-b", None, None, &run_id, &[])
            .expect_err("manual run must be rejected");

        assert!(matches!(error, StorageError::Conflict(_)), "{error:?}");
    }
}
