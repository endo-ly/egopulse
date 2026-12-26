//! Turn service: durable intake, scheduling, dispatch, observation, and progress.

pub(crate) mod context;
pub mod dispatch;
pub mod intake;
pub(crate) mod notification;
pub(crate) mod observer;
pub(crate) mod progress;
pub mod scheduler;

pub use context::TurnContext;
pub use dispatch::{
    ObservedTurnSubmission, execute_observed_turn, submit_agent_turn, submit_observed_agent_turn,
    submit_observed_agent_turn_with_identity, submit_scheduled_turn,
};
pub use intake::{
    ToolFollowupOutcome, session_has_unfinished_turn, try_stage_tool_followup,
    try_stage_tool_followup_with_turn_id,
};
pub use observer::{TurnObserver, TurnObserverRegistry};
pub use scheduler::{ActiveTurnTracker, TurnScheduler, TurnTracker};
