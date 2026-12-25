//! Web Push payload construction.

use serde::Serialize;

use egopulse_core::conversation::NotificationKind;
use egopulse_core::util::text::truncate_by_chars;

const EXCERPT_MAX_CHARS: usize = 200;
const TEST_TAG: &str = "push-test";

/// JSON payload delivered to the browser's Service Worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct PushPayload {
    pub(super) title: String,
    pub(super) body: String,
    pub(super) tag: String,
    pub(super) path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) chat_id: Option<i64>,
}

impl PushPayload {
    /// Builds the notification payload for a persisted conversation event.
    pub(super) fn notification(
        kind: NotificationKind,
        agent_id: &str,
        agent_name: &str,
        content: &str,
        show_preview: bool,
        chat_id: i64,
    ) -> Self {
        let (title, fallback_body) = match kind {
            NotificationKind::TurnCompleted => (agent_name.to_string(), "新しい応答があります"),
            NotificationKind::TurnFailed => {
                (format!("{agent_name} — 失敗"), "ターンが失敗しました")
            }
            NotificationKind::PulseNotify => {
                (format!("Pulse · {agent_name}"), "Pulseからの通知があります")
            }
        };
        let body = if show_preview {
            excerpt(content)
        } else {
            fallback_body.to_string()
        };
        Self {
            title,
            body,
            tag: format!("chat-{chat_id}"),
            path: format!("/agents/{agent_id}/chat/s/chat:{chat_id}"),
            chat_id: Some(chat_id),
        }
    }

    /// Builds the fixed payload used by the test-notification endpoint.
    pub(super) fn test_notification() -> Self {
        Self {
            title: "EgoPulse".to_string(),
            body: "通知のテストです".to_string(),
            tag: TEST_TAG.to_string(),
            path: "/config".to_string(),
            chat_id: None,
        }
    }
}

fn excerpt(content: &str) -> String {
    let normalized = content.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_by_chars(&normalized, EXCERPT_MAX_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_payload_uses_display_name_and_session_path() {
        // Arrange / Act
        let completed = PushPayload::notification(
            NotificationKind::TurnCompleted,
            "lyre",
            "Lyre",
            "ignored",
            false,
            42,
        );
        let failed = PushPayload::notification(
            NotificationKind::TurnFailed,
            "lyre",
            "Lyre",
            "ignored",
            false,
            42,
        );
        let pulse = PushPayload::notification(
            NotificationKind::PulseNotify,
            "lyre",
            "Lyre",
            "ignored",
            false,
            42,
        );

        // Assert
        assert_eq!(
            completed,
            PushPayload {
                title: "Lyre".to_string(),
                body: "新しい応答があります".to_string(),
                tag: "chat-42".to_string(),
                path: "/agents/lyre/chat/s/chat:42".to_string(),
                chat_id: Some(42),
            }
        );
        assert_eq!(failed.title, "Lyre — 失敗");
        assert_eq!(failed.body, "ターンが失敗しました");
        assert_eq!(pulse.title, "Pulse · Lyre");
        assert_eq!(pulse.body, "Pulseからの通知があります");
    }

    #[test]
    fn preview_collapses_whitespace_and_truncates_to_two_hundred_chars() {
        // Arrange
        let content = format!("  first\n\tsecond  {}\n", "あ".repeat(300));

        // Act
        let payload = PushPayload::notification(
            NotificationKind::TurnCompleted,
            "default",
            "Default",
            &content,
            true,
            7,
        );

        // Assert
        assert!(payload.body.starts_with("first second "));
        assert!(!payload.body.contains('\n'));
        assert!(!payload.body.contains('\t'));
        assert!(!payload.body.contains("  "));
        assert_eq!(payload.body.chars().count(), EXCERPT_MAX_CHARS);
        assert!(payload.body.ends_with("..."));
    }

    #[test]
    fn test_notification_has_no_chat_and_targets_config() {
        // Arrange / Act
        let payload = PushPayload::test_notification();

        // Assert
        assert_eq!(payload.chat_id, None);
        assert_eq!(payload.path, "/config");
        assert_eq!(payload.body, "通知のテストです");
        assert_eq!(payload.tag, TEST_TAG);
        assert_eq!(
            serde_json::to_value(&payload).expect("json"),
            serde_json::json!({
                "title": "EgoPulse",
                "body": "通知のテストです",
                "tag": "push-test",
                "path": "/config",
            })
        );
    }
}
