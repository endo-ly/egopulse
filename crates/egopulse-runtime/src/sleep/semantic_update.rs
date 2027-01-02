//! semantic_update — folds episode events into `semantic.md` via the LLM.

use std::sync::Arc;

use tracing::warn;

use crate::llm::LlmProvider;
use crate::llm::tokens::{estimate_uncalibrated_tokens, tokens_to_utf8_bytes};
use egopulse_core::messages::Message;
use egopulse_storage::storage::EpisodeEvent;

use super::SleepBatchError;
use super::prompt::{
    MAX_SLEEP_CHUNK_SESSION_TOKENS, escape_xml_content, normalize_llm_response,
    sleep_context_threshold,
};

const SEMANTIC_PROMPT_TEMPLATE: &str = include_str!("prompts/semantic_prompt.md");
const SEMANTIC_INPUT_HEADER: &str = "\n\n## 入力データ\n\n";
const EVENTS_SECTION_OPEN: &str = "<episode-events>\n";
const EVENTS_SECTION_CLOSE: &str = "\n</episode-events>\n";

const SEMANTIC_RETRY_GUARD: &str = "\
Your previous response was not valid JSON. \
You must respond with ONLY a JSON object containing exactly one key: \
\"semantic\". \
Do not include any other keys, markdown formatting, code blocks, or explanatory text. \
Output the raw JSON object and nothing else.";

/// Validated input for one semantic LLM call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SemanticInput {
    pub agent_id: String,
    pub semantic: String,
    pub events_json: String,
}

fn serialize_event(event: &EpisodeEvent) -> serde_json::Value {
    serde_json::json!({
        "experienced_at": event.experienced_at,
        "kind": event.kind.to_string(),
        "title": event.title,
        "body_md": event.body_md,
        "ripple_strength": event.ripple_strength,
        "certainty": event.certainty.to_string(),
    })
}

/// Serializes the next ordered batch of events within the escaped UTF-8 byte
/// budget used by the rendered prompt.
///
/// A single event larger than the budget is returned alone so prompt validation
/// can reject it instead of stalling the loop. Returns `None` only for an empty
/// input slice.
pub(super) fn next_event_batch(
    events: &[EpisodeEvent],
    max_escaped_bytes: usize,
) -> Option<(String, usize)> {
    let (first, rest) = events.split_first()?;
    let mut current = vec![serialize_event(first)];
    let mut consumed = 1;

    for event in rest {
        current.push(serialize_event(event));
        let serialized = serde_json::to_string(&current).expect("events serialize");
        if escape_xml_content(&serialized).len() > max_escaped_bytes {
            current.pop();
            break;
        }
        consumed += 1;
    }

    Some((
        serde_json::to_string(&current).expect("events serialize"),
        consumed,
    ))
}

/// Escaped event JSON bytes available in one rendered semantic prompt.
pub(super) fn semantic_events_byte_budget(
    agent_id: &str,
    context_window_tokens: usize,
    semantic_text: &str,
) -> usize {
    let prompt_limit = tokens_to_utf8_bytes(sleep_context_threshold(context_window_tokens));
    let base_prompt = build_semantic_system_prompt(&SemanticInput {
        agent_id: agent_id.to_string(),
        semantic: semantic_text.to_string(),
        events_json: String::new(),
    });
    let event_overhead = if semantic_text.is_empty() {
        SEMANTIC_INPUT_HEADER.len()
    } else {
        0
    } + EVENTS_SECTION_OPEN.len()
        + EVENTS_SECTION_CLOSE.len();
    let remaining = prompt_limit
        .saturating_sub(base_prompt.len())
        .saturating_sub(event_overhead);
    remaining.min(tokens_to_utf8_bytes(MAX_SLEEP_CHUNK_SESSION_TOKENS))
}

/// # Errors
///
/// `UnsafeAgentId` for unsafe ids, `ContextOverflow` when the rendered prompt
/// exceeds the sleep context threshold.
pub(super) fn build_semantic_input(
    agent_id: &str,
    semantic: String,
    events_json: String,
    context_window_tokens: usize,
) -> Result<SemanticInput, SleepBatchError> {
    let trimmed = agent_id.trim();
    if trimmed.is_empty()
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains(':')
    {
        return Err(SleepBatchError::UnsafeAgentId(agent_id.to_string()));
    }

    let input = SemanticInput {
        agent_id: agent_id.to_string(),
        semantic,
        events_json,
    };
    let prompt = build_semantic_system_prompt(&input);
    if estimate_uncalibrated_tokens(&prompt) > sleep_context_threshold(context_window_tokens) {
        return Err(SleepBatchError::ContextOverflow {
            agent_id: agent_id.to_string(),
        });
    }

    Ok(input)
}

