//! Durable representation of a turn submitted to the runtime scheduler.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::conversation::SurfaceContext;
use crate::error::TurnContractError;

/// A turn submitted to the runtime scheduler for ordered execution.
///
/// Extends the durable request with origin tracking for runaway prevention.
#[derive(Debug, Clone)]
pub struct ScheduledTurn {
    /// Stable Turn ID, also the primary key in `turn_runs`.
    pub turn_id: String,
    /// Surface context identifying the agent session.
    pub context: SurfaceContext,
    /// The input text for this turn.
    pub input: String,
    /// Who the input comes from, which decides how it is stored and shown to
    /// the model.
    pub input_kind: TurnInputKind,
    /// Origin ID: UUID tracking all turns caused by a single human input.
    pub origin_id: String,
    /// Timestamp captured at durable input acceptance. Recovery preserves it
    /// so the LLM direct-input metadata does not change after promotion.
    pub received_at: Option<String>,
    /// Immutable configuration selected at turn acceptance.
    ///
    /// This is populated for live turns before durable acceptance and carried
    /// through the in-memory scheduler so a queued turn does not switch to a
    /// newer configuration generation before execution.
    pub config_snapshot: Option<Arc<crate::config::manager::ConfigSnapshot>>,
    /// Runtime response destination. Client-owned output is delivered to a
    /// live transport observer when one exists and is never sent to the
    /// session's channel adapter.
    pub response_delivery: ResponseDelivery,
}

impl ScheduledTurn {
    /// Returns the stable session key for this turn's target session.
    pub fn session_key(&self) -> String {
        self.context.session_key()
    }
}

/// Source of a Turn's input.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnInputKind {
    /// Input received from a surface: a human, a webhook or another agent.
    #[default]
    Direct,
    /// Runtime input that continues a failed Turn. It is stored as a system
    /// event, not as something the user said.
    Recovery,
}

/// Selects where a scheduled turn's output is delivered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ResponseDelivery {
    /// Send the response through the session's channel adapter.
    #[default]
    Channel,
    /// Keep output owned by the submitting client instead of the session's
    /// channel. The live observer is process-local and is not durable.
    ClientOwned,
}

/// Durable encoding for a scheduled turn's response policy.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
enum PersistedResponseDelivery {
    #[serde(rename = "Channel")]
    #[default]
    Channel,
    #[serde(rename = "ClientOwned")]
    ClientOwned,
}

impl From<&ResponseDelivery> for PersistedResponseDelivery {
    fn from(delivery: &ResponseDelivery) -> Self {
        match delivery {
            ResponseDelivery::Channel => Self::Channel,
            ResponseDelivery::ClientOwned => Self::ClientOwned,
        }
    }
}

impl From<PersistedResponseDelivery> for ResponseDelivery {
    fn from(delivery: PersistedResponseDelivery) -> Self {
        match delivery {
            PersistedResponseDelivery::Channel => Self::Channel,
            PersistedResponseDelivery::ClientOwned => Self::ClientOwned,
        }
    }
}

/// Canonical (order-independent) serialization of a turn request. Fields are
/// declared in sorted-key order so the resulting digest remains stable while
/// avoiding per-call map allocations.
#[derive(Serialize)]
struct CanonicalRequest<'a> {
    agent_id: &'a str,
    chain_depth: usize,
    channel: &'a str,
    channel_log_chat_id: Option<i64>,
    chat_type: &'a str,
    input: &'a str,
    surface_thread: &'a str,
    surface_user: &'a str,
    version: u32,
}

/// Computes the canonical request hash from the full surface context and input.
/// The hash is independent of JSON field order or whitespace, so the same
/// logical request always produces the same digest. `origin_id`, `request_key`,
/// and `trace_id` are excluded: they are identity/routing values, not part of
/// the request content.
pub fn canonical_request_hash(context: &SurfaceContext, input: &str) -> String {
    let canonical = CanonicalRequest {
        agent_id: &context.agent_id,
        chain_depth: context.chain_depth,
        channel: &context.channel,
        channel_log_chat_id: context.channel_log_chat_id,
        chat_type: &context.chat_type,
        input,
        surface_thread: &context.surface_thread,
        surface_user: &context.surface_user,
        version: 1u32,
    };
    // Fields are declared in sorted-key order, giving an order-independent
    // digest without a per-call BTreeMap allocation.
    let bytes = serde_json::to_vec(&canonical).expect("canonical request serialization");
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
}

