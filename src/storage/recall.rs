//! SQLite queries backing memory recall.

use chrono::{DateTime, Utc};
use rusqlite::types::Value as SqlValue;
use rusqlite::{OptionalExtension, params, params_from_iter};

use crate::error::StorageError;

use super::chat::row_to_stored_message;
use super::episode::{
    EPISODE_EVENT_COLUMNS, EPISODE_ROLLUP_COLUMNS, RANGE_MARGIN_DAYS, parse_experienced_at,
    row_to_episode_event, row_to_episode_rollup,
};
use super::{
    Database, EpisodeEvent, EpisodeEventCertainty, EpisodeEventKind, EpisodeRollup, StoredMessage,
    placeholders,
};

const MESSAGE_SELECT_COLUMNS: &str = "m.id, m.chat_id, m.sender_id, m.content, m.sender_kind, \
     m.timestamp, m.message_kind, m.recipient_agent_id, m.seq, m.turn_id, m.parent_message_id, \
     m.finish_reason";

const CONVERSATIONAL_MESSAGE_PREDICATE: &str =
    "m.seq IS NOT NULL AND m.message_kind = 'message' AND m.sender_kind IN ('user', 'assistant')";

const SEARCHABLE_CHAT_PREDICATE: &str = "c.chat_type NOT IN ('channel_log', 'voice')";

/// Text bounds are compared lexically against stored timestamps whose offsets
/// and fractional seconds vary, so widen the UTC boundary by one day and drop
/// the sub-second suffix before applying the indexed comparison. The method
/// then filters the returned rows by exact instant.
const MESSAGE_PREFIX_WIDENING_DAYS: i64 = 1;

/// Query tokens split by the recall engine according to their search strategy.
#[derive(Debug, Clone, Default)]
pub(crate) struct SearchTokens {
    pub fts: Vec<String>,
    pub like: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct EpisodeEventCandidate {
    pub id: String,
    pub experienced_at: String,
    pub ripple_strength: i64,
    pub bm25: Option<f64>,
}

#[derive(Debug, Clone)]
pub(crate) struct EpisodeRollupCandidate {
    pub id: String,
    pub period_start: String,
    pub period_end_exclusive: String,
    pub max_ripple: i64,
    pub bm25: Option<f64>,
}

#[derive(Debug, Clone)]
pub(crate) struct MessageCandidate {
    pub id: String,
    pub chat_id: i64,
    pub seq: i64,
    pub timestamp: String,
    pub bm25: Option<f64>,
}

#[derive(Debug, Clone)]
pub(crate) struct RecalledMessage {
    pub message: StoredMessage,
    pub channel: String,
}

pub(crate) struct EpisodeSearchFilter<'a> {
    pub agent_id: &'a str,
    pub tokens: &'a SearchTokens,
    pub kinds: &'a [EpisodeEventKind],
    pub min_ripple: Option<i64>,
    pub certainties: &'a [EpisodeEventCertainty],
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
}

pub(crate) struct RollupSearchFilter<'a> {
    pub agent_id: &'a str,
    pub tokens: &'a SearchTokens,
    pub min_ripple: Option<i64>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
}

pub(crate) struct MessageSearchFilter<'a> {
    pub agent_id: &'a str,
    pub tokens: &'a SearchTokens,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
}

fn escape_fts_tokens(tokens: &[String]) -> Option<String> {
    if tokens.is_empty() {
        return None;
    }
    let phrases: Vec<String> = tokens
        .iter()
        .map(|token| format!("\"{}\"", token.replace('"', "\"\"")))
        .collect();
    Some(phrases.join(" "))
}

fn like_pattern(token: &str) -> String {
    let mut pattern = String::with_capacity(token.len() + 2);
    pattern.push('%');
    for ch in token.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    pattern.push('%');
    pattern
}

fn append_in_text_clause(
    sql: &mut String,
    params: &mut Vec<SqlValue>,
    column: &str,
    values: impl IntoIterator<Item = String>,
) {
    let values: Vec<String> = values.into_iter().collect();
    if values.is_empty() {
        return;
    }
    sql.push_str(" AND ");
    sql.push_str(column);
    sql.push_str(" IN (");
    for (index, value) in values.into_iter().enumerate() {
        if index > 0 {
            sql.push_str(", ");
        }
        sql.push('?');
        params.push(SqlValue::Text(value));
    }
    sql.push(')');
}

fn within_range(timestamp: &str, from: Option<DateTime<Utc>>, to: Option<DateTime<Utc>>) -> bool {
    let Some(timestamp) = parse_experienced_at(timestamp) else {
        return false;
    };
    let timestamp = timestamp.with_timezone(&Utc);
    from.is_none_or(|from| timestamp >= from) && to.is_none_or(|to| timestamp < to)
}

