//! Memory recall search engine: request validation, date resolution, scoring,
//! and context reconstruction over the storage recall queries.

mod query;
mod ranking;

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use thiserror::Error;

use crate::error::StorageError;
use crate::storage::{
    Database, EpisodeEvent, EpisodeEventCandidate, EpisodeEventCertainty, EpisodeEventKind,
    EpisodeRollup, EpisodeRollupCandidate, EpisodeSearchFilter, EpisodeSourceRef, MessageCandidate,
    MessageSearchFilter, RecalledMessage, RollupGranularity, RollupSearchFilter, SenderKind,
    StoredMessage,
};

const MAX_SOURCE_REFS: usize = 3;
const APPROXIMATE_CONTEXT_MINUTES: i64 = 30;
const APPROXIMATE_CONTEXT_EXTENDED_MINUTES: i64 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecallSource {
    Events,
    Rollups,
    Messages,
}

impl RecallSource {
    fn order(self) -> u8 {
        match self {
            Self::Events => 0,
            Self::Rollups => 1,
            Self::Messages => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecallSort {
    Relevance,
    Recent,
    Ripple,
}

#[derive(Debug, Clone)]
pub(crate) struct RecallSearchRequest {
    pub agent_id: String,
    pub timezone: String,
    pub query: Option<String>,
    pub sources: Vec<RecallSource>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub kinds: Vec<EpisodeEventKind>,
    pub min_ripple: Option<i64>,
    pub certainties: Vec<EpisodeEventCertainty>,
    pub sort: Option<RecallSort>,
    pub limit: Option<usize>,
}

#[derive(Debug, Error)]
pub(crate) enum RecallError {
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("messages database unavailable")]
    MessagesDatabaseUnavailable,
    #[error("storage: {0}")]
    Storage(#[from] StorageError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecallEventHit {
    pub id: String,
    pub experienced_at: String,
    pub kind: EpisodeEventKind,
    pub ripple_strength: i64,
    pub certainty: EpisodeEventCertainty,
    pub title: String,
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecallRollupHit {
    pub id: String,
    pub granularity: RollupGranularity,
    pub period_key: String,
    pub max_ripple: i64,
    pub event_count: i64,
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecallMessageHit {
    pub id: String,
    pub chat_id: i64,
    pub seq: i64,
    pub timestamp: String,
    pub channel: String,
    pub sender_kind: SenderKind,
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecallHit {
    Event(RecallEventHit),
    Rollup(RecallRollupHit),
    Message(RecallMessageHit),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecallSearchResponse {
    pub total_matched: usize,
    pub hits: Vec<RecallHit>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RollupDetail {
    pub rollup: EpisodeRollup,
    pub events: Vec<EpisodeEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventContextMode {
    SourceRefs,
    Approximate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EventContext {
    pub event: EpisodeEvent,
    pub messages: Vec<StoredMessage>,
    pub mode: EventContextMode,
}

/// Searches episodic memory and conversation history for a single agent.
pub(crate) struct RecallEngine {
    /// Normal database holding episode events, rollups and their source messages.
    memory_db: Arc<Database>,
    /// Database of the current conversation scope; `None` when it is not configured.
    conversation_db: Option<Arc<Database>>,
}

enum RankedCandidate {
    Event {
        candidate: EpisodeEventCandidate,
        time: DateTime<Utc>,
        score: f64,
    },
    Rollup {
        candidate: EpisodeRollupCandidate,
        time: DateTime<Utc>,
        score: f64,
    },
    Message {
        candidate: MessageCandidate,
        time: DateTime<Utc>,
        score: f64,
    },
}

impl RankedCandidate {
    fn id(&self) -> &str {
        match self {
            Self::Event { candidate, .. } => &candidate.id,
            Self::Rollup { candidate, .. } => &candidate.id,
            Self::Message { candidate, .. } => &candidate.id,
        }
    }

    fn time(&self) -> DateTime<Utc> {
        match self {
            Self::Event { time, .. } | Self::Rollup { time, .. } | Self::Message { time, .. } => {
                *time
            }
        }
    }

    fn score(&self) -> f64 {
        match self {
            Self::Event { score, .. }
            | Self::Rollup { score, .. }
            | Self::Message { score, .. } => *score,
        }
    }

    fn ripple(&self) -> Option<i64> {
        match self {
            Self::Event { candidate, .. } => Some(candidate.ripple_strength),
            Self::Rollup { candidate, .. } => Some(candidate.max_ripple),
            Self::Message { .. } => None,
        }
    }

    fn source(&self) -> RecallSource {
        match self {
            Self::Event { .. } => RecallSource::Events,
            Self::Rollup { .. } => RecallSource::Rollups,
            Self::Message { .. } => RecallSource::Messages,
        }
    }
}

fn parse_instant(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|instant| instant.with_timezone(&Utc))
}

impl RecallEngine {
    pub(crate) fn new(memory_db: Arc<Database>, conversation_db: Option<Arc<Database>>) -> Self {
        Self {
            memory_db,
            conversation_db,
        }
    }

    pub(crate) fn search(
        &self,
        request: RecallSearchRequest,
        now: DateTime<Utc>,
    ) -> Result<RecallSearchResponse, RecallError> {
        let validated = query::validate(
            request.query.as_deref(),
            &request.timezone,
            request.from.as_deref(),
            request.to.as_deref(),
            request.min_ripple,
            request.sort,
            request.limit,
        )?;

        let wants_events = request.sources.contains(&RecallSource::Events);
        let wants_rollups = request.sources.contains(&RecallSource::Rollups)
            && request.kinds.is_empty()
            && request.certainties.is_empty();
        let wants_messages = request.sources.contains(&RecallSource::Messages);
        if wants_messages && self.conversation_db.is_none() {
            return Err(RecallError::MessagesDatabaseUnavailable);
        }

        let has_fts = !validated.tokens.fts.is_empty();
        let has_like = !validated.tokens.like.is_empty();
        let mut ranked = Vec::new();

        if wants_events {
            let candidates = self.memory_db.search_episode_events(&EpisodeSearchFilter {
                agent_id: &request.agent_id,
                tokens: &validated.tokens,
                kinds: &request.kinds,
                min_ripple: request.min_ripple,
                certainties: &request.certainties,
                from: validated.from,
                to: validated.to,
            })?;
            for candidate in candidates {
                let Some(time) = parse_instant(&candidate.experienced_at) else {
                    continue;
                };
                let lexical = ranking::lexical_score(candidate.bm25, has_fts, has_like);
                let score = ranking::event_score(lexical, candidate.ripple_strength, time, now);
                ranked.push(RankedCandidate::Event {
                    candidate,
                    time,
                    score,
                });
            }
        }

        if wants_rollups {
            let candidates = self.memory_db.search_episode_rollups(&RollupSearchFilter {
                agent_id: &request.agent_id,
                tokens: &validated.tokens,
                min_ripple: request.min_ripple,
                from: validated.from,
                to: validated.to,
            })?;
            for candidate in candidates {
                let Some(time) = parse_instant(&candidate.period_start) else {
                    continue;
                };
                let lexical = ranking::lexical_score(candidate.bm25, has_fts, has_like);
                let score = ranking::rollup_score(lexical, candidate.max_ripple, time, now);
                ranked.push(RankedCandidate::Rollup {
                    candidate,
                    time,
                    score,
                });
            }
        }

        if wants_messages {
            let conversation_db = self
                .conversation_db
                .as_ref()
                .ok_or(RecallError::MessagesDatabaseUnavailable)?;
            let candidates = conversation_db.search_agent_messages(&MessageSearchFilter {
                agent_id: &request.agent_id,
                tokens: &validated.tokens,
                from: validated.from,
                to: validated.to,
            })?;
            for candidate in candidates {
                let Some(time) = parse_instant(&candidate.timestamp) else {
                    continue;
                };
                let lexical = ranking::lexical_score(candidate.bm25, has_fts, has_like);
                let score = ranking::message_score(lexical, time, now);
                ranked.push(RankedCandidate::Message {
                    candidate,
                    time,
                    score,
                });
            }
        }

        let total_matched = ranked.len();
        match validated.sort {
            RecallSort::Relevance => ranked.sort_by(|a, b| {
                b.score()
                    .total_cmp(&a.score())
                    .then_with(|| b.time().cmp(&a.time()))
                    .then_with(|| a.id().cmp(b.id()))
                    .then_with(|| a.source().order().cmp(&b.source().order()))
            }),
            RecallSort::Recent => ranked.sort_by(|a, b| {
                b.time()
                    .cmp(&a.time())
                    .then_with(|| a.id().cmp(b.id()))
                    .then_with(|| a.source().order().cmp(&b.source().order()))
            }),
            RecallSort::Ripple => ranked.sort_by(compare_ripple),
        }
        ranked.truncate(validated.limit);

        let event_ids: Vec<String> = ranked
            .iter()
            .filter_map(|candidate| match candidate {
                RankedCandidate::Event { candidate, .. } => Some(candidate.id.clone()),
                _ => None,
            })
            .collect();
        let events: HashMap<String, EpisodeEvent> = self
            .memory_db
            .get_episode_events_by_ids(&request.agent_id, &event_ids)?
            .into_iter()
            .map(|event| (event.id.clone(), event))
            .collect();

        let rollup_ids: Vec<String> = ranked
            .iter()
            .filter_map(|candidate| match candidate {
                RankedCandidate::Rollup { candidate, .. } => Some(candidate.id.clone()),
                _ => None,
            })
            .collect();
        let rollups: HashMap<String, EpisodeRollup> = self
            .memory_db
            .get_episode_rollups_by_ids(&request.agent_id, &rollup_ids)?
            .into_iter()
            .map(|rollup| (rollup.id.clone(), rollup))
            .collect();

        let message_keys: Vec<(i64, &str)> = ranked
            .iter()
            .filter_map(|candidate| match candidate {
                RankedCandidate::Message { candidate, .. } => {
                    Some((candidate.chat_id, candidate.id.as_str()))
                }
                _ => None,
            })
            .collect();
        let messages: HashMap<(i64, String), RecalledMessage> = if message_keys.is_empty() {
            HashMap::new()
        } else {
            let conversation_db = self
                .conversation_db
                .as_ref()
                .ok_or(RecallError::MessagesDatabaseUnavailable)?;
            conversation_db
                .get_recalled_messages(&request.agent_id, &message_keys)?
                .into_iter()
                .map(|record| ((record.message.chat_id, record.message.id.clone()), record))
                .collect()
        };

        let mut hits = Vec::with_capacity(ranked.len());
        for candidate in ranked {
            match candidate {
                RankedCandidate::Event {
                    candidate,
                    time: _,
                    score: _,
                } => {
                    let Some(event) = events.get(&candidate.id) else {
                        continue;
                    };
                    let snippet = ranking::extract_snippet(&event.body_md, &validated.tokens);
                    hits.push(RecallHit::Event(RecallEventHit {
                        id: event.id.clone(),
                        experienced_at: event.experienced_at.clone(),
                        kind: event.kind,
                        ripple_strength: event.ripple_strength,
                        certainty: event.certainty,
                        title: event.title.clone(),
                        snippet,
                    }));
                }
                RankedCandidate::Rollup {
                    candidate,
                    time: _,
                    score: _,
                } => {
                    let Some(rollup) = rollups.get(&candidate.id) else {
                        continue;
                    };
                    let snippet = ranking::extract_snippet(&rollup.summary_md, &validated.tokens);
                    hits.push(RecallHit::Rollup(RecallRollupHit {
                        id: rollup.id.clone(),
                        granularity: rollup.granularity,
                        period_key: rollup.period_key.clone(),
                        max_ripple: rollup.max_ripple,
                        event_count: rollup.event_count,
                        snippet,
                    }));
                }
                RankedCandidate::Message {
                    candidate,
                    time: _,
                    score: _,
                } => {
                    let Some(record) = messages.get(&(candidate.chat_id, candidate.id.clone()))
                    else {
                        continue;
                    };
                    let message = &record.message;
                    let snippet = ranking::extract_snippet(&message.content, &validated.tokens);
                    hits.push(RecallHit::Message(RecallMessageHit {
                        id: message.id.clone(),
                        chat_id: message.chat_id,
                        seq: message.seq.unwrap_or(candidate.seq),
                        timestamp: message.timestamp.clone(),
                        channel: record.channel.clone(),
                        sender_kind: message.sender_kind,
                        snippet,
                    }));
                }
            }
        }

        Ok(RecallSearchResponse {
            total_matched,
            hits,
        })
    }

    pub(crate) fn get_event(
        &self,
        agent_id: &str,
        event_id: &str,
    ) -> Result<EpisodeEvent, RecallError> {
        self.memory_db
            .get_episode_event(agent_id, event_id)?
            .ok_or_else(|| RecallError::NotFound(format!("event '{event_id}'")))
    }

    pub(crate) fn get_rollup(
        &self,
        agent_id: &str,
        period_key: &str,
    ) -> Result<RollupDetail, RecallError> {
        let rollup = self
            .memory_db
            .get_episode_rollup_by_period_key(agent_id, period_key)?
            .ok_or_else(|| RecallError::NotFound(format!("rollup '{period_key}'")))?;
        let events = self.memory_db.list_episode_events_in_range(
            agent_id,
            &rollup.period_start,
            &rollup.period_end_exclusive,
        )?;
        Ok(RollupDetail { rollup, events })
    }

    pub(crate) fn chat_context(
        &self,
        agent_id: &str,
        chat_id: i64,
        seq: i64,
        before: usize,
        after: usize,
    ) -> Result<Vec<StoredMessage>, RecallError> {
        let conversation_db = self
            .conversation_db
            .as_ref()
            .ok_or(RecallError::MessagesDatabaseUnavailable)?;
        conversation_db
            .get_message_context_window(agent_id, chat_id, seq, before, after)?
            .ok_or_else(|| RecallError::NotFound(format!("chat {chat_id} seq {seq}")))
    }

    /// Episode events are always encoded from normal conversations, so their
    /// source messages are read from the memory database in every scope.
    pub(crate) fn event_context(
        &self,
        agent_id: &str,
        event_id: &str,
        before: usize,
        after: usize,
    ) -> Result<EventContext, RecallError> {
        let event = self.get_event(agent_id, event_id)?;

        if let Some(references) = parse_source_refs(&event) {
            let mut found_reference = false;
            let mut windows = Vec::new();
            for reference in references.iter().take(MAX_SOURCE_REFS) {
                let Some(seq) = self.memory_db.find_message_seq_in_chat(
                    agent_id,
                    reference.chat_id,
                    &reference.message_id,
                )?
                else {
                    continue;
                };
                let Some(window) = self.memory_db.get_message_context_window(
                    agent_id,
                    reference.chat_id,
                    seq,
                    before,
                    after,
                )?
                else {
                    continue;
                };
                found_reference = true;
                windows.push(window);
            }
            if found_reference {
                return Ok(EventContext {
                    event,
                    messages: merge_windows(windows),
                    mode: EventContextMode::SourceRefs,
                });
            }
        }

        let anchor = parse_instant(&event.experienced_at).ok_or_else(|| {
            RecallError::Storage(StorageError::Conflict(format!(
                "event '{}' has invalid experienced_at",
                event.id
            )))
        })?;
        let limit = before.saturating_add(after).saturating_add(1);
        let mut messages = self.memory_db.find_nearest_messages_by_time(
            agent_id,
            anchor,
            chrono::Duration::minutes(APPROXIMATE_CONTEXT_MINUTES),
            limit,
        )?;
        if messages.is_empty() {
            messages = self.memory_db.find_nearest_messages_by_time(
                agent_id,
                anchor,
                chrono::Duration::minutes(APPROXIMATE_CONTEXT_EXTENDED_MINUTES),
                limit,
            )?;
        }
        Ok(EventContext {
            event,
            messages,
            mode: EventContextMode::Approximate,
        })
    }

    pub(crate) fn record_event_recalls(
        &self,
        agent_id: &str,
        event_ids: &[String],
        recalled_at: &str,
    ) -> Result<(), RecallError> {
        self.memory_db
            .record_episode_event_recalls(agent_id, event_ids, recalled_at)?;
        Ok(())
    }
}

fn compare_ripple(a: &RankedCandidate, b: &RankedCandidate) -> Ordering {
    let ripple_order = match (a.ripple(), b.ripple()) {
        (Some(a), Some(b)) => b.cmp(&a),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    };
    ripple_order
        .then_with(|| b.time().cmp(&a.time()))
        .then_with(|| a.id().cmp(b.id()))
        .then_with(|| a.source().order().cmp(&b.source().order()))
}

fn parse_source_refs(event: &EpisodeEvent) -> Option<Vec<EpisodeSourceRef>> {
    let raw = event.source_refs_json.as_deref()?;
    if raw.trim().is_empty() {
        return None;
    }
    match serde_json::from_str::<Vec<EpisodeSourceRef>>(raw) {
        Ok(references) if references.is_empty() => None,
        Ok(references) => Some(references),
        Err(error) => {
            tracing::warn!(
                event_id = %event.id,
                error = %error,
                "ignoring malformed episode source_refs_json"
            );
            None
        }
    }
}

fn merge_windows(windows: Vec<Vec<StoredMessage>>) -> Vec<StoredMessage> {
    let mut seen = HashSet::new();
    let mut merged = Vec::new();
    for message in windows.into_iter().flatten() {
        if seen.insert((message.chat_id, message.id.clone())) {
            merged.push(message);
        }
    }
    merged.sort_by(|a, b| {
        parse_instant(&a.timestamp)
            .cmp(&parse_instant(&b.timestamp))
            .then_with(|| a.chat_id.cmp(&b.chat_id))
            .then_with(|| a.seq.cmp(&b.seq))
            .then_with(|| a.id.cmp(&b.id))
    });
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{EpisodeEventKind, EpisodeSourceRef, RollupGranularity};
    use rusqlite::params;

    fn test_db() -> (Arc<Database>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = Arc::new(Database::new(&db_path).expect("db"));
        (db, dir)
    }

    fn engine_for(db: &Arc<Database>) -> RecallEngine {
        RecallEngine::new(Arc::clone(db), Some(Arc::clone(db)))
    }

    fn request(agent_id: &str, query: Option<&str>) -> RecallSearchRequest {
        RecallSearchRequest {
            agent_id: agent_id.to_string(),
            timezone: "UTC".to_string(),
            query: query.map(str::to_string),
            sources: vec![RecallSource::Events, RecallSource::Rollups],
            from: None,
            to: None,
            kinds: Vec::new(),
            min_ripple: None,
            certainties: Vec::new(),
            sort: None,
            limit: None,
        }
    }

    fn fixed_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-02-01T00:00:00Z")
            .expect("now")
            .with_timezone(&Utc)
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

    fn insert_message(
        db: &Database,
        id: &str,
        chat_id: i64,
        seq: i64,
        sender_kind: &str,
        timestamp: &str,
        content: &str,
    ) {
        let conn = db.get_conn().expect("conn");
        conn.execute(
            "INSERT INTO messages
                 (id, chat_id, sender_id, content, sender_kind, timestamp, message_kind, seq)
             VALUES (?1, ?2, 'sender', ?3, ?4, ?5, 'message', ?6)",
            params![id, chat_id, content, sender_kind, timestamp, seq],
        )
        .expect("insert message");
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
                event_count: 1,
                source_fingerprint: None,
                generated_run_id: "run-test".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
            };
            $db.upsert_episode_rollup(&rollup).expect("insert rollup");
        }};
    }

    fn hit_id(hit: &RecallHit) -> &str {
        match hit {
            RecallHit::Event(hit) => &hit.id,
            RecallHit::Rollup(hit) => &hit.id,
            RecallHit::Message(hit) => &hit.id,
        }
    }

    #[test]
    fn search_returns_global_recent_top_and_total_matched_across_sources() {
        // Arrange
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_chat(&db, 1, "agent-a", "private");
        insert_event!(
            &db,
            "evt-old",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "insight",
            "共有キーワード 古い",
            "body",
            3,
            "stated",
            None,
        );
        insert_event!(
            &db,
            "evt-new",
            "agent-a",
            "2026-01-05T00:00:00Z",
            "insight",
            "共有キーワード 新しい",
            "body",
            3,
            "stated",
            None,
        );
        insert_rollup!(
            &db,
            "rollup-old",
            "agent-a",
            RollupGranularity::Week,
            "2026-W01",
            "2025-12-29T00:00:00Z",
            "2026-01-05T00:00:00Z",
            "共有キーワード 古い週",
            3,
        );
        insert_rollup!(
            &db,
            "rollup-mid",
            "agent-a",
            RollupGranularity::Week,
            "2026-W02",
            "2026-01-04T00:00:00Z",
            "2026-01-11T00:00:00Z",
            "共有キーワード 中間週",
            3,
        );
        insert_message(
            &db,
            "msg-old",
            1,
            1,
            "user",
            "2026-01-02T00:00:00Z",
            "共有キーワード 古い会話",
        );
        insert_message(
            &db,
            "msg-new",
            1,
            2,
            "assistant",
            "2026-01-06T00:00:00Z",
            "共有キーワード 新しい会話",
        );
        let mut req = request("agent-a", Some("共有キーワード"));
        req.sources = vec![
            RecallSource::Events,
            RecallSource::Rollups,
            RecallSource::Messages,
        ];
        req.sort = Some(RecallSort::Recent);
        req.limit = Some(3);

        // Act
        let response = engine.search(req, fixed_now()).expect("search");

        // Assert
        assert_eq!(response.total_matched, 6);
        let ids: Vec<&str> = response.hits.iter().map(hit_id).collect();
        assert_eq!(ids, vec!["msg-new", "evt-new", "rollup-mid"]);
    }

    #[test]
    fn search_defaults_to_relevance_with_query_and_recent_without() {
        // Arrange: with a short LIKE query both events share lexical score, so
        // relevance favors the high-ripple event while recent favors the newer.
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_event!(
            &db,
            "evt-ripple",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "insight",
            "候補 high",
            "body",
            5,
            "stated",
            None,
        );
        insert_event!(
            &db,
            "evt-recent",
            "agent-a",
            "2026-01-20T00:00:00Z",
            "insight",
            "候補 low",
            "body",
            1,
            "stated",
            None,
        );

        // Act
        let relevance = engine
            .search(request("agent-a", Some("候補")), fixed_now())
            .expect("relevance");
        let recent = engine
            .search(request("agent-a", None), fixed_now())
            .expect("recent");
        let mut no_query_relevance = request("agent-a", None);
        no_query_relevance.sort = Some(RecallSort::Relevance);
        let explicit = engine
            .search(no_query_relevance, fixed_now())
            .expect("explicit relevance");

        // Assert
        let relevance_ids: Vec<&str> = relevance.hits.iter().map(hit_id).collect();
        assert_eq!(relevance_ids, vec!["evt-ripple", "evt-recent"]);
        let recent_ids: Vec<&str> = recent.hits.iter().map(hit_id).collect();
        assert_eq!(recent_ids, vec!["evt-recent", "evt-ripple"]);
        assert_eq!(explicit.hits.len(), 2);
        assert_eq!(explicit.total_matched, 2);
    }

    #[test]
    fn search_sorts_by_ripple_and_places_messages_last() {
        // Arrange
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_chat(&db, 1, "agent-a", "private");
        insert_event!(
            &db,
            "evt-high",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "insight",
            "候補 high",
            "body",
            5,
            "stated",
            None,
        );
        insert_event!(
            &db,
            "evt-low",
            "agent-a",
            "2026-01-20T00:00:00Z",
            "insight",
            "候補 low",
            "body",
            2,
            "stated",
            None,
        );
        insert_rollup!(
            &db,
            "rollup-mid",
            "agent-a",
            RollupGranularity::Week,
            "2026-W02",
            "2026-01-10T00:00:00Z",
            "2026-01-17T00:00:00Z",
            "候補 rollup",
            4,
        );
        insert_message(
            &db,
            "msg-newest",
            1,
            1,
            "user",
            "2026-01-25T00:00:00Z",
            "候補 message",
        );
        let mut req = request("agent-a", Some("候補"));
        req.sources = vec![
            RecallSource::Events,
            RecallSource::Rollups,
            RecallSource::Messages,
        ];
        req.sort = Some(RecallSort::Ripple);

        // Act
        let response = engine.search(req, fixed_now()).expect("ripple sort");

        // Assert
        let ids: Vec<&str> = response.hits.iter().map(hit_id).collect();
        assert_eq!(ids, vec!["evt-high", "rollup-mid", "evt-low", "msg-newest"]);
    }

    #[test]
    fn search_applies_dst_timezone_dates_to_events_and_messages() {
        // Arrange: 2026-03-08 in America/Los_Angeles is
        // [2026-03-08T08:00:00Z, 2026-03-09T07:00:00Z).
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_chat(&db, 1, "agent-a", "private");
        insert_event!(
            &db,
            "evt-before",
            "agent-a",
            "2026-03-08T07:59:59Z",
            "insight",
            "境界前",
            "body",
            3,
            "stated",
            None,
        );
        insert_event!(
            &db,
            "evt-start",
            "agent-a",
            "2026-03-08T08:00:00Z",
            "insight",
            "境界開始",
            "body",
            3,
            "stated",
            None,
        );
        insert_event!(
            &db,
            "evt-jst",
            "agent-a",
            "2026-03-08T18:00:00+09:00",
            "insight",
            "境界JST",
            "body",
            3,
            "stated",
            None,
        );
        insert_event!(
            &db,
            "evt-end",
            "agent-a",
            "2026-03-09T07:00:00Z",
            "insight",
            "境界終了",
            "body",
            3,
            "stated",
            None,
        );
        insert_event!(
            &db,
            "evt-other",
            "agent-b",
            "2026-03-08T09:00:00Z",
            "insight",
            "境界他",
            "body",
            3,
            "stated",
            None,
        );
        insert_message(
            &db,
            "msg-before",
            1,
            1,
            "user",
            "2026-03-08T16:30:00+09:00",
            "境界メッセージ",
        );
        insert_message(
            &db,
            "msg-in",
            1,
            2,
            "assistant",
            "2026-03-08T17:30:00+09:00",
            "境界メッセージ",
        );
        insert_message(
            &db,
            "msg-end",
            1,
            3,
            "user",
            "2026-03-09T07:00:00Z",
            "境界メッセージ",
        );
        let mut req = request("agent-a", Some("境界"));
        req.sources = vec![RecallSource::Events, RecallSource::Messages];
        req.timezone = "America/Los_Angeles".to_string();
        req.from = Some("2026-03-08".to_string());
        req.to = Some("2026-03-08".to_string());
        req.limit = Some(30);

        // Act
        let response = engine.search(req, fixed_now()).expect("search");

        // Assert
        let mut ids: Vec<&str> = response.hits.iter().map(hit_id).collect();
        ids.sort();
        assert_eq!(ids, vec!["evt-jst", "evt-start", "msg-in"]);
        assert_eq!(response.total_matched, 3);
    }

    #[test]
    fn search_excludes_rollups_when_kind_or_certainty_filter_is_set() {
        // Arrange
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_event!(
            &db,
            "evt-decision",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "decision",
            "対象の決断",
            "body",
            3,
            "stated",
            None,
        );
        insert_rollup!(
            &db,
            "rollup-week",
            "agent-a",
            RollupGranularity::Week,
            "2026-W01",
            "2025-12-29T00:00:00Z",
            "2026-01-05T00:00:00Z",
            "対象の週次",
            3,
        );
        let mut by_kind = request("agent-a", Some("対象"));
        by_kind.sources = vec![RecallSource::Events, RecallSource::Rollups];
        by_kind.kinds = vec![EpisodeEventKind::Decision];
        let mut by_certainty = request("agent-a", Some("対象"));
        by_certainty.sources = vec![RecallSource::Events, RecallSource::Rollups];
        by_certainty.certainties = vec![EpisodeEventCertainty::Stated];

        // Act
        let kind_response = engine.search(by_kind, fixed_now()).expect("kind");
        let certainty_response = engine.search(by_certainty, fixed_now()).expect("certainty");

        // Assert
        let kind_ids: Vec<&str> = kind_response.hits.iter().map(hit_id).collect();
        assert_eq!(kind_ids, vec!["evt-decision"]);
        let certainty_ids: Vec<&str> = certainty_response.hits.iter().map(hit_id).collect();
        assert_eq!(certainty_ids, vec!["evt-decision"]);
    }

    #[test]
    fn search_reports_unavailable_messages_database_only_for_message_requests() {
        // Arrange
        let (db, _dir) = test_db();
        let engine = RecallEngine::new(Arc::clone(&db), None);
        insert_event!(
            &db,
            "evt-only",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "insight",
            "確認事項",
            "body",
            3,
            "stated",
            None,
        );
        let mut events_request = request("agent-a", Some("確認"));
        events_request.sources = vec![RecallSource::Events];
        let mut messages_request = request("agent-a", Some("確認"));
        messages_request.sources = vec![RecallSource::Events, RecallSource::Messages];

        // Act
        let events_response = engine.search(events_request, fixed_now());
        let messages_response = engine.search(messages_request, fixed_now());

        // Assert
        assert_eq!(events_response.expect("events").total_matched, 1);
        assert!(matches!(
            messages_response,
            Err(RecallError::MessagesDatabaseUnavailable)
        ));
    }

    #[test]
    fn get_event_and_rollup_are_agent_scoped_and_expand_rollup_events() {
        // Arrange
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_event!(
            &db,
            "evt-in-range",
            "agent-a",
            "2026-01-02T00:00:00Z",
            "insight",
            "期間内",
            "body",
            3,
            "stated",
            None,
        );
        insert_event!(
            &db,
            "evt-outside",
            "agent-a",
            "2026-01-10T00:00:00Z",
            "insight",
            "期間外",
            "body",
            3,
            "stated",
            None,
        );
        insert_event!(
            &db,
            "evt-other-agent",
            "agent-b",
            "2026-01-03T00:00:00Z",
            "insight",
            "他エージェント",
            "body",
            3,
            "stated",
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
            "own summary",
            3,
        );
        insert_rollup!(
            &db,
            "rollup-other",
            "agent-b",
            RollupGranularity::Week,
            "2026-W01",
            "2025-12-29T00:00:00Z",
            "2026-01-05T00:00:00Z",
            "other summary",
            3,
        );

        // Act
        let event = engine.get_event("agent-a", "evt-in-range");
        let other_event = engine.get_event("agent-a", "evt-other-agent");
        let missing_event = engine.get_event("agent-a", "evt-missing");
        let rollup = engine.get_rollup("agent-a", "2026-W01");
        let other_rollup = engine.get_rollup("agent-c", "2026-W01");

        // Assert
        assert_eq!(event.expect("event").title, "期間内");
        assert!(matches!(other_event, Err(RecallError::NotFound(_))));
        assert!(matches!(missing_event, Err(RecallError::NotFound(_))));
        let rollup = rollup.expect("rollup");
        assert_eq!(rollup.rollup.id, "rollup-own");
        let event_ids: Vec<&str> = rollup.events.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(event_ids, vec!["evt-in-range"]);
        assert!(matches!(other_rollup, Err(RecallError::NotFound(_))));
    }

    #[test]
    fn chat_context_returns_messages_and_maps_missing_or_other_agent_to_not_found() {
        // Arrange
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_chat(&db, 1, "agent-a", "private");
        insert_chat(&db, 2, "agent-b", "private");
        insert_message(
            &db,
            "m-way-before",
            1,
            1,
            "user",
            "2026-01-01T00:00:00Z",
            "before",
        );
        insert_message(&db, "m1", 1, 2, "user", "2026-01-01T00:00:01Z", "one");
        insert_message(&db, "m2", 1, 3, "assistant", "2026-01-01T00:00:02Z", "two");
        insert_message(&db, "m3", 1, 4, "user", "2026-01-01T00:00:03Z", "three");
        insert_message(&db, "other", 2, 1, "user", "2026-01-01T00:00:01Z", "other");
        let no_messages_engine = RecallEngine::new(Arc::clone(&db), None);

        // Act
        let context = engine.chat_context("agent-a", 1, 3, 1, 1);
        let other_agent = engine.chat_context("agent-a", 2, 1, 1, 1);
        let missing_seq = engine.chat_context("agent-a", 1, 99, 1, 1);
        let no_db = no_messages_engine.chat_context("agent-a", 1, 3, 1, 1);

        // Assert
        let context = context.expect("context");
        let ids: Vec<&str> = context.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m1", "m2", "m3"]);
        assert!(matches!(other_agent, Err(RecallError::NotFound(_))));
        assert!(matches!(missing_seq, Err(RecallError::NotFound(_))));
        assert!(matches!(
            no_db,
            Err(RecallError::MessagesDatabaseUnavailable)
        ));
    }

    #[test]
    fn event_context_with_source_refs_merges_overlapping_windows_without_duplicates() {
        // Arrange
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_chat(&db, 1, "agent-a", "private");
        for index in 1..=6 {
            insert_message(
                &db,
                &format!("m{index}"),
                1,
                index,
                if index % 2 == 0 { "assistant" } else { "user" },
                &format!("2026-01-01T00:00:{index:02}Z"),
                &format!("message {index}"),
            );
        }
        let refs = serde_json::to_string(&vec![
            EpisodeSourceRef {
                chat_id: 1,
                message_id: "m2".to_string(),
            },
            EpisodeSourceRef {
                chat_id: 1,
                message_id: "m4".to_string(),
            },
        ])
        .expect("refs json");
        insert_event!(
            &db,
            "evt-refs",
            "agent-a",
            "2026-01-01T00:00:03Z",
            "insight",
            "参照あり",
            "body",
            3,
            "stated",
            Some(&refs),
        );

        // Act
        let context = engine
            .event_context("agent-a", "evt-refs", 1, 1)
            .expect("context");

        // Assert
        assert_eq!(context.mode, EventContextMode::SourceRefs);
        assert_eq!(context.event.id, "evt-refs");
        let ids: Vec<&str> = context.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m1", "m2", "m3", "m4", "m5"]);
    }

    #[test]
    fn event_context_skips_dead_and_other_agent_refs_and_falls_back_when_all_fail() {
        // Arrange
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_chat(&db, 1, "agent-a", "private");
        insert_chat(&db, 2, "agent-b", "private");
        insert_message(
            &db,
            "m-near",
            1,
            1,
            "user",
            "2026-01-01T12:10:00Z",
            "近くの会話",
        );
        insert_message(
            &db,
            "m-other",
            2,
            1,
            "user",
            "2026-01-01T12:11:00Z",
            "他者の会話",
        );
        let refs = serde_json::to_string(&vec![
            EpisodeSourceRef {
                chat_id: 1,
                message_id: "m-missing".to_string(),
            },
            EpisodeSourceRef {
                chat_id: 2,
                message_id: "m-other".to_string(),
            },
        ])
        .expect("refs json");
        insert_event!(
            &db,
            "evt-dead-refs",
            "agent-a",
            "2026-01-01T12:00:00Z",
            "insight",
            "参照全滅",
            "body",
            3,
            "stated",
            Some(&refs),
        );

        // Act
        let context = engine
            .event_context("agent-a", "evt-dead-refs", 1, 1)
            .expect("context");

        // Assert
        assert_eq!(context.mode, EventContextMode::Approximate);
        assert_eq!(context.event.experienced_at, "2026-01-01T12:00:00Z");
        let ids: Vec<&str> = context.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m-near"]);
    }

    #[test]
    fn event_context_uses_30_minutes_then_2_hours_when_refs_are_missing_or_empty() {
        // Arrange
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_chat(&db, 1, "agent-a", "private");
        insert_chat(&db, 2, "agent-a", "channel_log");
        insert_chat(&db, 3, "agent-a", "voice");
        insert_message(
            &db,
            "m-near-30",
            1,
            1,
            "user",
            "2026-01-01T12:20:00Z",
            "30分以内",
        );
        insert_message(
            &db,
            "m-90",
            1,
            2,
            "assistant",
            "2026-01-01T13:30:00Z",
            "2時間以内",
        );
        insert_message(
            &db,
            "m-channel-log",
            2,
            1,
            "user",
            "2026-01-01T12:05:00Z",
            "channel log",
        );
        insert_message(
            &db,
            "m-voice",
            3,
            1,
            "user",
            "2026-01-01T12:06:00Z",
            "voice",
        );
        insert_event!(
            &db,
            "evt-null-refs",
            "agent-a",
            "2026-01-01T12:00:00Z",
            "insight",
            "参照なし",
            "body",
            3,
            "stated",
            None,
        );
        insert_message(
            &db,
            "m-next-90",
            1,
            3,
            "user",
            "2026-01-02T13:30:00Z",
            "2時間フォールバック",
        );
        insert_event!(
            &db,
            "evt-empty-refs",
            "agent-a",
            "2026-01-02T12:00:00Z",
            "insight",
            "参照空",
            "body",
            3,
            "stated",
            Some("[]"),
        );

        // Act
        let null_context = engine
            .event_context("agent-a", "evt-null-refs", 1, 1)
            .expect("null refs");
        let empty_context = engine
            .event_context("agent-a", "evt-empty-refs", 0, 0)
            .expect("empty refs");

        // Assert: 30-minute window wins over the farther 90-minute message,
        // and excluded chats never appear.
        assert_eq!(null_context.mode, EventContextMode::Approximate);
        let ids: Vec<&str> = null_context
            .messages
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(ids, vec!["m-near-30"]);

        // Assert: empty refs fall back outside 30 minutes but inside 2 hours.
        assert_eq!(empty_context.mode, EventContextMode::Approximate);
        let ids: Vec<&str> = empty_context
            .messages
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(ids, vec!["m-next-90"]);
    }

    #[test]
    fn event_context_skips_dead_refs_but_keeps_valid_ones_and_limits_refs_to_three() {
        // Arrange
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_chat(&db, 1, "agent-a", "private");
        insert_chat(&db, 2, "agent-b", "private");
        insert_message(
            &db,
            "m-valid",
            1,
            1,
            "user",
            "2026-01-01T12:05:00Z",
            "valid",
        );
        insert_message(
            &db,
            "m-other",
            2,
            1,
            "user",
            "2026-01-01T12:06:00Z",
            "other",
        );
        let mixed_refs = serde_json::to_string(&vec![
            EpisodeSourceRef {
                chat_id: 1,
                message_id: "m-missing".to_string(),
            },
            EpisodeSourceRef {
                chat_id: 2,
                message_id: "m-other".to_string(),
            },
            EpisodeSourceRef {
                chat_id: 1,
                message_id: "m-valid".to_string(),
            },
        ])
        .expect("refs json");
        insert_event!(
            &db,
            "evt-mixed-refs",
            "agent-a",
            "2026-01-01T12:00:00Z",
            "insight",
            "混在参照",
            "body",
            3,
            "stated",
            Some(&mixed_refs),
        );
        let fourth_ref_only = serde_json::to_string(&vec![
            EpisodeSourceRef {
                chat_id: 1,
                message_id: "missing-1".to_string(),
            },
            EpisodeSourceRef {
                chat_id: 1,
                message_id: "missing-2".to_string(),
            },
            EpisodeSourceRef {
                chat_id: 1,
                message_id: "missing-3".to_string(),
            },
            EpisodeSourceRef {
                chat_id: 1,
                message_id: "m-valid".to_string(),
            },
        ])
        .expect("refs json");
        insert_event!(
            &db,
            "evt-fourth-ref",
            "agent-a",
            "2026-01-01T12:00:00Z",
            "insight",
            "4番目参照",
            "body",
            3,
            "stated",
            Some(&fourth_ref_only),
        );

        // Act
        let mixed = engine
            .event_context("agent-a", "evt-mixed-refs", 0, 0)
            .expect("mixed refs");
        let fourth = engine
            .event_context("agent-a", "evt-fourth-ref", 0, 0)
            .expect("fourth ref");

        // Assert
        assert_eq!(mixed.mode, EventContextMode::SourceRefs);
        let ids: Vec<&str> = mixed.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m-valid"]);
        assert_eq!(fourth.mode, EventContextMode::Approximate);
    }

    #[test]
    fn search_breaks_score_ties_by_time_desc_then_identifier() {
        // Arrange
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_event!(
            &db,
            "evt-b",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "insight",
            "同点",
            "body",
            3,
            "stated",
            None,
        );
        insert_event!(
            &db,
            "evt-a",
            "agent-a",
            "2026-01-01T00:00:00Z",
            "insight",
            "同点",
            "body",
            3,
            "stated",
            None,
        );

        // Act
        let response = engine
            .search(request("agent-a", Some("同点")), fixed_now())
            .expect("search");

        // Assert
        let ids: Vec<&str> = response.hits.iter().map(hit_id).collect();
        assert_eq!(ids, vec!["evt-a", "evt-b"]);
    }

    #[test]
    fn event_context_malformed_source_refs_falls_back_to_approximate() {
        // Arrange
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_chat(&db, 1, "agent-a", "private");
        insert_message(&db, "m-near", 1, 1, "user", "2026-01-01T12:05:00Z", "near");
        insert_event!(
            &db,
            "evt-bad-json",
            "agent-a",
            "2026-01-01T12:00:00Z",
            "insight",
            "壊れたJSON",
            "body",
            3,
            "stated",
            Some("{not valid json"),
        );

        // Act
        let context = engine
            .event_context("agent-a", "evt-bad-json", 1, 1)
            .expect("context");

        // Assert
        assert_eq!(context.mode, EventContextMode::Approximate);
        let ids: Vec<&str> = context.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m-near"]);
    }

    #[test]
    fn event_context_reads_the_memory_database_even_when_the_conversation_database_differs() {
        // Arrange: both databases hold the same chat and message identifiers.
        let (memory_db, _memory_dir) = test_db();
        let (conversation_db, _conversation_dir) = test_db();
        for (db, content) in [(&memory_db, "normal"), (&conversation_db, "secret")] {
            insert_chat(db, 1, "agent-a", "private");
            insert_message(db, "m1", 1, 1, "user", "2026-01-01T12:05:00Z", content);
        }
        for (id, source_refs) in [
            ("evt-refs", Some(r#"[{"chat_id":1,"message_id":"m1"}]"#)),
            ("evt-no-refs", None),
        ] {
            insert_event!(
                &memory_db,
                id,
                "agent-a",
                "2026-01-01T12:00:00Z",
                "insight",
                "title",
                "body",
                3,
                "stated",
                source_refs,
            );
        }
        let secret_engine = RecallEngine::new(Arc::clone(&memory_db), Some(conversation_db));
        let unconfigured_engine = RecallEngine::new(memory_db, None);

        for engine in [secret_engine, unconfigured_engine] {
            for (id, mode) in [
                ("evt-refs", EventContextMode::SourceRefs),
                ("evt-no-refs", EventContextMode::Approximate),
            ] {
                // Act
                let context = engine.event_context("agent-a", id, 1, 1).expect("context");

                // Assert
                assert_eq!(context.mode, mode);
                let contents: Vec<&str> = context
                    .messages
                    .iter()
                    .map(|m| m.content.as_str())
                    .collect();
                assert_eq!(contents, vec!["normal"]);
            }
        }
    }
}
