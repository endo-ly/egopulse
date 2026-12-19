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

/// Tool activity is stored as ordinary assistant messages: results carry a
/// `parent_message_id`, and calls without narration consist of the
/// `[tool_call] {names}` marker alone and own rows in `tool_calls`.
const CONVERSATIONAL_MESSAGE_PREDICATE: &str = "m.seq IS NOT NULL AND m.message_kind = 'message' \
     AND m.sender_kind IN ('user', 'assistant') AND m.parent_message_id IS NULL \
     AND NOT (substr(m.content, 1, 12) = '[tool_call] ' AND EXISTS( \
         SELECT 1 FROM tool_calls t WHERE t.chat_id = m.chat_id AND t.message_id = m.id))";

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

impl SearchTokens {
    pub(crate) fn is_empty(&self) -> bool {
        self.fts.is_empty() && self.like.is_empty()
    }
}

/// Raw event search row before scoring; `bm25` is `None` for LIKE-only queries.
#[derive(Debug, Clone)]
pub(crate) struct EpisodeEventCandidate {
    pub id: String,
    pub experienced_at: String,
    pub ripple_strength: i64,
    pub bm25: Option<f64>,
}

/// Raw rollup search row before scoring; `bm25` is `None` for LIKE-only queries.
#[derive(Debug, Clone)]
pub(crate) struct EpisodeRollupCandidate {
    pub id: String,
    pub period_start: String,
    pub period_end_exclusive: String,
    pub max_ripple: i64,
    pub bm25: Option<f64>,
}

/// Raw message search row before scoring; `bm25` is `None` for LIKE-only queries.
#[derive(Debug, Clone)]
pub(crate) struct MessageCandidate {
    pub id: String,
    pub chat_id: i64,
    pub timestamp: String,
    pub bm25: Option<f64>,
}

/// Stored message paired with its chat's channel label.
#[derive(Debug, Clone)]
pub(crate) struct RecalledMessage {
    pub message: StoredMessage,
    pub channel: String,
}

/// Filters for event recall; `from` is inclusive and `to` is exclusive.
pub(crate) struct EpisodeSearchFilter<'a> {
    pub agent_id: &'a str,
    pub tokens: &'a SearchTokens,
    pub kinds: &'a [EpisodeEventKind],
    pub min_ripple: Option<i64>,
    pub certainties: &'a [EpisodeEventCertainty],
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
}

/// Filters for rollup recall; a rollup matches when its period overlaps
/// `[from, to)`.
pub(crate) struct RollupSearchFilter<'a> {
    pub agent_id: &'a str,
    pub tokens: &'a SearchTokens,
    pub min_ripple: Option<i64>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
}

/// Filters for message recall; `from` is inclusive and `to` is exclusive.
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

fn bm25_column(fts_match: Option<&str>, fts_table: &str) -> String {
    if fts_match.is_some() {
        format!("bm25({fts_table})")
    } else {
        "NULL".to_string()
    }
}

fn append_fts_join(sql: &mut String, fts_match: Option<&str>, fts_table: &str, alias: &str) {
    if fts_match.is_some() {
        sql.push_str(&format!(
            " JOIN {fts_table} ON {fts_table}.rowid = {alias}.rowid"
        ));
    }
}

fn append_fts_match(
    sql: &mut String,
    params: &mut Vec<SqlValue>,
    fts_match: Option<&str>,
    fts_table: &str,
) {
    if let Some(fts_match) = fts_match {
        sql.push_str(&format!(" AND {fts_table} MATCH ?"));
        params.push(SqlValue::Text(fts_match.to_string()));
    }
}

/// Appends `julianday(column) <comparison> bound + margin_days`.
fn append_julianday_bound(
    sql: &mut String,
    params: &mut Vec<SqlValue>,
    column: &str,
    comparison: &str,
    bound: DateTime<Utc>,
    margin_days: f64,
) {
    sql.push_str(&format!(
        " AND julianday({column}) {comparison} julianday(?) + ?"
    ));
    params.push(SqlValue::Text(bound.to_rfc3339()));
    params.push(SqlValue::Real(margin_days));
}

fn widened_message_timestamp(instant: DateTime<Utc>, offset_days: i64) -> String {
    (instant + chrono::Duration::days(offset_days))
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string()
}