pub(super) fn build_semantic_system_prompt(input: &SemanticInput) -> String {
    let mut prompt = SEMANTIC_PROMPT_TEMPLATE.replace("{AGENT_NAME}", &input.agent_id);

    let mut input_data = String::new();
    if !input.semantic.is_empty() {
        input_data.push_str(&format!(
            "<memory-semantic>\n{}\n</memory-semantic>\n\n",
            escape_xml_content(&input.semantic)
        ));
    }
    if !input.events_json.is_empty() {
        input_data.push_str(&format!(
            "{EVENTS_SECTION_OPEN}{}{EVENTS_SECTION_CLOSE}",
            escape_xml_content(&input.events_json)
        ));
    }

    if !input_data.is_empty() {
        prompt.push_str(SEMANTIC_INPUT_HEADER);
        prompt.push_str(&input_data);
    }

    prompt
}

/// # Errors
///
/// `Llm` on provider failure, `ParseFailed` when both the first response and
/// the guarded retry are not `{"semantic": string}`.
pub(super) async fn send_semantic_request(
    provider: &Arc<dyn LlmProvider>,
    agent_id: &str,
    system_prompt: &str,
    batch_index: usize,
) -> Result<(String, i64, i64), SleepBatchError> {
    let user_message = Message::user(format!(
        "Please process semantic update batch {batch_index}."
    ));
    let response = super::llm_call::send(
        provider,
        agent_id,
        system_prompt,
        Arc::new(vec![user_message.clone()]),
        "semantic_update",
    )
    .await?;

    let (semantic, response) = match parse_semantic_response(&response.content) {
        Ok(semantic) => (semantic, response),
        Err(first_error) => {
            warn!(
                agent_id = %agent_id,
                batch_index,
                error = %first_error,
                "semantic update parse failed; retrying once with JSON guard"
            );

            let first_input = response.usage.as_ref().map_or(0, |u| u.input_tokens);
            let first_output = response.usage.as_ref().map_or(0, |u| u.output_tokens);

            let retry_messages = vec![
                user_message,
                Message::assistant(&response.content),
                Message::user(SEMANTIC_RETRY_GUARD),
            ];
            let retry_response = super::llm_call::send(
                provider,
                agent_id,
                system_prompt,
                Arc::new(retry_messages),
                "semantic_update",
            )
            .await?;

            let retry_input = retry_response.usage.as_ref().map_or(0, |u| u.input_tokens);
            let retry_output = retry_response.usage.as_ref().map_or(0, |u| u.output_tokens);
            let combined_input = first_input.saturating_add(retry_input);
            let combined_output = first_output.saturating_add(retry_output);

            match parse_semantic_response(&retry_response.content) {
                Ok(semantic) => return Ok((semantic, combined_input, combined_output)),
                Err(retry_error) => {
                    warn!(
                        agent_id = %agent_id,
                        batch_index,
                        error = %retry_error,
                        "semantic update retry also failed"
                    );
                    return Err(retry_error);
                }
            }
        }
    };

    let input_tokens = response.usage.as_ref().map_or(0, |u| u.input_tokens);
    let output_tokens = response.usage.as_ref().map_or(0, |u| u.output_tokens);
    Ok((semantic, input_tokens, output_tokens))
}

