use async_trait::async_trait;
use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use egopulse_core::config::AgentId;
use egopulse_core::conversation::SurfaceContext;
use egopulse_core::ports::channel::ChannelAdapter;
use egopulse_runtime::turn::TurnContext;

use super::web::WebState;

/// Channel adapter for inbound Voice API turns.
///
/// `VoiceAdapter` registers voice conversations with the channel registry. It
/// does not provide outbound delivery; responses are returned synchronously by
/// the Voice API handler.
pub struct VoiceAdapter;

#[async_trait]
impl ChannelAdapter for VoiceAdapter {
    /// Returns the stable channel name used for voice sessions.
    fn name(&self) -> &str {
        "voice"
    }

    /// Registers `voice` conversations as private, agent-scoped sessions.
    /// Rejects outbound delivery because voice replies use the HTTP response.
    ///
    /// This method intentionally always returns
    /// `Err("outbound voice delivery is not supported")`.
    async fn send_text(&self, _external_chat_id: &str, _text: &str) -> Result<(), String> {
        Err("outbound voice delivery is not supported".to_string())
    }
}

/// JSON request accepted by `POST /api/voice/turn`.
#[derive(Debug, Deserialize)]
pub(crate) struct VoiceTurnRequest {
    /// Required STT result. Whitespace-only text is rejected.
    text: String,
    /// Optional voice surface; defaults to `channels.voice.default_surface`.
    /// Must be non-empty and must not contain `:`.
    surface: Option<String>,
    /// Optional session within the surface; defaults to
    /// `channels.voice.default_session`. Must not be empty or contain `:`.
    session_key: Option<String>,
    /// Optional stable speaker identifier; defaults to `voice-user`.
    /// Must not be empty or contain `:`.
    user_id: Option<String>,
    /// Optional trigger or transcription source; defaults to `unknown`.
    source: Option<String>,
    /// Optional target agent; defaults to the configured default agent.
    /// Must not be empty or contain `:`.
    agent_id: Option<String>,
}

/// Successful JSON response returned by `POST /api/voice/turn`.
#[derive(Debug, Serialize)]
pub(crate) struct VoiceTurnResponse {
    /// Always `true` for this success response type.
    ok: bool,
    /// Agent-generated reply. It may be empty when the runtime returns silence.
    response: String,
    /// Normalized session key used for persistence.
    session_key: String,
    /// Normalized voice surface used for persistence.
    surface: String,
    /// Stable `{surface}:{session_key}` conversation identifier.
    surface_thread: String,
    /// Agent that processed the turn.
    agent_id: String,
    /// UUID identifying this turn in logs and runtime telemetry.
    trace_id: String,
}

/// Authenticates Voice API requests using `Authorization: Bearer <token>`.
///
/// The middleware reads configuration from `State<WebState>`, inspects the
/// supplied `HeaderMap`, and forwards the original `Request<Body>` through
/// `Next::run` after a constant-time token comparison. It returns `404 Not
/// Found` when Voice authentication is disabled and `401 Unauthorized` when
/// the header is missing or invalid.
pub(crate) async fn require_voice_auth(
    State(state): State<WebState>,
    headers: HeaderMap,
    request: Request<Body>,
    next: Next,
) -> Response {
    let snapshot = state.turn.config_manager.current_blocking();
    let Some(expected) = snapshot.config.voice_auth_token() else {
        return error(
            StatusCode::NOT_FOUND,
            "voice_channel_disabled",
            "voice channel is disabled",
        );
    };
    let candidate = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    let authorized =
        candidate.is_some_and(|token| super::web::auth::constant_time_eq(token.trim(), expected));
    if !authorized {
        tracing::warn!("voice auth failed: invalid or missing token");
        return error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "invalid voice auth token",
        );
    }
    next.run(request).await
}

/// Handles the asynchronous Voice API entry point.
///
/// `state` supplies the shared `WebState`; `request` is a JSON
/// [`VoiceTurnRequest`]. A body over the size limit returns `413 Payload Too
/// Large` with the `payload_too_large` code; other JSON extraction failures
/// return `400 Bad Request` with the `invalid_params` code. Both carry
/// `JsonRejection::body_text()`. Valid input is
/// delegated to `process_request`, returning its JSON success response or
/// forwarding its error response unchanged. Processing records conversation
/// history and runtime telemetry through the agent runtime.
pub(crate) async fn turn(
    State(state): State<WebState>,
    request: Result<Json<VoiceTurnRequest>, JsonRejection>,
) -> Response {
    let Json(request) = match request {
        Ok(request) => request,
        Err(rejection) => {
            let (status, code) = match rejection.status() {
                status @ StatusCode::PAYLOAD_TOO_LARGE => (status, "payload_too_large"),
                _ => (StatusCode::BAD_REQUEST, "invalid_params"),
            };
            return error(status, code, &rejection.body_text());
        }
    };
    let turn = state.turn.clone();
    match process_request(&turn, request).await {
        Ok(response) => Json(response).into_response(),
        Err(response) => response,
    }
}

