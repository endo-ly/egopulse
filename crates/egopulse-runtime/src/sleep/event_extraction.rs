//! Event extraction step — extracts episode events from session chunks.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;

use chrono::DateTime;

use tracing::warn;

use crate::agent_loop::message_format::strip_thinking;
use crate::agent_loop::tool_execution::TOOL_RESULT_PREVIEW_MAX_CHARS;
use crate::llm::LlmProvider;
use egopulse_core::messages::Message;
use egopulse_core::util::text::truncate_by_chars;
use egopulse_storage::storage::{
    EpisodeEvent, EpisodeEventCertainty, EpisodeEventKind, EpisodeSourceRef, MAX_RIPPLE,
    MIN_RIPPLE, MessageKind, SenderKind, StoredMessage,
};

use super::SleepBatchError;
use super::prompt::{escape_xml_attr, escape_xml_content, normalize_llm_response};

/// Guard message injected on retry when the event extraction response is not valid JSON.
const EVENTS_RETRY_GUARD: &str = "\
Your previous response was not valid JSON. \
You must respond with ONLY a JSON object containing exactly one key: \
\"events\" (an array of episode event objects). \
Do not include any other keys, markdown formatting, code blocks, or explanatory text. \
Output the raw JSON object and nothing else.";

const MESSAGE_CLOSE_TAG: &str = "</message>";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExtractedEvent {
    pub experienced_at: String,
    pub kind: EpisodeEventKind,
    pub title: String,
    pub body_md: String,
    pub ripple_strength: i64,
    pub certainty: EpisodeEventCertainty,
    pub source_message_ids: Vec<String>,
}

/// Extracted event whose message references were resolved within its own chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResolvedExtractedEvent {
    event: ExtractedEvent,
    source_refs: Vec<EpisodeSourceRef>,
}

#[derive(Debug, Clone)]
pub(crate) struct ExtractEventsOutput {
    pub events: Vec<ExtractedEvent>,
}

#[derive(Debug)]
pub(super) struct ExtractSession {
    pub channel: String,
    pub(super) external_chat_id: String,
    pub(super) messages: Vec<StoredMessage>,
}

#[derive(Debug)]
pub(super) struct ExtractChunk {
    text: String,
    /// message_id -> (chat_id, timestamp) for messages present in this chunk only.
    message_refs: HashMap<String, Vec<(i64, String)>>,
}

pub(crate) fn parse_extract_events_response(
    response: &str,
) -> Result<ExtractEventsOutput, SleepBatchError> {
    let normalized = normalize_llm_response(response);
    let value: serde_json::Value = serde_json::from_str(&normalized)
        .map_err(|e| SleepBatchError::ParseFailed(format!("invalid JSON: {e}")))?;

    let map = value.as_object().ok_or_else(|| {
        SleepBatchError::ParseFailed("response must be a JSON object".to_string())
    })?;

    let events_val = map
        .get("events")
        .ok_or_else(|| SleepBatchError::ParseFailed("missing required key: events".to_string()))?;

    let events_arr = events_val
        .as_array()
        .ok_or_else(|| SleepBatchError::ParseFailed("events must be an array".to_string()))?;

    let mut events = Vec::with_capacity(events_arr.len());
    for (i, ev) in events_arr.iter().enumerate() {
        let obj = ev.as_object().ok_or_else(|| {
            SleepBatchError::ParseFailed(format!("events[{i}] must be an object"))
        })?;

        let experienced_at = obj
            .get("experienced_at")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SleepBatchError::ParseFailed(format!(
                    "events[{i}]: missing or invalid experienced_at"
                ))
            })?
            .to_string();
        DateTime::parse_from_rfc3339(&experienced_at).map_err(|error| {
            SleepBatchError::ParseFailed(format!("events[{i}]: invalid experienced_at: {error}"))
        })?;

        let kind_str = obj.get("kind").and_then(|v| v.as_str()).ok_or_else(|| {
            SleepBatchError::ParseFailed(format!("events[{i}]: missing or invalid kind"))
        })?;
        let kind = EpisodeEventKind::from_str(kind_str).map_err(SleepBatchError::ParseFailed)?;

        let title = obj
            .get("title")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SleepBatchError::ParseFailed(format!("events[{i}]: missing or invalid title"))
            })?
            .to_string();

        let body_md = obj
            .get("body_md")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SleepBatchError::ParseFailed(format!("events[{i}]: missing or invalid body_md"))
            })?
            .to_string();

        let ripple_strength = obj
            .get("ripple_strength")
            .and_then(|v| v.as_i64())
            .unwrap_or(3);
        if !(MIN_RIPPLE..=MAX_RIPPLE).contains(&ripple_strength) {
            return Err(SleepBatchError::ParseFailed(format!(
                "events[{i}]: ripple_strength must be {MIN_RIPPLE}-{MAX_RIPPLE}, got {ripple_strength}"
            )));
        }

        let certainty_str = obj
            .get("certainty")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SleepBatchError::ParseFailed(format!("events[{i}]: missing or invalid certainty"))
            })?;
        let certainty =
            EpisodeEventCertainty::from_str(certainty_str).map_err(SleepBatchError::ParseFailed)?;

        let source_message_ids = match obj.get("source_message_ids") {
            None => Vec::new(),
            Some(value) => {
                let ids = value.as_array().ok_or_else(|| {
                    SleepBatchError::ParseFailed(format!(
                        "events[{i}]: source_message_ids must be an array"
                    ))
                })?;
                let mut parsed = Vec::with_capacity(ids.len());
                for (j, id) in ids.iter().enumerate() {
                    let id = id.as_str().ok_or_else(|| {
                        SleepBatchError::ParseFailed(format!(
                            "events[{i}]: source_message_ids[{j}] must be a string"
                        ))
                    })?;
                    parsed.push(id.to_string());
                }
                parsed
            }
        };

        events.push(ExtractedEvent {
            experienced_at,
            kind,
            title,
            body_md,
            ripple_strength,
            certainty,
            source_message_ids,
        });
    }

    Ok(ExtractEventsOutput { events })
}