fn append_message_time_range(
    sql: &mut String,
    params: &mut Vec<SqlValue>,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
) {
    if let Some(from) = from {
        sql.push_str(" AND m.timestamp >= ?");
        params.push(SqlValue::Text(widened_message_timestamp(
            from,
            -MESSAGE_PREFIX_WIDENING_DAYS,
        )));
    }
    if let Some(to) = to {
        sql.push_str(" AND m.timestamp < ?");
        params.push(SqlValue::Text(widened_message_timestamp(
            to,
            MESSAGE_PREFIX_WIDENING_DAYS,
        )));
    }
}

fn within_range(timestamp: &str, from: Option<DateTime<Utc>>, to: Option<DateTime<Utc>>) -> bool {
    let Some(timestamp) = parse_experienced_at(timestamp) else {
        return false;
    };
    let timestamp = timestamp.with_timezone(&Utc);
    from.is_none_or(|from| timestamp >= from) && to.is_none_or(|to| timestamp < to)
}

fn compare_message_position(a: &StoredMessage, b: &StoredMessage) -> std::cmp::Ordering {
    a.chat_id
        .cmp(&b.chat_id)
        .then_with(|| a.seq.cmp(&b.seq))
        .then_with(|| a.id.cmp(&b.id))
}

struct TimedMessage {
    distance: chrono::TimeDelta,
    timestamp: DateTime<Utc>,
    message: StoredMessage,
}

impl Database {
    /// Returns events matching token and field filters. `from`/`to` bounds are
    /// enforced on exact instants after a widened SQL prefilter.
    pub(crate) fn search_episode_events(
        &self,
        filter: &EpisodeSearchFilter<'_>,
    ) -> Result<Vec<EpisodeEventCandidate>, StorageError> {
        let conn = self.get_conn()?;
        let fts_match = escape_fts_tokens(&filter.tokens.fts);
        let mut sql = format!(
            "SELECT e.id, e.experienced_at, e.ripple_strength, {} FROM episode_events e",
            bm25_column(fts_match.as_deref(), "episode_events_fts")
        );
        append_fts_join(&mut sql, fts_match.as_deref(), "episode_events_fts", "e");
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
            append_julianday_bound(
                &mut sql,
                &mut params,
                "e.experienced_at",
                ">=",
                from,
                -RANGE_MARGIN_DAYS,
            );
        }
        if let Some(to) = filter.to {
            append_julianday_bound(
                &mut sql,
                &mut params,
                "e.experienced_at",
                "<",
                to,
                RANGE_MARGIN_DAYS,
            );
        }
        append_fts_match(
            &mut sql,
            &mut params,
            fts_match.as_deref(),
            "episode_events_fts",
        );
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