impl Database {
    pub(crate) fn search_episode_events(
        &self,
        filter: &EpisodeSearchFilter<'_>,
    ) -> Result<Vec<EpisodeEventCandidate>, StorageError> {
        let conn = self.get_conn()?;
        let fts_match = escape_fts_tokens(&filter.tokens.fts);
        let mut sql = String::from("SELECT e.id, e.experienced_at, e.ripple_strength, ");
        sql.push_str(if fts_match.is_some() {
            "bm25(episode_events_fts)"
        } else {
            "NULL"
        });
        sql.push_str(" FROM episode_events e");
        if fts_match.is_some() {
            sql.push_str(" JOIN episode_events_fts ON episode_events_fts.rowid = e.rowid");
        }
        sql.push_str(" WHERE e.agent_id = ?");
        let mut params = vec![SqlValue::Text(filter.agent_id.to_string())];

        append_in_text_clause(
            &mut sql,
            &mut params,
            "e.kind",
            filter.kinds.iter().map(ToString::to_string),
        );
        append_in_text_clause(
            &mut sql,
            &mut params,
            "e.certainty",
            filter.certainties.iter().map(ToString::to_string),
        );
        if let Some(min_ripple) = filter.min_ripple {
            sql.push_str(" AND e.ripple_strength >= ?");
            params.push(SqlValue::Integer(min_ripple));
        }
        if let Some(from) = filter.from {
            sql.push_str(" AND julianday(e.experienced_at) >= julianday(?) - ?");
            params.push(SqlValue::Text(from.to_rfc3339()));
            params.push(SqlValue::Real(RANGE_MARGIN_DAYS));
        }
        if let Some(to) = filter.to {
            sql.push_str(" AND julianday(e.experienced_at) < julianday(?) + ?");
            params.push(SqlValue::Text(to.to_rfc3339()));
            params.push(SqlValue::Real(RANGE_MARGIN_DAYS));
        }
        if let Some(fts_match) = fts_match {
            sql.push_str(" AND episode_events_fts MATCH ?");
            params.push(SqlValue::Text(fts_match));
        }
        for token in &filter.tokens.like {
            let pattern = like_pattern(token);
            sql.push_str(" AND (e.title LIKE ? ESCAPE '\\' OR e.body_md LIKE ? ESCAPE '\\')");
            params.push(SqlValue::Text(pattern.clone()));
            params.push(SqlValue::Text(pattern));
        }

        let mut stmt = conn.prepare(&sql)?;
        let candidates = stmt
            .query_map(params_from_iter(params.iter()), |row| {
                Ok(EpisodeEventCandidate {
                    id: row.get(0)?,
                    experienced_at: row.get(1)?,
                    ripple_strength: row.get(2)?,
                    bm25: row.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        if filter.from.is_none() && filter.to.is_none() {
            return Ok(candidates);
        }
        Ok(candidates
            .into_iter()
            .filter(|candidate| within_range(&candidate.experienced_at, filter.from, filter.to))
            .collect())
    }

    pub(crate) fn search_episode_rollups(
        &self,
        filter: &RollupSearchFilter<'_>,
    ) -> Result<Vec<EpisodeRollupCandidate>, StorageError> {
        let conn = self.get_conn()?;
        let fts_match = escape_fts_tokens(&filter.tokens.fts);
        let mut sql =
            String::from("SELECT r.id, r.period_start, r.period_end_exclusive, r.max_ripple, ");
        sql.push_str(if fts_match.is_some() {
            "bm25(episode_rollups_fts)"
        } else {
            "NULL"
        });
        sql.push_str(" FROM episode_rollups r");
        if fts_match.is_some() {
            sql.push_str(" JOIN episode_rollups_fts ON episode_rollups_fts.rowid = r.rowid");
        }
        sql.push_str(" WHERE r.agent_id = ?");
        let mut params = vec![SqlValue::Text(filter.agent_id.to_string())];

        if let Some(min_ripple) = filter.min_ripple {
            sql.push_str(" AND r.max_ripple >= ?");
            params.push(SqlValue::Integer(min_ripple));
        }
        if let Some(from) = filter.from {
            sql.push_str(" AND julianday(r.period_end_exclusive) > julianday(?) - ?");
            params.push(SqlValue::Text(from.to_rfc3339()));
            params.push(SqlValue::Real(RANGE_MARGIN_DAYS));
        }
        if let Some(to) = filter.to {
            sql.push_str(" AND julianday(r.period_start) < julianday(?) + ?");
            params.push(SqlValue::Text(to.to_rfc3339()));
            params.push(SqlValue::Real(RANGE_MARGIN_DAYS));
        }
        if let Some(fts_match) = fts_match {
            sql.push_str(" AND episode_rollups_fts MATCH ?");
            params.push(SqlValue::Text(fts_match));
        }
        for token in &filter.tokens.like {
            sql.push_str(" AND r.summary_md LIKE ? ESCAPE '\\'");
            params.push(SqlValue::Text(like_pattern(token)));
        }

        let mut stmt = conn.prepare(&sql)?;
        let candidates = stmt
            .query_map(params_from_iter(params.iter()), |row| {
                Ok(EpisodeRollupCandidate {
                    id: row.get(0)?,
                    period_start: row.get(1)?,
                    period_end_exclusive: row.get(2)?,
                    max_ripple: row.get(3)?,
                    bm25: row.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        if filter.from.is_none() && filter.to.is_none() {
            return Ok(candidates);
        }
        Ok(candidates
            .into_iter()
            .filter(|candidate| {
                let (Some(start), Some(end)) = (
                    parse_experienced_at(&candidate.period_start),
                    parse_experienced_at(&candidate.period_end_exclusive),
                ) else {
                    return false;
                };
                let start = start.with_timezone(&Utc);
                let end = end.with_timezone(&Utc);
                filter.from.is_none_or(|from| end > from) && filter.to.is_none_or(|to| start < to)
            })
            .collect())
    }

    pub(crate) fn search_agent_messages(
        &self,
        filter: &MessageSearchFilter<'_>,
    ) -> Result<Vec<MessageCandidate>, StorageError> {
        let conn = self.get_conn()?;
        let fts_match = escape_fts_tokens(&filter.tokens.fts);
        let mut sql = String::from("SELECT m.id, m.chat_id, m.seq, m.timestamp, ");
        sql.push_str(if fts_match.is_some() {
            "bm25(messages_fts)"
        } else {
            "NULL"
        });
        sql.push_str(" FROM messages m JOIN chats c ON c.chat_id = m.chat_id");
        if fts_match.is_some() {
            sql.push_str(" JOIN messages_fts ON messages_fts.rowid = m.rowid");
        }
        sql.push_str(" WHERE c.agent_id = ?");
        sql.push_str(" AND ");
        sql.push_str(SEARCHABLE_CHAT_PREDICATE);
        sql.push_str(" AND ");
        sql.push_str(CONVERSATIONAL_MESSAGE_PREDICATE);
        let mut params = vec![SqlValue::Text(filter.agent_id.to_string())];

        if let Some(from) = filter.from {
            let bound = (from - chrono::Duration::days(MESSAGE_PREFIX_WIDENING_DAYS))
                .format("%Y-%m-%dT%H:%M:%S")
                .to_string();
            sql.push_str(" AND m.timestamp >= ?");
            params.push(SqlValue::Text(bound));
        }
        if let Some(to) = filter.to {
            let bound = (to + chrono::Duration::days(MESSAGE_PREFIX_WIDENING_DAYS))
                .format("%Y-%m-%dT%H:%M:%S")
                .to_string();
            sql.push_str(" AND m.timestamp < ?");
            params.push(SqlValue::Text(bound));
        }
        if let Some(fts_match) = fts_match {
            sql.push_str(" AND messages_fts MATCH ?");
            params.push(SqlValue::Text(fts_match));
        }
        for token in &filter.tokens.like {
            sql.push_str(" AND m.content LIKE ? ESCAPE '\\'");
            params.push(SqlValue::Text(like_pattern(token)));
        }

        let mut stmt = conn.prepare(&sql)?;
        let candidates = stmt
            .query_map(params_from_iter(params.iter()), |row| {
                Ok(MessageCandidate {
                    id: row.get(0)?,
                    chat_id: row.get(1)?,
                    seq: row.get(2)?,
                    timestamp: row.get(3)?,
                    bm25: row.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        if filter.from.is_none() && filter.to.is_none() {
            return Ok(candidates);
        }
        Ok(candidates
            .into_iter()
            .filter(|candidate| within_range(&candidate.timestamp, filter.from, filter.to))
            .collect())
    }

    pub(crate) fn get_episode_event(
        &self,
        agent_id: &str,
        event_id: &str,
    ) -> Result<Option<EpisodeEvent>, StorageError> {
        let conn = self.get_conn()?;
        let sql = format!(
            "SELECT {EPISODE_EVENT_COLUMNS} FROM episode_events WHERE agent_id = ?1 AND id = ?2"
        );
        conn.query_row(&sql, params![agent_id, event_id], row_to_episode_event)
            .optional()
            .map_err(Into::into)
    }

    pub(crate) fn get_episode_rollup_by_period_key(
        &self,
        agent_id: &str,
        period_key: &str,
    ) -> Result<Option<EpisodeRollup>, StorageError> {
        let conn = self.get_conn()?;
        let sql = format!(
            "SELECT {EPISODE_ROLLUP_COLUMNS} FROM episode_rollups
             WHERE agent_id = ?1 AND period_key = ?2
             ORDER BY granularity
             LIMIT 1"
        );
        conn.query_row(&sql, params![agent_id, period_key], row_to_episode_rollup)
            .optional()
            .map_err(Into::into)
    }

    pub(crate) fn get_episode_events_by_ids(
        &self,
        agent_id: &str,
        event_ids: &[String],
    ) -> Result<Vec<EpisodeEvent>, StorageError> {
        if event_ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.get_conn()?;
        let sql = format!(
            "SELECT {EPISODE_EVENT_COLUMNS} FROM episode_events
             WHERE agent_id = ? AND id IN ({})",
            placeholders(event_ids.len())
        );
        let mut params = vec![SqlValue::Text(agent_id.to_string())];
        params.extend(event_ids.iter().cloned().map(SqlValue::Text));
        let mut stmt = conn.prepare(&sql)?;
        stmt.query_map(params_from_iter(params.iter()), row_to_episode_event)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub(crate) fn get_episode_rollups_by_ids(
        &self,
        agent_id: &str,
        rollup_ids: &[String],
    ) -> Result<Vec<EpisodeRollup>, StorageError> {
        if rollup_ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.get_conn()?;
        let sql = format!(
            "SELECT {EPISODE_ROLLUP_COLUMNS} FROM episode_rollups
             WHERE agent_id = ? AND id IN ({})",
            placeholders(rollup_ids.len())
        );
        let mut params = vec![SqlValue::Text(agent_id.to_string())];
        params.extend(rollup_ids.iter().cloned().map(SqlValue::Text));
        let mut stmt = conn.prepare(&sql)?;
        stmt.query_map(params_from_iter(params.iter()), row_to_episode_rollup)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub(crate) fn get_recalled_messages(
        &self,
        agent_id: &str,
        keys: &[(i64, &str)],
    ) -> Result<Vec<RecalledMessage>, StorageError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.get_conn()?;
        let key_clause = vec!["(m.chat_id = ? AND m.id = ?)"; keys.len()].join(" OR ");
        let sql = format!(
            "SELECT {MESSAGE_SELECT_COLUMNS}, c.channel
             FROM messages m JOIN chats c ON c.chat_id = m.chat_id
             WHERE c.agent_id = ? AND ({key_clause})"
        );
        let mut params = vec![SqlValue::Text(agent_id.to_string())];
        for (chat_id, message_id) in keys {
            params.push(SqlValue::Integer(*chat_id));
            params.push(SqlValue::Text((*message_id).to_string()));
        }
        let mut stmt = conn.prepare(&sql)?;
        stmt.query_map(params_from_iter(params.iter()), |row| {
            Ok(RecalledMessage {
                message: row_to_stored_message(row)?,
                channel: row.get(12)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
    }

    pub(crate) fn get_message_context_window(
        &self,
        agent_id: &str,
        chat_id: i64,
        seq: i64,
        before: usize,
        after: usize,
    ) -> Result<Option<Vec<StoredMessage>>, StorageError> {
        let conn = self.get_conn()?;
        let chat_matches: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM chats WHERE chat_id = ?1 AND agent_id = ?2)",
            params![chat_id, agent_id],
            |row| row.get(0),
        )?;
        if !chat_matches {
            return Ok(None);
        }
        let target_exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE chat_id = ?1 AND seq = ?2)",
            params![chat_id, seq],
            |row| row.get(0),
        )?;
        if !target_exists {
            return Ok(None);
        }

        let mut messages = Vec::new();
        if before > 0 {
            let sql = format!(
                "SELECT {MESSAGE_SELECT_COLUMNS} FROM messages m
                 WHERE m.chat_id = ?1 AND m.seq < ?2 AND {CONVERSATIONAL_MESSAGE_PREDICATE}
                 ORDER BY m.seq DESC
                 LIMIT ?3"
            );
            let mut stmt = conn.prepare_cached(&sql)?;
            let mut before_messages = stmt
                .query_map(params![chat_id, seq, before as i64], row_to_stored_message)?
                .collect::<Result<Vec<_>, _>>()?;
            before_messages.reverse();
            messages.extend(before_messages);
        }

        let target_sql = format!(
            "SELECT {MESSAGE_SELECT_COLUMNS} FROM messages m
             WHERE m.chat_id = ?1 AND m.seq = ?2 AND {CONVERSATIONAL_MESSAGE_PREDICATE}"
        );
        if let Some(target) = conn
            .query_row(&target_sql, params![chat_id, seq], row_to_stored_message)
            .optional()?
        {
            messages.push(target);
        }

        if after > 0 {
            let sql = format!(
                "SELECT {MESSAGE_SELECT_COLUMNS} FROM messages m
                 WHERE m.chat_id = ?1 AND m.seq > ?2 AND {CONVERSATIONAL_MESSAGE_PREDICATE}
                 ORDER BY m.seq ASC
                 LIMIT ?3"
            );
            let mut stmt = conn.prepare_cached(&sql)?;
            let after_messages = stmt
                .query_map(params![chat_id, seq, after as i64], row_to_stored_message)?
                .collect::<Result<Vec<_>, _>>()?;
            messages.extend(after_messages);
        }

        Ok(Some(messages))
    }

    pub(crate) fn find_message_seq_in_chat(
        &self,
        agent_id: &str,
        chat_id: i64,
        message_id: &str,
    ) -> Result<Option<i64>, StorageError> {
        let conn = self.get_conn()?;
        let seq = conn
            .query_row(
                "SELECT m.seq
                 FROM messages m JOIN chats c ON c.chat_id = m.chat_id
                 WHERE m.chat_id = ?1 AND m.id = ?2 AND c.agent_id = ?3 AND m.seq IS NOT NULL
                 LIMIT 1",
                params![chat_id, message_id, agent_id],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten();
        Ok(seq)
    }

    pub(crate) fn find_nearest_messages_by_time(
        &self,
        agent_id: &str,
        anchor: DateTime<Utc>,
        window: chrono::Duration,
        limit: usize,
    ) -> Result<Vec<StoredMessage>, StorageError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.get_conn()?;
        let lower = anchor - window;
        let upper = anchor + window;
        let sql = format!(
            "SELECT {MESSAGE_SELECT_COLUMNS}
             FROM messages m JOIN chats c ON c.chat_id = m.chat_id
             WHERE c.agent_id = ?1
               AND {SEARCHABLE_CHAT_PREDICATE}
               AND {CONVERSATIONAL_MESSAGE_PREDICATE}
               AND julianday(m.timestamp) >= julianday(?2) - ?4
               AND julianday(m.timestamp) <= julianday(?3) + ?4"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(
                params![
                    agent_id,
                    lower.to_rfc3339(),
                    upper.to_rfc3339(),
                    RANGE_MARGIN_DAYS
                ],
                row_to_stored_message,
            )?
            .collect::<Result<Vec<_>, _>>()?;

        let mut matched: Vec<(chrono::TimeDelta, DateTime<Utc>, StoredMessage)> = Vec::new();
        for message in rows {
            let Some(timestamp) = parse_experienced_at(&message.timestamp) else {
                continue;
            };
            let timestamp = timestamp.with_timezone(&Utc);
            let diff = timestamp - anchor;
            if diff < -window || diff > window {
                continue;
            }
            let distance = if diff < chrono::TimeDelta::zero() {
                -diff
            } else {
                diff
            };
            matched.push((distance, timestamp, message));
        }
        matched.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.chat_id.cmp(&b.2.chat_id))
                .then_with(|| a.2.seq.cmp(&b.2.seq))
                .then_with(|| a.2.id.cmp(&b.2.id))
        });
        matched.truncate(limit);
        matched.sort_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| a.2.chat_id.cmp(&b.2.chat_id))
                .then_with(|| a.2.seq.cmp(&b.2.seq))
                .then_with(|| a.2.id.cmp(&b.2.id))
        });
        Ok(matched.into_iter().map(|(_, _, message)| message).collect())
    }

    pub(crate) fn record_episode_event_recalls(
        &self,
        agent_id: &str,
        event_ids: &[String],
        recalled_at: &str,
    ) -> Result<(), StorageError> {
        if event_ids.is_empty() {
            return Ok(());
        }
        let conn = self.get_conn()?;
        let tx = conn.unchecked_transaction()?;
        let sql = format!(
            "UPDATE episode_events
             SET recall_count = recall_count + 1, last_recalled_at = ?
             WHERE agent_id = ? AND id IN ({})",
            placeholders(event_ids.len())
        );
        let mut params = vec![
            SqlValue::Text(recalled_at.to_string()),
            SqlValue::Text(agent_id.to_string()),
        ];
        params.extend(event_ids.iter().cloned().map(SqlValue::Text));
        tx.execute(&sql, params_from_iter(params.iter()))?;
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{EpisodeEventKind, RollupGranularity};

    fn test_db() -> (Database, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = Database::new(&db_path).expect("db");
        (db, dir)
    }

    fn insert_chat(db: &Database, chat_id: i64, agent_id: &str, chat_type: &str) {
        let conn = db.get_conn().expect("conn");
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

    macro_rules! insert_message {
        ($db:expr, $id:expr, $chat_id:expr, $seq:expr, $sender_kind:expr, $message_kind:expr, $timestamp:expr, $content:expr $(,)?) => {{
            let seq: Option<i64> = $seq;
            let conn = $db.get_conn().expect("conn");
            conn.execute(
                "INSERT INTO messages
                     (id, chat_id, sender_id, content, sender_kind, timestamp, message_kind, seq)
                 VALUES (?1, ?2, 'sender', ?3, ?4, ?5, ?6, ?7)",
                params![
                    $id,
                    $chat_id,
                    $content,
                    $sender_kind,
                    $timestamp,
                    $message_kind,
                    seq
                ],
            )
            .expect("insert message");
        }};
    }

    macro_rules! insert_event {
        ($db:expr, $id:expr, $agent_id:expr, $experienced_at:expr, $kind:expr, $title:expr, $body_md:expr, $ripple:expr, $certainty:expr, $source_refs_json:expr $(,)?) => {{
            let source_refs_json: Option<&str> = $source_refs_json;
            let conn = $db.get_conn().expect("conn");
            conn.execute(
                "INSERT INTO episode_events
                     (id, agent_id, experienced_at, encoded_at, kind, title, body_md,
                      ripple_strength, certainty, sleep_run_id, source_refs_json,
                      created_at, updated_at)
                 VALUES (?1, ?2, ?3, '2026-01-01T00:00:00Z', ?4, ?5, ?6,
                         ?7, ?8, 'run-test', ?9, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![
                    $id,
                    $agent_id,
                    $experienced_at,
                    $kind,
                    $title,
                    $body_md,
                    $ripple,
                    $certainty,
                    source_refs_json
                ],
            )
            .expect("insert event");
        }};
    }

    macro_rules! insert_rollup {
        ($db:expr, $id:expr, $agent_id:expr, $granularity:expr, $period_key:expr, $period_start:expr, $period_end_exclusive:expr, $summary_md:expr, $max_ripple:expr $(,)?) => {{
            let rollup = EpisodeRollup {
                id: $id.to_string(),
                agent_id: $agent_id.to_string(),
                granularity: $granularity,
                period_key: $period_key.to_string(),
                period_start: $period_start.to_string(),
                period_end_exclusive: $period_end_exclusive.to_string(),
                summary_md: $summary_md.to_string(),
                max_ripple: $max_ripple,
                event_count: 2,
                source_fingerprint: None,
                generated_run_id: "run-test".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
            };
            $db.upsert_episode_rollup(&rollup).expect("insert rollup");
        }};
    }

    fn tokens(fts: &[&str], like: &[&str]) -> SearchTokens {
        SearchTokens {
            fts: fts.iter().map(|s| s.to_string()).collect(),
            like: like.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn event_search_combines_fts_and_like_tokens_with_and_semantics() {
        // Arrange
        let (db, _dir) = test_db();
        insert_event!(
            &db,
            "evt-match",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "insight",
            "東京の天気",
            "東京 は 晴れ 50% complete_match",
            3,
            "stated",
            None,
        );
        insert_event!(
            &db,
            "evt-missing-short",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "insight",
            "東京の天気",
            "東京 は 曇り 50x complete_match",
            3,
            "stated",
            None,
        );
        insert_event!(
            &db,
            "evt-missing-fts",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "insight",
            "大阪の天気",
            "東京 は 晴れ 50% complete_match",
            3,
            "stated",
            None,
        );

        // Act: long tokens via FTS (including a literal '%') and a short token via LIKE.
        let found = db
            .search_episode_events(&EpisodeSearchFilter {
                agent_id: "agent-a",
                tokens: &tokens(&["東京の"], &["晴", "50%"]),
                kinds: &[],
                min_ripple: None,
                certainties: &[],
                from: None,
                to: None,
            })
            .expect("search");

        // Assert
        let ids: Vec<&str> = found.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["evt-match"]);
        assert!(found[0].bm25.is_some());
    }

    #[test]
    fn event_search_treats_fts_syntax_as_literal_phrases() {
        // Arrange
        let (db, _dir) = test_db();
        insert_event!(
            &db,
            "evt-literal",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "insight",
            "title",
            "prefix \"foo:bar (baz)\" suffix",
            3,
            "stated",
            None,
        );
        insert_event!(
            &db,
            "evt-other",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "insight",
            "title",
            "prefix foobar baz suffix",
            3,
            "stated",
            None,
        );

        // Act
        let found = db
            .search_episode_events(&EpisodeSearchFilter {
                agent_id: "agent-a",
                tokens: &tokens(&["\"foo:bar", "(baz)\""], &[]),
                kinds: &[],
                min_ripple: None,
                certainties: &[],
                from: None,
                to: None,
            })
            .expect("search special characters");

        // Assert
        let ids: Vec<&str> = found.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["evt-literal"]);
    }

    #[test]
    fn fts_tokens_with_star_percent_and_underscore_are_literal() {
        // Arrange
        let (db, _dir) = test_db();
        insert_event!(
            &db,
            "evt-special",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "insight",
            "記号",
            "foo*bar p%q a_b literal",
            3,
            "stated",
            None,
        );
        insert_event!(
            &db,
            "evt-bait",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "insight",
            "記号",
            "fooxbar pxq aXb literal",
            3,
            "stated",
            None,
        );

        // Act
        let found = db
            .search_episode_events(&EpisodeSearchFilter {
                agent_id: "agent-a",
                tokens: &tokens(&["foo*bar", "p%q", "a_b"], &[]),
                kinds: &[],
                min_ripple: None,
                certainties: &[],
                from: None,
                to: None,
            })
            .expect("search literal syntax");

        // Assert
        let ids: Vec<&str> = found.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["evt-special"]);
    }

    #[test]
    fn event_and_rollup_search_filter_agent_kind_ripple_and_certainty() {
        // Arrange
        let (db, _dir) = test_db();
        insert_event!(
            &db,
            "evt-own",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "decision",
            "共同計画",
            "decision body",
            4,
            "derived",
            None,
        );
        insert_event!(
            &db,
            "evt-low-ripple",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "decision",
            "共同計画",
            "decision body",
            2,
            "derived",
            None,
        );
        insert_event!(
            &db,
            "evt-other-agent",
            "agent-b",
            "2026-01-01T00:00:00Z",
            "decision",
            "共同計画",
            "decision body",
            5,
            "derived",
            None,
        );
        insert_rollup!(
            &db,
            "rollup-own",
            "agent-a",
            RollupGranularity::Week,
            "2026-W01",
            "2025-12-29T00:00:00Z",
            "2026-01-05T00:00:00Z",
            "共同計画 summary",
            4,
        );
        insert_rollup!(
            &db,
            "rollup-other-agent",
            "agent-b",
            RollupGranularity::Week,
            "2026-W01",
            "2025-12-29T00:00:00Z",
            "2026-01-05T00:00:00Z",
            "共同計画 summary",
            5,
        );

        // Act
        let events = db
            .search_episode_events(&EpisodeSearchFilter {
                agent_id: "agent-a",
                tokens: &tokens(&[], &["計画"]),
                kinds: &[EpisodeEventKind::Decision],
                min_ripple: Some(3),
                certainties: &[EpisodeEventCertainty::Derived],
                from: None,
                to: None,
            })
            .expect("search events");
        let rollups = db
            .search_episode_rollups(&RollupSearchFilter {
                agent_id: "agent-a",
                tokens: &tokens(&[], &["計画"]),
                min_ripple: Some(3),
                from: None,
                to: None,
            })
            .expect("search rollups");

        // Assert
        let event_ids: Vec<&str> = events.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(event_ids, vec!["evt-own"]);
        let rollup_ids: Vec<&str> = rollups.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(rollup_ids, vec!["rollup-own"]);
    }

    #[test]
    fn search_ranges_compare_instants_across_timezone_offsets() {
        // Arrange
        let (db, _dir) = test_db();
        insert_event!(
            &db,
            "evt-jst",
            "agent-a",
            "2026-11-05T12:00:00+09:00",
            "insight",
            "一",
            "body",
            3,
            "stated",
            None,
        );
        insert_event!(
            &db,
            "evt-z",
            "agent-a",
            "2026-11-05T03:00:00Z",
            "insight",
            "二",
            "body",
            3,
            "stated",
            None,
        );
        insert_event!(
            &db,
            "evt-outside",
            "agent-a",
            "2026-11-05T17:00:00+09:00",
            "insight",
            "三",
            "body",
            3,
            "stated",
            None,
        );

        // Act: [2026-11-04 00:00 PST, 2026-11-05 00:00 PST) is
        // [2026-11-04T08:00:00Z, 2026-11-05T08:00:00Z).
        let from = DateTime::parse_from_rfc3339("2026-11-04T08:00:00Z")
            .expect("from")
            .with_timezone(&Utc);
        let to = DateTime::parse_from_rfc3339("2026-11-05T08:00:00Z")
            .expect("to")
            .with_timezone(&Utc);
        let found = db
            .search_episode_events(&EpisodeSearchFilter {
                agent_id: "agent-a",
                tokens: &tokens(&[], &[]),
                kinds: &[],
                min_ripple: None,
                certainties: &[],
                from: Some(from),
                to: Some(to),
            })
            .expect("search events");

        // Assert
        let ids: Vec<&str> = found.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["evt-jst", "evt-z"]);
    }

    #[test]
    fn rollup_range_matches_periods_overlapping_the_window() {
        // Arrange
        let (db, _dir) = test_db();
        insert_rollup!(
            &db,
            "rollup-before",
            "agent-a",
            RollupGranularity::Week,
            "2026-W01",
            "2025-12-29T00:00:00Z",
            "2026-01-05T00:00:00Z",
            "one",
            3,
        );
        insert_rollup!(
            &db,
            "rollup-overlap-start",
            "agent-a",
            RollupGranularity::Week,
            "2026-W02",
            "2026-01-05T00:00:00Z",
            "2026-01-12T00:00:00Z",
            "two",
            3,
        );
        insert_rollup!(
            &db,
            "rollup-overlap-end",
            "agent-a",
            RollupGranularity::Week,
            "2026-W03",
            "2026-01-12T00:00:00Z",
            "2026-01-19T00:00:00Z",
            "three",
            3,
        );
        insert_rollup!(
            &db,
            "rollup-after",
            "agent-a",
            RollupGranularity::Week,
            "2026-W04",
            "2026-01-19T00:00:00Z",
            "2026-01-26T00:00:00Z",
            "four",
            3,
        );
        let from = DateTime::parse_from_rfc3339("2026-01-10T00:00:00Z")
            .expect("from")
            .with_timezone(&Utc);
        let to = DateTime::parse_from_rfc3339("2026-01-15T00:00:00Z")
            .expect("to")
            .with_timezone(&Utc);

        // Act
        let found = db
            .search_episode_rollups(&RollupSearchFilter {
                agent_id: "agent-a",
                tokens: &tokens(&[], &[]),
                min_ripple: None,
                from: Some(from),
                to: Some(to),
            })
            .expect("search rollups");

        // Assert
        let ids: Vec<&str> = found.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["rollup-overlap-start", "rollup-overlap-end"]);
    }

    #[test]
    fn message_search_excludes_ineligible_rows_chats_and_agents() {
        // Arrange
        let (db, _dir) = test_db();
        insert_chat(&db, 1, "agent-a", "private");
        insert_chat(&db, 2, "agent-a", "channel_log");
        insert_chat(&db, 3, "agent-a", "voice");
        insert_chat(&db, 4, "agent-b", "private");
        insert_message!(
            &db,
            "msg-ok",
            1,
            Some(1),
            "user",
            "message",
            "2026-01-01T00:00:00Z",
            "検索対象のキーワード",
        );
        insert_message!(
            &db,
            "msg-no-seq",
            1,
            None,
            "user",
            "message",
            "2026-01-01T00:00:00Z",
            "検索対象のキーワード",
        );
        insert_message!(
            &db,
            "msg-kind",
            1,
            Some(2),
            "assistant",
            "tool_call",
            "2026-01-01T00:00:00Z",
            "検索対象のキーワード",
        );
        insert_message!(
            &db,
            "msg-sender",
            1,
            Some(3),
            "system",
            "message",
            "2026-01-01T00:00:00Z",
            "検索対象のキーワード",
        );
        insert_message!(
            &db,
            "msg-channel-log",
            2,
            Some(1),
            "user",
            "message",
            "2026-01-01T00:00:00Z",
            "検索対象のキーワード",
        );
        insert_message!(
            &db,
            "msg-voice",
            3,
            Some(1),
            "user",
            "message",
            "2026-01-01T00:00:00Z",
            "検索対象のキーワード",
        );
        insert_message!(
            &db,
            "msg-other-agent",
            4,
            Some(1),
            "user",
            "message",
            "2026-01-01T00:00:00Z",
            "検索対象のキーワード",
        );

        // Act
        let found = db
            .search_agent_messages(&MessageSearchFilter {
                agent_id: "agent-a",
                tokens: &tokens(&["検索対象"], &[]),
                from: None,
                to: None,
            })
            .expect("search messages");

        // Assert
        let ids: Vec<&str> = found.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["msg-ok"]);
    }

    #[test]
    fn message_search_filters_mixed_timestamp_formats_by_exact_instant() {
        // Arrange
        let (db, _dir) = test_db();
        insert_chat(&db, 1, "agent-a", "private");
        insert_message!(
            &db,
            "msg-z",
            1,
            Some(1),
            "user",
            "message",
            "2026-01-01T01:00:00Z",
            "日付テスト",
        );
        insert_message!(
            &db,
            "msg-offset",
            1,
            Some(2),
            "user",
            "message",
            "2026-01-01T10:30:00+09:00",
            "日付テスト",
        );
        insert_message!(
            &db,
            "msg-early",
            1,
            Some(3),
            "user",
            "message",
            "2026-01-01T00:59:59.500Z",
            "日付テスト",
        );
        insert_message!(
            &db,
            "msg-fraction",
            1,
            Some(4),
            "user",
            "message",
            "2026-01-01T01:00:00.500Z",
            "日付テスト",
        );
        insert_message!(
            &db,
            "msg-late",
            1,
            Some(5),
            "user",
            "message",
            "2026-01-01T02:00:00+00:00",
            "日付テスト",
        );
        let from = DateTime::parse_from_rfc3339("2026-01-01T01:00:00Z")
            .expect("from")
            .with_timezone(&Utc);
        let to = DateTime::parse_from_rfc3339("2026-01-01T02:00:00Z")
            .expect("to")
            .with_timezone(&Utc);

        // Act
        let found = db
            .search_agent_messages(&MessageSearchFilter {
                agent_id: "agent-a",
                tokens: &tokens(&[], &["日付"]),
                from: Some(from),
                to: Some(to),
            })
            .expect("search messages");

        // Assert
        let mut ids: Vec<&str> = found.iter().map(|row| row.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, vec!["msg-fraction", "msg-offset", "msg-z"]);
    }

    #[test]
    fn context_window_counts_conversational_messages_across_tool_rows() {
        // Arrange: seq 2 and seq 4 are non-conversational tool rows.
        let (db, _dir) = test_db();
        insert_chat(&db, 1, "agent-a", "private");
        insert_message!(
            &db,
            "m1",
            1,
            Some(1),
            "user",
            "message",
            "2026-01-01T00:00:01Z",
            "before-2",
        );
        insert_message!(
            &db,
            "m2",
            1,
            Some(2),
            "tool",
            "message",
            "2026-01-01T00:00:02Z",
            "tool-row",
        );
        insert_message!(
            &db,
            "m3",
            1,
            Some(3),
            "assistant",
            "message",
            "2026-01-01T00:00:03Z",
            "target",
        );
        insert_message!(
            &db,
            "m4",
            1,
            Some(4),
            "tool",
            "tool_call",
            "2026-01-01T00:00:04Z",
            "tool-call",
        );
        insert_message!(
            &db,
            "m5",
            1,
            Some(5),
            "user",
            "message",
            "2026-01-01T00:00:05Z",
            "after-1",
        );
        insert_message!(
            &db,
            "m6",
            1,
            Some(6),
            "assistant",
            "message",
            "2026-01-01T00:00:06Z",
            "after-2",
        );

        // Act: one conversational message on each side of seq 3.
        let context = db
            .get_message_context_window("agent-a", 1, 3, 1, 1)
            .expect("context")
            .expect("found");

        // Assert
        let ids: Vec<&str> = context.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m1", "m3", "m5"]);

        // Act: anchor on a tool row; neighbors still count by conversation.
        let anchored_on_tool = db
            .get_message_context_window("agent-a", 1, 4, 1, 1)
            .expect("context")
            .expect("found");

        // Assert
        let ids: Vec<&str> = anchored_on_tool.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m3", "m5"]);
    }

    #[test]
    fn context_window_rejects_other_agents_and_missing_rows_identically() {
        // Arrange
        let (db, _dir) = test_db();
        insert_chat(&db, 1, "agent-a", "private");
        insert_chat(&db, 2, "agent-b", "private");
        insert_message!(
            &db,
            "m1",
            1,
            Some(1),
            "user",
            "message",
            "2026-01-01T00:00:01Z",
            "hi",
        );
        insert_message!(
            &db,
            "m2",
            2,
            Some(1),
            "user",
            "message",
            "2026-01-01T00:00:01Z",
            "other",
        );

        // Act
        let other_agent = db
            .get_message_context_window("agent-a", 2, 1, 1, 1)
            .expect("query");
        let missing_chat = db
            .get_message_context_window("agent-a", 99, 1, 1, 1)
            .expect("query");
        let missing_row = db
            .get_message_context_window("agent-a", 1, 99, 1, 1)
            .expect("query");

        // Assert
        assert_eq!(other_agent, None);
        assert_eq!(missing_chat, None);
        assert_eq!(missing_row, None);
    }

    #[test]
    fn nearest_messages_are_closest_within_window_and_chronological() {
        // Arrange
        let (db, _dir) = test_db();
        insert_chat(&db, 1, "agent-a", "private");
        insert_chat(&db, 2, "agent-a", "channel_log");
        insert_message!(
            &db,
            "m-out-window",
            1,
            Some(1),
            "user",
            "message",
            "2026-01-01T00:00:00Z",
            "too-early",
        );
        insert_message!(
            &db,
            "m-far",
            1,
            Some(2),
            "user",
            "message",
            "2026-01-01T00:11:00Z",
            "far",
        );
        insert_message!(
            &db,
            "m-near-before",
            1,
            Some(3),
            "user",
            "message",
            "2026-01-01T00:14:00Z",
            "near-before",
        );
        insert_message!(
            &db,
            "m-near-after",
            1,
            Some(4),
            "assistant",
            "message",
            "2026-01-01T00:16:00Z",
            "near-after",
        );
        insert_message!(
            &db,
            "m-excluded-channel",
            2,
            Some(1),
            "user",
            "message",
            "2026-01-01T00:15:00Z",
            "channel-log",
        );
        let anchor = DateTime::parse_from_rfc3339("2026-01-01T00:15:00Z")
            .expect("anchor")
            .with_timezone(&Utc);

        // Act
        let found = db
            .find_nearest_messages_by_time("agent-a", anchor, chrono::Duration::minutes(30), 2)
            .expect("nearest");

        // Assert: the two closest rows are returned in chronological order.
        let ids: Vec<&str> = found.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m-near-before", "m-near-after"]);
    }

    #[test]
    fn like_tokens_treat_percent_underscore_and_backslash_as_literals() {
        // Arrange
        let (db, _dir) = test_db();
        insert_event!(
            &db,
            "evt-literal",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "insight",
            "記号",
            "rate 5% done_ok back\\slash",
            3,
            "stated",
            None,
        );
        insert_event!(
            &db,
            "evt-wildcard-bait",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "insight",
            "記号",
            "rate 5x doneXok back/slash",
            3,
            "stated",
            None,
        );

        // Act
        let percent = db
            .search_episode_events(&EpisodeSearchFilter {
                agent_id: "agent-a",
                tokens: &tokens(&[], &["5%"]),
                kinds: &[],
                min_ripple: None,
                certainties: &[],
                from: None,
                to: None,
            })
            .expect("percent");
        let underscore = db
            .search_episode_events(&EpisodeSearchFilter {
                agent_id: "agent-a",
                tokens: &tokens(&[], &["_"]),
                kinds: &[],
                min_ripple: None,
                certainties: &[],
                from: None,
                to: None,
            })
            .expect("underscore");
        let backslash = db
            .search_episode_events(&EpisodeSearchFilter {
                agent_id: "agent-a",
                tokens: &tokens(&[], &["\\"]),
                kinds: &[],
                min_ripple: None,
                certainties: &[],
                from: None,
                to: None,
            })
            .expect("backslash");

        // Assert
        for found in [percent, underscore, backslash] {
            let ids: Vec<&str> = found.iter().map(|row| row.id.as_str()).collect();
            assert_eq!(ids, vec!["evt-literal"]);
        }
    }

    #[test]
    fn record_recalls_increments_only_own_events_and_preserves_updated_at() {
        // Arrange
        let (db, _dir) = test_db();
        insert_event!(
            &db,
            "evt-own",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "insight",
            "title",
            "body",
            3,
            "stated",
            None,
        );
        insert_event!(
            &db,
            "evt-other",
            "agent-b",
            "2026-01-01T00:00:00Z",
            "insight",
            "title",
            "body",
            3,
            "stated",
            None,
        );

        // Act
        db.record_episode_event_recalls(
            "agent-a",
            &["evt-own".to_string(), "evt-other".to_string()],
            "2026-02-01T00:00:00Z",
        )
        .expect("record");

        // Assert
        let conn = db.get_conn().expect("conn");
        let own: (i64, Option<String>, String) = conn
            .query_row(
                "SELECT recall_count, last_recalled_at, updated_at
                 FROM episode_events WHERE id = 'evt-own'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("own row");
        let other: (i64, Option<String>) = conn
            .query_row(
                "SELECT recall_count, last_recalled_at
                 FROM episode_events WHERE id = 'evt-other'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("other row");
        assert_eq!(own.0, 1);
        assert_eq!(own.1.as_deref(), Some("2026-02-01T00:00:00Z"));
        assert_eq!(own.2, "2026-01-01T00:00:00Z");
        assert_eq!(other, (0, None));
    }
}