pub(crate) fn build_extract_system_prompt(agent_id: &str, sessions_text: &str) -> String {
    let mut prompt = include_str!("prompts/extract_prompt.md").replace("{AGENT_NAME}", agent_id);

    if !sessions_text.is_empty() {
        prompt.push_str("\n\n## 入力データ\n\n<sessions>\n");
        prompt.push_str(sessions_text);
        prompt.push_str("\n</sessions>\n");
    }

    prompt
}

pub(crate) async fn send_extract_events_request(
    provider: &Arc<dyn LlmProvider>,
    agent_id: &str,
    system_prompt: &str,
    chunk_index: usize,
    total_chunks: usize,
) -> Result<(ExtractEventsOutput, i64, i64), SleepBatchError> {
    let user_message = Message::user(format!(
        "Extract episode events from chunk {chunk_index} of {total_chunks}."
    ));
    let response = super::llm_call::send(
        provider,
        agent_id,
        system_prompt,
        Arc::new(vec![user_message.clone()]),
        "event_extraction",
    )
    .await?;

    let (output, response) = match parse_extract_events_response(&response.content) {
        Ok(parsed) => (parsed, response),
        Err(first_error) => {
            warn!(
                agent_id = %agent_id,
                chunk_index,
                total_chunks,
                error = %first_error,
                "event extraction parse failed; retrying once with events guard"
            );
            let first_input = response.usage.as_ref().map_or(0, |u| u.input_tokens);
            let first_output = response.usage.as_ref().map_or(0, |u| u.output_tokens);

            let retry_messages = vec![
                user_message,
                Message::assistant(&response.content),
                Message::user(EVENTS_RETRY_GUARD),
            ];
            let retry_response = super::llm_call::send(
                provider,
                agent_id,
                system_prompt,
                Arc::new(retry_messages),
                "event_extraction",
            )
            .await?;

            let retry_input = retry_response.usage.as_ref().map_or(0, |u| u.input_tokens);
            let retry_output = retry_response.usage.as_ref().map_or(0, |u| u.output_tokens);
            let combined_input = first_input.saturating_add(retry_input);
            let combined_output = first_output.saturating_add(retry_output);

            match parse_extract_events_response(&retry_response.content) {
                Ok(parsed) => {
                    return Ok((parsed, combined_input, combined_output));
                }
                Err(retry_error) => {
                    warn!(
                        agent_id = %agent_id,
                        chunk_index,
                        total_chunks,
                        error = %retry_error,
                        "event extraction retry also failed"
                    );
                    return Err(retry_error);
                }
            }
        }
    };

    let input_tokens = response.usage.as_ref().map_or(0, |u| u.input_tokens);
    let output_tokens = response.usage.as_ref().map_or(0, |u| u.output_tokens);
    Ok((output, input_tokens, output_tokens))
}

pub(super) async fn run_extract_events_for_chunks(
    provider: &Arc<dyn LlmProvider>,
    agent_id: &str,
    session_chunks: Vec<ExtractChunk>,
    total_chunks: usize,
) -> Result<(Vec<ResolvedExtractedEvent>, i64, i64), SleepBatchError> {
    let mut all_events = Vec::new();
    let mut total_input = 0_i64;
    let mut total_output = 0_i64;

    for (index, chunk) in session_chunks.into_iter().enumerate() {
        let chunk_index = index + 1;
        let system_prompt = build_extract_system_prompt(agent_id, &chunk.text);
        match send_extract_events_request(
            provider,
            agent_id,
            &system_prompt,
            chunk_index,
            total_chunks,
        )
        .await
        {
            Ok((output, in_tok, out_tok)) => {
                total_input = total_input.saturating_add(in_tok);
                total_output = total_output.saturating_add(out_tok);
                for event in output.events {
                    let source_refs = resolve_source_refs(
                        &event,
                        &chunk.message_refs,
                        agent_id,
                        chunk_index,
                        total_chunks,
                    );
                    all_events.push(ResolvedExtractedEvent { event, source_refs });
                }
            }
            Err(e) => {
                warn!(
                    agent_id = %agent_id,
                    chunk_index,
                    total_chunks,
                    error = %e,
                    "event extraction failed for chunk"
                );
                return Err(e);
            }
        }
    }

    Ok((all_events, total_input, total_output))
}

fn message_role(msg: &StoredMessage) -> &'static str {
    if msg.message_kind == MessageKind::ToolResultPreview {
        return "tool";
    }
    match msg.sender_kind {
        SenderKind::User => "user",
        SenderKind::Assistant => "assistant",
        SenderKind::System => "system",
    }
}

