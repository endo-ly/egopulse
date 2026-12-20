//! Turn service: durable intake, scheduling, dispatch, observation, and progress.

pub(crate) mod context;
pub(crate) mod dispatch;
pub(crate) mod intake;
pub(crate) mod observer;
pub(crate) mod progress;
pub(crate) mod scheduler;

pub(crate) use context::TurnContext;
pub(crate) use dispatch::{
    ObservedTurnSubmission, execute_observed_turn, submit_agent_turn, submit_observed_agent_turn,
    submit_observed_agent_turn_with_identity, submit_scheduled_turn,
};
pub(crate) use intake::{
    ToolFollowupOutcome, session_has_unfinished_turn, try_stage_tool_followup,
    try_stage_tool_followup_with_turn_id,
};
pub(crate) use observer::{TurnObserver, TurnObserverRegistry};
pub(crate) use scheduler::{ActiveTurnTracker, TurnScheduler, TurnTracker};
