//! Shared conversation identity, surface context and the system events the
//! runtime writes into a conversation.

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

/// The storage boundary a conversation belongs to.
///
/// Determines which database and archive root are used for persistence.
/// `Normal` routes to the primary `egopulse.db`; `Secret` routes to the
/// isolated `secret.db` and `secret_groups` archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ConversationScope {
    /// Default scope — persists to `egopulse.db` and `runtime/groups`.
    Normal,
    /// Secret scope — persists to `secret.db` and `secret_groups` archive.
    Secret,
}

impl std::fmt::Display for ConversationScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Normal => write!(f, "normal"),
            Self::Secret => write!(f, "secret"),
        }
    }
}

/// Notification that a conversation changed durably.
///
/// Consumers use this to refresh their own view instead of polling. The event
/// carries identities only: message content stays in storage. Subscribers that
/// serve a specific scope must filter on `scope`; the bus does not enforce
/// visibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConversationChanged {
    pub scope: ConversationScope,
    pub chat_id: i64,
}

/// In-process fan-out for cloned events of type `T`.
///
/// A slow receiver detects dropped events through the lagged error returned by
/// the [`broadcast::Receiver`]; the bus does not buffer history or replay.
pub struct BroadcastEventBus<T> {
    sender: broadcast::Sender<T>,
}

impl<T: Clone> BroadcastEventBus<T> {
    /// Creates a bus with room for `capacity` unread events per subscriber.
    pub fn new(capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(capacity);
        Self { sender }
    }

    /// Publishes an event. Dropped when nobody is listening.
    pub fn publish(&self, event: T) {
        let _ = self.sender.send(event);
    }

    /// Subscribes to future events. Lagged receivers discover missed events
    /// from their next receive result.
    pub fn subscribe(&self) -> broadcast::Receiver<T> {
        self.sender.subscribe()
    }
}

impl<T: Clone> Default for BroadcastEventBus<T> {
    fn default() -> Self {
        Self::new(256)
    }
}

/// In-process fan-out for [`ConversationChanged`] notifications.
pub type ConversationEventBus = BroadcastEventBus<ConversationChanged>;

/// Meaning-level notification kinds emitted when a durable event completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationKind {
    TurnCompleted,
    TurnFailed,
    PulseNotify,
}

/// Notification that a user-visible event completed in a conversation.
///
/// Carries identities only: notification text is built from storage by the
/// consumer. The scope is part of the event so a consumer can discard secret
/// conversations before reading any content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotificationEvent {
    pub kind: NotificationKind,
    pub scope: ConversationScope,
    pub chat_id: i64,
    pub message_id: String,
}

/// In-process fan-out for [`NotificationEvent`] notifications.
pub type NotificationEventBus = BroadcastEventBus<NotificationEvent>;

/// Identifies the external conversation surface mapped to a persisted session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceContext {
    pub channel: String,
    pub surface_user: String,
    pub surface_thread: String,
    pub chat_type: String,
    pub agent_id: String,
    /// For multi-agent rooms: the Channel Log chat ID used for Shared Room Context injection.
    /// `None` for single-agent channels and DMs.
    pub channel_log_chat_id: Option<i64>,
    /// Current `agent_send` chain depth (0 for user-initiated turns).
    pub chain_depth: usize,
    /// Origin ID: UUID tracking all turns caused by a single human input.
    /// Empty string when origin tracking is not applicable (e.g. non-Discord channels).
    pub origin_id: String,
    /// Trace ID for observability: UUID correlating all log events within a single turn.
    /// Generated in `execute_scheduled_turn` and propagated through the turn lifecycle.
    pub trace_id: String,
    /// Storage scope for this conversation surface.
    pub scope: ConversationScope,
    /// Stable ingress identity used for idempotent Turn acceptance
    /// (`turn_runs.request_key`). Deduplicates re-delivered platform messages:
    /// the same `chat_id + request_key` maps to the same Turn instead of a
    /// duplicate. Each ingress derives it from a stable platform identifier
    /// (e.g. Discord `channel_id:message_id`); an empty value falls back to a
    /// fresh UUID at acceptance so distinct inputs never collide.
    pub request_key: String,
}

impl SurfaceContext {
    /// Creates a new `SurfaceContext` identifying the external conversation surface.
    pub fn new(
        channel: String,
        surface_user: String,
        surface_thread: String,
        chat_type: String,
        agent_id: String,
    ) -> Self {
        Self {
            channel,
            surface_user,
            surface_thread,
            chat_type,
            agent_id,
            channel_log_chat_id: None,
            chain_depth: 0,
            origin_id: String::new(),
            trace_id: String::new(),
            scope: ConversationScope::Normal,
            request_key: String::new(),
        }
    }