/// Durable serialization of a [`ScheduledTurn`] for crash-safe persistence.
///
/// Stored as `turn_runs.scheduled_request_json`. On restart the turn dispatcher
/// rebuilds the [`ScheduledTurn`] from this payload so an `accepted` turn can
/// resume even if the process crashed before execution began. The `version`
/// field lets a future schema change distinguish and migrate older payloads
/// instead of silently misreading them.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedScheduledTurnV1 {
    /// Envelope version, always [`SCHEDULED_TURN_VERSION`].
    version: u32,
    /// Surface context identifying the agent session.
    context: SurfaceContext,
    /// The input text for this turn.
    input: String,
    /// Source of the input. Payloads without the field carry direct input.
    #[serde(default)]
    input_kind: TurnInputKind,
    /// Original durable acceptance timestamp, absent in older payloads.
    #[serde(default)]
    received_at: Option<String>,
    /// Response routing contract. Old payloads default to the channel route.
    #[serde(default)]
    response_delivery: PersistedResponseDelivery,
}

/// Current durable scheduled-turn payload version.
const SCHEDULED_TURN_VERSION: u32 = 1;

/// Serializes a [`ScheduledTurn`] for durable persistence.
///
/// # Errors
///
/// Returns [`TurnContractError`] when JSON serialization fails.
pub fn serialize_scheduled_turn(turn: &ScheduledTurn) -> Result<String, TurnContractError> {
    let payload = PersistedScheduledTurnV1 {
        version: SCHEDULED_TURN_VERSION,
        context: turn.context.clone(),
        input: turn.input.clone(),
        input_kind: turn.input_kind,
        received_at: turn.received_at.clone(),
        response_delivery: (&turn.response_delivery).into(),
    };
    serde_json::to_string(&payload).map_err(|source| TurnContractError::SerializeFailed { source })
}

/// Rebuilds a [`ScheduledTurn`] from its durable persisted payload.
///
/// # Errors
///
/// Returns [`TurnContractError`] when JSON deserialization fails, the
/// payload is malformed, or its version is not `SCHEDULED_TURN_VERSION`.
pub fn deserialize_scheduled_turn(json: &str) -> Result<ScheduledTurn, TurnContractError> {
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|source| TurnContractError::DeserializeFailed { source })?;
    let version = value
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .ok_or(TurnContractError::MissingVersion)? as u32;
    if version != SCHEDULED_TURN_VERSION {
        return Err(TurnContractError::UnsupportedVersion {
            found: version,
            supported: SCHEDULED_TURN_VERSION,
        });
    }
    let payload: PersistedScheduledTurnV1 = serde_json::from_value(value)
        .map_err(|source| TurnContractError::DeserializeFailed { source })?;
    Ok(ScheduledTurn {
        turn_id: String::new(),
        context: payload.context.clone(),
        input: payload.input,
        input_kind: payload.input_kind,
        origin_id: payload.context.origin_id.clone(),
        received_at: payload.received_at,
        config_snapshot: None,
        response_delivery: payload.response_delivery.into(),
    })
}

/// Maximum chain depth for `agent_send` cascading (A→B→C…).
///
/// The root turn has depth 0, so a chain makes at most 4 hops and runs 5
/// consecutive turns. That covers a delegation that is handed on and reported
/// back, while two agents answering each other stop after a few turns.
const MAX_AGENT_CHAIN_DEPTH: usize = 4;

/// Maximum turns allowed per human-originated input chain.
const MAX_AGENT_TURNS_PER_INPUT: usize = 12;

/// Maximum turns queued for a single session before new turns are rejected.
///
/// Bounds the in-memory `TurnScheduler` queue of a single hot session under
/// burst load (e.g. webhook storms or channel floods) while preserving
/// in-session ordering. Durable acceptance in `egopulse-storage` applies the
/// same limit to each session's pending input.
pub const MAX_QUEUED_TURNS_PER_SESSION: usize = 32;

