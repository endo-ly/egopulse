//! エージェントループの内部ライフサイクルイベントを定義するモジュール。
//!
//! チャネル層（Web SSE / Discord / Telegram）はこれらのイベントを購読して、
//! それぞれの表示形式へ変換する。イベントの正統な居住場所は agent loop であり、
//! 各チャネルは受動的な消費者にとどまる。

use serde::Serialize;
use std::sync::Arc;

use egopulse_core::attachment::AttachmentInfo;

/// Represents internal events emitted while the agent processes a turn.
///
/// Message identity is stable end to end: the user message keeps the
/// canonical id the client sent (`web:<uuid>`, the Turn's `request_key`),
/// and every assistant message keeps the deterministic id assigned before
/// its model iteration (`turn:{turn_id}:assistant:{iteration}`) from the
/// first streamed delta through tool previews to the persisted final row.
/// Consumers address messages by these ids only; no event renames them.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    /// Iteration counter.
    Iteration { iteration: usize },
    /// Incremental text chunk from LLM streaming. Carries the stable id of
    /// the assistant message the chunk belongs to; consumers append chunks
    /// onto that id.
    Delta { message_id: String, text: String },
    /// Tool execution started.
    ToolStart {
        name: String,
        input: serde_json::Value,
        /// LLM-issued tool call id. Disambiguates concurrent same-name tools.
        call_id: String,
    },
    /// Tool execution completed.
    ToolResult {
        name: String,
        is_error: bool,
        preview: String,
        duration_ms: u128,
        /// LLM-issued tool call id. Disambiguates concurrent same-name tools.
        call_id: String,
        /// Files delivered to a channel that renders them later (Web).
        attachments: Vec<AttachmentInfo>,
        /// Ledger failure classification when `is_error` is true.
        error_kind: Option<String>,
    },
    /// A human message accepted during the Tool phase and committed after its
    /// Tool Results. The event is emitted only after the database commit.
    /// `message_id` is the canonical client-issued id, identical to the
    /// optimistic entry the client already shows, so delivery is an upsert.
    UserInputInjected {
        message_id: String,
        sender_id: String,
        text: String,
        timestamp: String,
    },
    /// A streamed assistant message the loop will not persist: a retry
    /// supersedes it (declarative-only or malformed response). Consumers
    /// delete the message with this id; the retry streams under a new id.
    AssistantMessageDiscarded { message_id: String },
    /// Final response. `terminal` is determined by the shared observer
    /// interaction lifecycle for client-owned delivery. `turn_id` is the
    /// durable Turn that produced the response; one client interaction can
    /// span several Turns (staged follow-up promotion). `assistant_message_id`
    /// is the stable id the response streamed under. Duplicate-delivery
    /// notices (no persisted final) carry the origin-assigned notice id.
    /// Every FinalResponse names its message: a response without an
    /// identity is unrepresentable by construction.
    FinalResponse {
        turn_id: String,
        assistant_message_id: String,
        text: String,
        /// Why the model stopped early, when this is a truncated answer.
        finish_reason: Option<egopulse_core::messages::TruncationReason>,
        terminal: bool,
    },
    /// Error occurred. `terminal` is false when the shared interaction still
    /// owns a staged follow-up that will continue on the same observer.
    /// `turn_id` identifies the durable Turn that failed, for the same
    /// reason as [`AgentEvent::FinalResponse`]. Partial output keeps the id
    /// it streamed under; no lookup is needed to resolve anything.
    Error {
        turn_id: String,
        message: String,
        terminal: bool,
    },
}

/// Type-erased callback for agent lifecycle events.
#[derive(Clone)]
pub(crate) struct EventEmitter(Option<Arc<dyn Fn(AgentEvent) + Send + Sync>>);

impl EventEmitter {
    /// Creates a no-op emitter that discards all events.
    pub(crate) fn none() -> Self {
        Self(None)
    }

    /// Creates an emitter from a concrete callback.
    pub(crate) fn new<F>(f: F) -> Self
    where
        F: Fn(AgentEvent) + Send + Sync + 'static,
    {
        Self(Some(Arc::new(f)))
    }

    /// Emits a single event if a callback is registered.
    pub(crate) fn emit(&self, event: AgentEvent) {
        if let Some(f) = &self.0 {
            f(event);
        }
    }
}
