//! Agent の 1 Turn 実行を構成するモジュール群。
//!
//! Turn orchestration、Agent Loop、model step、tool execution、prompt、
//! session/compactionを責務別に分離する。

pub(crate) mod compaction;
pub mod event;
pub(crate) mod execution;
pub(crate) mod loop_runner;
pub mod message_format;
pub(crate) mod model_step;
pub mod prompt;
pub(crate) mod response_guard;
pub(crate) mod session;
pub(crate) mod session_snapshot;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub(crate) mod tool_execution;

pub use execution::process_turn;
pub use execution::services::TurnServices;
pub(crate) use execution::{
    process_turn_with_events, process_turn_with_events_and_snapshot_and_received_at,
    resume_input_committed_turn, resume_tools_completed_turn,
};
pub use session::{load_transcript_history, resolve_chat_id};
