//! LLM response normalization, JSON extraction, and prompt sizing utilities.

use crate::llm::tokens::tokens_to_utf8_bytes;

/// Fraction of the context window a sleep LLM call may occupy.
const SLEEP_BATCH_OVERFLOW_RATIO: f64 = 0.80;

/// Upper bound on the session tokens in one sleep prompt chunk.
///
/// It stays below the default 16K output limit while leaving enough session
/// text for the model to extract events reliably.
pub(super) const MAX_SLEEP_CHUNK_SESSION_TOKENS: usize = 12_000;

/// Token ceiling for a sleep prompt from the model's context window.
pub(super) fn sleep_context_threshold(context_window_tokens: usize) -> usize {
    (context_window_tokens as f64 * SLEEP_BATCH_OVERFLOW_RATIO) as usize
}

/// Token budget for one sleep prompt chunk.
fn chunk_token_budget(context_window_tokens: usize) -> usize {
    sleep_context_threshold(context_window_tokens)
        .saturating_div(3)
        .min(MAX_SLEEP_CHUNK_SESSION_TOKENS)
}

/// UTF-8 byte budget for one sleep prompt chunk derived from the token budget.
pub(super) fn chunk_byte_budget(context_window_tokens: usize) -> usize {
    tokens_to_utf8_bytes(chunk_token_budget(context_window_tokens))
}

/// Normalizes a raw LLM response into a string that is more likely to parse as JSON.
///
/// Applies in order:
/// 1. Strips `<thinking>` / `<thought>` / `<reasoning>` tag blocks.
/// 2. Extracts JSON from markdown code blocks (```` ```json ... ``` ````).
/// 3. Extracts the outermost `{ … }` span to remove preamble text.
pub(crate) fn normalize_llm_response(raw: &str) -> String {
    let stripped = crate::agent_loop::message_format::strip_thinking(raw);

    if let Some(json) = extract_json_from_code_block(&stripped) {
        return json;
    }

    extract_json_object_span(&stripped).unwrap_or(stripped)
}

pub(crate) fn extract_json_from_code_block(text: &str) -> Option<String> {
    let marker = "```json";
    let start = text.find(marker)?;
    let content_start = start + marker.len();
    let end = text[content_start..].find("```")?;
    Some(text[content_start..content_start + end].trim().to_string())
}

pub(crate) fn extract_json_object_span(text: &str) -> Option<String> {
    let first = text.find('{')?;
    let last = text.rfind('}')?;
    if first < last {
        Some(text[first..=last].to_string())
    } else {
        None
    }
}

/// Escapes XML special characters in content to prevent injection.
pub(crate) fn escape_xml_content(content: &str) -> String {
    content
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Escapes XML special characters for use inside a double-quoted attribute value.
pub(crate) fn escape_xml_attr(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_llm_response_extracts_from_json_code_block() {
        let input = "```json\n{\"key\": \"value\"}\n```";
        let result = normalize_llm_response(input);
        assert_eq!(result, "{\"key\": \"value\"}");
    }

    #[test]
    fn normalize_llm_response_extracts_brace_span_when_no_code_block() {
        let input = "Some preamble {\"key\": \"value\"} trailing text";
        let result = normalize_llm_response(input);
        assert_eq!(result, "{\"key\": \"value\"}");
    }

    #[test]
    fn normalize_llm_response_returns_as_is_when_no_json_structure() {
        let input = "just plain text";
        let result = normalize_llm_response(input);
        assert_eq!(result, "just plain text");
    }

    #[test]
    fn escape_xml_attr_escapes_quotes_and_entities() {
        // Arrange
        let value = "a&b<c>d\"e'f";

        // Act
        let escaped = escape_xml_attr(value);

        // Assert
        assert_eq!(escaped, "a&amp;b&lt;c&gt;d&quot;e&apos;f");
    }
}
