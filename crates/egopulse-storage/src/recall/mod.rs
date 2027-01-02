//! Memory recall search engine: request validation, date resolution, scoring,
//! and context reconstruction over the storage recall queries.

mod query;
mod ranking;

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use thiserror::Error;

use crate::storage::{
    Database, EpisodeEvent, EpisodeEventCertainty, EpisodeEventKind, EpisodeRollup,
    EpisodeSearchFilter, EpisodeSourceRef, MessageSearchFilter, RecalledMessage, RollupGranularity,
    RollupSearchFilter, SearchTokens, SenderKind, StoredMessage,
};
use egopulse_core::error::StorageError;

pub use crate::storage::{MAX_RIPPLE, MIN_RIPPLE};
use query::ValidatedSearch;
pub use query::{DEFAULT_LIMIT, MAX_LIMIT};

const MAX_SOURCE_REFS: usize = 3;
const APPROXIMATE_CONTEXT_MINUTES: i64 = 30;
const APPROXIMATE_CONTEXT_EXTENDED_MINUTES: i64 = 120;

/// Memory source selectable in [`RecallSearchRequest::sources`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RecallSource {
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

/// Ordering applied to recall hits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecallSort {
    /// Weighted lexical, ripple and recency score, highest first.
    Relevance,
    /// Occurrence time, newest first.
    Recent,
    /// Ripple strength, highest first, with messages after scored sources.
    Ripple,
}

/// Parameters for one recall search; unset sort/limit use engine defaults.
#[derive(Debug, Clone)]
pub struct RecallSearchRequest {
    pub agent_id: String,
    /// IANA timezone for date-only bounds; invalid names fall back to UTC.
    pub timezone: String,
    pub query: Option<String>,
    pub sources: Vec<RecallSource>,
    /// Inclusive lower bound: a date starts at local midnight.
    pub from: Option<String>,
    /// Exclusive upper bound: a date extends through the end of that local day.
    pub to: Option<String>,
    pub kinds: Vec<EpisodeEventKind>,
    pub min_ripple: Option<i64>,
    pub certainties: Vec<EpisodeEventCertainty>,
    /// Defaults to relevance when query tokens exist, recent otherwise.
    pub sort: Option<RecallSort>,
    /// Defaults to [`DEFAULT_LIMIT`]; values above [`MAX_LIMIT`] are rejected.
    pub limit: Option<usize>,
}

/// Errors returned while validating recall input or querying memory storage.
#[derive(Debug, Error)]
pub enum RecallError {
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("messages database unavailable")]
    MessagesDatabaseUnavailable,
    #[error("storage: {0}")]
    Storage(#[from] StorageError),
}
impl egopulse_core::error::ClassifiedError for RecallError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::InvalidInput(_) => "recall_invalid_input",
            Self::NotFound(_) => "recall_not_found",
            Self::MessagesDatabaseUnavailable => "recall_messages_database_unavailable",
            Self::Storage(_) => "recall_storage_failed",
        }
    }
}

/// Event match with a query-centered excerpt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecallEventHit {
    pub id: String,
    pub experienced_at: String,
    pub kind: EpisodeEventKind,
    pub ripple_strength: i64,
    pub certainty: EpisodeEventCertainty,
    pub title: String,
    pub snippet: String,
}

/// Rollup match identified by `period_key`, with a query-centered excerpt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecallRollupHit {
    pub granularity: RollupGranularity,
    pub period_key: String,
    pub max_ripple: i64,
    pub event_count: i64,
    pub snippet: String,
}

/// Message match identified by `(chat_id, seq)`, with its channel and excerpt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecallMessageHit {
    pub chat_id: i64,
    pub seq: i64,
    pub timestamp: String,
    pub channel: String,
    pub sender_kind: SenderKind,
    pub snippet: String,
}

/// One ranked recall result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecallHit {
    Event(RecallEventHit),
    Rollup(RecallRollupHit),
    Message(RecallMessageHit),
}

/// Ranked recall results plus the match count before the requested limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecallSearchResponse {
    /// Number of candidates matching the request before `limit` truncation.
    pub total_matched: usize,
    /// Hits surviving sorting and the requested limit, best first.
    pub hits: Vec<RecallHit>,
}

/// Rollup row with the events experienced during its period.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollupDetail {
    pub rollup: EpisodeRollup,
    pub events: Vec<EpisodeEvent>,
}

