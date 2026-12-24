//! Reading saved messages aloud: chunk planning and audio delivery.

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{Response, StatusCode};
use serde_json::json;

use egopulse_core::config::AgentId;
use egopulse_core::conversation::ConversationScope;
use egopulse_core::error::{ClassifiedError, SpeechError};
use egopulse_storage::storage::{MessageKind, SenderKind, call_blocking};

use super::attachments::build_media_response;
use super::{ApiError, ApiResult, WebState, api_error, bad_request, internal_error, not_found};

/// Plans the chunks that read one saved assistant message aloud in its
/// agent's voice.
///
/// # Errors
///
/// `404` for an unknown message or an agent without a voice, `400` for a
/// message that is not an assistant answer, and `422` when it has no text to
/// read.
pub(super) async fn create_message_speech_plan(
    State(state): State<WebState>,
    Path((chat_id, message_id)): Path<(i64, String)>,
) -> ApiResult {
    let message = call_blocking(state.turn.db.clone(), move |db| {
        db.get_message_by_id(chat_id, &message_id)
    })
    .await
    .map_err(|error| {
        tracing::warn!(%error, chat_id, "failed to load message for speech");
        internal_error()
    })?
    .ok_or_else(|| not_found("message_not_found"))?;
    if message.sender_kind != SenderKind::Assistant
        || message.message_kind == MessageKind::TurnFailure
    {
        return Err(bad_request("message_not_speakable"));
    }

    let plan = state
        .turn
        .speech
        .plan_message_speech(
            &AgentId::new(&message.sender_id),
            &message.content,
            ConversationScope::Normal,
        )
        .await
        .map_err(speech_error)?;
    let chunks: Vec<_> = plan
        .chunks
        .iter()
        .map(|chunk| {
            json!({
                "index": chunk.index,
                "asset_key": chunk.asset_key,
                "ready": chunk.ready,
                "url": format!("/api/speech/plans/{}/chunks/{}", plan.plan_id, chunk.index),
            })
        })
        .collect();
    Ok(Json(json!({
        "ok": true,
        "plan_id": plan.plan_id,
        "agent_id": plan.agent_id,
        "chunks": chunks,
    })))
}

/// Serves the audio of one planned chunk, synthesizing it if needed. A client
/// that disconnects drops this future, which cancels the synthesis once nobody
/// else is waiting for it.
///
/// # Errors
///
/// `404` for an unknown or expired plan or index; see [`speech_error`] for
/// synthesis failures.
pub(super) async fn get_speech_chunk(
    State(state): State<WebState>,
    Path((plan_id, index)): Path<(String, usize)>,
) -> Result<Response<Body>, ApiError> {
    let audio = state
        .turn
        .speech
        .synthesize_plan_chunk(&plan_id, index)
        .await
        .map_err(speech_error)?;
    build_media_response(audio.bytes, &audio.mime_type, None)
}

/// The response for a speech failure. The body carries only a code: error
/// details can hold local paths and engine output.
fn speech_error(error: SpeechError) -> ApiError {
    let (status, code) = match &error {
        SpeechError::NotConfigured | SpeechError::VoiceNotConfigured { .. } => {
            (StatusCode::NOT_FOUND, "voice_not_configured")
        }
        SpeechError::VoiceFileNotFound { .. } => (StatusCode::NOT_FOUND, "voice_file_not_found"),
        SpeechError::NoSpeakableText => (StatusCode::UNPROCESSABLE_ENTITY, "no_speakable_text"),
        SpeechError::PlanNotFound { .. } | SpeechError::ChunkOutOfRange { .. } => {
            (StatusCode::NOT_FOUND, error.error_code())
        }
        SpeechError::Cancelled => (StatusCode::SERVICE_UNAVAILABLE, error.error_code()),
        SpeechError::Timeout { .. } => (StatusCode::GATEWAY_TIMEOUT, error.error_code()),
        SpeechError::PayloadTooLarge { .. } => (StatusCode::PAYLOAD_TOO_LARGE, error.error_code()),
        SpeechError::InvalidWorkerResponse(_)
        | SpeechError::ProviderFailed(_)
        | SpeechError::ConcatenationUnsupportedFormat { .. }
        | SpeechError::IncompatibleAudioFormat(_)
        | SpeechError::InvalidWav(_) => (StatusCode::BAD_GATEWAY, error.error_code()),
        SpeechError::Storage(_) | SpeechError::Io(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, error.error_code())
        }
    };
    if status.is_server_error() || matches!(error, SpeechError::VoiceFileNotFound { .. }) {
        tracing::warn!(code = error.error_code(), "speech request failed");
        // Engine output and paths stay out of the default log level.
        tracing::debug!(%error, "speech failure detail");
    }
    api_error(status, code)
}
