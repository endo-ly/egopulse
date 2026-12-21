//! Sleep batch execution and scheduling.

use thiserror::Error;

pub mod scheduler;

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
    Storage(#[from] egopulse_core::error::StorageError),
    #[error("internal error: {0}")]
    Internal(String),
    #[error("parse failed: {0}")]
    ParseFailed(String),
    #[error("no retry attempts configured")]
    NoAttemptsConfigured,
    #[error("renderer '{renderer}' produced no output")]
    RendererNoOutput { renderer: &'static str },
    #[error("serialization failed for {context}: {source}")]
    SerializationFailed {
        context: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error("chunk budget too small for {context}: {budget} chars")]
    ChunkBudgetTooSmall {
        context: &'static str,
        budget: usize,
    },
    #[error("context overflow for agent '{agent_id}'")]
    ContextOverflow { agent_id: String },
    #[error("I/O error: {0}")]
    Io(String),
    #[error("unsafe agent_id: {0}")]
    UnsafeAgentId(String),
    #[error("LLM error: {0}")]
    Llm(String),
    #[error(transparent)]
    Memory(#[from] egopulse_storage::memory::MemoryError),
    #[error("incomplete memory snapshot set for run '{run_id}'")]
    IncompleteSnapshotSet { run_id: String },
    #[error("task '{task}' panicked: {message}")]
    TaskPanicked { task: &'static str, message: String },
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
impl egopulse_core::error::ClassifiedError for SleepBatchError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::AlreadyRunning { .. } => "sleep_batch_already_running",
            Self::Storage(_) => "sleep_batch_storage_failed",
            Self::Internal(_) => "sleep_batch_internal_error",
            Self::ParseFailed(_) => "sleep_batch_parse_failed",
            Self::NoAttemptsConfigured => "sleep_batch_no_attempts",
            Self::RendererNoOutput { .. } => "sleep_batch_renderer_no_output",
            Self::SerializationFailed { .. } => "sleep_batch_serialization_failed",
            Self::ChunkBudgetTooSmall { .. } => "sleep_batch_chunk_budget_too_small",
            Self::ContextOverflow { .. } => "sleep_batch_context_overflow",
            Self::Io(_) => "sleep_batch_io_failed",
            Self::UnsafeAgentId(_) => "sleep_batch_unsafe_agent_id",
            Self::Llm(_) => "sleep_batch_llm_failed",
            Self::Memory(_) => "sleep_batch_memory_failed",
            Self::IncompleteSnapshotSet { .. } => "sleep_batch_incomplete_snapshot_set",
            Self::TaskPanicked { .. } => "sleep_batch_task_panicked",
            Self::PublicationPending { .. } => "sleep_batch_publication_pending",
            Self::ArchivePending { .. } => "sleep_batch_archive_pending",
        }
    }
}

pub use orchestrator::{SKIP_THRESHOLD, recover_memory_publication};
pub use orchestrator::{run_events_extract, run_sleep_batch};

#[cfg(test)]
mod tests {
    use egopulse_core::error::{ClassifiedError, StorageError};
    use egopulse_storage::memory::MemoryError;

    use super::SleepBatchError;

    #[test]
    fn classified_failures_expose_stable_variant_codes() {
        let cases = [
            (
                SleepBatchError::NoAttemptsConfigured,
                "sleep_batch_no_attempts",
            ),
            (
                SleepBatchError::RendererNoOutput {
                    renderer: "episodic",
                },
                "sleep_batch_renderer_no_output",
            ),
            (
                SleepBatchError::ChunkBudgetTooSmall {
                    context: "session wrapper",
                    budget: 8,
                },
                "sleep_batch_chunk_budget_too_small",
            ),
            (
                SleepBatchError::IncompleteSnapshotSet {
                    run_id: "run-1".to_string(),
                },
                "sleep_batch_incomplete_snapshot_set",
            ),
            (
                SleepBatchError::TaskPanicked {
                    task: "sleep finalization",
                    message: "panic".to_string(),
                },
                "sleep_batch_task_panicked",
            ),
            (
                SleepBatchError::Memory(MemoryError::UnsafeAgentId("bad".to_string())),
                "sleep_batch_memory_failed",
            ),
            (
                SleepBatchError::Storage(StorageError::CorruptData("bad".to_string())),
                "sleep_batch_storage_failed",
            ),
        ];

        for (error, expected) in cases {
            assert_eq!(error.error_code(), expected);
        }
    }
}
