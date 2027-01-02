//! Shared dependency context for the turn service.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

use crate::agent_loop::TurnServices;
use crate::agent_loop::prompt::SoulAgentsLoader;
use crate::llm::LlmProvider;
use crate::llm::calibration::UsageCalibrator;
use crate::speech::SpeechService;
use crate::tools::ToolRegistry;
use egopulse_core::assets::AssetStore;
use egopulse_core::config::{Config, ConfigManager};
use egopulse_core::conversation::{ConversationEventBus, ConversationScope, NotificationEventBus};
use egopulse_core::observability::status::RuntimeStatus;
use egopulse_core::ports::TurnSupervisor;
use egopulse_core::ports::channel::ChannelDirectory;
use egopulse_core::skills::SkillManager;
use egopulse_storage::memory::MemoryLoader;
use egopulse_storage::storage::Database;

use super::observer::TurnObserverRegistry;
use super::scheduler::{ActiveTurnTracker, TurnScheduler, TurnTracker};

/// Dependency bundle owned by the composition root and shared with the turn
/// service and its adapters.
#[derive(Clone)]
pub struct TurnContext {
    pub db: Arc<Database>,
    pub secret_db: Option<Arc<Database>>,
    pub config: Config,
    pub config_manager: Arc<ConfigManager>,
    pub config_path: Option<PathBuf>,
    pub llm_override: Option<Arc<dyn LlmProvider>>,
    pub llm_cache: Arc<Mutex<crate::llm::ProviderCache>>,
    pub tools: Arc<ToolRegistry>,
    pub skills: Arc<SkillManager>,
    pub soul_agents: Arc<SoulAgentsLoader>,
    pub memory_loader: Arc<MemoryLoader>,
    pub assets: Arc<AssetStore>,
    pub speech: Arc<SpeechService>,
    pub usage_calibrator: Arc<UsageCalibrator>,
    pub active_turns: Arc<ActiveTurnTracker>,
    pub conversation_events: Arc<ConversationEventBus>,
    pub notification_events: Arc<NotificationEventBus>,
    pub turn_scheduler: Arc<TurnScheduler>,
    /// Wakes the turn dispatcher before its next periodic scan.
    pub dispatcher_wake: Arc<Notify>,
    pub turn_tracker: Arc<TurnTracker>,
    pub turn_observers: Arc<TurnObserverRegistry>,
    pub runtime_status: Arc<RuntimeStatus>,
    pub channels: Arc<dyn ChannelDirectory>,
    pub supervisor: Arc<dyn TurnSupervisor>,
}

impl TurnContext {
    /// Returns a shared handle to this context from an existing `Arc`.
    pub fn shared(self: &Arc<Self>) -> Arc<Self> {
        Arc::clone(self)
    }

    /// Returns an owned handle to the appropriate database for `scope`.
    ///
    /// # Panics
    ///
    /// Panics if `scope` is `Secret` but `secret_db` was not initialized.
    pub fn db_for(&self, scope: ConversationScope) -> Arc<Database> {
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
    pub fn scoped_databases(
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
    pub fn turn_services(&self) -> TurnServices {
        TurnServices {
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
            notification_events: Arc::clone(&self.notification_events),
        }
    }
}

#[cfg(test)]
mod tests {
    use egopulse_core::test_support::test_config;

    use super::*;
    use crate::test_support::build_sleep_state;

    fn context(state_root: &tempfile::TempDir) -> TurnContext {
        let config = test_config(state_root.path().to_str().expect("utf8 path"));
        build_sleep_state(config, None)
    }

    #[test]
    fn each_scope_is_routed_to_its_own_database() {
        // Arrange
        let root = tempfile::tempdir().expect("tempdir");
        let mut context = context(&root);
        let secret_db = Arc::new(
            egopulse_storage::test_support::open_secret_database(&root.path().join("secret.db"))
                .expect("secret db"),
        );
        context.secret_db = Some(Arc::clone(&secret_db));

        // Act
        let normal = context.db_for(ConversationScope::Normal);
        let secret = context.db_for(ConversationScope::Secret);

        // Assert
        assert!(Arc::ptr_eq(&normal, &context.db));
        assert!(Arc::ptr_eq(&secret, &secret_db));
    }

    #[test]
    #[should_panic(expected = "secret db required but not initialized")]
    fn secret_scope_never_falls_back_to_the_normal_database() {
        let root = tempfile::tempdir().expect("tempdir");

        context(&root).db_for(ConversationScope::Secret);
    }
}