fn sanitized_message_body(msg: &StoredMessage) -> String {
    let content = if msg.message_kind == MessageKind::ToolResultPreview {
        truncate_by_chars(&msg.content, TOOL_RESULT_PREVIEW_MAX_CHARS)
    } else {
        msg.content.clone()
    };
    strip_thinking(&content).replace('\n', "\\n")
}

fn message_open_tag(msg: &StoredMessage) -> String {
    format!(
        "<message id=\"{}\" ts=\"{}\" role=\"{}\">",
        escape_xml_attr(&msg.id),
        escape_xml_attr(&msg.timestamp),
        message_role(msg),
    )
}

fn messages_to_extract_lines(messages: &[StoredMessage]) -> Vec<String> {
    messages
        .iter()
        .map(|msg| {
            format!(
                "{}{}{}",
                message_open_tag(msg),
                escape_xml_content(&sanitized_message_body(msg)),
                MESSAGE_CLOSE_TAG
            )
        })
        .collect()
}

/// UTF-8 bytes `ch` occupies after XML content escaping.
fn escaped_content_width(ch: char) -> usize {
    match ch {
        '&' => 5,
        '<' | '>' => 4,
        _ => ch.len_utf8(),
    }
}

/// Escapes the longest prefix of `value` that fits in `max_bytes` together with
/// a trailing ellipsis, never cutting through a character or an escaped entity.
fn truncate_escaped_content(value: &str, max_bytes: usize) -> String {
    const ELLIPSIS: &str = "...";

    let budget = max_bytes.saturating_sub(ELLIPSIS.len());
    let mut used = 0usize;
    let prefix: String = value
        .chars()
        .take_while(|ch| {
            used += escaped_content_width(*ch);
            used <= budget
        })
        .collect();
    let mut escaped = escape_xml_content(&prefix);
    escaped.extend(ELLIPSIS.chars().take(max_bytes));
    escaped
}

fn truncate_message_line(
    msg: &StoredMessage,
    max_line_bytes: usize,
) -> Result<String, SleepBatchError> {
    let open = message_open_tag(msg);
    let overhead = open.len() + MESSAGE_CLOSE_TAG.len();
    if overhead > max_line_bytes {
        return Err(SleepBatchError::ChunkBudgetTooSmall {
            context: "message tags",
            budget: max_line_bytes,
        });
    }
    let body_budget = max_line_bytes - overhead;
    let mut line = open;
    line.push_str(&truncate_escaped_content(
        &sanitized_message_body(msg),
        body_budget,
    ));
    line.push_str(MESSAGE_CLOSE_TAG);
    Ok(line)
}

pub(super) fn build_extract_chunks(
    sessions: &[ExtractSession],
    max_bytes: usize,
) -> Result<Vec<ExtractChunk>, SleepBatchError> {
    let mut fragments = Vec::new();
    for session in sessions {
        if session.messages.is_empty() {
            continue;
        }
        fragments.extend(build_session_fragments(session, max_bytes)?);
    }
    Ok(pack_chunks(fragments, max_bytes))
}

struct SessionFragment {
    lines: Vec<String>,
    total_bytes: usize,
    message_refs: HashMap<String, Vec<(i64, String)>>,
}

