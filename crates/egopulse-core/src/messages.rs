//! Shared chat message and tool-call DTOs used across the agent loop, tools,
//! LLM providers, and channel adapters.

use serde::{Deserialize, Serialize};

/// A single tool call requested by the LLM.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
    /// Parse error when the provider sent arguments that are not valid JSON.
    ///
    /// `arguments` is `{}` in that case. The call is reported back to the
    /// model as a tool error instead of being executed, and this marker is not
    /// persisted.
    #[serde(skip)]
    pub invalid_arguments: Option<String>,
}

/// Tool definition passed to the LLM for function calling.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// Role of a chat message sent to or received from an LLM provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
}

impl MessageRole {
    /// Stable wire and display name for the role.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

impl std::fmt::Display for MessageRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Chat message in a conversation.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Message {
    pub role: MessageRole,
    pub content: MessageContent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Why an assistant message ended before the model chose to stop.
    ///
    /// The field is persisted with the session message and never sent to the
    /// provider: request translation reads the content and tool calls only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<TruncationReason>,
}

/// Message content: either plain text or multimodal parts.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Parts(Vec<MessageContentPart>),
}

/// A single part of a multimodal message.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type")]
#[allow(clippy::enum_variant_names)]
pub enum MessageContentPart {
    #[serde(rename = "input_text")]
    Text { text: String },
    #[serde(rename = "input_image")]
    Image {
        image_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
}

impl Default for MessageContent {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

impl MessageContent {
    /// Wrap plain text into `MessageContent::Text`.
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }

    /// Wrap multimodal parts into `MessageContent::Parts`.
    pub fn parts(parts: Vec<MessageContentPart>) -> Self {
        Self::Parts(parts)
    }

    /// Returns `true` if the content includes at least one image part.
    pub fn is_multimodal(&self) -> bool {
        matches!(self, Self::Parts(parts) if parts.iter().any(|part| matches!(part, MessageContentPart::Image { .. })))
    }

    /// Extract all text, discarding images (lossy conversion).
    pub fn as_text_lossy(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Parts(parts) => parts
                .iter()
                .filter_map(|part| match part {
                    MessageContentPart::Text { text } => Some(text.clone()),
                    MessageContentPart::Image { .. } => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    /// Returns `true` if there is no textual content after trimming.
    pub fn is_empty_textual(&self) -> bool {
        self.as_text_lossy().trim().is_empty()
    }
}

impl Message {
    /// Create a plain-text message with the given role.
    pub fn text(role: MessageRole, content: impl Into<String>) -> Self {
        Self {
            role,
            content: MessageContent::text(content),
            reasoning_content: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            finish_reason: None,
        }
    }

    /// Create a plain-text system message.
    pub fn system(content: impl Into<String>) -> Self {
        Self::text(MessageRole::System, content)
    }

    /// Create a plain-text user message.
    pub fn user(content: impl Into<String>) -> Self {
        Self::text(MessageRole::User, content)
    }

    /// Create a plain-text assistant message.
    pub fn assistant(content: impl Into<String>) -> Self {
        Self::text(MessageRole::Assistant, content)
    }

    /// Create a plain-text tool result message.
    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        let mut message = Self::text(MessageRole::Tool, content);
        message.tool_call_id = Some(tool_call_id.into());
        message
    }
}

/// Why a provider stopped a generation before the model chose to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TruncationReason {
    /// The generation reached the requested (or context-clamped) output limit.
    MaxOutputTokens,
}

impl TruncationReason {
    /// Stable text used in errors and logs.
    pub fn as_str(self) -> &'static str {
        "max_output_tokens"
    }

    /// Parses the persisted form; unknown values read as "no reason".
    pub fn from_stored(value: &str) -> Option<Self> {
        match value {
            "max_output_tokens" => Some(Self::MaxOutputTokens),
            _ => None,
        }
    }

    /// Text shown next to a truncated answer on text-only channels.
    pub fn notice(self) -> &'static str {
        "The response stopped at the output limit, so it may be incomplete."
    }
}

#[cfg(test)]
mod tests {
    use super::{Message, MessageRole};

    #[test]
    fn roles_serialize_as_lowercase_wire_names() {
        for (role, expected) in [
            (MessageRole::System, "\"system\""),
            (MessageRole::User, "\"user\""),
            (MessageRole::Assistant, "\"assistant\""),
            (MessageRole::Tool, "\"tool\""),
        ] {
            assert_eq!(
                serde_json::to_string(&role).expect("serialize role"),
                expected
            );
            assert_eq!(role.as_str(), expected.trim_matches('"'));
            assert_eq!(role.to_string(), expected.trim_matches('"'));
        }
    }

    #[test]
    fn constructors_set_role_and_tool_call_id() {
        assert_eq!(Message::system("s").role, MessageRole::System);
        assert_eq!(Message::user("u").role, MessageRole::User);
        assert_eq!(Message::assistant("a").role, MessageRole::Assistant);
        let tool = Message::tool("call-1", "result");
        assert_eq!(tool.role, MessageRole::Tool);
        assert_eq!(tool.tool_call_id.as_deref(), Some("call-1"));
    }
}