    /// Returns the stable session key for the current surface and agent.
    pub fn session_key(&self) -> String {
        if !self.agent_id.is_empty() {
            return format!(
                "{}:{}:agent:{}",
                self.channel, self.surface_thread, self.agent_id
            );
        }
        format!("{}:{}", self.channel, self.surface_thread)
    }

    /// Recovers the raw `surface_thread` from a stored session key.
    ///
    /// This is the inverse of [`Self::session_key`]: it strips the
    /// `{channel}:` prefix and the `:agent:{agent_id}` suffix so that a context
    /// rebuilt from a persisted `external_chat_id` maps back to the same
    /// session instead of nesting the key. Keys without the prefix or suffix
    /// are returned with only the parts that are present removed.
    pub fn surface_thread_from_session_key(
        channel: &str,
        session_key: &str,
        agent_id: &str,
    ) -> String {
        let thread = session_key
            .strip_prefix(channel)
            .and_then(|rest| rest.strip_prefix(':'))
            .unwrap_or(session_key);
        if agent_id.is_empty() {
            return thread.to_string();
        }
        thread
            .strip_suffix(&format!(":agent:{agent_id}"))
            .unwrap_or(thread)
            .to_string()
    }
}

/// Kind of a runtime event written into a conversation for the model.
///
/// System events are said by neither the user nor the agent. They are rendered
/// with a tag that keeps them distinguishable from direct input while they
/// reach the model in conversation order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemEventKind {
    /// A Turn ended without a final response.
    TurnFailure,
    /// A Pulse activation ended without a result.
    PulseFailure,
    /// A Turn that continues a failed one.
    TurnRecovery,
}

impl SystemEventKind {
    /// Renders `text` as model input for this event.
    pub fn render(self, text: &str) -> String {
        let kind = match self {
            Self::TurnFailure => "turn_failure",
            Self::PulseFailure => "pulse_failure",
            Self::TurnRecovery => "turn_recovery",
        };
        format!(
            "<system-event kind=\"{kind}\">\n{}\n</system-event>",
            text.trim()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_key_includes_agent_for_all_channels() {
        let ctx = SurfaceContext::new(
            "web".to_string(),
            "dev".to_string(),
            "session-1".to_string(),
            "web".to_string(),
            "vega".to_string(),
        );

        assert_eq!(ctx.session_key(), "web:session-1:agent:vega");
    }

    #[test]
    fn session_key_without_agent_uses_simple_format() {
        let ctx = SurfaceContext::new(
            "cli".to_string(),
            "user".to_string(),
            "mysession".to_string(),
            "cli".to_string(),
            "".to_string(),
        );

        assert_eq!(ctx.session_key(), "cli:mysession");
    }

    #[test]
    fn surface_thread_from_session_key_round_trips_agent_scoped_keys() {
        // Arrange
        let original = SurfaceContext::new(
            "discord".to_string(),
            "user".to_string(),
            "999".to_string(),
            "discord".to_string(),
            "vega".to_string(),
        );
        let stored_key = original.session_key();

        // Act
        let thread =
            SurfaceContext::surface_thread_from_session_key("discord", &stored_key, "vega");

        // Assert
        assert_eq!(thread, "999");
    }

    #[test]
    fn surface_thread_from_session_key_keeps_keys_without_prefix_or_suffix() {
        // Arrange
        let legacy_key = "1489661143982149763";

        // Act
        let thread = SurfaceContext::surface_thread_from_session_key("discord", legacy_key, "lyre");

        // Assert
        assert_eq!(thread, legacy_key);
    }

    #[test]
    fn surface_thread_from_session_key_handles_keys_without_agent() {
        // Arrange
        let stored_key = "cli:mysession";

        // Act
        let thread = SurfaceContext::surface_thread_from_session_key("cli", stored_key, "");

        // Assert
        assert_eq!(thread, "mysession");
    }

    #[test]
    fn system_event_wraps_text_with_its_kind() {
        // Act
        let rendered = SystemEventKind::TurnFailure.render("  LLM API rate limited.\n");

        // Assert
        assert_eq!(
            rendered,
            "<system-event kind=\"turn_failure\">\nLLM API rate limited.\n</system-event>"
        );
    }
}
