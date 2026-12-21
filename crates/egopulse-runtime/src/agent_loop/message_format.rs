//! メッセージのフォーマット、サニタイズ、表示用テキスト変換。

use crate::agent_loop::tool_execution::MAX_TOOL_RESULT_TEXT_CHARS;

use egopulse_core::error::FailureClass;
use egopulse_core::messages::{Message, MessageContent, MessageContentPart, ToolCall};
use egopulse_storage::storage::StoredMessage;

/// Formats a user input in the representation shared by initial turns and
/// same-Turn follow-ups.
pub(crate) fn format_direct_input(input: &str, received_at: &str, timezone: &str) -> String {
    let timestamp = format_current_time_at(received_at, timezone);
    format!("<direct-input>\n[Current time: {timestamp}]\n{input}\n</direct-input>")
}

/// Instructions shared by every run that recovers a failed one.
///
/// The failed run is not replayed: its completed work is in the conversation,
/// and the recovery continues from it.
pub(crate) const RECOVERY_INSTRUCTIONS: &str = "\
Review the saved history, including the completed tool results, and continue the unfinished work.
Do not repeat side effects that already completed.
If continuing is no longer needed or is unsafe, say so briefly and stop.";

/// Formats the input of a Turn that recovers a failed one.
///
/// Tools whose result is unknown are named so the agent checks their effect
/// before acting again.
pub(crate) fn format_turn_recovery_input(
    class: FailureClass,
    attempt: u32,
    unknown_tools: &[String],
) -> String {
    let reason = match class {
        FailureClass::Transient => "the model provider failed temporarily",
        FailureClass::Malformed => "the model returned a response that could not be used",
        FailureClass::Interrupted => "the runtime stopped before the turn finished",
        FailureClass::Permanent => "the turn failed",
    };
    let mut input = format!(
        "The previous turn ended without a final response because {reason}.\n\
         This is automatic recovery attempt {attempt}.\n\
         {RECOVERY_INSTRUCTIONS}"
    );
    if !unknown_tools.is_empty() {
        input.push_str(&format!(
            "\nThe result of these tool calls is unknown: {}. Check their effect before acting again.",
            unknown_tools.join(", ")
        ));
    }
    input
}

fn format_current_time_at(received_at: &str, timezone: &str) -> String {
    use chrono::{DateTime, Datelike, Utc};
    use chrono_tz::Tz;

    let tz: Tz = timezone.parse().unwrap_or(chrono_tz::UTC);
    let time = DateTime::parse_from_rfc3339(received_at)
        .map(|value| value.with_timezone(&tz))
        .unwrap_or_else(|_| Utc::now().with_timezone(&tz));
    let weekday = match time.weekday().number_from_monday() {
        1 => "Mon",
        2 => "Tue",
        3 => "Wed",
        4 => "Thu",
        5 => "Fri",
        6 => "Sat",
        7 => "Sun",
        _ => "???",
    };
    format!(
        "{} ({}) {} {}",
        time.format("%Y-%m-%d"),
        weekday,
        time.format("%H:%M:%S"),
        tz,
    )
}

pub(crate) fn format_tool_result(
    tool_call: &ToolCall,
    result: &crate::tools::ToolResult,
) -> String {
    let mut payload = serde_json::json!({
        "tool": tool_call.name,
        "status": if result.is_error { "error" } else { "success" },
        "result": &result.content,
    });
    if let Some(details) = &result.details {
        payload["details"] = details.clone();
    }
    if !result.attachments.is_empty() {
        payload["attachments"] = serde_json::json!(&result.attachments);
    }
    payload.to_string()
}

/// Extracts the human-facing result text from a structured tool result payload.
///
/// Falls back to the raw string when the payload is not JSON or lacks a string
/// `result` field.
pub fn extract_tool_result_text(payload: &str) -> String {
    serde_json::from_str::<serde_json::Value>(payload)
        .ok()
        .and_then(|value| {
            value
                .get("result")
                .and_then(|r| r.as_str())
                .map(String::from)
        })
        .unwrap_or_else(|| payload.to_string())
}