/// Validates and executes one normalized voice turn.
///
/// Surface and session defaults come from configuration, while `:` is rejected
/// in identity components because it separates the `{surface}:{session_key}`
/// thread identity. The configured surface allowlist is enforced before a
/// traced [`SurfaceContext`] is passed to
/// [`egopulse_runtime::turn::execute_observed_turn`].
#[allow(clippy::result_large_err)]
async fn process_request(
    state: &TurnContext,
    request: VoiceTurnRequest,
) -> Result<VoiceTurnResponse, Response> {
    let snapshot = state.config_manager.current_blocking();
    let config = &snapshot.config;
    let text = request.text.trim();
    if text.is_empty() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "invalid_params",
            "text is required",
        ));
    }
    let surface = normalized_component(
        request.surface.as_deref(),
        config.voice_default_surface(),
        "surface",
    )
    .map_err(validation_error_response)?;
    let session_key = normalized_component(
        request.session_key.as_deref(),
        config.voice_default_session(),
        "session_key",
    )
    .map_err(validation_error_response)?;
    let allowed = config.voice_allowed_surfaces();
    if !allowed.is_empty() && !allowed.iter().any(|candidate| candidate == &surface) {
        return Err(error(
            StatusCode::FORBIDDEN,
            "surface_not_allowed",
            "surface is not allowed",
        ));
    }
    let user_id = normalized_component(request.user_id.as_deref(), "voice-user", "user_id")
        .map_err(validation_error_response)?;
    let raw_agent_id = normalized_component(
        request.agent_id.as_deref(),
        config.default_agent.as_str(),
        "agent_id",
    )
    .map_err(validation_error_response)?;
    let agent_id = AgentId::new(&raw_agent_id);
    if !config.is_known_agent(&agent_id) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "invalid_agent_id",
            "agent_id is not configured",
        ));
    }
    let agent_id = agent_id.to_string();
    let source = request.source.as_deref().unwrap_or("unknown").trim();
    let surface_thread = format!("{surface}:{session_key}");
    let trace_id = Uuid::new_v4().to_string();
    let mut context = SurfaceContext::new(
        "voice".to_string(),
        user_id,
        surface_thread.clone(),
        "voice".to_string(),
        agent_id.clone(),
    );
    context.trace_id = trace_id.clone();
    tracing::info!(
        channel = "voice",
        surface,
        session_key,
        surface_thread,
        source,
        agent_id,
        trace_id,
        "processing voice turn"
    );
    let response = egopulse_runtime::turn::execute_observed_turn(state, &context, text)
        .await
        .map_err(|err| {
            tracing::error!(error = %err, trace_id, "voice turn failed");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "turn_failed",
                "voice turn failed",
            )
        })?;

    Ok(VoiceTurnResponse {
        ok: true,
        response,
        session_key,
        surface,
        surface_thread,
        agent_id,
        trace_id,
    })
}

fn normalized_component(
    value: Option<&str>,
    fallback: &str,
    field: &str,
) -> Result<String, String> {
    let value = value.unwrap_or(fallback).trim();
    if value.is_empty() || value.contains(':') {
        return Err(format!(
            "{field} must be non-empty and must not contain ':'"
        ));
    }
    Ok(value.to_string())
}

fn validation_error_response(message: String) -> Response {
    error(StatusCode::BAD_REQUEST, "invalid_params", &message)
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({"ok": false, "error": code, "message": message})),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn voice_identity_rejects_delimiter() {
        assert!(normalized_component(Some("desk:mic"), "voice", "surface").is_err());
        assert_eq!(
            normalized_component(Some(" stackchan "), "voice", "surface").unwrap(),
            "stackchan"
        );
    }

    struct StubLlm;

    #[async_trait::async_trait]
    impl egopulse_runtime::llm::LlmProvider for StubLlm {
        fn provider_name(&self) -> &str {
            "stub"
        }

        fn model_name(&self) -> &str {
            "stub-model"
        }

        async fn send_message(
            &self,
            _system: &str,
            _messages: Arc<Vec<egopulse_core::messages::Message>>,
            _tools: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
        ) -> Result<egopulse_runtime::llm::MessagesResponse, egopulse_core::error::LlmError>
        {
            Ok(egopulse_runtime::llm::MessagesResponse {
                content: "voice reply".to_string(),
                reasoning_content: None,
                tool_calls: Vec::new(),
                usage: None,
            })
        }

        async fn send_message_streaming(
            &self,
            system: &str,
            messages: Arc<Vec<egopulse_core::messages::Message>>,
            tools: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
            on_delta: &(dyn Fn(String) + Send + Sync),
        ) -> Result<egopulse_runtime::llm::MessagesResponse, egopulse_core::error::LlmError>
        {
            let _ = on_delta;
            self.send_message(system, messages, tools).await
        }
    }

    #[tokio::test]
    async fn voice_turn_normalizes_and_accepts_configured_agent_id() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config =
            egopulse_core::test_support::test_config(dir.path().to_str().expect("utf8 state root"));
        config.agents.insert(
            AgentId::new("lyre"),
            egopulse_core::config::AgentConfig::default(),
        );
        let state = egopulse_runtime::test_support::build_state_with_config(
            config,
            Some(Arc::new(StubLlm)),
            None,
            None,
            None,
        );
        let request = VoiceTurnRequest {
            text: "hello".to_string(),
            surface: None,
            session_key: None,
            user_id: None,
            source: None,
            agent_id: Some("LYRE".to_string()),
        };

        // Act
        let response = process_request(&state, request)
            .await
            .expect("configured agent must be accepted");

        // Assert
        assert!(response.ok);
        assert_eq!(response.agent_id, "lyre");
        assert_eq!(response.response, "voice reply");
    }

    #[tokio::test]
    async fn voice_turn_rejects_unknown_agent_id() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let config =
            egopulse_core::test_support::test_config(dir.path().to_str().expect("utf8 state root"));
        let state =
            egopulse_runtime::test_support::build_state_with_config(config, None, None, None, None);
        let request = VoiceTurnRequest {
            text: "hello".to_string(),
            surface: None,
            session_key: None,
            user_id: None,
            source: None,
            agent_id: Some("missing".to_string()),
        };

        // Act
        let response = process_request(&state, request)
            .await
            .expect_err("unknown agent must be rejected");

        // Assert
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(payload["error"], "invalid_agent_id");
    }
}