fn parse_semantic_response(response: &str) -> Result<String, SleepBatchError> {
    let normalized = normalize_llm_response(response);
    let value: serde_json::Value = serde_json::from_str(&normalized)
        .map_err(|e| SleepBatchError::ParseFailed(format!("invalid JSON: {e}")))?;

    let map = value.as_object().ok_or_else(|| {
        SleepBatchError::ParseFailed("response must be a JSON object".to_string())
    })?;

    if map.len() != 1 {
        return Err(SleepBatchError::ParseFailed(format!(
            "expected exactly 1 key, got {}",
            map.len()
        )));
    }

    let semantic = map
        .get("semantic")
        .ok_or_else(|| SleepBatchError::ParseFailed("missing required key: semantic".to_string()))?
        .as_str()
        .ok_or_else(|| SleepBatchError::ParseFailed("semantic must be a string".to_string()))?;

    Ok(semantic.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use egopulse_storage::storage::{EpisodeEventCertainty, EpisodeEventKind};

    fn event(id: &str, title: &str, body_md: &str) -> EpisodeEvent {
        EpisodeEvent {
            id: id.to_string(),
            agent_id: "agent-a".to_string(),
            experienced_at: "2026-01-01T00:00:00Z".to_string(),
            encoded_at: "2026-01-01T00:00:00Z".to_string(),
            kind: EpisodeEventKind::Insight,
            title: title.to_string(),
            body_md: body_md.to_string(),
            ripple_strength: 3,
            certainty: EpisodeEventCertainty::Stated,
            sleep_run_id: "run-1".to_string(),
            source_refs_json: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            recall_count: 0,
            last_recalled_at: None,
        }
    }

    #[test]
    fn parse_semantic_response_extracts_single_file() {
        // Arrange
        let response = serde_json::json!({"semantic": "# Semantic\n\n- fact"}).to_string();

        // Act
        let semantic = parse_semantic_response(&response).expect("should parse");

        // Assert
        assert_eq!(semantic, "# Semantic\n\n- fact");
    }

    #[test]
    fn parse_semantic_response_rejects_extra_keys_and_non_string_values() {
        // Arrange
        let responses = [
            r#"{"semantic":"s","extra":"p"}"#,
            r#"{"summary_md":"s"}"#,
            r#"{"semantic":42}"#,
            r#"{"semantic":"s","extra":null}"#,
        ];

        // Act / Assert
        for response in responses {
            let error = parse_semantic_response(response).expect_err("should fail");
            assert!(matches!(error, SleepBatchError::ParseFailed(_)));
        }
    }

    #[test]
    fn parse_semantic_response_normalizes_wrapped_json() {
        // Arrange
        let responses = [
            "```json\n{\"semantic\": \"s\"}\n```",
            "<thinking>hmm</thinking>{\"semantic\": \"s\"}",
            "Here is the result:\n{\"semantic\": \"s\"}",
        ];

        // Act / Assert
        for response in responses {
            let semantic = parse_semantic_response(response).expect("should parse");
            assert_eq!(semantic, "s");
        }
    }

    fn drain_batches(events: &[EpisodeEvent], max_bytes: usize) -> Vec<(String, usize)> {
        let mut batches = Vec::new();
        let mut remaining = events;
        while let Some((batch, consumed)) = next_event_batch(remaining, max_bytes) {
            assert!(consumed > 0, "each batch must consume an event");
            batches.push((batch, consumed));
            remaining = &remaining[consumed..];
        }
        batches
    }

    #[test]
    fn next_event_batch_preserves_order_and_splits_within_bound() {
        // Arrange
        let events = vec![
            event("e-1", "first", "body-1"),
            event("e-2", "second", "body-2"),
            event("e-3", "third", "body-3"),
        ];

        // Act
        let batches = drain_batches(&events, 200);

        // Assert
        assert_eq!(batches.len(), 3);
        let parsed: Vec<serde_json::Value> =
            serde_json::from_str(&batches[0].0).expect("batch json");
        assert_eq!(parsed[0]["title"], "first");
        let parsed: Vec<serde_json::Value> =
            serde_json::from_str(&batches[2].0).expect("batch json");
        assert_eq!(parsed[0]["title"], "third");
        for (batch, _) in &batches {
            assert!(
                escape_xml_content(batch).len() <= 200,
                "batch exceeds bound: {}",
                escape_xml_content(batch).len()
            );
        }
    }

    #[test]
    fn next_event_batch_keeps_oversized_event_as_its_own_batch() {
        // Arrange
        let events = vec![
            event("e-1", "small", "x"),
            event("e-2", "huge", &"y".repeat(100)),
        ];

        // Act
        let batches = drain_batches(&events, 220);

        // Assert
        assert_eq!(batches.len(), 2);
        assert_eq!(
            serde_json::from_str::<Vec<serde_json::Value>>(&batches[1].0).expect("json")[0]["title"],
            "huge"
        );
        assert!(escape_xml_content(&batches[1].0).len() > 220);
    }

    #[test]
    fn next_event_batch_omits_event_ids() {
        // Arrange
        let events = vec![event("secret-event-id", "title", "body")];

        // Act
        let (batch, consumed) = next_event_batch(&events, 10_000).expect("batch");

        // Assert
        assert_eq!(consumed, 1);
        assert!(!batch.contains("secret-event-id"));
        assert!(!batch.contains("\"id\""));
    }

    #[test]
    fn next_event_batch_returns_oversized_event_alone_for_overflow_validation() {
        // Arrange
        let events = vec![event("e-1", "huge", &"x".repeat(10_000))];

        // Act
        let (batch, consumed) = next_event_batch(&events, 100).expect("batch");
        let error = build_semantic_input("agent-a", String::new(), batch, 2_000)
            .expect_err("oversized event should overflow");

        // Assert
        assert_eq!(consumed, 1);
        assert!(matches!(error, SleepBatchError::ContextOverflow { .. }));
    }

    #[test]
    fn next_event_batch_measures_escaped_xml_length() {
        // Arrange: escaping "&" expands the first event well past its raw size.
        let first = event("e-1", "tag & more", &"&".repeat(100));
        let second = event("e-2", "second", "body");
        let (first_json, _) =
            next_event_batch(std::slice::from_ref(&first), usize::MAX).expect("first batch");
        let escaped_budget = escape_xml_content(&first_json).len();

        // Act
        let (batch, consumed) = next_event_batch(&[first, second], escaped_budget).expect("batch");

        // Assert
        assert_eq!(consumed, 1);
        assert_eq!(batch, first_json);
    }

    #[test]
    fn semantic_events_byte_budget_uses_rendered_prompt() {
        // Arrange
        let window = 10_000;

        // Act
        let empty = semantic_events_byte_budget("agent-a", window, "");
        let with_semantic = semantic_events_byte_budget("agent-a", window, &"a".repeat(1_000));
        let with_escaped = semantic_events_byte_budget("agent-a", window, &"&".repeat(1_000));
        let longer_agent = semantic_events_byte_budget("agent-with-longer-name", window, "");

        // Assert
        assert!(empty > with_semantic);
        assert!(empty - with_semantic >= 1_000);
        assert!(empty - with_escaped > empty - with_semantic);
        assert!(longer_agent < empty);
    }

    #[test]
    fn semantic_events_byte_budget_saturates_to_zero_when_exhausted() {
        // Arrange: the rendered semantic prompt alone exceeds the threshold.

        // Act
        let budget = semantic_events_byte_budget("agent-a", 1_000, &"x".repeat(10_000));

        // Assert
        assert_eq!(budget, 0);
    }

    #[test]
    fn build_semantic_input_counts_escaped_prompt_length() {
        // Arrange: raw bytes fit but XML escaping pushes the rendered prompt
        // over the threshold.
        let events_json = format!(r#"[{{"body_md":"{}"}}]"#, "&".repeat(1_000));

        // Act
        let error = build_semantic_input("agent-a", String::new(), events_json, 2_000)
            .expect_err("escaped prompt should overflow");

        // Assert
        assert!(matches!(error, SleepBatchError::ContextOverflow { .. }));
    }

    #[test]
    fn build_semantic_input_rejects_context_overflow() {
        // Arrange / Act
        let error = build_semantic_input("agent-a", "x".repeat(300), "y".repeat(300), 100)
            .expect_err("should overflow");

        // Assert
        assert!(matches!(error, SleepBatchError::ContextOverflow { .. }));
    }

    #[test]
    fn build_semantic_input_counts_the_fixed_prompt_tokens() {
        // Arrange: the semantic text fits the threshold alone, but not together
        // with the rendered system prompt.

        // Act
        let error = build_semantic_input("agent-a", "x".repeat(3_000), "[]".to_string(), 2_000)
            .expect_err("fixed prompt must consume budget");

        // Assert
        assert!(matches!(error, SleepBatchError::ContextOverflow { .. }));
    }

    #[test]
    fn build_semantic_input_sizes_japanese_text_by_utf8_length() {
        // Arrange: 200 characters would fit an 80-token threshold at 4
        // characters per token, but their 600 bytes do not.
        let semantic = "あ".repeat(200);

        // Act
        let error = build_semantic_input("agent-a", semantic, String::new(), 100)
            .expect_err("should overflow");

        // Assert
        assert!(matches!(error, SleepBatchError::ContextOverflow { .. }));
    }

    #[test]
    fn build_semantic_input_rejects_unsafe_agent_id() {
        // Arrange / Act
        let error = build_semantic_input("../escape", String::new(), String::new(), 100_000)
            .expect_err("should reject");

        // Assert
        assert!(matches!(error, SleepBatchError::UnsafeAgentId(_)));
    }

    #[test]
    fn build_semantic_system_prompt_escapes_and_contains_only_memory_and_events() {
        // Arrange
        let input = SemanticInput {
            agent_id: "agent-a".to_string(),
            semantic: "# Semantic <old>".to_string(),
            events_json: r#"[{"title":"<event> & more"}]"#.to_string(),
        };

        // Act
        let prompt = build_semantic_system_prompt(&input);

        // Assert
        assert!(prompt.contains("<memory-semantic>"));
        assert!(prompt.contains("<episode-events>"));
        assert!(!prompt.contains("<sessions>"));
        assert!(!prompt.contains("<old>"));
        assert!(!prompt.contains("<event>"));
        assert!(prompt.contains("&lt;old&gt;"));
        assert!(prompt.contains("&lt;event&gt;"));
    }
}