pub(crate) fn tool_message_content(
    payload: &str,
    result: &crate::tools::ToolResult,
) -> egopulse_core::messages::MessageContent {
    match &result.llm_content {
        egopulse_core::messages::MessageContent::Text(_) => {
            egopulse_core::messages::MessageContent::text(payload)
        }
        egopulse_core::messages::MessageContent::Parts(parts) => {
            let mut content = Vec::with_capacity(parts.len() + 1);
            content.push(egopulse_core::messages::MessageContentPart::InputText {
                text: payload.to_string(),
            });
            content.extend(parts.iter().filter_map(|part| match part {
                egopulse_core::messages::MessageContentPart::InputText { .. } => None,
                egopulse_core::messages::MessageContentPart::InputImage { image_url, detail } => {
                    Some(egopulse_core::messages::MessageContentPart::InputImage {
                        image_url: image_url.clone(),
                        detail: detail.clone(),
                    })
                }
            }));
            egopulse_core::messages::MessageContent::parts(content)
        }
    }
}

pub(crate) fn summarize_tool_calls_with_content(content: &str, tool_calls: &[ToolCall]) -> String {
    let names = tool_calls
        .iter()
        .map(|tool_call| tool_call.name.as_str())
        .collect::<Vec<_>>();
    if content.trim().is_empty() {
        format!("{TOOL_CALL_PREFIX}{}", names.join(", "))
    } else {
        format!("{} {TOOL_CALL_PREFIX}{}", content.trim(), names.join(", "))
    }
}

pub(crate) fn message_to_text(message: &Message) -> String {
    if message.tool_call_id.is_some() {
        return render_tool_message_text(message, true);
    }

    render_message_with_tool_calls(
        format_content_for_display(message, should_strip_thinking_for_role(&message.role)),
        &message.tool_calls,
    )
}

pub(crate) fn is_tool_error_message(message: &Message) -> bool {
    tool_result_has_status(message, "error")
}

/// Returns `true` only when the tool result explicitly reports success.
///
/// A missing or malformed status is not success: compaction uses this to avoid
/// listing a file as modified when the corresponding tool never changed it.
pub(crate) fn is_tool_result_success(message: &Message) -> bool {
    tool_result_has_status(message, "success")
}

fn tool_result_has_status(message: &Message, expected: &str) -> bool {
    let Some(payload) = tool_result_payload(message) else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(payload)
        .ok()
        .is_some_and(|value| {
            value.get("status").and_then(|status| status.as_str()) == Some(expected)
        })
}

pub(crate) fn tool_result_body(payload: &str) -> String {
    serde_json::from_str::<serde_json::Value>(payload)
        .ok()
        .and_then(|value| {
            value
                .get("result")
                .and_then(|result| result.as_str())
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| payload.to_string())
}

pub(crate) fn sanitize_assistant_response_text(content: &str) -> String {
    strip_thinking(content.trim())
}

pub(crate) fn should_strip_thinking_for_role(role: &str) -> bool {
    matches!(role, "assistant" | "tool")
}

pub(crate) fn message_to_archive_text(message: &Message) -> String {
    if message.tool_call_id.is_some() {
        return render_tool_message_text(message, false);
    }

    render_message_with_tool_calls(
        format_content_for_archive(message, should_strip_thinking_for_role(&message.role)),
        &message.tool_calls,
    )
}

fn render_tool_message_text(message: &Message, truncate: bool) -> String {
    let payload = tool_result_payload(message).unwrap_or_default();
    let body = render_tool_body(payload, truncate);
    format!("{}{body}", tool_message_prefix(message))
}

fn render_tool_body(payload: &str, truncate: bool) -> String {
    if truncate {
        return egopulse_core::util::text::truncate_by_chars(
            &strip_thinking(&tool_result_body(payload)),
            MAX_TOOL_RESULT_TEXT_CHARS,
        );
    }

    strip_thinking(payload)
}

const TOOL_CALL_PREFIX: &str = "[tool_call] ";
const TOOL_RESULT_PREFIX: &str = "[tool_result]: ";
const TOOL_ERROR_PREFIX: &str = "[tool_error]: ";

/// Returns `true` when `content` is a tool preview message persisted for
/// text-only channels (`[tool_call] {name}`, `[tool_result]: ...`, or
/// `[tool_error]: ...`).
///
/// These previews are emitted by `summarize_tool_calls_with_content` and
/// `render_tool_message_text`. Structured UIs that render tool results from
/// the `tool_calls` table can use this to skip the duplicate preview.
pub fn is_tool_preview_message(content: &str) -> bool {
    content.starts_with(TOOL_CALL_PREFIX)
        || content.starts_with(TOOL_RESULT_PREFIX)
        || content.starts_with(TOOL_ERROR_PREFIX)
}

/// Returns the narration part of a persisted tool-call preview.
///
/// Previews are stored as `{narration} [tool_call] {names}` (or the bare
/// `[tool_call] {names}` form when the model emitted no narration).
/// Structured UIs render the tool calls from the `tool_calls` table, so the
/// history projection shows only the narration — the same text the client
/// streamed live under this message id. Content without the marker is
/// returned unchanged.
pub fn tool_preview_narration(content: &str) -> &str {
    const MARKER: &str = " [tool_call] ";
    match content.rfind(MARKER) {
        Some(index) => content[..index].trim_end(),
        None => content,
    }
}

fn tool_message_prefix(message: &Message) -> &'static str {
    if is_tool_error_message(message) {
        TOOL_ERROR_PREFIX
    } else {
        TOOL_RESULT_PREFIX
    }
}

