//! Shared dependency context for the turn service.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::agent_loop::TurnDependencies;
use crate::agent_loop::prompt::SoulAgentsLoader;
use crate::assets::AssetStore;
use crate::config::{Config, ConfigManager};
use crate::conversation::{ConversationEventBus, ConversationScope};
use crate::llm::LlmProvider;
use crate::llm::calibration::UsageCalibrator;
use crate::memory::MemoryLoader;
use crate::observability::status::RuntimeStatus;
use crate::ports::TurnSupervisor;
use crate::ports::channel::ChannelDirectory;
use crate::skills::SkillManager;
use crate::storage::Database;
use crate::tools::ToolRegistry;

use super::observer::TurnObserverRegistry;
use super::scheduler::{ActiveTurnTracker, TurnScheduler, TurnTracker};

/// Dependency bundle owned by the composition root and shared with the turn
/// service and its adapters.
pub(crate) struct TurnContext {
    pub(crate) db: Arc<Database>,
    pub(crate) secret_db: Option<Arc<Database>>,
    pub(crate) config: Config,
    pub(crate) config_manager: Arc<ConfigManager>,
    pub(crate) config_path: Option<PathBuf>,
    pub(crate) llm_override: Option<Arc<dyn LlmProvider>>,
    pub(crate) llm_cache: Arc<Mutex<crate::llm::ProviderCache>>,
    pub(crate) tools: Arc<ToolRegistry>,
    pub(crate) skills: Arc<SkillManager>,
    pub(crate) soul_agents: Arc<SoulAgentsLoader>,
    pub(crate) memory_loader: Arc<MemoryLoader>,
    pub(crate) assets: Arc<AssetStore>,
    pub(crate) usage_calibrator: Arc<UsageCalibrator>,
    pub(crate) active_turns: Arc<ActiveTurnTracker>,
    pub(crate) conversation_events: Arc<ConversationEventBus>,
    pub(crate) turn_scheduler: Arc<TurnScheduler>,
    pub(crate) turn_tracker: Arc<TurnTracker>,
    pub(crate) turn_observers: Arc<TurnObserverRegistry>,
    pub(crate) runtime_status: Arc<RuntimeStatus>,
    pub(crate) channels: Arc<dyn ChannelDirectory>,
    pub(crate) supervisor: Arc<dyn TurnSupervisor>,
}

impl TurnContext {
    /// Returns an owned handle to the appropriate database for `scope`.
    ///
    /// # Panics
    ///
    /// Panics if `scope` is `Secret` but `secret_db` was not initialized.
    pub(crate) fn db_for(&self, scope: ConversationScope) -> Arc<Database> {
        match scope {
            ConversationScope::Normal => Arc::clone(&self.db),
            ConversationScope::Secret => Arc::clone(
                self.secret_db
                    .as_ref()
                    .expect("secret db required but not initialized"),
            ),
        }
    }

    /// Returns every initialized conversation scope with its database handle.
    pub(crate) fn scoped_databases(
        &self,
    ) -> impl Iterator<Item = (ConversationScope, Arc<Database>)> + '_ {
        std::iter::once((ConversationScope::Normal, Arc::clone(&self.db))).chain(
            self.secret_db
                .iter()
                .map(|db| (ConversationScope::Secret, Arc::clone(db))),
        )
    }

    /// Returns the current validated configuration snapshot.
    pub(crate) fn current_config(&self) -> Arc<Config> {
        Arc::new(self.config_manager.current_blocking().config.clone())
    }

    /// Builds the narrow dependency bundle consumed by agent-loop turns.
    pub(crate) fn turn_dependencies(&self) -> TurnDependencies {
        TurnDependencies {
            db: Arc::clone(&self.db),
            secret_db: self.secret_db.clone(),
            config_manager: Arc::clone(&self.config_manager),
            config_path: self.config_path.clone(),
            llm_override: self.llm_override.clone(),
            llm_cache: Arc::clone(&self.llm_cache),
            tools: Arc::clone(&self.tools),
            skills: Arc::clone(&self.skills),
            soul_agents: Arc::clone(&self.soul_agents),
            memory_loader: Arc::clone(&self.memory_loader),
            assets: Arc::clone(&self.assets),
            usage_calibrator: Arc::clone(&self.usage_calibrator),
            conversation_events: Arc::clone(&self.conversation_events),
        }
    }
}

#[cfg(test)]
mod test_support {
    use super::*;

    impl From<crate::runtime::AppState> for TurnContext {
        fn from(state: crate::runtime::AppState) -> Self {
            Self {
                db: state.db,
                secret_db: state.secret_db,
                config: state.config,
                config_manager: state.config_manager,
                config_path: state.config_path,
                llm_override: state.llm_override,
                llm_cache: state.llm_cache,
                tools: state.tools,
                skills: state.skills,
                soul_agents: state.soul_agents,
                memory_loader: state.memory_loader,
                assets: state.assets,
                usage_calibrator: state.usage_calibrator,
                active_turns: state.active_turns,
                conversation_events: state.conversation_events,
                turn_scheduler: state.turn_scheduler,
                turn_tracker: state.turn_tracker,
                turn_observers: state.turn_observers,
                runtime_status: state.runtime_status,
                channels: state.channels,
                supervisor: state.supervisor,
            }
        }
    }
}
