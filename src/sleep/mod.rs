//! Sleep batch execution and scheduling.

use std::sync::Arc;

use thiserror::Error;

use crate::agent_loop::TurnDependencies;
use crate::assets::AssetStore;
use crate::config::ConfigManager;
use crate::llm::LlmProvider;
use crate::memory::MemoryLoader;
use crate::storage::Database;
use crate::turn::ActiveTurnTracker;
use crate::turn::TurnContext;

pub(crate) mod scheduler;

mod episodic_renderer;
mod event_extraction;
mod event_rollup;
mod llm_call;
mod orchestrator;
mod prompt;
mod semantic_update;

#[derive(Debug, Error)]
pub enum SleepBatchError {
    #[error("already running for agent '{agent_id}'")]
    AlreadyRunning { agent_id: String },
    #[error(transparent)]
    Storage(#[from] crate::error::StorageError),
    #[error("internal error: {0}")]
    Internal(String),
    #[error("parse failed: {0}")]
    ParseFailed(String),
    #[error("context overflow for agent '{agent_id}'")]
    ContextOverflow { agent_id: String },
    #[error("I/O error: {0}")]
    Io(String),
    #[error("unsafe agent_id: {0}")]
    UnsafeAgentId(String),
    #[error("LLM error: {0}")]
    Llm(String),
    /// Memory publication failed but the candidate snapshot set is intact, so
    /// the run is intentionally left `running` (not failed) for a retry — by
    /// the scheduler on the next cycle, or by startup recovery. The caller
    /// observes this as an error, never as success.
    #[error("memory publication pending for run '{run_id}' (agent '{agent_id}'): {reason}")]
    PublicationPending {
        agent_id: String,
        run_id: String,
        reason: String,
    },
    /// Archiving/truncating a source session failed, so the run must NOT be
    /// finalized as `Success`. The run is intentionally left `running` so a
    /// retry converges to the same end state (already-archived sessions are
    /// skipped via a per-session `archive` checkpoint). The caller observes
    /// this as an error, never as success.
    #[error("session archive pending for run '{run_id}' (agent '{agent_id}'): {reason}")]
    ArchivePending {
        agent_id: String,
        run_id: String,
        reason: String,
    },
}

pub(crate) use orchestrator::{SKIP_THRESHOLD, recover_memory_publication};
pub(crate) use orchestrator::{run_events_extract, run_sleep_batch};

/// Narrow dependency surface used by sleep orchestration and scheduling.
pub(crate) trait SleepContext: Send + Sync {
    fn db(&self) -> &Arc<Database>;
    fn config_manager(&self) -> &Arc<ConfigManager>;
    fn assets(&self) -> &Arc<AssetStore>;
    fn memory_loader(&self) -> &Arc<MemoryLoader>;
    fn llm_override(&self) -> Option<Arc<dyn LlmProvider>>;
    fn turn_dependencies(&self) -> TurnDependencies;
    fn active_turns(&self) -> &Arc<ActiveTurnTracker>;
}

/// Concrete context assembled by the composition root.
pub(crate) struct SleepDeps {
    turn: Arc<TurnContext>,
}

impl SleepDeps {
    pub(crate) fn new(turn: Arc<TurnContext>) -> Self {
        Self { turn }
    }
}

impl SleepContext for SleepDeps {
    fn db(&self) -> &Arc<Database> {
        &self.turn.db
    }

    fn config_manager(&self) -> &Arc<ConfigManager> {
        &self.turn.config_manager
    }

    fn assets(&self) -> &Arc<AssetStore> {
        &self.turn.assets
    }

    fn memory_loader(&self) -> &Arc<MemoryLoader> {
        &self.turn.memory_loader
    }

    fn llm_override(&self) -> Option<Arc<dyn LlmProvider>> {
        self.turn.llm_override.clone()
    }

    fn turn_dependencies(&self) -> TurnDependencies {
        self.turn.turn_dependencies()
    }

    fn active_turns(&self) -> &Arc<ActiveTurnTracker> {
        &self.turn.active_turns
    }
}

#[cfg(test)]
mod test_support {
    use super::*;

    impl SleepContext for crate::runtime::AppState {
        fn db(&self) -> &Arc<Database> {
            &self.db
        }

        fn config_manager(&self) -> &Arc<ConfigManager> {
            &self.config_manager
        }

        fn assets(&self) -> &Arc<AssetStore> {
            &self.assets
        }

        fn memory_loader(&self) -> &Arc<MemoryLoader> {
            &self.memory_loader
        }

        fn llm_override(&self) -> Option<Arc<dyn LlmProvider>> {
            self.llm_override.clone()
        }

        fn turn_dependencies(&self) -> TurnDependencies {
            crate::runtime::AppState::turn_dependencies(self)
        }

        fn active_turns(&self) -> &Arc<ActiveTurnTracker> {
            &self.active_turns
        }
    }
}