/// How [`EventContext::messages`] were selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventContextMode {
    /// Messages were resolved from the event's recorded source references.
    SourceRefs,
    /// Messages were approximated around the event timestamp.
    Approximate,
}

/// Event paired with its context messages and how they were selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventContext {
    pub event: EpisodeEvent,
    pub messages: Vec<StoredMessage>,
    /// Positions in `messages` that the context is centered on.
    pub focus: Vec<usize>,
    pub mode: EventContextMode,
    /// Recorded source references left out because of the per-event cap.
    pub omitted_source_refs: usize,
}

/// Searches episodic memory and conversation history for a single agent.
pub struct RecallEngine {
    /// Normal database holding episode events, rollups and their source messages.
    memory_db: Arc<Database>,
    /// Database of the current conversation scope; `None` when it is not configured.
    conversation_db: Option<Arc<Database>>,
}

enum CandidateKey {
    Event(String),
    Rollup(String),
    Message { chat_id: i64, id: String },
}

impl CandidateKey {
    fn id(&self) -> &str {
        match self {
            Self::Event(id) | Self::Rollup(id) => id,
            Self::Message { id, .. } => id,
        }
    }

    fn source(&self) -> RecallSource {
        match self {
            Self::Event(_) => RecallSource::Events,
            Self::Rollup(_) => RecallSource::Rollups,
            Self::Message { .. } => RecallSource::Messages,
        }
    }
}

struct RankedCandidate {
    key: CandidateKey,
    time: DateTime<Utc>,
    ripple: Option<i64>,
    score: f64,
}

fn parse_instant(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|instant| instant.with_timezone(&Utc))
}

impl RecallEngine {
    /// Creates an engine over the normal memory database and the current
    /// conversation database, which is `None` when not configured for the scope.
    pub fn new(memory_db: Arc<Database>, conversation_db: Option<Arc<Database>>) -> Self {
        Self {
            memory_db,
            conversation_db,
        }
    }

    /// Searches the requested sources and returns the best `limit` hits.
    /// `total_matched` reports all matches before truncation.
    pub fn search(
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

        let mut ranked = Vec::new();
        if wants_events {
            ranked.extend(self.collect_event_candidates(&request, &validated, now)?);
        }
        if wants_rollups {
            ranked.extend(self.collect_rollup_candidates(&request, &validated, now)?);
        }
        if wants_messages {
            ranked.extend(self.collect_message_candidates(&request, &validated, now)?);
        }

        let total_matched = ranked.len();
        ranked.sort_by(|a, b| compare_candidates(validated.sort, a, b));
        ranked.truncate(validated.limit);

        let hits = self.build_hits(&request.agent_id, &ranked, &validated.tokens)?;
        Ok(RecallSearchResponse {
            total_matched,
            hits,
        })
    }

    /// Returns an event owned by `agent_id`; absent or foreign events are `NotFound`.
    pub fn get_event(&self, agent_id: &str, event_id: &str) -> Result<EpisodeEvent, RecallError> {
        self.memory_db
            .get_episode_event(agent_id, event_id)?
            .ok_or_else(|| RecallError::NotFound(format!("event '{event_id}'")))
    }