impl SessionFragment {
    fn new(wrapper_bytes: usize) -> Self {
        Self {
            lines: Vec::new(),
            total_bytes: wrapper_bytes,
            message_refs: HashMap::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    fn can_append(&self, line_bytes: usize, max_bytes: usize) -> bool {
        let separator = usize::from(!self.lines.is_empty());
        self.total_bytes
            .saturating_add(separator)
            .saturating_add(line_bytes)
            <= max_bytes
    }

    fn push(&mut self, line: String, message: &StoredMessage) {
        let line_bytes = line.len();
        let separator = usize::from(!self.lines.is_empty());
        self.total_bytes += separator + line_bytes;
        self.lines.push(line);
        self.message_refs
            .entry(message.id.clone())
            .or_default()
            .push((message.chat_id, message.timestamp.clone()));
    }

    fn into_chunk(self, open: &str) -> ExtractChunk {
        let mut text = String::new();
        text.push_str(open);
        text.push('\n');
        text.push_str(&self.lines.join("\n"));
        text.push_str("\n</session>\n");
        ExtractChunk {
            text,
            message_refs: self.message_refs,
        }
    }
}

fn build_session_fragments(
    session: &ExtractSession,
    max_bytes: usize,
) -> Result<Vec<ExtractChunk>, SleepBatchError> {
    let open = format!(
        "<session channel=\"{}\" chat=\"{}\">",
        escape_xml_attr(&session.channel),
        escape_xml_attr(&session.external_chat_id),
    );
    let wrapper_bytes = open.len() + "</session>".len() + 3;
    if max_bytes <= wrapper_bytes {
        return Err(SleepBatchError::ChunkBudgetTooSmall {
            context: "session wrapper",
            budget: max_bytes,
        });
    }
    let max_line_bytes = max_bytes - wrapper_bytes;
    let lines = messages_to_extract_lines(&session.messages);
    let mut fragments = Vec::new();
    let mut current = SessionFragment::new(wrapper_bytes);

    for (message, full_line) in session.messages.iter().zip(lines) {
        let full_line_bytes = full_line.len();
        if current.can_append(full_line_bytes, max_bytes) {
            current.push(full_line, message);
            continue;
        }

        if !current.is_empty() {
            let finished = std::mem::replace(&mut current, SessionFragment::new(wrapper_bytes));
            fragments.push(finished.into_chunk(&open));
        }

        if current.can_append(full_line_bytes, max_bytes) {
            current.push(full_line, message);
        } else {
            let line = truncate_message_line(message, max_line_bytes)?;
            current.push(line, message);
        }
    }

    if !current.is_empty() {
        fragments.push(current.into_chunk(&open));
    }

    Ok(fragments)
}

fn pack_chunks(fragments: Vec<ExtractChunk>, max_bytes: usize) -> Vec<ExtractChunk> {
    let mut chunks: Vec<ExtractChunk> = Vec::new();
    for fragment in fragments {
        let fits = chunks
            .last()
            .is_some_and(|current| current.text.len() + fragment.text.len() <= max_bytes);
        if fits {
            let current = chunks.last_mut().expect("checked last chunk");
            current.text.push_str(&fragment.text);
            for (message_id, entries) in fragment.message_refs {
                current
                    .message_refs
                    .entry(message_id)
                    .or_default()
                    .extend(entries);
            }
        } else {
            chunks.push(fragment);
        }
    }
    chunks
}

fn resolve_source_refs(
    event: &ExtractedEvent,
    message_refs: &HashMap<String, Vec<(i64, String)>>,
    agent_id: &str,
    chunk_index: usize,
    total_chunks: usize,
) -> Vec<EpisodeSourceRef> {
    let event_time = DateTime::parse_from_rfc3339(&event.experienced_at).ok();
    let mut resolved = Vec::new();
    let mut seen = HashSet::new();
    let mut missing = 0usize;

    for message_id in &event.source_message_ids {
        let Some(candidates) = message_refs.get(message_id) else {
            missing += 1;
            continue;
        };
        let Some(chat_id) = nearest_chat_id(event_time, candidates) else {
            missing += 1;
            continue;
        };
        if seen.insert((chat_id, message_id.clone())) {
            resolved.push(EpisodeSourceRef {
                chat_id,
                message_id: message_id.clone(),
            });
        }
    }

    if missing > 0 {
        warn!(
            agent_id = %agent_id,
            chunk_index,
            total_chunks,
            missing_source_refs = missing,
            "event extraction referenced message ids not present in chunk"
        );
    }

    resolved
}

fn nearest_chat_id(
    event_time: Option<DateTime<chrono::FixedOffset>>,
    candidates: &[(i64, String)],
) -> Option<i64> {
    candidates
        .iter()
        .min_by_key(|(_, timestamp)| {
            match (event_time, DateTime::parse_from_rfc3339(timestamp).ok()) {
                (Some(event_time), Some(candidate_time)) => event_time
                    .signed_duration_since(candidate_time)
                    .num_milliseconds()
                    .unsigned_abs(),
                _ => u64::MAX,
            }
        })
        .map(|(chat_id, _)| *chat_id)
}

pub(super) fn to_episode_events(
    events: Vec<ResolvedExtractedEvent>,
    agent_id: &str,
    run_id: &str,
) -> Result<Vec<EpisodeEvent>, SleepBatchError> {
    let now = chrono::Utc::now().to_rfc3339();
    events
        .into_iter()
        .map(|ResolvedExtractedEvent { event, source_refs }| {
            let source_refs_json = if source_refs.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&source_refs).map_err(|source| {
                    SleepBatchError::SerializationFailed {
                        context: "source_refs_json",
                        source,
                    }
                })?)
            };
            Ok(EpisodeEvent {
                id: uuid::Uuid::new_v4().to_string(),
                agent_id: agent_id.to_string(),
                experienced_at: event.experienced_at,
                encoded_at: now.clone(),
                kind: event.kind,
                title: event.title,
                body_md: event.body_md,
                ripple_strength: event.ripple_strength,
                certainty: event.certainty,
                sleep_run_id: run_id.to_string(),
                source_refs_json,
                created_at: now.clone(),
                updated_at: now.clone(),
                recall_count: 0,
                last_recalled_at: None,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::MessagesResponse;
    use async_trait::async_trait;
    use egopulse_core::messages::ToolDefinition;

    fn make_message(
        id: &str,
        chat_id: i64,
        sender_kind: SenderKind,
        content: &str,
        timestamp: &str,
    ) -> StoredMessage {
        StoredMessage {
            id: id.to_string(),
            chat_id,
            sender_id: "sender".to_string(),
            content: content.to_string(),
            sender_kind,
            timestamp: timestamp.to_string(),
            message_kind: egopulse_storage::storage::MessageKind::Message,
            recipient_agent_id: None,
            seq: None,
            turn_id: None,
            parent_message_id: None,
            finish_reason: None,
        }
    }

    fn make_session(external_chat_id: &str, messages: Vec<StoredMessage>) -> ExtractSession {
        ExtractSession {
            channel: "test".to_string(),
            external_chat_id: external_chat_id.to_string(),
            messages,
        }
    }

    fn assert_valid_xml_entities(text: &str) {
        let entities = ["&amp;", "&lt;", "&gt;", "&quot;", "&apos;"];
        let mut rest = text;
        while let Some(position) = rest.find('&') {
            let after = &rest[position..];
            assert!(
                entities.iter().any(|entity| after.starts_with(entity)),
                "broken XML entity near {:?}",
                &after[..after.len().min(12)]
            );
            rest = &after[1..];
        }
    }

    struct FixedResponseProvider {
        response: String,
    }

    #[async_trait]
    impl LlmProvider for FixedResponseProvider {
        fn provider_name(&self) -> &str {
            "fixed-mock"
        }

        fn model_name(&self) -> &str {
            "fixed-mock-model"
        }

        async fn send_message(
            &self,
            _system: &str,
            _messages: Arc<Vec<Message>>,
            _tools: Option<Arc<Vec<ToolDefinition>>>,
        ) -> Result<MessagesResponse, egopulse_core::error::LlmError> {
            Ok(MessagesResponse {
                content: self.response.clone(),
                reasoning_content: None,
                tool_calls: vec![],
                usage: None,
            })
        }

        async fn send_message_streaming(
            &self,
            system: &str,
            messages: Arc<Vec<Message>>,
            tools: Option<Arc<Vec<ToolDefinition>>>,
            on_delta: &(dyn Fn(String) + Send + Sync),
        ) -> Result<MessagesResponse, egopulse_core::error::LlmError> {
            let _ = on_delta;
            self.send_message(system, messages, tools).await
        }
    }

    #[test]
    fn parse_extract_events_response_valid() {
        let response = r#"{"events":[{"experienced_at":"2025-01-01T00:01:00Z","kind":"decision","title":"test","body_md":"body","ripple_strength":3,"certainty":"stated"}]}"#;
        let result = parse_extract_events_response(response).expect("parse");
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].title, "test");
        assert_eq!(result.events[0].kind, EpisodeEventKind::Decision);
        assert_eq!(result.events[0].ripple_strength, 3);
        assert_eq!(result.events[0].certainty, EpisodeEventCertainty::Stated);
        assert!(result.events[0].source_message_ids.is_empty());
    }

    #[test]
    fn parse_extract_events_response_reads_source_message_ids() {
        // Arrange
        let response = r#"{"events":[{"experienced_at":"2025-01-01T00:01:00Z","kind":"decision","title":"t","body_md":"b","ripple_strength":3,"certainty":"stated","source_message_ids":["m1","m2"]}]}"#;

        // Act
        let result = parse_extract_events_response(response).expect("parse");

        // Assert
        assert_eq!(result.events[0].source_message_ids, vec!["m1", "m2"]);
    }

    #[test]
    fn parse_extract_events_response_rejects_non_array_source_message_ids() {
        // Arrange
        let response = r#"{"events":[{"experienced_at":"2025-01-01T00:01:00Z","kind":"decision","title":"t","body_md":"b","ripple_strength":3,"certainty":"stated","source_message_ids":"m1"}]}"#;

        // Act
        let result = parse_extract_events_response(response);

        // Assert
        assert!(matches!(result, Err(SleepBatchError::ParseFailed(_))));
    }

    #[test]
    fn parse_extract_events_response_rejects_non_string_source_message_id() {
        // Arrange
        let response = r#"{"events":[{"experienced_at":"2025-01-01T00:01:00Z","kind":"decision","title":"t","body_md":"b","ripple_strength":3,"certainty":"stated","source_message_ids":["m1",42]}]}"#;

        // Act
        let result = parse_extract_events_response(response);

        // Assert
        assert!(matches!(result, Err(SleepBatchError::ParseFailed(_))));
    }

    #[test]
    fn parse_extract_events_response_invalid_experienced_at() {
        let response = r#"{"events":[{"experienced_at":"not a timestamp","kind":"decision","title":"t","body_md":"b","ripple_strength":3,"certainty":"stated"}]}"#;
        let err = parse_extract_events_response(response).unwrap_err();
        match err {
            SleepBatchError::ParseFailed(message) => {
                assert!(message.contains("experienced_at"), "{message}")
            }
            other => panic!("expected ParseFailed, got: {other}"),
        }
    }

    #[test]
    fn parse_extract_events_response_missing_events_key() {
        let response = r#"{"not_events":[]}"#;
        let err = parse_extract_events_response(response).unwrap_err();
        assert!(matches!(err, SleepBatchError::ParseFailed(_)));
    }

    #[test]
    fn parse_extract_events_response_invalid_event_kind() {
        let response = r#"{"events":[{"experienced_at":"2025-01-01T00:01:00Z","kind":"unknown","title":"t","body_md":"b","ripple_strength":3,"certainty":"stated"}]}"#;
        let err = parse_extract_events_response(response).unwrap_err();
        assert!(matches!(err, SleepBatchError::ParseFailed(_)));
    }

    #[test]
    fn parse_extract_events_response_salience_out_of_range() {
        let response = r#"{"events":[{"experienced_at":"2025-01-01T00:01:00Z","kind":"decision","title":"t","body_md":"b","ripple_strength":6,"certainty":"stated"}]}"#;
        let err = parse_extract_events_response(response).unwrap_err();
        assert!(matches!(err, SleepBatchError::ParseFailed(_)));
    }

    #[test]
    fn parse_extract_events_response_certainty_invalid() {
        let response = r#"{"events":[{"experienced_at":"2025-01-01T00:01:00Z","kind":"decision","title":"t","body_md":"b","ripple_strength":3,"certainty":"invalid"}]}"#;
        let err = parse_extract_events_response(response).unwrap_err();
        assert!(matches!(err, SleepBatchError::ParseFailed(_)));
    }

    #[test]
    fn parse_extract_events_response_with_thinking_tags() {
        let response = "<thinking>let me think</thinking>{\"events\":[{\"experienced_at\":\"2025-01-01T00:01:00Z\",\"kind\":\"decision\",\"title\":\"t\",\"body_md\":\"b\",\"ripple_strength\":3,\"certainty\":\"stated\"}]}";
        let result = parse_extract_events_response(response).expect("parse");
        assert_eq!(result.events.len(), 1);
    }

    #[test]
    fn parse_extract_events_response_json_code_block() {
        let response = "```json\n{\"events\":[{\"experienced_at\":\"2025-01-01T00:01:00Z\",\"kind\":\"insight\",\"title\":\"t\",\"body_md\":\"b\",\"ripple_strength\":4,\"certainty\":\"derived\"}]}\n```";
        let result = parse_extract_events_response(response).expect("parse");
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].kind, EpisodeEventKind::Insight);
    }

    #[test]
    fn extract_prompt_contains_input_and_event_contract() {
        let prompt = build_extract_system_prompt("test-agent", "session data here");
        assert!(prompt.contains("session data here"));
        assert!(
            prompt.contains("decision") || prompt.contains("insight") || prompt.contains("anomaly")
        );
    }

    #[test]
    fn messages_to_extract_lines_escape_attributes_and_content() {
        // Arrange
        let message = make_message(
            "m&\"1'",
            7,
            SenderKind::User,
            "line1 & <tag> \"q\" 's'\nline2",
            "2025-01-01T00:00:00Z",
        );

        // Act
        let lines = messages_to_extract_lines(&[message]);

        // Assert
        assert_eq!(
            lines,
            vec![
                "<message id=\"m&amp;&quot;1&apos;\" ts=\"2025-01-01T00:00:00Z\" role=\"user\">line1 &amp; &lt;tag&gt; \"q\" 's'\\nline2</message>"
            ]
        );
    }

    #[test]
    fn messages_to_extract_lines_format_and_sanitize_a_conversation_fixture() {
        // Arrange
        let long_content = "A".repeat(300);
        let mut m3 = make_message(
            "m3",
            1,
            SenderKind::Assistant,
            &long_content,
            "2025-01-01T00:00:02Z",
        );
        m3.message_kind = MessageKind::ToolResultPreview;
        let mut m4 = make_message(
            "m4",
            1,
            SenderKind::Assistant,
            "short",
            "2025-01-01T00:00:03Z",
        );
        m4.message_kind = MessageKind::ToolResultPreview;
        let messages = vec![
            make_message(
                "m1",
                1,
                SenderKind::User,
                "hello world",
                "2025-01-01T00:00:00Z",
            ),
            make_message(
                "m2",
                1,
                SenderKind::Assistant,
                "<thinking>internal</thinking>visible",
                "2025-01-01T00:00:01Z",
            ),
            m3,
            m4,
            StoredMessage::tool_result_preview(
                1,
                "agent".to_string(),
                "[tool_result]: ok".to_string(),
                "m2".to_string(),
            ),
        ];

        // Act
        let lines = messages_to_extract_lines(&messages);

        // Assert
        assert_eq!(lines.len(), 5);
        assert!(lines[4].contains("role=\"tool\">[tool_result]: ok<"));
        assert_eq!(
            lines[0],
            "<message id=\"m1\" ts=\"2025-01-01T00:00:00Z\" role=\"user\">hello world</message>"
        );
        assert!(lines[1].contains(">visible</message>"));
        assert!(!lines[1].contains("thinking"));
        assert!(!lines[1].contains("internal"));
        assert!(lines[2].contains("role=\"tool\""));
        assert!(lines[2].contains(&format!(">{}...</message>", "A".repeat(197))));
        assert!(lines[3].contains(">short</message>"));
        assert!(!lines[3].contains("..."));
    }

    #[test]
    fn build_extract_system_prompt_embeds_preescaped_sessions() {
        // Arrange
        let session = make_session(
            "chat\"1",
            vec![make_message(
                "m&1",
                1,
                SenderKind::User,
                "x & <y> \"q\"\nz",
                "2025-01-01T00:00:00Z",
            )],
        );
        let chunks = build_extract_chunks(&[session], 1000).expect("chunks");
        let sessions_text = &chunks[0].text;

        // Act
        let prompt = build_extract_system_prompt("test-agent", sessions_text);

        // Assert
        assert!(sessions_text.contains("<session channel=\"test\" chat=\"chat&quot;1\">"));
        assert!(sessions_text.contains(
            "<message id=\"m&amp;1\" ts=\"2025-01-01T00:00:00Z\" role=\"user\">x &amp; &lt;y&gt; \"q\"\\nz</message>"
        ));
        assert!(prompt.contains(&format!("<sessions>\n{sessions_text}\n</sessions>")));
        assert!(!prompt.contains("&amp;amp;"));
        assert!(!prompt.contains("&lt;message"));
        assert!(!prompt.contains("&lt;session"));
    }

    #[test]
    fn build_extract_chunks_returns_no_chunks_when_no_messages() {
        // Arrange
        let sessions = vec![
            make_session("empty", vec![]),
            make_session("also-empty", vec![]),
        ];

        // Act
        let chunks = build_extract_chunks(&sessions, 1000).expect("chunks");

        // Assert
        assert!(chunks.is_empty());
    }

    #[test]
    fn build_extract_chunks_wraps_messages_and_tracks_refs() {
        // Arrange
        let session = make_session(
            "chat-9",
            vec![
                make_message("m1", 9, SenderKind::User, "hello", "2025-01-01T00:00:00Z"),
                make_message(
                    "m2",
                    9,
                    SenderKind::Assistant,
                    "world",
                    "2025-01-01T00:00:01Z",
                ),
            ],
        );

        // Act
        let chunks = build_extract_chunks(&[session], 1000).expect("chunks");

        // Assert
        assert_eq!(chunks.len(), 1);
        assert_eq!(
            chunks[0].text,
            "<session channel=\"test\" chat=\"chat-9\">\n\
             <message id=\"m1\" ts=\"2025-01-01T00:00:00Z\" role=\"user\">hello</message>\n\
             <message id=\"m2\" ts=\"2025-01-01T00:00:01Z\" role=\"assistant\">world</message>\n\
             </session>\n"
        );
        assert_eq!(
            chunks[0].message_refs.get("m1"),
            Some(&vec![(9, "2025-01-01T00:00:00Z".to_string())])
        );
        assert_eq!(
            chunks[0].message_refs.get("m2"),
            Some(&vec![(9, "2025-01-01T00:00:01Z".to_string())])
        );
        assert_eq!(chunks[0].message_refs.len(), 2);
    }

    #[test]
    fn build_extract_chunks_splits_long_sessions_on_message_boundaries() {
        // Arrange
        let messages: Vec<StoredMessage> = (0..10)
            .map(|i| {
                make_message(
                    &format!("m{i}"),
                    5,
                    SenderKind::User,
                    &"あ".repeat(120),
                    &format!("2025-01-01T00:{i:02}:00Z"),
                )
            })
            .collect();
        let session = make_session("chat-5", messages);

        // Act
        let chunks = build_extract_chunks(&[session], 600).expect("chunks");

        // Assert
        assert!(chunks.len() > 1, "should split into multiple chunks");
        for chunk in &chunks {
            let bytes = chunk.text.len();
            assert!(bytes <= 600, "chunk has {bytes} bytes");
            assert!(
                chunk
                    .text
                    .starts_with("<session channel=\"test\" chat=\"chat-5\">\n")
            );
            assert!(chunk.text.ends_with("\n</session>\n"));
            assert_eq!(chunk.text.matches("<message ").count(), 1);
            assert_eq!(chunk.text.matches("</message>").count(), 1);
            assert_eq!(chunk.message_refs.len(), 1);
            assert_eq!(chunk.text.chars().filter(|ch| *ch == 'あ').count(), 120);
            assert_valid_xml_entities(&chunk.text);
        }
        let refs: HashSet<&str> = chunks
            .iter()
            .flat_map(|chunk| chunk.message_refs.keys().map(String::as_str))
            .collect();
        for i in 0..10 {
            assert!(refs.contains(format!("m{i}").as_str()));
        }
    }

    #[test]
    fn build_extract_chunks_truncates_single_oversized_message_and_closes_tag() {
        // Arrange
        let session = make_session(
            "chat-1",
            vec![make_message(
                "m1",
                1,
                SenderKind::User,
                &"A".repeat(1000),
                "2025-01-01T00:00:00Z",
            )],
        );

        // Act
        let chunks = build_extract_chunks(&[session], 220).expect("chunks");

        // Assert
        assert_eq!(chunks.len(), 1);
        let text = &chunks[0].text;
        assert!(text.len() <= 220, "bytes={}", text.len());
        assert!(text.starts_with("<session channel=\"test\" chat=\"chat-1\">\n"));
        assert!(text.contains("<message id=\"m1\" ts=\"2025-01-01T00:00:00Z\" role=\"user\">"));
        assert!(text.ends_with("...</message>\n</session>\n"));
        assert_eq!(text.matches("<message ").count(), 1);
        assert_eq!(text.matches("</message>").count(), 1);
        let a_count = text.chars().filter(|ch| *ch == 'A').count();
        assert!(a_count > 0 && a_count < 1000, "a_count={a_count}");
        assert_eq!(chunks[0].message_refs.len(), 1);
    }

    #[test]
    fn build_extract_chunks_truncates_multibyte_text_on_character_boundaries() {
        // Arrange: consecutive budgets cover every offset within a 3-byte
        // character.
        for max_bytes in 220..223 {
            let session = make_session(
                "chat-1",
                vec![make_message(
                    "m1",
                    1,
                    SenderKind::User,
                    &"あ".repeat(150),
                    "2025-01-01T00:00:00Z",
                )],
            );

            // Act
            let chunks = build_extract_chunks(&[session], max_bytes).expect("chunks");

            // Assert: the prefix fills the budget up to the last whole character.
            assert_eq!(chunks.len(), 1);
            let text = &chunks[0].text;
            assert!(text.len() <= max_bytes, "bytes={}", text.len());
            assert!(
                max_bytes - text.len() < 'あ'.len_utf8(),
                "bytes={}",
                text.len()
            );
            assert!(text.ends_with("あ...</message>\n</session>\n"));
        }
    }

    #[test]
    fn build_extract_chunks_truncates_without_breaking_escaped_entities() {
        // Arrange
        let session = make_session(
            "c",
            vec![make_message(
                "m1",
                1,
                SenderKind::User,
                &"&".repeat(500),
                "2025-01-01T00:00:00Z",
            )],
        );

        // Act
        let chunks = build_extract_chunks(&[session], 200).expect("chunks");

        // Assert
        assert_eq!(chunks.len(), 1);
        let text = &chunks[0].text;
        assert!(text.len() <= 200, "bytes={}", text.len());
        assert!(text.contains("</message>\n</session>\n"));
        assert!(text.contains("&amp;"));
        assert_valid_xml_entities(text);
    }

    #[tokio::test]
    async fn run_extract_events_for_chunks_resolves_refs_only_within_each_chunk() {
        // Arrange
        let session_a = make_session(
            "chat-a",
            vec![make_message(
                "shared",
                1,
                SenderKind::User,
                &"A".repeat(140),
                "2025-01-01T00:00:00Z",
            )],
        );
        let session_b = make_session(
            "chat-b",
            vec![make_message(
                "shared",
                2,
                SenderKind::User,
                &"B".repeat(140),
                "2025-01-01T01:00:00Z",
            )],
        );
        let chunks = build_extract_chunks(&[session_a, session_b], 320).expect("chunks");
        assert_eq!(chunks.len(), 2);
        let response = serde_json::json!({
            "events": [{
                "experienced_at": "2025-01-01T00:00:00Z",
                "kind": "decision",
                "title": "t",
                "body_md": "b",
                "ripple_strength": 3,
                "certainty": "stated",
                "source_message_ids": ["shared", "ghost", "shared"]
            }]
        })
        .to_string();
        let provider: Arc<dyn LlmProvider> = Arc::new(FixedResponseProvider { response });

        // Act
        let (events, _, _) = run_extract_events_for_chunks(&provider, "test-agent", chunks, 2)
            .await
            .expect("extract");

        // Assert
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0].source_refs,
            vec![EpisodeSourceRef {
                chat_id: 1,
                message_id: "shared".to_string(),
            }]
        );
        assert_eq!(
            events[1].source_refs,
            vec![EpisodeSourceRef {
                chat_id: 2,
                message_id: "shared".to_string(),
            }]
        );
    }

    #[test]
    fn resolve_source_refs_prefers_nearest_timestamp_and_preserves_first_seen_order() {
        // Arrange
        let mut refs: HashMap<String, Vec<(i64, String)>> = HashMap::new();
        refs.insert(
            "dup".to_string(),
            vec![
                (10, "2025-01-01T00:00:00Z".to_string()),
                (20, "2025-01-01T01:00:00Z".to_string()),
            ],
        );
        refs.insert(
            "first".to_string(),
            vec![(10, "2025-01-01T00:30:00Z".to_string())],
        );
        refs.insert(
            "second".to_string(),
            vec![(10, "2025-01-01T00:40:00Z".to_string())],
        );
        let event = ExtractedEvent {
            experienced_at: "2025-01-01T01:00:00Z".to_string(),
            kind: EpisodeEventKind::Decision,
            title: "t".to_string(),
            body_md: "b".to_string(),
            ripple_strength: 3,
            certainty: EpisodeEventCertainty::Stated,
            source_message_ids: vec![
                "second".to_string(),
                "dup".to_string(),
                "missing".to_string(),
                "first".to_string(),
                "dup".to_string(),
            ],
        };

        // Act
        let resolved = resolve_source_refs(&event, &refs, "test-agent", 1, 1);

        // Assert
        assert_eq!(
            resolved,
            vec![
                EpisodeSourceRef {
                    chat_id: 10,
                    message_id: "second".to_string(),
                },
                EpisodeSourceRef {
                    chat_id: 20,
                    message_id: "dup".to_string(),
                },
                EpisodeSourceRef {
                    chat_id: 10,
                    message_id: "first".to_string(),
                },
            ]
        );
    }

    #[test]
    fn to_episode_events_serializes_source_refs_json() {
        // Arrange
        let event = ExtractedEvent {
            experienced_at: "2025-01-01T00:00:00Z".to_string(),
            kind: EpisodeEventKind::Decision,
            title: "t".to_string(),
            body_md: "b".to_string(),
            ripple_strength: 3,
            certainty: EpisodeEventCertainty::Stated,
            source_message_ids: Vec::new(),
        };
        let event_with_refs = ResolvedExtractedEvent {
            event: event.clone(),
            source_refs: vec![
                EpisodeSourceRef {
                    chat_id: 3,
                    message_id: "m2".to_string(),
                },
                EpisodeSourceRef {
                    chat_id: 1,
                    message_id: "m1".to_string(),
                },
            ],
        };
        let event_without_refs = ResolvedExtractedEvent {
            event,
            source_refs: Vec::new(),
        };

        // Act
        let events = to_episode_events(
            vec![event_with_refs, event_without_refs],
            "test-agent",
            "run-1",
        )
        .expect("events");

        // Assert
        assert_eq!(
            events[0].source_refs_json.as_deref(),
            Some(r#"[{"chat_id":3,"message_id":"m2"},{"chat_id":1,"message_id":"m1"}]"#)
        );
        assert_eq!(events[1].source_refs_json, None);
    }
}
