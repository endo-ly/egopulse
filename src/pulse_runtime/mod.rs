//! Pulse runtime: activation runner, output delivery, scheduler, and capsule.

pub(crate) mod capsule;
pub(crate) mod output;
pub(crate) mod runner;
pub(crate) mod scheduler;

use std::sync::Arc;

use crate::agent_loop::TurnDependencies;
use crate::config::ConfigManager;
use crate::conversation::ConversationEventBus;
use crate::ports::channel::ChannelDirectory;
use crate::storage::Database;
use crate::tools::ToolRegistry;
use crate::turn::ActiveTurnTracker;
use crate::turn::TurnContext;

/// Narrow dependency surface used by Pulse runtime components.
pub(crate) trait PulseContext: Send + Sync {
    fn db(&self) -> &Arc<Database>;
    fn db_for(&self, scope: crate::conversation::ConversationScope) -> Arc<Database>;
    fn config_manager(&self) -> &Arc<ConfigManager>;
    fn channels(&self) -> Arc<dyn ChannelDirectory>;
    fn active_turns(&self) -> &Arc<ActiveTurnTracker>;
    fn tools(&self) -> &Arc<ToolRegistry>;
    fn conversation_events(&self) -> &Arc<ConversationEventBus>;
    fn turn_dependencies(&self) -> TurnDependencies;
}

/// Concrete context assembled by the composition root.
pub(crate) struct PulseDeps {
    turn: Arc<TurnContext>,
}

impl PulseDeps {
    pub(crate) fn new(turn: Arc<TurnContext>) -> Self {
        Self { turn }
    }
}

impl PulseContext for PulseDeps {
    fn db(&self) -> &Arc<Database> {
        &self.turn.db
    }

    fn db_for(&self, scope: crate::conversation::ConversationScope) -> Arc<Database> {
        self.turn.db_for(scope)
    }

    fn config_manager(&self) -> &Arc<ConfigManager> {
        &self.turn.config_manager
    }

    fn channels(&self) -> Arc<dyn ChannelDirectory> {
        Arc::clone(&self.turn.channels)
    }

    fn active_turns(&self) -> &Arc<ActiveTurnTracker> {
        &self.turn.active_turns
    }

    fn tools(&self) -> &Arc<ToolRegistry> {
        &self.turn.tools
    }

    fn conversation_events(&self) -> &Arc<ConversationEventBus> {
        &self.turn.conversation_events
    }

    fn turn_dependencies(&self) -> TurnDependencies {
        self.turn.turn_dependencies()
    }
}

#[cfg(test)]
mod test_support {
    use super::*;

    impl PulseContext for crate::runtime::AppState {
        fn db(&self) -> &Arc<Database> {
            &self.db
        }

        fn db_for(&self, scope: crate::conversation::ConversationScope) -> Arc<Database> {
            crate::runtime::AppState::db_for(self, scope)
        }

        fn config_manager(&self) -> &Arc<ConfigManager> {
            &self.config_manager
        }

        fn channels(&self) -> Arc<dyn ChannelDirectory> {
            self.channels.clone()
        }

        fn active_turns(&self) -> &Arc<ActiveTurnTracker> {
            &self.active_turns
        }

        fn tools(&self) -> &Arc<ToolRegistry> {
            &self.tools
        }

        fn conversation_events(&self) -> &Arc<ConversationEventBus> {
            &self.conversation_events
        }

        fn turn_dependencies(&self) -> TurnDependencies {
            crate::runtime::AppState::turn_dependencies(self)
        }
    }
}