    /// Returns a rollup and its events for `agent_id`; a missing period is `NotFound`.
    pub fn get_rollup(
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

    /// Returns the target message and its conversational neighbors in ascending
    /// `seq` order. A chat belonging to another agent or a missing target `seq`
    /// produces `NotFound`.
    pub fn chat_context(
        &self,
        agent_id: &str,
        chat_id: i64,
        seq: i64,
        before: usize,
        after: usize,
    ) -> Result<Vec<StoredMessage>, RecallError> {
        self.conversation_db()?
            .get_message_context_window(agent_id, chat_id, seq, before, after)?
            .ok_or_else(|| RecallError::NotFound(format!("chat {chat_id} seq {seq}")))
    }

    /// Returns source messages for an event, or messages near its timestamp when
    /// recorded references are absent or unusable.
    ///
    /// Episode events are always encoded from normal conversations, so their
    /// source messages are read from the memory database in every scope.
    pub fn event_context(
        &self,
        agent_id: &str,
        event_id: &str,
        before: usize,
        after: usize,
    ) -> Result<EventContext, RecallError> {
        let event = self.get_event(agent_id, event_id)?;

        let mut source_refs = parse_source_refs(&event);
        let omitted_source_refs = source_refs.len().saturating_sub(MAX_SOURCE_REFS);
        source_refs.truncate(MAX_SOURCE_REFS);
        let windows = self.source_ref_windows(agent_id, &source_refs, before, after)?;
        if !windows.is_empty() {
            let messages = merge_windows(windows);
            let focus = messages
                .iter()
                .enumerate()
                .filter(|(_, message)| {
                    source_refs.iter().any(|reference| {
                        reference.chat_id == message.chat_id && reference.message_id == message.id
                    })
                })
                .map(|(index, _)| index)
                .collect();
            return Ok(EventContext {
                event,
                messages,
                focus,
                mode: EventContextMode::SourceRefs,
                omitted_source_refs,
            });
        }

        let anchor = parse_instant(&event.experienced_at).ok_or_else(|| {
            RecallError::Storage(StorageError::CorruptData(format!(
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
        let nearest = messages.partition_point(|message| {
            parse_instant(&message.timestamp).is_some_and(|time| time < anchor)
        });
        Ok(EventContext {
            event,
            messages,
            focus: vec![nearest],
            mode: EventContextMode::Approximate,
            omitted_source_refs,
        })
    }

    /// Increments recall counters for the listed events owned by `agent_id`.
    pub fn record_event_recalls(
        &self,
        agent_id: &str,
        event_ids: &[String],
        recalled_at: &str,
    ) -> Result<(), RecallError> {
        self.memory_db
            .record_episode_event_recalls(agent_id, event_ids, recalled_at)?;
        Ok(())
    }

    /// Resolves one window per recorded source reference, skipping references
    /// whose message no longer exists or belongs to another agent.
    fn source_ref_windows(
        &self,
        agent_id: &str,
        source_refs: &[EpisodeSourceRef],
        before: usize,
        after: usize,
    ) -> Result<Vec<Vec<StoredMessage>>, RecallError> {
        let mut windows = Vec::new();
        for reference in source_refs {
            let Some(seq) = self.memory_db.find_message_seq_in_chat(
                agent_id,
                reference.chat_id,
                &reference.message_id,
            )?
            else {
                continue;
            };
            windows.extend(self.memory_db.get_message_context_window(
                agent_id,
                reference.chat_id,
                seq,
                before,
                after,
            )?);
        }
        Ok(windows)
    }

    fn conversation_db(&self) -> Result<&Database, RecallError> {
        self.conversation_db
            .as_deref()
            .ok_or(RecallError::MessagesDatabaseUnavailable)
    }

    fn collect_event_candidates(
        &self,
        request: &RecallSearchRequest,
        validated: &ValidatedSearch,
        now: DateTime<Utc>,
    ) -> Result<Vec<RankedCandidate>, RecallError> {
        let candidates = self.memory_db.search_episode_events(&EpisodeSearchFilter {
            agent_id: &request.agent_id,
            tokens: &validated.tokens,
            kinds: &request.kinds,
            min_ripple: request.min_ripple,
            certainties: &request.certainties,
            from: validated.from,
            to: validated.to,
        })?;
        Ok(candidates
            .into_iter()
            .filter_map(|candidate| {
                let time = parse_instant(&candidate.experienced_at)?;
                let lexical = ranking::lexical_score(candidate.bm25, &validated.tokens);
                let score = ranking::event_score(lexical, candidate.ripple_strength, time, now);
                Some(RankedCandidate {
                    key: CandidateKey::Event(candidate.id),
                    time,
                    ripple: Some(candidate.ripple_strength),
                    score,
                })
            })
            .collect())
    }

    fn collect_rollup_candidates(
        &self,
        request: &RecallSearchRequest,
        validated: &ValidatedSearch,
        now: DateTime<Utc>,
    ) -> Result<Vec<RankedCandidate>, RecallError> {
        let candidates = self.memory_db.search_episode_rollups(&RollupSearchFilter {
            agent_id: &request.agent_id,
            tokens: &validated.tokens,
            min_ripple: request.min_ripple,
            from: validated.from,
            to: validated.to,
        })?;
        Ok(candidates
            .into_iter()
            .filter_map(|candidate| {
                let time = parse_instant(&candidate.period_start)?;
                let lexical = ranking::lexical_score(candidate.bm25, &validated.tokens);
                let score = ranking::rollup_score(lexical, candidate.max_ripple, time, now);
                Some(RankedCandidate {
                    key: CandidateKey::Rollup(candidate.id),
                    time,
                    ripple: Some(candidate.max_ripple),
                    score,
                })
            })
            .collect())
    }

    fn collect_message_candidates(
        &self,
        request: &RecallSearchRequest,
        validated: &ValidatedSearch,
        now: DateTime<Utc>,
    ) -> Result<Vec<RankedCandidate>, RecallError> {
        let candidates = self
            .conversation_db()?
            .search_agent_messages(&MessageSearchFilter {
                agent_id: &request.agent_id,
                tokens: &validated.tokens,
                from: validated.from,
                to: validated.to,
            })?;
        Ok(candidates
            .into_iter()
            .filter_map(|candidate| {
                let time = parse_instant(&candidate.timestamp)?;
                let lexical = ranking::lexical_score(candidate.bm25, &validated.tokens);
                let score = ranking::message_score(lexical, time, now);
                Some(RankedCandidate {
                    key: CandidateKey::Message {
                        chat_id: candidate.chat_id,
                        id: candidate.id,
                    },
                    time,
                    ripple: None,
                    score,
                })
            })
            .collect())
    }

    fn build_hits(
        &self,
        agent_id: &str,
        ranked: &[RankedCandidate],
        tokens: &SearchTokens,
    ) -> Result<Vec<RecallHit>, RecallError> {
        let events = self.load_event_bodies(agent_id, ranked)?;
        let rollups = self.load_rollup_bodies(agent_id, ranked)?;
        let messages = self.load_message_bodies(agent_id, ranked)?;

        let mut hits = Vec::with_capacity(ranked.len());
        for candidate in ranked {
            match &candidate.key {
                CandidateKey::Event(id) => {
                    let Some(event) = events.get(id) else {
                        continue;
                    };
                    let snippet = ranking::extract_snippet(&event.body_md, tokens);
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
                CandidateKey::Rollup(id) => {
                    let Some(rollup) = rollups.get(id) else {
                        continue;
                    };
                    let snippet = ranking::extract_snippet(&rollup.summary_md, tokens);
                    hits.push(RecallHit::Rollup(RecallRollupHit {
                        granularity: rollup.granularity,
                        period_key: rollup.period_key.clone(),
                        max_ripple: rollup.max_ripple,
                        event_count: rollup.event_count,
                        snippet,
                    }));
                }
                CandidateKey::Message { chat_id, id } => {
                    let Some(record) = messages.get(&(*chat_id, id.clone())) else {
                        continue;
                    };
                    let message = &record.message;
                    let Some(seq) = message.seq else {
                        continue;
                    };
                    let snippet = ranking::extract_snippet(&message.content, tokens);
                    hits.push(RecallHit::Message(RecallMessageHit {
                        chat_id: message.chat_id,
                        seq,
                        timestamp: message.timestamp.clone(),
                        channel: record.channel.clone(),
                        sender_kind: message.sender_kind,
                        snippet,
                    }));
                }
            }
        }
        Ok(hits)
    }

    fn load_event_bodies(
        &self,
        agent_id: &str,
        ranked: &[RankedCandidate],
    ) -> Result<HashMap<String, EpisodeEvent>, RecallError> {
        let ids: Vec<String> = ranked
            .iter()
            .filter_map(|candidate| match &candidate.key {
                CandidateKey::Event(id) => Some(id.clone()),
                _ => None,
            })
            .collect();
        Ok(self
            .memory_db
            .get_episode_events_by_ids(agent_id, &ids)?
            .into_iter()
            .map(|event| (event.id.clone(), event))
            .collect())
    }

    fn load_rollup_bodies(
        &self,
        agent_id: &str,
        ranked: &[RankedCandidate],
    ) -> Result<HashMap<String, EpisodeRollup>, RecallError> {
        let ids: Vec<String> = ranked
            .iter()
            .filter_map(|candidate| match &candidate.key {
                CandidateKey::Rollup(id) => Some(id.clone()),
                _ => None,
            })
            .collect();
        Ok(self
            .memory_db
            .get_episode_rollups_by_ids(agent_id, &ids)?
            .into_iter()
            .map(|rollup| (rollup.id.clone(), rollup))
            .collect())
    }

    fn load_message_bodies(
        &self,
        agent_id: &str,
        ranked: &[RankedCandidate],
    ) -> Result<HashMap<(i64, String), RecalledMessage>, RecallError> {
        let keys: Vec<(i64, &str)> = ranked
            .iter()
            .filter_map(|candidate| match &candidate.key {
                CandidateKey::Message { chat_id, id } => Some((*chat_id, id.as_str())),
                _ => None,
            })
            .collect();
        if keys.is_empty() {
            return Ok(HashMap::new());
        }
        let conversation_db = self.conversation_db()?;
        Ok(conversation_db
            .get_recalled_messages(agent_id, &keys)?
            .into_iter()
            .map(|record| ((record.message.chat_id, record.message.id.clone()), record))
            .collect())
    }
}

fn compare_candidates(sort: RecallSort, a: &RankedCandidate, b: &RankedCandidate) -> Ordering {
    let primary = match sort {
        RecallSort::Relevance => b.score.total_cmp(&a.score),
        RecallSort::Recent => Ordering::Equal,
        RecallSort::Ripple => match (a.ripple, b.ripple) {
            (Some(a), Some(b)) => b.cmp(&a),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        },
    };
    primary
        .then_with(|| b.time.cmp(&a.time))
        .then_with(|| a.key.id().cmp(b.key.id()))
        .then_with(|| a.key.source().order().cmp(&b.key.source().order()))
}

fn parse_source_refs(event: &EpisodeEvent) -> Vec<EpisodeSourceRef> {
    let Some(raw) = event.source_refs_json.as_deref() else {
        return Vec::new();
    };
    serde_json::from_str(raw).unwrap_or_else(|error| {
        tracing::warn!(
            event_id = %event.id,
            error = %error,
            "ignoring malformed episode source_refs_json"
        );
        Vec::new()
    })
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
    use crate::test_support::recall_fixture::{
        EventRow, MessageRow, RollupRow, insert_chat, insert_event, insert_message, insert_rollup,
        test_db,
    };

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

    fn hit_key(hit: &RecallHit) -> String {
        match hit {
            RecallHit::Event(hit) => hit.id.clone(),
            RecallHit::Rollup(hit) => hit.period_key.clone(),
            RecallHit::Message(hit) => format!("{}:{}", hit.chat_id, hit.seq),
        }
    }

    #[test]
    fn search_returns_global_recent_top_and_total_matched_across_sources() {
        // Arrange
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_chat(&db, 1, "agent-a", "private");
        insert_event(
            &db,
            EventRow {
                id: "evt-old".into(),
                experienced_at: "2026-01-01T00:00:00Z".into(),
                title: "共有キーワード 古い".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-new".into(),
                experienced_at: "2026-01-05T00:00:00Z".into(),
                title: "共有キーワード 新しい".into(),
                ..Default::default()
            },
        );
        insert_rollup(
            &db,
            RollupRow {
                id: "rollup-old".into(),
                period_key: "2026-W01".into(),
                period_start: "2025-12-29T00:00:00Z".into(),
                period_end_exclusive: "2026-01-05T00:00:00Z".into(),
                summary_md: "共有キーワード 古い週".into(),
                ..Default::default()
            },
        );
        insert_rollup(
            &db,
            RollupRow {
                id: "rollup-mid".into(),
                period_key: "2026-W02".into(),
                period_start: "2026-01-04T00:00:00Z".into(),
                period_end_exclusive: "2026-01-11T00:00:00Z".into(),
                summary_md: "共有キーワード 中間週".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "msg-old".into(),
                timestamp: "2026-01-02T00:00:00Z".into(),
                content: "共有キーワード 古い会話".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "msg-new".into(),
                seq: Some(2),
                sender_kind: SenderKind::Assistant,
                timestamp: "2026-01-06T00:00:00Z".into(),
                content: "共有キーワード 新しい会話".into(),
                ..Default::default()
            },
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
        let keys: Vec<String> = response.hits.iter().map(hit_key).collect();
        assert_eq!(keys, vec!["1:2", "evt-new", "2026-W02"]);
    }

    #[test]
    fn search_defaults_to_relevance_with_query_and_recent_without() {
        // Arrange: with a short LIKE query both events share lexical score, so
        // relevance favors the high-ripple event while recent favors the newer.
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_event(
            &db,
            EventRow {
                id: "evt-ripple".into(),
                title: "候補 high".into(),
                ripple_strength: 5,
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-recent".into(),
                experienced_at: "2026-01-20T00:00:00Z".into(),
                title: "候補 low".into(),
                ripple_strength: 1,
                ..Default::default()
            },
        );
        let mut no_query_relevance = request("agent-a", None);
        no_query_relevance.sort = Some(RecallSort::Relevance);

        // Act
        let relevance = engine
            .search(request("agent-a", Some("候補")), fixed_now())
            .expect("relevance");
        let recent = engine
            .search(request("agent-a", None), fixed_now())
            .expect("recent");
        let explicit = engine
            .search(no_query_relevance, fixed_now())
            .expect("explicit relevance");

        // Assert
        let relevance_keys: Vec<String> = relevance.hits.iter().map(hit_key).collect();
        assert_eq!(relevance_keys, vec!["evt-ripple", "evt-recent"]);
        let recent_keys: Vec<String> = recent.hits.iter().map(hit_key).collect();
        assert_eq!(recent_keys, vec!["evt-recent", "evt-ripple"]);
        assert_eq!(explicit.hits.len(), 2);
        assert_eq!(explicit.total_matched, 2);
    }

    #[test]
    fn search_sorts_by_ripple_and_places_messages_last() {
        // Arrange
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_chat(&db, 1, "agent-a", "private");
        insert_event(
            &db,
            EventRow {
                id: "evt-high".into(),
                title: "候補 high".into(),
                ripple_strength: 5,
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-low".into(),
                experienced_at: "2026-01-20T00:00:00Z".into(),
                title: "候補 low".into(),
                ripple_strength: 2,
                ..Default::default()
            },
        );
        insert_rollup(
            &db,
            RollupRow {
                id: "rollup-mid".into(),
                period_key: "2026-W02".into(),
                period_start: "2026-01-10T00:00:00Z".into(),
                period_end_exclusive: "2026-01-17T00:00:00Z".into(),
                summary_md: "候補 rollup".into(),
                max_ripple: 4,
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "msg-newest".into(),
                timestamp: "2026-01-25T00:00:00Z".into(),
                content: "候補 message".into(),
                ..Default::default()
            },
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
        let keys: Vec<String> = response.hits.iter().map(hit_key).collect();
        assert_eq!(keys, vec!["evt-high", "2026-W02", "evt-low", "1:1"]);
    }

    #[test]
    fn search_applies_dst_timezone_dates_to_events_and_messages() {
        // Arrange: 2026-03-08 in America/Los_Angeles is
        // [2026-03-08T08:00:00Z, 2026-03-09T07:00:00Z).
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_chat(&db, 1, "agent-a", "private");
        insert_event(
            &db,
            EventRow {
                id: "evt-before".into(),
                experienced_at: "2026-03-08T07:59:59Z".into(),
                title: "境界前".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-start".into(),
                experienced_at: "2026-03-08T08:00:00Z".into(),
                title: "境界開始".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-jst".into(),
                experienced_at: "2026-03-08T18:00:00+09:00".into(),
                title: "境界JST".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-end".into(),
                experienced_at: "2026-03-09T07:00:00Z".into(),
                title: "境界終了".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-other".into(),
                agent_id: "agent-b".into(),
                experienced_at: "2026-03-08T09:00:00Z".into(),
                title: "境界他".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "msg-before".into(),
                timestamp: "2026-03-08T16:30:00+09:00".into(),
                content: "境界メッセージ".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "msg-in".into(),
                seq: Some(2),
                sender_kind: SenderKind::Assistant,
                timestamp: "2026-03-08T17:30:00+09:00".into(),
                content: "境界メッセージ".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "msg-end".into(),
                seq: Some(3),
                timestamp: "2026-03-09T07:00:00Z".into(),
                content: "境界メッセージ".into(),
                ..Default::default()
            },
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
        let mut keys: Vec<String> = response.hits.iter().map(hit_key).collect();
        keys.sort();
        assert_eq!(keys, vec!["1:2", "evt-jst", "evt-start"]);
        assert_eq!(response.total_matched, 3);
    }

    #[test]
    fn search_excludes_rollups_when_kind_or_certainty_filter_is_set() {
        // Arrange
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_event(
            &db,
            EventRow {
                id: "evt-decision".into(),
                kind: EpisodeEventKind::Decision,
                title: "対象の決断".into(),
                ..Default::default()
            },
        );
        insert_rollup(
            &db,
            RollupRow {
                id: "rollup-week".into(),
                period_key: "2026-W01".into(),
                period_start: "2025-12-29T00:00:00Z".into(),
                period_end_exclusive: "2026-01-05T00:00:00Z".into(),
                summary_md: "対象の週次".into(),
                ..Default::default()
            },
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
        let kind_keys: Vec<String> = kind_response.hits.iter().map(hit_key).collect();
        assert_eq!(kind_keys, vec!["evt-decision"]);
        let certainty_keys: Vec<String> = certainty_response.hits.iter().map(hit_key).collect();
        assert_eq!(certainty_keys, vec!["evt-decision"]);
    }

    #[test]
    fn search_reports_unavailable_messages_database_only_for_message_requests() {
        // Arrange
        let (db, _dir) = test_db();
        let engine = RecallEngine::new(Arc::clone(&db), None);
        insert_event(
            &db,
            EventRow {
                id: "evt-only".into(),
                title: "確認事項".into(),
                ..Default::default()
            },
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
        insert_event(
            &db,
            EventRow {
                id: "evt-in-range".into(),
                experienced_at: "2026-01-02T00:00:00Z".into(),
                title: "期間内".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-outside".into(),
                experienced_at: "2026-01-10T00:00:00Z".into(),
                title: "期間外".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-other-agent".into(),
                agent_id: "agent-b".into(),
                experienced_at: "2026-01-03T00:00:00Z".into(),
                title: "他エージェント".into(),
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
                summary_md: "own summary".into(),
                ..Default::default()
            },
        );
        insert_rollup(
            &db,
            RollupRow {
                id: "rollup-other".into(),
                agent_id: "agent-b".into(),
                period_key: "2026-W01".into(),
                period_start: "2025-12-29T00:00:00Z".into(),
                period_end_exclusive: "2026-01-05T00:00:00Z".into(),
                summary_md: "other summary".into(),
                ..Default::default()
            },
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
            MessageRow {
                id: "m-way-before".into(),
                timestamp: "2026-01-01T00:00:00Z".into(),
                content: "before".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m1".into(),
                seq: Some(2),
                timestamp: "2026-01-01T00:00:01Z".into(),
                content: "one".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m2".into(),
                seq: Some(3),
                sender_kind: SenderKind::Assistant,
                timestamp: "2026-01-01T00:00:02Z".into(),
                content: "two".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m3".into(),
                seq: Some(4),
                timestamp: "2026-01-01T00:00:03Z".into(),
                content: "three".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "other".into(),
                chat_id: 2,
                timestamp: "2026-01-01T00:00:01Z".into(),
                content: "other".into(),
                ..Default::default()
            },
        );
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
                MessageRow {
                    id: format!("m{index}"),
                    seq: Some(index),
                    sender_kind: if index % 2 == 0 {
                        SenderKind::Assistant
                    } else {
                        SenderKind::User
                    },
                    timestamp: format!("2026-01-01T00:00:{index:02}Z"),
                    content: format!("message {index}"),
                    ..Default::default()
                },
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
        insert_event(
            &db,
            EventRow {
                id: "evt-refs".into(),
                experienced_at: "2026-01-01T00:00:03Z".into(),
                source_refs_json: Some(refs),
                ..Default::default()
            },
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
            MessageRow {
                id: "m-near".into(),
                timestamp: "2026-01-01T12:10:00Z".into(),
                content: "近くの会話".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m-other".into(),
                chat_id: 2,
                timestamp: "2026-01-01T12:11:00Z".into(),
                content: "他者の会話".into(),
                ..Default::default()
            },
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
        insert_event(
            &db,
            EventRow {
                id: "evt-dead-refs".into(),
                experienced_at: "2026-01-01T12:00:00Z".into(),
                source_refs_json: Some(refs),
                ..Default::default()
            },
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
            MessageRow {
                id: "m-near-30".into(),
                timestamp: "2026-01-01T12:20:00Z".into(),
                content: "30分以内".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m-90".into(),
                seq: Some(2),
                sender_kind: SenderKind::Assistant,
                timestamp: "2026-01-01T13:30:00Z".into(),
                content: "2時間以内".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m-channel-log".into(),
                chat_id: 2,
                timestamp: "2026-01-01T12:05:00Z".into(),
                content: "channel log".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m-voice".into(),
                chat_id: 3,
                timestamp: "2026-01-01T12:06:00Z".into(),
                content: "voice".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-null-refs".into(),
                experienced_at: "2026-01-01T12:00:00Z".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m-next-90".into(),
                seq: Some(3),
                timestamp: "2026-01-02T13:30:00Z".into(),
                content: "2時間フォールバック".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-empty-refs".into(),
                experienced_at: "2026-01-02T12:00:00Z".into(),
                source_refs_json: Some("[]".into()),
                ..Default::default()
            },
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
            MessageRow {
                id: "m-valid".into(),
                timestamp: "2026-01-01T12:05:00Z".into(),
                content: "valid".into(),
                ..Default::default()
            },
        );
        insert_message(
            &db,
            MessageRow {
                id: "m-other".into(),
                chat_id: 2,
                timestamp: "2026-01-01T12:06:00Z".into(),
                content: "other".into(),
                ..Default::default()
            },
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
        insert_event(
            &db,
            EventRow {
                id: "evt-mixed-refs".into(),
                experienced_at: "2026-01-01T12:00:00Z".into(),
                source_refs_json: Some(mixed_refs),
                ..Default::default()
            },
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
        insert_event(
            &db,
            EventRow {
                id: "evt-fourth-ref".into(),
                experienced_at: "2026-01-01T12:00:00Z".into(),
                source_refs_json: Some(fourth_ref_only),
                ..Default::default()
            },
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
        assert_eq!(mixed.omitted_source_refs, 0);
        assert_eq!(fourth.mode, EventContextMode::Approximate);
        assert_eq!(fourth.omitted_source_refs, 1);
    }

    #[test]
    fn search_breaks_score_ties_by_time_desc_then_identifier() {
        // Arrange
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_event(
            &db,
            EventRow {
                id: "evt-b".into(),
                title: "同点".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-a".into(),
                title: "同点".into(),
                ..Default::default()
            },
        );

        // Act
        let response = engine
            .search(request("agent-a", Some("同点")), fixed_now())
            .expect("search");

        // Assert
        let keys: Vec<String> = response.hits.iter().map(hit_key).collect();
        assert_eq!(keys, vec!["evt-a", "evt-b"]);
    }

    #[test]
    fn search_ranks_stronger_fts_match_higher_by_relevance() {
        // Arrange: both events share time, ripple and fields except that the
        // strong event repeats the queried trigrams.
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_event(
            &db,
            EventRow {
                id: "evt-a-weak".into(),
                title: "alpha beta".into(),
                body_md: "alpha beta".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-b-strong".into(),
                title: "alpha beta".into(),
                body_md: "alpha beta alpha beta alpha beta".into(),
                ..Default::default()
            },
        );

        // Act
        let response = engine
            .search(request("agent-a", Some("alpha beta")), fixed_now())
            .expect("search");

        // Assert
        let keys: Vec<String> = response.hits.iter().map(hit_key).collect();
        assert_eq!(keys, vec!["evt-b-strong", "evt-a-weak"]);
    }

    #[test]
    fn event_context_malformed_source_refs_falls_back_to_approximate() {
        // Arrange
        let (db, _dir) = test_db();
        let engine = engine_for(&db);
        insert_chat(&db, 1, "agent-a", "private");
        insert_message(
            &db,
            MessageRow {
                id: "m-near".into(),
                timestamp: "2026-01-01T12:05:00Z".into(),
                content: "near".into(),
                ..Default::default()
            },
        );
        insert_event(
            &db,
            EventRow {
                id: "evt-bad-json".into(),
                experienced_at: "2026-01-01T12:00:00Z".into(),
                source_refs_json: Some("{not valid json".into()),
                ..Default::default()
            },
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
            insert_message(
                db,
                MessageRow {
                    id: "m1".into(),
                    timestamp: "2026-01-01T12:05:00Z".into(),
                    content: content.into(),
                    ..Default::default()
                },
            );
        }
        for (id, source_refs) in [
            ("evt-refs", Some(r#"[{"chat_id":1,"message_id":"m1"}]"#)),
            ("evt-no-refs", None),
        ] {
            insert_event(
                &memory_db,
                EventRow {
                    id: id.into(),
                    experienced_at: "2026-01-01T12:00:00Z".into(),
                    source_refs_json: source_refs.map(str::to_string),
                    ..Default::default()
                },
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