fn render_message_with_tool_calls(content: String, tool_calls: &[ToolCall]) -> String {
    let mut parts = Vec::new();
    if !content.trim().is_empty() {
        parts.push(content);
    }
    for tool_call in tool_calls {
        parts.push(format!(
            "[tool_use: {}({})]",
            tool_call.name, tool_call.arguments
        ));
    }
    parts.join("\n")
}

fn format_content_for_display(message: &Message, should_strip: bool) -> String {
    format_message_content(&message.content, should_strip, false)
}

fn format_content_for_archive(message: &Message, should_strip: bool) -> String {
    format_message_content(&message.content, should_strip, true)
}

fn format_message_content(
    content: &MessageContent,
    should_strip: bool,
    include_image_payload: bool,
) -> String {
    match content {
        MessageContent::Text(text) => sanitize_message_text(text, should_strip),
        MessageContent::Parts(parts) => parts
            .iter()
            .filter_map(|part| format_message_part(part, should_strip, include_image_payload))
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn format_message_part(
    part: &MessageContentPart,
    should_strip: bool,
    include_image_payload: bool,
) -> Option<String> {
    match part {
        MessageContentPart::InputText { text } => {
            let text = sanitize_message_text(text, should_strip);
            (!text.is_empty()).then_some(text)
        }
        MessageContentPart::InputImage { image_url, detail } => {
            Some(match (include_image_payload, detail) {
                (false, _) => "[image]".to_string(),
                (true, Some(detail)) => format!("[image: {image_url} detail={detail}]"),
                (true, None) => format!("[image: {image_url}]"),
            })
        }
    }
}

fn sanitize_message_text(text: &str, should_strip: bool) -> String {
    if should_strip {
        strip_thinking(text)
    } else {
        text.to_string()
    }
}

pub(crate) fn tool_result_payload(message: &Message) -> Option<&str> {
    match &message.content {
        egopulse_core::messages::MessageContent::Text(text) => Some(text.as_str()),
        egopulse_core::messages::MessageContent::Parts(parts) => {
            parts.iter().find_map(|part| match part {
                egopulse_core::messages::MessageContentPart::InputText { text } => {
                    Some(text.as_str())
                }
                egopulse_core::messages::MessageContentPart::InputImage { .. } => None,
            })
        }
    }
}

/// `<think`>`...`</think`>` や `<thought`>`...`</thought`>` などの
/// thinking タグブロックをモデル出力から除去する。
pub(crate) fn strip_thinking(text: &str) -> String {
    fn strip_tag_blocks(input: &str, open: &str, close: &str) -> String {
        let mut result = String::with_capacity(input.len());
        let mut rest = input;
        while let Some(start) = rest.find(open) {
            result.push_str(&rest[..start]);
            if let Some(end) = rest[start..].find(close) {
                rest = &rest[start + end + close.len()..];
            } else {
                rest = "";
                break;
            }
        }
        result.push_str(rest);
        result
    }

    let no_think = strip_tag_blocks(text, "\u{3C}think\u{3E}", "\u{3C}/think\u{3E}");
    let no_thought = strip_tag_blocks(&no_think, "\u{3C}thought\u{3E}", "\u{3C}/thought\u{3E}");
    let no_thinking =
        strip_tag_blocks(&no_thought, "\u{3C}thinking\u{3E}", "\u{3C}/thinking\u{3E}");
    let no_reasoning = strip_tag_blocks(
        &no_thinking,
        "\u{3C}reasoning\u{3E}",
        "\u{3C}/reasoning\u{3E}",
    );
    no_reasoning.trim().to_string()
}

pub(crate) fn format_channel_log_message(msg: &StoredMessage) -> String {
    let sender = msg.sender_id.as_str();
    let recipient = msg.recipient_agent_id.as_deref().unwrap_or("-");

    format!(
        "[room-event kind={} sender={} recipient={} sender-kind={}]\n{}",
        msg.message_kind, sender, recipient, msg.sender_kind, msg.content
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_loop::test_support::tool_result_message;

    use egopulse_core::messages::{Message, MessageContent, MessageContentPart, ToolCall};

    #[test]
    fn direct_input_uses_the_durable_acceptance_time_and_timezone() {
        let formatted = format_direct_input("follow-up", "2026-08-28T12:34:56Z", "Asia/Tokyo");

        assert_eq!(
            formatted,
            "<direct-input>\n[Current time: 2026-08-28 (Fri) 21:34:56 Asia/Tokyo]\nfollow-up\n</direct-input>"
        );
    }

    #[test]
    fn format_tool_result_includes_delivered_attachments() {
        // Arrange
        let call = ToolCall {
            id: "call-audio".to_string(),
            name: "send_attachment".to_string(),
            arguments: serde_json::json!({"attachment_path": "reply.mp3"}),
            invalid_arguments: None,
        };
        let result = crate::tools::ToolResult::success("Attachment sent successfully".to_string())
            .with_attachments(vec![egopulse_core::attachment::AttachmentInfo {
                id: "00000000-0000-4000-8000-000000000000.mp3".to_string(),
                filename: "reply.mp3".to_string(),
                content_type: "audio/mpeg".to_string(),
                size_bytes: 1234,
            }]);

        // Act
        let payload = format_tool_result(&call, &result);

        // Assert
        let parsed: serde_json::Value = serde_json::from_str(&payload).expect("payload");
        assert_eq!(parsed["attachments"][0]["filename"], "reply.mp3");
        assert_eq!(parsed["attachments"][0]["content_type"], "audio/mpeg");
    }

    #[test]
    fn message_to_text_preserves_plain_text() {
        let message = Message::text("assistant", "hello world");

        assert_eq!(message_to_text(&message), "hello world");
    }

    #[test]
    fn message_to_text_strips_hidden_reasoning_from_text() {
        let message = Message::text("assistant", "hello <thought>secret</thought> world");

        assert_eq!(message_to_text(&message), "hello  world");
    }

    #[test]
    fn message_to_text_preserves_user_literal_thinking_tags() {
        let message = Message::text("user", "hello <think>literal</think> world");

        assert_eq!(
            message_to_text(&message),
            "hello <think>literal</think> world"
        );
    }

    #[test]
    fn message_to_text_renders_multimodal_images() {
        let message = Message {
            role: "user".to_string(),
            content: MessageContent::parts(vec![
                MessageContentPart::InputText {
                    text: "hello".to_string(),
                },
                MessageContentPart::InputImage {
                    image_url: "data:image/png;base64,abc".to_string(),
                    detail: None,
                },
            ]),
            reasoning_content: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            finish_reason: None,
        };

        assert_eq!(message_to_text(&message), "hello\n[image]");
    }

    #[test]
    fn message_to_text_strips_hidden_reasoning_from_input_text_and_tool_results() {
        let message = Message {
            role: "tool".to_string(),
            content: MessageContent::parts(vec![MessageContentPart::InputText {
                text: "prefix <think>secret</think> suffix".to_string(),
            }]),
            reasoning_content: None,
            tool_calls: Vec::new(),
            tool_call_id: Some("call-1".to_string()),
            finish_reason: None,
        };

        assert_eq!(message_to_text(&message), "[tool_result]: prefix  suffix");
    }

    #[test]
    fn message_to_text_renders_tool_use() {
        let message = Message {
            role: "assistant".to_string(),
            content: MessageContent::text(""),
            reasoning_content: None,
            tool_calls: vec![ToolCall {
                id: "call-1".to_string(),
                name: "search".to_string(),
                arguments: serde_json::json!({"query": "egopulse"}),
                invalid_arguments: None,
            }],
            tool_call_id: None,
            finish_reason: None,
        };

        assert_eq!(
            message_to_text(&message),
            "[tool_use: search({\"query\":\"egopulse\"})]"
        );
    }

    #[test]
    fn message_to_text_renders_tool_result() {
        let message = tool_result_message("success", "all good");

        assert_eq!(message_to_text(&message), "[tool_result]: all good");
    }

    #[test]
    fn message_to_text_renders_tool_error() {
        let message = tool_result_message("error", "something went wrong");

        assert_eq!(
            message_to_text(&message),
            "[tool_error]: something went wrong"
        );
    }

    #[test]
    fn message_to_text_truncates_tool_result_to_200_chars() {
        let result = "あ".repeat(260);
        let message = tool_result_message("success", &result);
        let rendered = message_to_text(&message);
        let prefix = "[tool_result]: ";
        assert!(rendered.starts_with(prefix));

        let body = &rendered[prefix.len()..];
        assert!(body.ends_with("..."));
        assert_eq!(body.chars().count(), 200);
        assert_eq!(body[..body.len() - 3].chars().count(), 197);
    }

    #[test]
    fn message_to_archive_text_preserves_full_tool_payload() {
        let result = "a".repeat(260);
        let message = tool_result_message("success", &result);

        let rendered = message_to_archive_text(&message);
        assert!(rendered.starts_with("[tool_result]: "));
        assert!(rendered.contains(&result));
        assert!(!rendered.contains("..."));
    }

    #[test]
    fn message_to_archive_text_renders_full_image_and_text_content() {
        let message = Message {
            role: "assistant".to_string(),
            content: MessageContent::parts(vec![
                MessageContentPart::InputText {
                    text: "hello <thinking>internal</thinking> world".to_string(),
                },
                MessageContentPart::InputImage {
                    image_url: "data:image/png;base64,abc".to_string(),
                    detail: Some("high".to_string()),
                },
            ]),
            reasoning_content: None,
            tool_calls: vec![ToolCall {
                id: "call-1".to_string(),
                name: "search".to_string(),
                arguments: serde_json::json!({"query": "egopulse"}),
                invalid_arguments: None,
            }],
            tool_call_id: None,
            finish_reason: None,
        };

        assert_eq!(
            message_to_archive_text(&message),
            "hello  world\n[image: data:image/png;base64,abc detail=high]\n[tool_use: search({\"query\":\"egopulse\"})]"
        );
    }

    #[test]
    fn message_to_archive_text_preserves_user_literal_thinking_tags() {
        let message = Message::text("user", "hello <thought>literal</thought> world");

        assert_eq!(
            message_to_archive_text(&message),
            "hello <thought>literal</thought> world"
        );
    }

    #[test]
    fn message_to_text_falls_back_to_raw_payload_when_result_is_missing() {
        let message = Message {
            role: "tool".to_string(),
            content: MessageContent::text(r#"{"tool":"read","status":"success"}"#),
            reasoning_content: None,
            tool_calls: Vec::new(),
            tool_call_id: Some("call-1".to_string()),
            finish_reason: None,
        };

        assert_eq!(
            message_to_text(&message),
            r#"[tool_result]: {"tool":"read","status":"success"}"#
        );
    }

    #[test]
    fn strip_thinking_removes_thinking_tags() {
        assert_eq!(strip_thinking("hello world"), "hello world");
        assert_eq!(
            strip_thinking("<thought>internal</thought>visible"),
            "visible"
        );
        assert_eq!(strip_thinking("<thinking>deep</thinking>result"), "result");
        assert_eq!(
            strip_thinking("<reasoning>logic</reasoning>output"),
            "output"
        );
        assert_eq!(
            strip_thinking("<thought>a</thought><thinking>b</thinking>final"),
            "final"
        );
    }

    #[test]
    fn format_channel_log_message_user() {
        let msg = StoredMessage::user(1, "Alice".to_string(), "hello".to_string());
        assert_eq!(
            format_channel_log_message(&msg),
            "[room-event kind=message sender=Alice recipient=- sender-kind=user]\nhello"
        );
    }

    #[test]
    fn format_channel_log_message_assistant() {
        let msg = StoredMessage::assistant(1, "lyre".to_string(), "response".to_string());
        assert_eq!(
            format_channel_log_message(&msg),
            "[room-event kind=message sender=lyre recipient=- sender-kind=assistant]\nresponse"
        );
    }

    #[test]
    fn format_channel_log_message_system() {
        let msg = StoredMessage::system(1, "boot complete".to_string());
        assert_eq!(
            format_channel_log_message(&msg),
            "[room-event kind=message sender=system recipient=- sender-kind=system]\nboot complete"
        );
    }

    #[test]
    fn format_channel_log_message_tool() {
        let msg = StoredMessage::tool(
            1,
            "lyre".to_string(),
            "vega".to_string(),
            "sent".to_string(),
        );
        assert_eq!(
            format_channel_log_message(&msg),
            "[room-event kind=message sender=lyre recipient=vega sender-kind=tool]\nsent"
        );
    }

    #[test]
    fn is_tool_preview_message_detects_generated_prefixes() {
        assert!(is_tool_preview_message("[tool_call] read"));
        assert!(is_tool_preview_message("[tool_result]: done"));
        assert!(is_tool_preview_message("[tool_error]: boom"));
    }

    #[test]
    fn is_tool_preview_message_rejects_other_messages() {
        assert!(!is_tool_preview_message(
            "ファイルを読みます [tool_call] read"
        ));
        assert!(!is_tool_preview_message("regular assistant text"));
        assert!(!is_tool_preview_message(""));
    }

    #[test]
    fn tool_preview_narration_strips_the_call_suffix() {
        assert_eq!(
            tool_preview_narration("ファイルを読みます [tool_call] read"),
            "ファイルを読みます"
        );
        assert_eq!(
            tool_preview_narration("checking [tool_call] read, shell"),
            "checking"
        );
        // Bare previews and unrelated text pass through; bare ones are
        // skipped by the projection before this helper runs.
        assert_eq!(
            tool_preview_narration("[tool_call] read"),
            "[tool_call] read"
        );
        assert_eq!(
            tool_preview_narration("regular assistant text"),
            "regular assistant text"
        );
        assert_eq!(tool_preview_narration(""), "");
    }

    #[test]
    fn turn_recovery_input_names_tools_with_unknown_results() {
        // Act
        let input = format_turn_recovery_input(
            FailureClass::Interrupted,
            2,
            &["shell".to_string(), "write".to_string()],
        );

        // Assert
        assert_eq!(
            input,
            format!(
                "The previous turn ended without a final response because the runtime stopped before the turn finished.\n\
                 This is automatic recovery attempt 2.\n\
                 {RECOVERY_INSTRUCTIONS}\n\
                 The result of these tool calls is unknown: shell, write. Check their effect before acting again."
            )
        );
    }

    #[test]
    fn turn_recovery_input_omits_unknown_tools_when_every_result_is_known() {
        // Act
        let input = format_turn_recovery_input(FailureClass::Transient, 3, &[]);

        // Assert
        assert!(input.ends_with(RECOVERY_INSTRUCTIONS));
        assert!(!input.contains("unknown"));
    }

    #[test]
    fn extract_tool_result_text_unwraps_json_and_preserves_plain_text() {
        // Act & Assert
        assert_eq!(
            extract_tool_result_text(r#"{"tool":"read","status":"success","result":"file body"}"#),
            "file body"
        );
        assert_eq!(
            extract_tool_result_text(r#"{"tool":"read","status":"success"}"#),
            r#"{"tool":"read","status":"success"}"#
        );
        assert_eq!(extract_tool_result_text("plain text"), "plain text");
    }
}