/// Maximum turns queued across all sessions before new turns are rejected.
///
/// Bounds the total in-memory `TurnScheduler` queue across the runtime during
/// sustained overload. Durable acceptance in `egopulse-storage` applies the
/// same limit to the pending input of each storage scope (normal or secret)
/// independently.
pub const MAX_GLOBAL_QUEUED_TURNS: usize = 512;

/// Maximum distinct origin IDs tracked by `TurnTracker`.
///
/// Each human input chain has its own origin; this bounds tracker memory during
/// prolonged high cardinality. At the limit a new origin takes the place of the
/// oldest idle one, and is rejected when every origin is still needed.
pub const MAX_TRACKED_ORIGINS: usize = 4096;

/// How long an origin is retained after its last activity.
///
/// Lets the chain guard reject late follow-up turns for the same origin while
/// keeping the tracker bounded. Origins with a running turn never expire.
pub const ORIGIN_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Reasons a scheduled turn may be rejected or stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    ChainDepthExceeded,
    TurnCountExceeded,
    AgentNotFound,
    LlmFailure,
}

impl std::fmt::Display for StopReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ChainDepthExceeded => write!(f, "chain_depth_exceeded"),
            Self::TurnCountExceeded => write!(f, "turn_count_exceeded"),
            Self::AgentNotFound => write!(f, "agent_not_found"),
            Self::LlmFailure => write!(f, "llm_failure"),
        }
    }
}

impl std::str::FromStr for StopReason {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "chain_depth_exceeded" => Ok(Self::ChainDepthExceeded),
            "turn_count_exceeded" => Ok(Self::TurnCountExceeded),
            "agent_not_found" => Ok(Self::AgentNotFound),
            "llm_failure" => Ok(Self::LlmFailure),
            other => Err(format!("unknown StopReason: {other}")),
        }
    }
}

/// Reason a turn was rejected at durable acceptance or by the scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// The session's durable pending turns or in-memory queue reached
    /// [`MAX_QUEUED_TURNS_PER_SESSION`].
    SessionQueueFull,
    /// The storage scope's durable pending turns or the runtime-wide in-memory
    /// queue reached [`MAX_GLOBAL_QUEUED_TURNS`].
    GlobalQueueFull,
    /// The request key was already used for a different payload.
    RequestConflict,
    /// The origin tracker holds [`MAX_TRACKED_ORIGINS`] origins and none of them
    /// is idle enough to make room for a new one. The turn is refused at
    /// acceptance so it is never silently dropped after a `202 Accepted` was
    /// already returned.
    OriginTrackerFull,
    /// The origin already recorded a terminal stop reason (its chain
    /// terminated earlier). Refused at acceptance rather than accepted and
    /// dropped later.
    ChainTerminated,
    /// The runtime supervisor has stopped accepting new input (shutdown in
    /// progress). Refused at acceptance so external callers learn the runtime
    /// is draining instead of accepting work it cannot start.
    Shutdown,
    /// The durable accept (persisting the request to `turn_runs`) failed, so
    /// the turn cannot be made crash-safe. Refused at acceptance so the caller
    /// can retry instead of accepting work that may be lost on crash.
    Internal,
}

impl RejectReason {
    /// Machine-readable code for the rejection, suitable for error responses
    /// and metric labels.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::SessionQueueFull => "session_queue_full",
            Self::GlobalQueueFull => "global_queue_full",
            Self::RequestConflict => "request_conflict",
            Self::OriginTrackerFull => "tracker_full",
            Self::ChainTerminated => "chain_terminated",
            Self::Shutdown => "shutdown",
            Self::Internal => "internal",
        }
    }

    /// User-facing message describing why the turn was rejected.
    ///
    /// Used in API/webhook responses so the reason is not masked behind a
    /// generic "queue at capacity" string when the rejection is actually a
    /// tracker-capacity or chain-terminated condition.
    pub fn message(&self) -> &'static str {
        match self {
            Self::SessionQueueFull => "session turn queue is at capacity",
            Self::GlobalQueueFull => "global turn queue is at capacity",
            Self::RequestConflict => "request id was already used for different input",
            Self::OriginTrackerFull => "origin turn tracker is at capacity",
            Self::ChainTerminated => "turn chain already terminated",
            Self::Shutdown => "runtime is shutting down",
            Self::Internal => "internal error during turn acceptance",
        }
    }
}