    /// Returns rollups matching token and ripple filters; a rollup matches the
    /// time window when its stored period overlaps `[from, to)`.
    pub(crate) fn search_episode_rollups(
        &self,
        filter: &RollupSearchFilter<'_>,
    ) -> Result<Vec<EpisodeRollupCandidate>, StorageError> {
        let conn = self.get_conn()?;
        let fts_match = escape_fts_tokens(&filter.tokens.fts);
        let mut sql = format!(
            "SELECT r.id, r.period_start, r.period_end_exclusive, r.max_ripple, {} \
             FROM episode_rollups r",
            bm25_column(fts_match.as_deref(), "episode_rollups_fts")
        );
        append_fts_join(&mut sql, fts_match.as_deref(), "episode_rollups_fts", "r");
        sql.push_str(" WHERE r.agent_id = ?");
        let mut params = vec![SqlValue::Text(filter.agent_id.to_string())];

        if let Some(min_ripple) = filter.min_ripple {
            sql.push_str(" AND r.max_ripple >= ?");
            params.push(SqlValue::Integer(min_ripple));
        }
        if let Some(from) = filter.from {
            append_julianday_bound(
                &mut sql,
                &mut params,
                "r.period_end_exclusive",
                ">",
                from,
                -RANGE_MARGIN_DAYS,
            );
        }
        if let Some(to) = filter.to {
            append_julianday_bound(
                &mut sql,
                &mut params,
                "r.period_start",
                "<",
                to,
                RANGE_MARGIN_DAYS,
            );
        }
        append_fts_match(
            &mut sql,
            &mut params,
            fts_match.as_deref(),
            "episode_rollups_fts",
        );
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

    /// Returns conversational user/assistant messages from searchable chats
    /// owned by `agent_id`, with exact instant filtering on `[from, to)`.
    pub(crate) fn search_agent_messages(
        &self,
        filter: &MessageSearchFilter<'_>,
    ) -> Result<Vec<MessageCandidate>, StorageError> {
        let conn = self.get_conn()?;
        let fts_match = escape_fts_tokens(&filter.tokens.fts);
        let mut sql = format!(
            "SELECT m.id, m.chat_id, m.timestamp, {} FROM messages m \
             JOIN chats c ON c.chat_id = m.chat_id",
            bm25_column(fts_match.as_deref(), "messages_fts")
        );
        append_fts_join(&mut sql, fts_match.as_deref(), "messages_fts", "m");
        sql.push_str(" WHERE c.agent_id = ?");
        sql.push_str(" AND ");
        sql.push_str(SEARCHABLE_CHAT_PREDICATE);
        sql.push_str(" AND ");
        sql.push_str(CONVERSATIONAL_MESSAGE_PREDICATE);
        let mut params = vec![SqlValue::Text(filter.agent_id.to_string())];

        append_message_time_range(&mut sql, &mut params, filter.from, filter.to);
        append_fts_match(&mut sql, &mut params, fts_match.as_deref(), "messages_fts");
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
                    timestamp: row.get(2)?,
                    bm25: row.get(3)?,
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

    /// Returns `None` when the event is absent or owned by another agent.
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

    /// Returns `None` when no rollup for `agent_id` has `period_key`, which is
    /// unique within an agent.
    pub(crate) fn get_episode_rollup_by_period_key(
        &self,
        agent_id: &str,
        period_key: &str,
    ) -> Result<Option<EpisodeRollup>, StorageError> {
        let conn = self.get_conn()?;
        let sql = format!(
            "SELECT {EPISODE_ROLLUP_COLUMNS} FROM episode_rollups
             WHERE agent_id = ?1 AND period_key = ?2"
        );
        conn.query_row(&sql, params![agent_id, period_key], row_to_episode_rollup)
            .optional()
            .map_err(Into::into)
    }

    /// Returns the matching events owned by `agent_id`; missing ids are omitted.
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

    /// Returns the matching rollups owned by `agent_id`; missing ids are omitted.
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

    /// Returns messages with their chat channel; missing or foreign keys are omitted.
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

    /// Returns up to `before` and `after` conversational neighbors around `seq`
    /// in ascending order; a non-conversational anchor row is omitted. Returns
    /// `None` when the chat does not belong to `agent_id` or the target `seq`
    /// does not exist in it.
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

    /// Returns the message `seq` only when the message belongs to a chat owned
    /// by `agent_id` and has a non-null `seq`.
    pub(crate) fn find_message_seq_in_chat(
        &self,
        agent_id: &str,
        chat_id: i64,
        message_id: &str,
    ) -> Result<Option<i64>, StorageError> {
        let conn = self.get_conn()?;
        conn.query_row(
            "SELECT m.seq
             FROM messages m JOIN chats c ON c.chat_id = m.chat_id
             WHERE m.chat_id = ?1 AND m.id = ?2 AND c.agent_id = ?3 AND m.seq IS NOT NULL",
            params![chat_id, message_id, agent_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    /// Returns up to `limit` messages within `±window` of `anchor`, closest
    /// first, then re-sorted chronologically.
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
        let mut sql = format!(
            "SELECT {MESSAGE_SELECT_COLUMNS}
             FROM messages m JOIN chats c ON c.chat_id = m.chat_id
             WHERE c.agent_id = ?
               AND {SEARCHABLE_CHAT_PREDICATE}
               AND {CONVERSATIONAL_MESSAGE_PREDICATE}"
        );
        let mut params = vec![SqlValue::Text(agent_id.to_string())];
        append_message_time_range(&mut sql, &mut params, Some(lower), Some(upper));
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(params.iter()), row_to_stored_message)?
            .collect::<Result<Vec<_>, _>>()?;

        let mut matched: Vec<TimedMessage> = Vec::new();
        for message in rows {
            let Some(timestamp) = parse_experienced_at(&message.timestamp) else {
                continue;
            };
            let timestamp = timestamp.with_timezone(&Utc);
            let diff = timestamp - anchor;
            let distance = diff.abs();
            if distance > window {
                continue;
            }
            matched.push(TimedMessage {
                distance,
                timestamp,
                message,
            });
        }
        matched.sort_by(|a, b| {
            a.distance
                .cmp(&b.distance)
                .then_with(|| a.timestamp.cmp(&b.timestamp))
                .then_with(|| compare_message_position(&a.message, &b.message))
        });
        matched.truncate(limit);
        matched.sort_by(|a, b| {
            a.timestamp
                .cmp(&b.timestamp)
                .then_with(|| compare_message_position(&a.message, &b.message))
        });
        Ok(matched.into_iter().map(|item| item.message).collect())
    }

    /// Increments `recall_count` and sets `last_recalled_at` for the listed
    /// events owned by `agent_id`.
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
        conn.execute(&sql, params_from_iter(params.iter()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{MessageKind, SenderKind};
    use crate::test_util::recall_fixture::{
        EventRow, MessageRow, RollupRow, insert_chat, insert_event, insert_message, insert_rollup,
        test_db,
    };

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
        insert_event(
            &db,
            EventRow {
                id: "evt-match".into(),
                title: "東京の天気".into(),
                body_md: "東京 は 晴れ 50% complete_match".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-missing-short".into(),
                title: "東京の天気".into(),
                body_md: "東京 は 曇り 50x complete_match".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-missing-fts".into(),
                title: "大阪の天気".into(),
                body_md: "東京 は 晴れ 50% complete_match".into(),
                ..Default::default()
            },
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
        insert_event(
            &db,
            EventRow {
                id: "evt-literal".into(),
                body_md: "prefix \"foo:bar (baz)\" suffix".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-other".into(),
                body_md: "prefix foobar baz suffix".into(),
                ..Default::default()
            },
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
        insert_event(
            &db,
            EventRow {
                id: "evt-special".into(),
                title: "記号".into(),
                body_md: "foo*bar p%q a_b literal".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-bait".into(),
                title: "記号".into(),
                body_md: "fooxbar pxq aXb literal".into(),
                ..Default::default()
            },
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
        insert_event(
            &db,
            EventRow {
                id: "evt-own".into(),
                kind: EpisodeEventKind::Decision,
                title: "共同計画".into(),
                body_md: "decision body".into(),
                ripple_strength: 4,
                certainty: EpisodeEventCertainty::Derived,
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-low-ripple".into(),
                kind: EpisodeEventKind::Decision,
                title: "共同計画".into(),
                body_md: "decision body".into(),
                ripple_strength: 2,
                certainty: EpisodeEventCertainty::Derived,
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-other-agent".into(),
                agent_id: "agent-b".into(),
                kind: EpisodeEventKind::Decision,
                title: "共同計画".into(),
                body_md: "decision body".into(),
                ripple_strength: 5,
                certainty: EpisodeEventCertainty::Derived,
                ..Default::default()
            },
        );
        insert_rollup(
            &db,
            RollupRow {
                id: "rollup-own".into(),
                period_key: "2026-W01".into(),
                period_start: "2025-12-29T00:00:00Z".into(),
                period_end_exclusive: "2026-01-05T00:00:00Z".into(),
                summary_md: "共同計画 summary".into(),
                max_ripple: 4,
                ..Default::default()
            },
        );
        insert_rollup(
            &db,
            RollupRow {
                id: "rollup-other-agent".into(),
                agent_id: "agent-b".into(),
                period_key: "2026-W01".into(),
                period_start: "2025-12-29T00:00:00Z".into(),
                period_end_exclusive: "2026-01-05T00:00:00Z".into(),
                summary_md: "共同計画 summary".into(),
                max_ripple: 5,
                ..Default::default()
            },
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
        insert_event(
            &db,
            EventRow {
                id: "evt-jst".into(),
                experienced_at: "2026-11-05T12:00:00+09:00".into(),
                title: "一".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-z".into(),
                experienced_at: "2026-11-05T03:00:00Z".into(),
                title: "二".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-outside".into(),
                experienced_at: "2026-11-05T17:00:00+09:00".into(),
                title: "三".into(),
                ..Default::default()
            },
        );
        // [2026-11-04 00:00 PST, 2026-11-05 00:00 PST) is
        // [2026-11-04T08:00:00Z, 2026-11-05T08:00:00Z).
        let from = DateTime::parse_from_rfc3339("2026-11-04T08:00:00Z")
            .expect("from")
            .with_timezone(&Utc);
        let to = DateTime::parse_from_rfc3339("2026-11-05T08:00:00Z")
            .expect("to")
            .with_timezone(&Utc);

        // Act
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
        insert_rollup(
            &db,
            RollupRow {
                id: "rollup-before".into(),
                period_key: "2026-W01".into(),
                period_start: "2025-12-29T00:00:00Z".into(),
                period_end_exclusive: "2026-01-05T00:00:00Z".into(),
                summary_md: "one".into(),
                ..Default::default()
            },
        );
        insert_rollup(
            &db,
            RollupRow {
                id: "rollup-overlap-start".into(),
                period_key: "2026-W02".into(),
                period_start: "2026-01-05T00:00:00Z".into(),
                period_end_exclusive: "2026-01-12T00:00:00Z".into(),
                summary_md: "two".into(),
                ..Default::default()
            },
        );
        insert_rollup(
            &db,
            RollupRow {
                id: "rollup-overlap-end".into(),
                period_key: "2026-W03".into(),
                period_start: "2026-01-12T00:00:00Z".into(),
                period_end_exclusive: "2026-01-19T00:00:00Z".into(),
                summary_md: "three".into(),
                ..Default::default()
            },
        );
        insert_rollup(
            &db,
            RollupRow {
                id: "rollup-after".into(),
                period_key: "2026-W04".into(),
                period_start: "2026-01-19T00:00:00Z".into(),
                period_end_exclusive: "2026-01-26T00:00:00Z".into(),
                summary_md: "four".into(),
                ..Default::default()
            },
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
        insert_message(
            &db,
            MessageRow {
                id: "msg-ok".into(),
                content: "検索対象のキーワード".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "msg-no-seq".into(),
                seq: None,
                content: "検索対象のキーワード".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "msg-kind".into(),
                seq: Some(2),
                sender_kind: SenderKind::Assistant,
                message_kind: MessageKind::ToolCall,
                content: "検索対象のキーワード".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "msg-tool-result".into(),
                seq: Some(4),
                sender_kind: SenderKind::Assistant,
                parent_message_id: Some("msg-ok".into()),
                content: "検索対象のキーワード".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "msg-sender".into(),
                seq: Some(3),
                sender_kind: SenderKind::System,
                content: "検索対象のキーワード".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "msg-channel-log".into(),
                chat_id: 2,
                content: "検索対象のキーワード".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "msg-voice".into(),
                chat_id: 3,
                content: "検索対象のキーワード".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "msg-other-agent".into(),
                chat_id: 4,
                content: "検索対象のキーワード".into(),
                ..Default::default()
            },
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
        insert_message(
            &db,
            MessageRow {
                id: "msg-z".into(),
                seq: Some(1),
                timestamp: "2026-01-01T01:00:00Z".into(),
                content: "日付テスト".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "msg-offset".into(),
                seq: Some(2),
                timestamp: "2026-01-01T10:30:00+09:00".into(),
                content: "日付テスト".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "msg-early".into(),
                seq: Some(3),
                timestamp: "2026-01-01T00:59:59.500Z".into(),
                content: "日付テスト".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "msg-fraction".into(),
                seq: Some(4),
                timestamp: "2026-01-01T01:00:00.500Z".into(),
                content: "日付テスト".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "msg-late".into(),
                seq: Some(5),
                timestamp: "2026-01-01T02:00:00+00:00".into(),
                content: "日付テスト".into(),
                ..Default::default()
            },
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
        insert_message(
            &db,
            MessageRow {
                id: "m1".into(),
                seq: Some(1),
                timestamp: "2026-01-01T00:00:01Z".into(),
                content: "before-2".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m2".into(),
                seq: Some(2),
                sender_kind: SenderKind::Tool,
                timestamp: "2026-01-01T00:00:02Z".into(),
                content: "tool-row".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m3".into(),
                seq: Some(3),
                sender_kind: SenderKind::Assistant,
                timestamp: "2026-01-01T00:00:03Z".into(),
                content: "target".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m4".into(),
                seq: Some(4),
                sender_kind: SenderKind::Assistant,
                parent_message_id: Some("m3".into()),
                timestamp: "2026-01-01T00:00:04Z".into(),
                content: "[tool_result]: ok".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m5".into(),
                seq: Some(5),
                timestamp: "2026-01-01T00:00:05Z".into(),
                content: "after-1".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m6".into(),
                seq: Some(6),
                sender_kind: SenderKind::Assistant,
                timestamp: "2026-01-01T00:00:06Z".into(),
                content: "after-2".into(),
                ..Default::default()
            },
        );

        // Act: one conversational message on each side of seq 3, then anchor
        // on a tool row where neighbors still count by conversation.
        let context = db
            .get_message_context_window("agent-a", 1, 3, 1, 1)
            .expect("context")
            .expect("found");
        let anchored_on_tool = db
            .get_message_context_window("agent-a", 1, 4, 1, 1)
            .expect("context")
            .expect("found");

        // Assert
        let ids: Vec<&str> = context.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m1", "m3", "m5"]);
        let ids: Vec<&str> = anchored_on_tool.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m3", "m5"]);
    }

    #[test]
    fn context_window_rejects_other_agents_and_missing_rows_identically() {
        // Arrange
        let (db, _dir) = test_db();
        insert_chat(&db, 1, "agent-a", "private");
        insert_chat(&db, 2, "agent-b", "private");
        insert_message(
            &db,
            MessageRow {
                id: "m1".into(),
                seq: Some(1),
                timestamp: "2026-01-01T00:00:01Z".into(),
                content: "hi".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m2".into(),
                chat_id: 2,
                seq: Some(1),
                timestamp: "2026-01-01T00:00:01Z".into(),
                content: "other".into(),
                ..Default::default()
            },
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
        insert_message(
            &db,
            MessageRow {
                id: "m-out-window".into(),
                seq: Some(1),
                timestamp: "2026-01-01T00:00:00Z".into(),
                content: "too-early".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m-far".into(),
                seq: Some(2),
                timestamp: "2026-01-01T00:11:00Z".into(),
                content: "far".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m-near-before".into(),
                seq: Some(3),
                timestamp: "2026-01-01T00:14:00Z".into(),
                content: "near-before".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m-near-after".into(),
                seq: Some(4),
                sender_kind: SenderKind::Assistant,
                timestamp: "2026-01-01T00:16:00Z".into(),
                content: "near-after".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m-excluded-channel".into(),
                chat_id: 2,
                seq: Some(1),
                timestamp: "2026-01-01T00:15:00Z".into(),
                content: "channel-log".into(),
                ..Default::default()
            },
        );
        let anchor = DateTime::parse_from_rfc3339("2026-01-01T00:15:00Z")
            .expect("anchor")
            .with_timezone(&Utc);

        // Act
        let window = chrono::Duration::minutes(10);
        let closest = db
            .find_nearest_messages_by_time("agent-a", anchor, window, 2)
            .expect("closest");
        let all_in_window = db
            .find_nearest_messages_by_time("agent-a", anchor, window, 10)
            .expect("all in window");

        // Assert
        let ids: Vec<&str> = closest.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m-near-before", "m-near-after"]);
        let ids: Vec<&str> = all_in_window.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m-far", "m-near-before", "m-near-after"]);
    }

    #[test]
    fn like_tokens_treat_percent_underscore_and_backslash_as_literals() {
        // Arrange
        let (db, _dir) = test_db();
        insert_event(
            &db,
            EventRow {
                id: "evt-literal".into(),
                title: "記号".into(),
                body_md: "rate 5% done_ok back\\slash".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-wildcard-bait".into(),
                title: "記号".into(),
                body_md: "rate 5x doneXok back/slash".into(),
                ..Default::default()
            },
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
        insert_event(
            &db,
            EventRow {
                id: "evt-own".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-other".into(),
                agent_id: "agent-b".into(),
                ..Default::default()
            },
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
