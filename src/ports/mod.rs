//! 層間境界の port 定義と共有 DTO。

pub(crate) mod channel;

use std::future::Future;
use std::pin::Pin;

/// A persisted observation used to rebuild calibration factors on startup.
///
/// Pairs the raw prompt estimate (`estimated_tokens`, UTF-16 code units
/// divided by 4) with the actual input token count (`input_tokens`) reported
/// by the provider for one LLM call. The ratio is the measured correction
/// factor for that call. `created_at` lets the caller merge observations from
/// multiple databases in true chronological order before replaying the EMA.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CalibrationObservation {
    /// LLM provider name.
    pub(crate) provider: String,
    /// LLM model name.
    pub(crate) model: String,
    /// Request path that produced the prompt.
    pub(crate) request_kind: String,
    /// Whether the request payload included tool definitions.
    pub(crate) has_tools: bool,
    /// Raw prompt estimate (UTF-16 code units divided by 4) for the call.
    pub(crate) estimated_tokens: usize,
    /// Actual input token count reported by the provider.
    pub(crate) input_tokens: i64,
    /// RFC3339 timestamp of the call, used only to order observations.
    pub(crate) created_at: String,
}

/// Narrow supervision capability required by the turn service.
///
/// The concrete supervisor lives in the composition root; the turn service
/// only needs to observe shutdown gates and hand off spawned turn tasks.
#[async_trait::async_trait]
pub(crate) trait TurnSupervisor: Send + Sync {
    /// Whether shutdown has begun.
    fn is_shutting_down(&self) -> bool;

    /// Whether the runtime is currently accepting new external input.
    fn accepting_inputs(&self) -> bool;

    /// Marks the runtime as accepting external input.
    fn start_accepting(&self);

    /// Spawns an in-flight turn task owned by the supervisor.
    fn spawn_turn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>);

    /// Runs graceful shutdown.
    async fn shutdown(&self);
}