impl std::fmt::Display for RejectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Internal result of `TurnScheduler::submit`.
///
/// Each variant names exactly one outcome so the caller does not have to read
/// comments to distinguish them:
/// - `Started` hands the turn back so the caller can begin execution.
/// - `Enqueued` buffered the turn behind an in-progress turn for this session.
/// - `AlreadyOwned` is an idempotent no-op: the same `turn_id` is already
///   running or queued, so a dispatcher re-scan does not enqueue a duplicate.
/// - `DeferredCapacity` hit the per-session or global in-memory capacity. The
///   turn is already durably accepted, so this is a wait-time problem for the
///   dispatcher, never a caller-visible rejection; the durable intake maps it
///   to [`SubmitOutcome::Queued`]. Acceptance-level capacity rejection
///   (`session_queue_full` / `global_queue_full`) is decided earlier, in the
///   same transaction as the durable commit.
pub enum ScheduleResult {
    Started(Box<ScheduledTurn>),
    /// Buffered behind an in-progress turn for this session.
    Enqueued,
    /// Same `turn_id` already running or queued (idempotent re-dispatch no-op).
    AlreadyOwned,
    /// Per-session or global in-memory capacity full; defer to the dispatcher.
    DeferredCapacity,
}

/// Caller-facing outcome of submitting a turn.
///
/// Mirrors [`ScheduleResult`] but without the turn payload, since execution is
/// spawned inside the submit path. Lets callers distinguish an accepted turn
/// (immediately started or queued) from a rejected one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitOutcome {
    Started,
    Queued,
    Rejected(RejectReason),
}

/// Evaluates all stop conditions for a scheduled turn.
///
/// Returns `Some(StopReason)` if the turn should be rejected, or `None` if
/// execution may proceed.
pub fn evaluate_stop_conditions(
    chain_depth: usize,
    turn_count: usize,
    agent_id: &str,
    valid_agent_ids: &[&str],
) -> Option<StopReason> {
    if chain_depth > MAX_AGENT_CHAIN_DEPTH {
        return Some(StopReason::ChainDepthExceeded);
    }
    if turn_count > MAX_AGENT_TURNS_PER_INPUT {
        return Some(StopReason::TurnCountExceeded);
    }
    if !valid_agent_ids.contains(&agent_id) {
        return Some(StopReason::AgentNotFound);
    }
    None
}

/// Narrow capability for durably accepting and scheduling a target turn.
///
/// Tools and other lower modules depend on this trait instead of the runtime
/// implementation, so they can submit turns without depending on the
/// composition root.
#[async_trait::async_trait]
pub trait TurnSubmitter: Send + Sync {
    /// Durably accepts and schedules one turn through the shared intake.
    async fn submit_turn(&self, turn: ScheduledTurn) -> SubmitOutcome;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_request_hash_matches_sorted_key_reference() {
        // Verify the canonical serialization against representative request
        // shapes so durable request hashes remain stable.
        use std::collections::BTreeMap;

        fn reference(context: &SurfaceContext, input: &str) -> String {
            let mut map: BTreeMap<&str, serde_json::Value> = BTreeMap::new();
            map.insert("version", serde_json::json!(1u32));
            map.insert("channel", serde_json::json!(context.channel));
            map.insert("surface_user", serde_json::json!(context.surface_user));
            map.insert("surface_thread", serde_json::json!(context.surface_thread));
            map.insert("chat_type", serde_json::json!(context.chat_type));
            map.insert("agent_id", serde_json::json!(context.agent_id));
            map.insert(
                "channel_log_chat_id",
                serde_json::json!(context.channel_log_chat_id),
            );
            map.insert("chain_depth", serde_json::json!(context.chain_depth));
            map.insert("input", serde_json::json!(input));
            let bytes = serde_json::to_vec(&map).expect("reference serialization");
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            hasher
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        }

        let cases = [
            (None, "", "", "", "", "", ""),
            (
                Some(7_i64),
                "discord",
                "123",
                "discord",
                "dev",
                "alice",
                "hello",
            ),
            (
                None,
                "telegram",
                "t-1",
                "telegram",
                "lyre",
                "bob",
                "あいうえお",
            ),
            (
                Some(-3_i64),
                "web",
                "w-9",
                "web",
                "vega",
                "carol",
                "{\"k\":1}",
            ),
        ];
        for (log_id, channel, thread, chat_type, agent, user, input) in cases {
            let mut context = SurfaceContext::new(
                channel.to_string(),
                user.to_string(),
                thread.to_string(),
                chat_type.to_string(),
                agent.to_string(),
            );
            context.channel_log_chat_id = log_id;
            context.chain_depth = 2;
            assert_eq!(
                canonical_request_hash(&context, input),
                reference(&context, input),
                "digest diverged for case {channel}/{agent}/{input:?}"
            );
        }
    }

