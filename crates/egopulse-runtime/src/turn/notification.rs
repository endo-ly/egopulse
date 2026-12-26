//! Publication of user-visible notification events from persisted outcomes.

use egopulse_core::conversation::{
    ConversationScope, NotificationEvent, NotificationEventBus, NotificationKind,
};
use egopulse_storage::storage::{TurnRunState, TurnTerminalTransition};

/// Persisted outcome that decides which notification is emitted.
pub(crate) enum NotificationFact {
    TurnTerminal(TurnTerminalTransition),
    Pulse { chat_id: i64, message_id: String },
}

impl From<TurnTerminalTransition> for NotificationFact {
    fn from(transition: TurnTerminalTransition) -> Self {
        Self::TurnTerminal(transition)
    }
}

/// Emits the notification for a persisted outcome.
///
/// Turn terminal facts map to the notification kind of their terminal state.
pub(crate) fn publish_notification(
    bus: &NotificationEventBus,
    scope: ConversationScope,
    fact: NotificationFact,
) {
    let (kind, chat_id, message_id) = match fact {
        NotificationFact::TurnTerminal(transition) => {
            let kind = match transition.state {
                TurnRunState::Completed => NotificationKind::TurnCompleted,
                TurnRunState::Failed | TurnRunState::Uncertain => NotificationKind::TurnFailed,
                TurnRunState::Accepted
                | TurnRunState::InputCommitted
                | TurnRunState::ModelPending
                | TurnRunState::ModelCompleted
                | TurnRunState::ToolsPending
                | TurnRunState::ToolsCompleted
                | TurnRunState::Cancelled => return,
            };
            (kind, transition.chat_id, transition.message_id)
        }
        NotificationFact::Pulse {
            chat_id,
            message_id,
        } => (NotificationKind::PulseNotify, chat_id, message_id),
    };
    bus.publish(NotificationEvent {
        kind,
        scope,
        chat_id,
        message_id,
    });
}