    #[test]
    fn scheduled_turn_serializes_and_deserializes() {
        // Arrange
        let mut context = SurfaceContext::new(
            "discord".to_string(),
            "alice".to_string(),
            "123".to_string(),
            "discord".to_string(),
            "dev".to_string(),
        );
        context.origin_id = "origin-1".to_string();
        let turn = ScheduledTurn {
            turn_id: "turn-1".to_string(),
            context,
            input: "hello world".to_string(),
            input_kind: TurnInputKind::Recovery,
            origin_id: "origin-1".to_string(),
            config_snapshot: None,
            received_at: Some("2026-01-02T03:04:05Z".to_string()),
            response_delivery: ResponseDelivery::ClientOwned,
        };

        // Act
        let json = serialize_scheduled_turn(&turn).expect("serialize");
        let back = deserialize_scheduled_turn(&json).expect("deserialize");

        // Assert: round-trip preserves input, origin, and surface context.
        assert_eq!(back.input, "hello world");
        assert_eq!(back.input_kind, TurnInputKind::Recovery);
        assert_eq!(back.origin_id, "origin-1");
        assert_eq!(back.context.channel, "discord");
        assert_eq!(back.context.agent_id, "dev");
        assert_eq!(back.response_delivery, ResponseDelivery::ClientOwned);
        assert!(!json.contains("observer_id"));
        assert!(!json.contains("Observer"));
    }

    #[test]
    fn deserialize_scheduled_turn_rejects_unknown_version() {
        // A future-version payload must be rejected, not silently misread.
        let future = serde_json::json!({
            "version": 999,
            "context": {
                "channel": "discord",
                "surface_user": "u",
                "surface_thread": "t",
                "chat_type": "discord",
                "agent_id": "a",
                "channel_log_chat_id": null,
                "chain_depth": 0,
                "origin_id": "",
                "trace_id": "",
                "scope": "normal",
                "request_key": ""
            },
            "input": "x"
        })
        .to_string();
        let err = deserialize_scheduled_turn(&future).expect_err("should reject");
        assert!(matches!(
            err,
            crate::error::TurnContractError::UnsupportedVersion {
                found: 999,
                supported: 1
            }
        ));
    }

    #[test]
    fn deserialize_scheduled_turn_rejects_missing_version() {
        // A payload without a version field is malformed.
        let no_version = serde_json::json!({
            "context": {
                "channel": "discord",
                "surface_user": "u",
                "surface_thread": "t",
                "chat_type": "discord",
                "agent_id": "a",
                "channel_log_chat_id": null,
                "chain_depth": 0,
                "origin_id": "",
                "trace_id": "",
                "scope": "normal",
                "request_key": ""
            },
            "input": "x"
        })
        .to_string();
        let err = deserialize_scheduled_turn(&no_version).expect_err("should reject");
        assert!(matches!(
            err,
            crate::error::TurnContractError::MissingVersion
        ));
    }
}
