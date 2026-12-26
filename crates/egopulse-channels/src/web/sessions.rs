//! Web UI 用のセッション一覧・履歴取得 API。
//!
//! 保存済みセッションを Web 向けのキー形式に正規化して返す。

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use std::collections::HashMap;

use egopulse_core::conversation::{ConversationChanged, ConversationScope};
use egopulse_storage::pulse_core;
use egopulse_storage::storage::{
    MessageKind, SenderKind, StoredMessage, ToolCall, ToolState, call_blocking,
};

use super::{WebState, web_external_chat_id, web_session_key};

const DEFAULT_HISTORY_LIMIT: usize = 300;
const MAX_LIMIT: usize = 500;
const MAX_NAME_CHARS: usize = 200;

/// Message kinds exposed by the Web history API.
///
/// Persisted rows keep their storage taxonomy; tool cards are synthesized from
/// the execution ledger and share the API field without sharing storage kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryMessageKind {
    Message,
    AgentSend,
    SystemEvent,
    ToolResultPreview,
    TurnFailure,
    ToolCall,
}

impl HistoryMessageKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::AgentSend => "agent_send",
            Self::SystemEvent => "system_event",
            Self::ToolResultPreview => "tool_result_preview",
            Self::TurnFailure => "turn_failure",
            Self::ToolCall => "tool_call",
        }
    }
}

impl From<MessageKind> for HistoryMessageKind {
    fn from(kind: MessageKind) -> Self {
        match kind {
            MessageKind::Message => Self::Message,
            MessageKind::AgentSend => Self::AgentSend,
            MessageKind::SystemEvent => Self::SystemEvent,
            MessageKind::ToolResultPreview => Self::ToolResultPreview,
            MessageKind::TurnFailure => Self::TurnFailure,
        }
    }
}

pub(crate) fn parse_chat_id_from_session_key(key: &str) -> Option<i64> {
    key.strip_prefix("chat:")?.parse::<i64>().ok()
}

#[derive(Debug, Deserialize)]
/// Captures query parameters for loading web chat history.
pub(super) struct HistoryQuery {
    pub session_key: Option<String>,
    pub limit: Option<usize>,
    /// Exclusive upper bound for older pages. Omitted loads the newest page.
    pub before_seq: Option<i64>,
}

#[derive(Debug, Serialize)]
/// Describes one persisted session as exposed to the web UI.
pub(super) struct SessionItem {
    pub session_key: String,
    /// User-managed display name; `None` when the session is unnamed.
    pub name: Option<String>,
    pub chat_id: i64,
    pub channel: String,
    pub agent_id: String,
    pub last_message_time: String,
    pub last_message_preview: Option<String>,
    pub archived: bool,
    pub pinned: bool,
}

#[derive(Debug, Deserialize)]
/// Request body for updating the user-facing session metadata.
pub(super) struct UpdateSessionRequest {
    /// Omitted leaves the name untouched; `null` clears it.
    #[serde(default, deserialize_with = "deserialize_optional_field")]
    pub name: Option<Option<String>>,
    #[serde(default)]
    pub archived: Option<bool>,
    #[serde(default)]
    pub pinned: Option<bool>,
}

/// Distinguishes "field omitted" from "field explicitly null" in JSON.
fn deserialize_optional_field<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

/// Lists persisted sessions that can be opened from the web UI.
pub(super) async fn list_sessions(
    State(state): State<WebState>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let db = Arc::clone(&state.turn.db);
    let sessions = match call_blocking(db, |db| db.list_sessions()).await {
        Ok(sessions) => sessions,
        Err(error) => {
            tracing::warn!(error = %error, "failed to list sessions");
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"ok": false, "sessions": [], "error": error.to_string()})),
            ));
        }
    };

    let items = sessions
        .into_iter()
        .map(|session| {
            // All channels share the canonical `chat:{id}` key so the WebUI can
            // round-trip a selected session back to history via `get_chat_by_id`,
            // regardless of the agent-scoped `external_chat_id` shape.
            let session_key = format!("chat:{}", session.chat_id);
            SessionItem {
                session_key,
                name: session.chat_title,
                chat_id: session.chat_id,
                channel: session.channel,
                agent_id: session.agent_id,
                last_message_time: session.last_message_time,
                last_message_preview: session.last_message_preview,
                archived: session.archived,
                pinned: session.pinned,
            }
        })
        .collect::<Vec<_>>();

    Ok(Json(serde_json::json!({"ok": true, "sessions": items})))
}

/// Updates the display name, archive flag, or pin flag of one session.
pub(super) async fn update_session(
    State(state): State<WebState>,
    Path(chat_id): Path<i64>,
    Json(request): Json<UpdateSessionRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if request.name.is_none() && request.archived.is_none() && request.pinned.is_none() {
        return Err(bad_request(
            "at least one of name, archived, pinned is required",
        ));
    }
    let name = match request.name {
        Some(Some(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(bad_request("name must not be empty"));
            }
            if trimmed.chars().count() > MAX_NAME_CHARS {
                return Err(bad_request("name is too long"));
            }
            Some(Some(trimmed.to_string()))
        }
        Some(None) => Some(None),
        None => None,
    };

    let db = Arc::clone(&state.turn.db);
    let updated = match call_blocking(db, move |db| {
        db.update_chat_display_meta(chat_id, name, request.archived, request.pinned)
    })
    .await
    {
        Ok(updated) => updated,
        Err(error) => {
            tracing::warn!(error = %error, chat_id, "failed to update session metadata");
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"ok": false, "error": error.to_string()})),
            ));
        }
    };
    if !updated {
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"ok": false, "error": "session not found"})),
        ));
    }

    state.turn.conversation_events.publish(ConversationChanged {
        scope: ConversationScope::Normal,
        chat_id,
    });

    Ok(Json(serde_json::json!({"ok": true})))
}

fn bad_request(message: &str) -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({"ok": false, "error": message})),
    )
}

/// Returns recent messages for a normalized web session.
pub(super) async fn get_history(
    State(state): State<WebState>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let requested_session_key = query.session_key.as_deref().unwrap_or("main");
    let parsed_chat_id = parse_chat_id_from_session_key(requested_session_key);
    let session_key = parsed_chat_id
        .map(|chat_id| format!("chat:{chat_id}"))
        .unwrap_or_else(|| web_session_key(requested_session_key));
    let limit = query
        .limit
        .unwrap_or(DEFAULT_HISTORY_LIMIT)
        .clamp(1, MAX_LIMIT);
    let before_seq = query.before_seq;
    let db = Arc::clone(&state.turn.db);

    let chat_id = match parsed_chat_id {
        Some(chat_id) => chat_id,
        None => {
            let external_chat_id = web_external_chat_id(&session_key);
            match call_blocking(Arc::clone(&db), {
                let channel = "web".to_string();
                let external_chat_id = external_chat_id.clone();
                move |db| db.resolve_chat_id(&channel, &external_chat_id)
            })
            .await
            {
                Ok(Some(id)) => id,
                Ok(None) => {
                    return Ok(Json(serde_json::json!({
                        "ok": true,
                        "session_key": session_key,
                        "messages": [],
                        "next_before_seq": null,
                        "newest_seq": null,
                    })));
                }
                Err(error) => {
                    tracing::warn!(session_key = %session_key, error = %error, "failed to resolve web session");
                    return Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(
                            serde_json::json!({"ok": false, "messages": [], "error": error.to_string()}),
                        ),
                    ));
                }
            }
        }
    };

    let page = match call_blocking(db, move |db| {
        let messages = db.get_messages_before(chat_id, before_seq, limit)?;
        let message_ids: Vec<String> = messages.iter().map(|message| message.id.clone()).collect();
        let tool_calls = db.get_tool_calls_for_messages(chat_id, &message_ids)?;
        let mut pulse_intentions = HashMap::new();
        for message in &messages {
            let Some(pulse_message) = pulse_core::message_id::parse(&message.id) else {
                continue;
            };
            if pulse_intentions.contains_key(pulse_message.run_id) {
                continue;
            }
            let intention_id = db
                .get_pulse_run(pulse_message.run_id)?
                .map(|run| run.intention_id);
            pulse_intentions.insert(pulse_message.run_id.to_string(), intention_id);
        }
        let oldest_seq = messages.iter().filter_map(|message| message.seq).min();
        let newest_seq = messages.iter().filter_map(|message| message.seq).max();
        let has_older = match oldest_seq {
            Some(seq) => db.has_messages_before(chat_id, seq)?,
            None => false,
        };
        let next_before_seq = if has_older { oldest_seq } else { None };
        Ok::<_, egopulse_core::error::StorageError>(HistoryPage {
            messages,
            tool_calls,
            pulse_intentions,
            next_before_seq,
            newest_seq,
        })
    })
    .await
    {
        Ok(page) => page,
        Err(error) => {
            tracing::warn!(chat_id, error = %error, "failed to load message history");
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"ok": false, "messages": [], "error": error.to_string()})),
            ));
        }
    };
    let HistoryPage {
        messages,
        tool_calls,
        pulse_intentions,
        next_before_seq,
        newest_seq,
    } = page;

    // The storage query is scoped to this page's messages, so every returned
    // tool call belongs directly after its parent message.
    let mut tools_by_message: HashMap<&str, Vec<&ToolCall>> = HashMap::new();
    for tool_call in &tool_calls {
        tools_by_message
            .entry(tool_call.message_id.as_str())
            .or_default()
            .push(tool_call);
    }

    // Order messages by timestamp and attach each tool card to its parent,
    // regardless of timestamp skew between the tables. Result preview rows are
    // a persisted render fallback; the structured ledger cards are the source
    // of truth, so the preview row itself is omitted from the API history.
    let mut sorted_messages: Vec<&StoredMessage> = messages.iter().collect();
    sorted_messages.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));

    let mut entries: Vec<serde_json::Value> = Vec::new();
    for message in &sorted_messages {
        // Empty tool anchors have no narration; emitting them splits tool groups per step.
        let anchors_tools = tools_by_message.contains_key(message.id.as_str());
        let empty_anchor = anchors_tools
            && message.sender_kind == SenderKind::Assistant
            && message.content.trim().is_empty();
        if message.message_kind != MessageKind::ToolResultPreview && !empty_anchor {
            entries.push(serde_json::json!({
                "id": message.id,
                "sender_id": message.sender_id,
                "sender_kind": message.sender_kind.to_string(),
                "content": message.content,
                "timestamp": message.timestamp,
                "message_kind": HistoryMessageKind::from(message.message_kind).as_str(),
                "finish_reason": message.finish_reason,
                "pulse": pulse_entry(&message.id, &pulse_intentions),
            }));
        }
        if let Some(tools) = tools_by_message.remove(message.id.as_str()) {
            for tool_call in tools {
                entries.push(tool_call_entry(tool_call, &pulse_intentions));
            }
        }
    }

    let messages_json: Vec<serde_json::Value> = entries;

    Ok(Json(serde_json::json!({
        "ok": true,
        "session_key": session_key,
        "messages": messages_json,
        "next_before_seq": next_before_seq,
        "newest_seq": newest_seq,
    })))
}

/// Builds the `message_kind: "tool_call"` JSON entry for a persisted tool
/// call, decoding its structured input/output payload for the WebUI card.
///
/// The card status follows the ledger `state`, not the presence of an output:
/// failed and uncertain calls carry no output by design, so deriving `pending`
/// from a missing output would freeze them as running forever.
fn tool_call_duration_ms(tool_call: &ToolCall) -> Option<i64> {
    let started = chrono::DateTime::parse_from_rfc3339(tool_call.started_at.as_deref()?).ok()?;
    let finished = chrono::DateTime::parse_from_rfc3339(tool_call.finished_at.as_deref()?).ok()?;
    let ms = finished.signed_duration_since(started).num_milliseconds();
    (ms >= 0).then_some(ms)
}

fn tool_call_entry(tool_call: &ToolCall, pulse_intentions: &PulseIntentions) -> serde_json::Value {
    let input = serde_json::from_str::<serde_json::Value>(&tool_call.tool_input)
        .unwrap_or(serde_json::Value::Null);
    let mut attachments = serde_json::json!([]);
    let (status, result) = match (&tool_call.state, tool_call.tool_output.as_ref()) {
        // The ledger state is the source of truth for the card status; the
        // output only carries the result body.
        (ToolState::Succeeded, Some(output)) => {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(output)
                && let Some(value) = parsed.get("attachments").filter(|value| value.is_array())
            {
                attachments = value.clone();
            }
            let result =
                egopulse_runtime::agent_loop::message_format::extract_tool_result_text(output);
            ("success".to_string(), result)
        }
        (ToolState::Succeeded, None) => ("success".to_string(), String::new()),
        (ToolState::Failed, _) => {
            let result = tool_call.error_message.clone().unwrap_or_else(|| {
                tool_call
                    .error_kind
                    .clone()
                    .unwrap_or_else(|| "tool execution failed".to_string())
            });
            ("error".to_string(), result)
        }
        (ToolState::Uncertain, _) => (
            "uncertain".to_string(),
            "interrupted before the result was recorded".to_string(),
        ),
        (ToolState::Pending | ToolState::Running, _) => ("pending".to_string(), String::new()),
    };
    let mut payload = serde_json::json!({
        "tool": tool_call.tool_name,
        "status": status,
        "result": result,
        "input": input,
        "attachments": attachments,
    });
    if let Some(duration_ms) = tool_call_duration_ms(tool_call) {
        payload["duration_ms"] = serde_json::json!(duration_ms);
    }
    if let Some(error_kind) = &tool_call.error_kind {
        payload["error_kind"] = serde_json::json!(error_kind);
    }
    serde_json::json!({
        "id": format!("tool:{}", tool_call.id),
        "sender_id": "assistant",
        "sender_kind": "assistant",
        "content": serde_json::to_string(&payload).unwrap_or_default(),
        "timestamp": tool_call.timestamp,
        "message_kind": HistoryMessageKind::ToolCall.as_str(),
        "pulse": pulse_entry(&tool_call.message_id, pulse_intentions),
    })
}

/// Pulse run ID → intention ID, for the runs that appear in one history page.
/// A run whose record is gone maps to `None`.
type PulseIntentions = HashMap<String, Option<String>>;

/// One history page as loaded from storage, before shaping for the WebUI.
struct HistoryPage {
    messages: Vec<StoredMessage>,
    tool_calls: Vec<ToolCall>,
    pulse_intentions: PulseIntentions,
    next_before_seq: Option<i64>,
    newest_seq: Option<i64>,
}

/// Builds the `pulse` field of a history entry: which Pulse activation the
/// row belongs to and its role there, or `null` for rows outside any
/// activation. Tool calls pass their parent message ID.
fn pulse_entry(message_id: &str, pulse_intentions: &PulseIntentions) -> serde_json::Value {
    let Some(pulse_message) = pulse_core::message_id::parse(message_id) else {
        return serde_json::Value::Null;
    };
    let intention_id = pulse_intentions
        .get(pulse_message.run_id)
        .cloned()
        .flatten();
    serde_json::json!({
        "run_id": pulse_message.run_id,
        "role": pulse_message.role.as_str(),
        "intention_id": intention_id,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        UpdateSessionRequest, get_history, list_sessions, parse_chat_id_from_session_key,
        update_session,
    };
    use axum::Json;
    use axum::extract::{Path, Query, State};
    use axum::http::StatusCode;

    use crate::web::{RunHub, WebState};
    use egopulse_core::error::LlmError;
    use egopulse_core::messages::Message;
    use egopulse_runtime::llm::{LlmProvider, MessagesResponse};
    use egopulse_runtime::test_support::build_state_with_provider;
    use egopulse_storage::storage::{MessageKind, StoredMessage};
    use std::sync::Arc;

    struct DummyLlm;

    #[async_trait::async_trait]
    impl LlmProvider for DummyLlm {
        fn provider_name(&self) -> &str {
            "dummy"
        }

        fn model_name(&self) -> &str {
            "dummy"
        }

        async fn send_message(
            &self,
            _system: &str,
            _messages: Arc<Vec<Message>>,
            _tools: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
        ) -> Result<MessagesResponse, LlmError> {
            panic!("handler tests should not call LLM")
        }

        async fn send_message_streaming(
            &self,
            system: &str,
            messages: Arc<Vec<Message>>,
            tools: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
            on_delta: &(dyn Fn(String) + Send + Sync),
        ) -> Result<MessagesResponse, LlmError> {
            let _ = on_delta;
            self.send_message(system, messages, tools).await
        }
    }

    fn test_web_state(dir: &tempfile::TempDir) -> WebState {
        let state_root = dir.path().to_string_lossy().to_string();
        let app_state = build_state_with_provider(&state_root, Box::new(DummyLlm));
        WebState {
            turn: Arc::new(app_state.clone()),
            mcp_manager: None,
            instance_lock_held: false,
            config_path: None,
            run_hub: RunHub::default(),
            active_ws_connections: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            push: crate::web::push::test_transport(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_tool_call_for_test(
        db: &egopulse_storage::storage::Database,
        id: &str,
        chat_id: i64,
        message_id: &str,
        tool_name: &str,
        tool_input: &str,
        tool_output: Option<&str>,
        timestamp: &str,
    ) -> Result<(), egopulse_core::error::StorageError> {
        let conn = egopulse_storage::test_support::connection(db)?;
        conn.execute(
            "INSERT INTO tool_calls
                 (id, chat_id, message_id, tool_name, tool_input, tool_output, timestamp, state)
              VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'succeeded')",
            rusqlite::params![
                id,
                chat_id,
                message_id,
                tool_name,
                tool_input,
                tool_output,
                timestamp
            ],
        )?;
        Ok(())
    }

    fn insert_web_chat(
        db: &egopulse_storage::storage::Database,
        external_chat_id: &str,
        agent_id: &str,
    ) -> i64 {
        let conn = egopulse_storage::test_support::connection(db).expect("pool");
        conn.execute(
            "INSERT INTO chats (channel, external_chat_id, chat_type, agent_id, last_message_time)
             VALUES ('web', ?1, 'dm', ?2, '2024-01-01T00:00:00Z')",
            rusqlite::params![external_chat_id, agent_id],
        )
        .expect("insert chat");
        conn.query_row(
            "SELECT chat_id FROM chats WHERE channel = 'web' AND external_chat_id = ?1",
            rusqlite::params![external_chat_id],
            |row| row.get::<_, i64>(0),
        )
        .expect("get chat_id")
    }

    #[tokio::test]
    async fn api_sessions_returns_agent_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);

        insert_web_chat(&db, "web:session-1", "lyre");
        insert_web_chat(&db, "web:session-2", "ace");
        insert_web_chat(&db, "web:session-3", "vega");

        let result = list_sessions(State(web_state)).await.expect("ok");
        let body = result.0;
        let sessions = body["sessions"].as_array().expect("sessions array");
        assert_eq!(sessions.len(), 3);

        let agent_ids: Vec<&str> = sessions
            .iter()
            .map(|s| s["agent_id"].as_str().expect("agent_id present"))
            .collect();
        assert!(agent_ids.contains(&"lyre"));
        assert!(agent_ids.contains(&"ace"));
        assert!(agent_ids.contains(&"vega"));
    }

    #[tokio::test]
    async fn api_sessions_exposes_name_and_organization_state() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);
        let chat_id = insert_web_chat(&db, "web:session-1:agent:lyre", "lyre");

        // Act
        let result = list_sessions(State(web_state.clone())).await.expect("ok");

        // Assert
        let sessions = result.0["sessions"].as_array().expect("sessions").clone();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["chat_id"], chat_id);
        assert!(sessions[0]["name"].is_null());
        assert_eq!(sessions[0]["archived"], false);
        assert_eq!(sessions[0]["pinned"], false);
    }

    #[tokio::test]
    async fn update_session_sets_and_clears_name() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);
        let chat_id = insert_web_chat(&db, "web:session-1:agent:lyre", "lyre");

        // Act
        let _ = update_session(
            State(web_state.clone()),
            Path(chat_id),
            Json(UpdateSessionRequest {
                name: Some(Some("  設計相談  ".to_string())),
                archived: None,
                pinned: None,
            }),
        )
        .await
        .expect("rename ok");

        // Assert
        let sessions = list_sessions(State(web_state.clone())).await.expect("ok");
        assert_eq!(sessions.0["sessions"][0]["name"], "設計相談");

        // Act: clear the name
        let _ = update_session(
            State(web_state.clone()),
            Path(chat_id),
            Json(UpdateSessionRequest {
                name: Some(None),
                archived: None,
                pinned: None,
            }),
        )
        .await
        .expect("clear ok");

        // Assert
        let sessions = list_sessions(State(web_state)).await.expect("ok");
        assert!(sessions.0["sessions"][0]["name"].is_null());
    }

    #[tokio::test]
    async fn update_session_toggles_archive_and_pin_independently() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);
        let chat_id = insert_web_chat(&db, "web:session-1:agent:lyre", "lyre");

        // Act
        let _ = update_session(
            State(web_state.clone()),
            Path(chat_id),
            Json(UpdateSessionRequest {
                name: None,
                archived: Some(true),
                pinned: Some(true),
            }),
        )
        .await
        .expect("archive and pin ok");

        // Assert: pin state survives archiving
        let sessions = list_sessions(State(web_state.clone())).await.expect("ok");
        assert_eq!(sessions.0["sessions"][0]["archived"], true);
        assert_eq!(sessions.0["sessions"][0]["pinned"], true);

        // Act: unarchive only
        let _ = update_session(
            State(web_state.clone()),
            Path(chat_id),
            Json(UpdateSessionRequest {
                name: None,
                archived: Some(false),
                pinned: None,
            }),
        )
        .await
        .expect("unarchive ok");

        // Assert
        let sessions = list_sessions(State(web_state)).await.expect("ok");
        assert_eq!(sessions.0["sessions"][0]["archived"], false);
        assert_eq!(sessions.0["sessions"][0]["pinned"], true);
    }

    #[tokio::test]
    async fn update_session_publishes_conversation_change() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);
        let chat_id = insert_web_chat(&db, "web:session-1:agent:lyre", "lyre");
        let mut events = web_state.turn.conversation_events.subscribe();

        // Act
        let _ = update_session(
            State(web_state),
            Path(chat_id),
            Json(UpdateSessionRequest {
                name: Some(Some("named".to_string())),
                archived: None,
                pinned: None,
            }),
        )
        .await
        .expect("rename ok");

        // Assert
        let event = events.recv().await.expect("conversation change");
        assert_eq!(event.chat_id, chat_id);
    }

    #[tokio::test]
    async fn update_session_rejects_invalid_requests() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);
        let chat_id = insert_web_chat(&db, "web:session-1:agent:lyre", "lyre");

        // Act / Assert: empty name
        let empty = update_session(
            State(web_state.clone()),
            Path(chat_id),
            Json(UpdateSessionRequest {
                name: Some(Some("   ".to_string())),
                archived: None,
                pinned: None,
            }),
        )
        .await;
        assert_eq!(empty.expect_err("empty name").0, StatusCode::BAD_REQUEST);

        // Act / Assert: no fields
        let none = update_session(
            State(web_state.clone()),
            Path(chat_id),
            Json(UpdateSessionRequest {
                name: None,
                archived: None,
                pinned: None,
            }),
        )
        .await;
        assert_eq!(none.expect_err("no fields").0, StatusCode::BAD_REQUEST);

        // Act / Assert: unknown session
        let missing = update_session(
            State(web_state),
            Path(chat_id + 999),
            Json(UpdateSessionRequest {
                name: None,
                archived: Some(true),
                pinned: None,
            }),
        )
        .await;
        assert_eq!(
            missing.expect_err("missing session").0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn api_history_returns_message_kind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);

        let chat_id = insert_web_chat(&db, "web:main", "default");

        let msg_message = StoredMessage::user(chat_id, "user:web".to_string(), "hello".to_string());
        db.store_message_only(&msg_message).expect("store message");

        let mut msg_event =
            StoredMessage::user(chat_id, "system".to_string(), "system event".to_string());
        msg_event.message_kind = MessageKind::SystemEvent;
        db.store_message_only(&msg_event).expect("store event");

        let query = Query(super::HistoryQuery {
            session_key: Some("main".to_string()),
            limit: None,
            before_seq: None,
        });
        let result = get_history(State(web_state), query).await.expect("ok");
        let body = result.0;

        let messages = body["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 2);

        let kinds: Vec<&str> = messages
            .iter()
            .map(|m| m["message_kind"].as_str().expect("message_kind present"))
            .collect();
        assert!(kinds.contains(&"message"));
        assert!(kinds.contains(&"system_event"));
    }

    #[tokio::test]
    async fn api_history_reports_the_model_finish_reason() {
        // Arrange: one truncated answer next to a complete one.
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);
        let chat_id = insert_web_chat(&db, "web:main", "default");

        let mut truncated =
            StoredMessage::assistant(chat_id, "lyre".to_string(), "partial".to_string());
        truncated.id = "truncated-1".to_string();
        truncated.finish_reason = Some("max_output_tokens".to_string());
        db.store_message_only(&truncated).expect("store truncated");
        let complete =
            StoredMessage::assistant(chat_id, "lyre".to_string(), "complete".to_string());
        db.store_message_only(&complete).expect("store complete");

        let query = Query(super::HistoryQuery {
            session_key: Some("main".to_string()),
            limit: None,
            before_seq: None,
        });

        // Act
        let result = get_history(State(web_state), query).await.expect("ok");

        // Assert
        let messages = result.0["messages"].as_array().expect("messages array");
        let truncated = messages
            .iter()
            .find(|message| message["id"] == "truncated-1")
            .expect("truncated row");
        assert_eq!(truncated["finish_reason"], "max_output_tokens");
        let complete = messages
            .iter()
            .find(|message| message["content"] == "complete")
            .expect("complete row");
        assert!(complete["finish_reason"].is_null());
    }

    #[tokio::test]
    async fn api_history_paginates_with_seq_cursor() {
        // Arrange: five committed messages and a page size of two.
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);
        let chat_id = insert_web_chat(&db, "web:session-page:agent:lyre", "lyre");
        for index in 0..5 {
            let message = StoredMessage::user(
                chat_id,
                "user:web".to_string(),
                format!("page message {index}"),
            );
            db.store_message_only(&message).expect("store message");
        }

        // Act: newest page.
        let first = get_history(
            State(web_state.clone()),
            Query(super::HistoryQuery {
                session_key: Some(format!("chat:{chat_id}")),
                limit: Some(2),
                before_seq: None,
            }),
        )
        .await
        .expect("first page")
        .0;

        // Assert: newest rows in display order, with the oldest row as cursor.
        let contents: Vec<&str> = first["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .map(|m| m["content"].as_str().expect("content"))
            .collect();
        assert_eq!(contents, ["page message 3", "page message 4"]);
        assert_eq!(first["next_before_seq"].as_i64(), Some(4));
        assert_eq!(first["newest_seq"].as_i64(), Some(5));

        // Act: second page below the cursor.
        let second = get_history(
            State(web_state.clone()),
            Query(super::HistoryQuery {
                session_key: Some(format!("chat:{chat_id}")),
                limit: Some(2),
                before_seq: Some(4),
            }),
        )
        .await
        .expect("second page")
        .0;
        let contents: Vec<&str> = second["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .map(|m| m["content"].as_str().expect("content"))
            .collect();
        assert_eq!(contents, ["page message 1", "page message 2"]);
        assert_eq!(second["next_before_seq"].as_i64(), Some(2));
        assert_eq!(second["newest_seq"].as_i64(), Some(3));

        // Act: final page.
        let third = get_history(
            State(web_state),
            Query(super::HistoryQuery {
                session_key: Some(format!("chat:{chat_id}")),
                limit: Some(2),
                before_seq: Some(2),
            }),
        )
        .await
        .expect("third page")
        .0;
        let contents: Vec<&str> = third["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .map(|m| m["content"].as_str().expect("content"))
            .collect();
        assert_eq!(contents, ["page message 0"]);
        assert!(third["next_before_seq"].is_null());
        assert_eq!(third["newest_seq"].as_i64(), Some(1));
    }

    #[tokio::test]
    async fn api_history_clamps_zero_limit_to_one() {
        // Arrange: an explicit zero would otherwise look like an empty final
        // page and hide the rest of the history from a paginating client.
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);
        let chat_id = insert_web_chat(&db, "web:session-zero:agent:lyre", "lyre");
        for index in 0..2 {
            db.store_message_only(&StoredMessage::user(
                chat_id,
                "user:web".to_string(),
                format!("zero {index}"),
            ))
            .expect("store message");
        }

        // Act
        let body = get_history(
            State(web_state),
            Query(super::HistoryQuery {
                session_key: Some(format!("chat:{chat_id}")),
                limit: Some(0),
                before_seq: None,
            }),
        )
        .await
        .expect("zero limit")
        .0;

        // Assert
        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["content"], "zero 1");
        assert_eq!(body["next_before_seq"].as_i64(), Some(2));
        assert_eq!(body["newest_seq"].as_i64(), Some(2));
    }

    #[tokio::test]
    async fn api_history_preview_only_page_still_advances_cursor() {
        // Arrange: three visible messages followed by three hidden result
        // previews. A page whose rows are all hidden returns no entries but
        // must still hand the client a cursor for the next page.
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);
        let chat_id = insert_web_chat(&db, "web:session-previews:agent:lyre", "lyre");
        for index in 0..3 {
            db.store_message_only(&StoredMessage::user(
                chat_id,
                "user:web".to_string(),
                format!("visible {index}"),
            ))
            .expect("store visible");
        }
        for index in 0..3 {
            let summary = StoredMessage::tool_result_preview(
                chat_id,
                "lyre".to_string(),
                format!("[tool_result]: hidden {index}"),
                format!("parent-{index}"),
            );
            db.store_message_only(&summary).expect("store preview");
        }

        // Act: the newest three rows are all previews.
        let first = get_history(
            State(web_state.clone()),
            Query(super::HistoryQuery {
                session_key: Some(format!("chat:{chat_id}")),
                limit: Some(3),
                before_seq: None,
            }),
        )
        .await
        .expect("preview page")
        .0;

        // Assert: empty projection, but the cursor still points below it.
        assert!(first["messages"].as_array().expect("messages").is_empty());
        assert_eq!(first["next_before_seq"].as_i64(), Some(4));
        assert_eq!(first["newest_seq"].as_i64(), Some(6));

        // Act: the next page reaches the visible rows.
        let second = get_history(
            State(web_state),
            Query(super::HistoryQuery {
                session_key: Some(format!("chat:{chat_id}")),
                limit: Some(10),
                before_seq: Some(4),
            }),
        )
        .await
        .expect("visible page")
        .0;

        // Assert
        let contents: Vec<&str> = second["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .map(|m| m["content"].as_str().expect("content"))
            .collect();
        assert_eq!(contents, ["visible 0", "visible 1", "visible 2"]);
        assert!(second["next_before_seq"].is_null());
    }

    #[tokio::test]
    async fn api_sessions_exposes_chat_id_key_regardless_of_external_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);

        let chat_id = insert_web_chat(&db, "web:session-1:agent:lyre", "lyre");

        let result = list_sessions(State(web_state)).await.expect("ok");
        let body = result.0;
        let sessions = body["sessions"].as_array().expect("sessions array");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["session_key"], format!("chat:{chat_id}"));
    }

    #[tokio::test]
    async fn api_history_interleaves_tool_calls() {
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);

        let chat_id = insert_web_chat(&db, "web:session-tool:agent:lyre", "lyre");

        let user_msg = StoredMessage::user(
            chat_id,
            "user:web".to_string(),
            "please read the file".to_string(),
        );
        db.store_message_only(&user_msg)
            .expect("store user message");

        // Tool calls are anchored to their issuing assistant message and carry
        // a structured JSON payload (result/status), matching what
        // format_tool_result persists.
        let assistant_msg =
            StoredMessage::assistant(chat_id, "lyre".to_string(), "読みます".to_string());
        db.store_message_only(&assistant_msg)
            .expect("store assistant message");
        insert_tool_call_for_test(
            &db,
            "call-1",
            chat_id,
            &assistant_msg.id,
            "read",
            r#"{"path":"a.txt"}"#,
            Some(r#"{"result":"file contents","status":"success"}"#),
            "2024-01-01T00:00:01Z",
        )
        .expect("store tool call");

        let query = Query(super::HistoryQuery {
            session_key: Some(format!("chat:{chat_id}")),
            limit: None,
            before_seq: None,
        });
        let result = get_history(State(web_state), query).await.expect("ok");
        let body = result.0;
        let messages = body["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 3, "user + assistant + tool card");

        let tool_message = messages
            .iter()
            .find(|m| m["message_kind"] == "tool_call")
            .expect("tool message present");
        assert_eq!(tool_message["id"], "tool:call-1");
        let content = serde_json::from_str::<serde_json::Value>(
            tool_message["content"].as_str().expect("content string"),
        )
        .expect("content json");
        assert_eq!(content["tool"], "read");
        assert_eq!(content["status"], "success");
        assert_eq!(content["result"], "file contents");
        assert_eq!(content["input"]["path"], "a.txt");
        assert_eq!(content["attachments"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn api_history_exposes_send_attachment_metadata() {
        // Arrange: a successful send_attachment result carries the stored
        // attachment metadata that the Web timeline renders as an audio card.
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);
        let chat_id = insert_web_chat(&db, "web:session-attachment:agent:lyre", "lyre");

        let assistant_msg =
            StoredMessage::assistant(chat_id, "lyre".to_string(), "sending audio".to_string());
        db.store_message_only(&assistant_msg)
            .expect("store assistant message");
        insert_tool_call_for_test(&db,
            "call-audio",
            chat_id,
            &assistant_msg.id,
            "send_attachment",
            r#"{"attachment_path":"media/reply.mp3"}"#,
            Some(
                r#"{"result":"Attachment sent successfully","status":"success","attachments":[{"id":"00000000-0000-4000-8000-000000000000.mp3","filename":"reply.mp3","content_type":"audio/mpeg","size_bytes":1234}]}"#,
            ),
            "2024-01-01T00:00:01Z",
        )
        .expect("store tool call");

        // Act
        let query = Query(super::HistoryQuery {
            session_key: Some(format!("chat:{chat_id}")),
            limit: None,
            before_seq: None,
        });
        let result = get_history(State(web_state), query).await.expect("ok");

        // Assert
        let body = result.0;
        let messages = body["messages"].as_array().expect("messages array");
        let tool_message = messages
            .iter()
            .find(|m| m["message_kind"] == "tool_call")
            .expect("tool message present");
        let content = serde_json::from_str::<serde_json::Value>(
            tool_message["content"].as_str().expect("content string"),
        )
        .expect("content json");
        let attachments = content["attachments"].as_array().expect("attachments");
        assert_eq!(attachments.len(), 1);
        assert_eq!(
            attachments[0]["id"],
            "00000000-0000-4000-8000-000000000000.mp3"
        );
        assert_eq!(attachments[0]["filename"], "reply.mp3");
        assert_eq!(attachments[0]["content_type"], "audio/mpeg");
        assert_eq!(attachments[0]["size_bytes"], 1234);
    }

    #[tokio::test]
    async fn api_history_marks_failed_and_uncertain_tool_calls() {
        // Arrange: calls that ended without an output — a recorded failure and
        // one left uncertain by an interruption — must surface as error cards,
        // never as perpetually running ones.
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);

        let chat_id = insert_web_chat(&db, "web:session-failed:agent:lyre", "lyre");
        let assistant_msg =
            StoredMessage::assistant(chat_id, "lyre".to_string(), "working".to_string());
        db.store_message_only(&assistant_msg)
            .expect("store assistant message");

        insert_tool_call_for_test(
            &db,
            "call-failed",
            chat_id,
            &assistant_msg.id,
            "shell",
            r#"{"command":"exit 1"}"#,
            None,
            "2024-01-01T00:00:01Z",
        )
        .expect("store failed tool call");
        insert_tool_call_for_test(
            &db,
            "call-uncertain",
            chat_id,
            &assistant_msg.id,
            "read",
            r#"{"path":"b.txt"}"#,
            None,
            "2024-01-01T00:00:02Z",
        )
        .expect("store uncertain tool call");

        let mark = |id: &str, sql: &str| {
            egopulse_storage::test_support::connection(&db)
                .expect("conn")
                .execute(sql, rusqlite::params![id])
                .expect("mark tool call");
        };
        mark(
            "call-failed",
            "UPDATE tool_calls SET state = 'failed', error_kind = 'exec_error', \
             error_message = 'command exited with code 1', \
             started_at = '2024-01-01T00:00:01.000Z', \
             finished_at = '2024-01-01T00:00:01.245Z' WHERE id = ?1",
        );
        mark(
            "call-uncertain",
            "UPDATE tool_calls SET state = 'uncertain' WHERE id = ?1",
        );

        // Act
        let query = Query(super::HistoryQuery {
            session_key: Some(format!("chat:{chat_id}")),
            limit: None,
            before_seq: None,
        });
        let result = get_history(State(web_state), query).await.expect("ok");
        let messages = result.0["messages"].as_array().expect("messages array");

        // Assert
        let content_for = |id: &str| {
            let entry = messages
                .iter()
                .find(|m| m["id"] == format!("tool:{id}"))
                .expect("tool entry present");
            serde_json::from_str::<serde_json::Value>(
                entry["content"].as_str().expect("content string"),
            )
            .expect("content json")
        };

        let failed = content_for("call-failed");
        assert_eq!(failed["status"], "error");
        assert_eq!(failed["error_kind"], "exec_error");
        assert_eq!(failed["duration_ms"], 245);
        assert_eq!(failed["result"], "command exited with code 1");

        let uncertain = content_for("call-uncertain");
        assert_eq!(uncertain["status"], "uncertain");
        assert!(uncertain.get("duration_ms").is_none());
        assert_eq!(
            uncertain["result"],
            "interrupted before the result was recorded"
        );
    }

    #[tokio::test]
    async fn api_history_trusts_ledger_state_over_output_status() {
        // The ledger state is the source of truth for the card status: even
        // if a succeeded row's stored output claims a different status (a
        // malformed payload), the card stays success.
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);

        let chat_id = insert_web_chat(&db, "web:session-status:agent:lyre", "lyre");
        let assistant_msg =
            StoredMessage::assistant(chat_id, "lyre".to_string(), "reading".to_string());
        db.store_message_only(&assistant_msg)
            .expect("store assistant message");
        insert_tool_call_for_test(
            &db,
            "call-1",
            chat_id,
            &assistant_msg.id,
            "read",
            r#"{"path":"a.txt"}"#,
            Some(r#"{"result":"file contents","status":"error"}"#),
            "2024-01-01T00:00:01Z",
        )
        .expect("store tool call");

        let query = Query(super::HistoryQuery {
            session_key: Some(format!("chat:{chat_id}")),
            limit: None,
            before_seq: None,
        });
        let result = get_history(State(web_state), query).await.expect("ok");
        let messages = result.0["messages"].as_array().expect("messages array");
        let tool_message = messages
            .iter()
            .find(|m| m["message_kind"] == "tool_call")
            .expect("tool message present");
        let content = serde_json::from_str::<serde_json::Value>(
            tool_message["content"].as_str().expect("content string"),
        )
        .expect("content json");
        assert_eq!(content["status"], "success");
        assert_eq!(content["result"], "file contents");
    }

    #[tokio::test]
    async fn api_history_skips_tool_result_preview_rows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);

        let chat_id = insert_web_chat(&db, "web:session-preview:agent:lyre", "lyre");

        // A result preview row is persisted as a render fallback, while the
        // structured tool card comes from the ledger. The API omits the
        // preview row by message_kind, never by sniffing its content.
        let narration_msg =
            StoredMessage::assistant(chat_id, "lyre".to_string(), "読みますね".to_string());
        let narration_id = narration_msg.id.clone();
        db.store_message_only(&narration_msg)
            .expect("store tool_call narration");
        insert_tool_call_for_test(
            &db,
            "call-narration",
            chat_id,
            &narration_id,
            "read",
            r#"{"path":"a.txt"}"#,
            Some(r#"{"result":"file contents","status":"success"}"#),
            "2026-09-12T00:00:01Z",
        )
        .expect("store narration tool call");
        for (content, parent) in [
            ("[tool_result]: file contents", narration_id.clone()),
            ("[tool_error]: boom", "parent-error".to_string()),
        ] {
            let summary = StoredMessage::tool_result_preview(
                chat_id,
                "lyre".to_string(),
                content.to_string(),
                parent,
            );
            db.store_message_only(&summary)
                .expect("store tool result preview");
        }

        // Ordinary assistant messages that merely contain marker-looking text
        // remain visible verbatim.
        db.store_message_only(&StoredMessage::assistant(
            chat_id,
            "lyre".to_string(),
            "[tool_call] write".to_string(),
        ))
        .expect("store marker-like assistant text");
        db.store_message_only(&StoredMessage::assistant(
            chat_id,
            "lyre".to_string(),
            "hello there".to_string(),
        ))
        .expect("store plain assistant");

        let query = Query(super::HistoryQuery {
            session_key: Some(format!("chat:{chat_id}")),
            limit: None,
            before_seq: None,
        });
        let result = get_history(State(web_state), query).await.expect("ok");
        let messages = result.0["messages"]
            .as_array()
            .expect("messages array")
            .clone();

        let contents: Vec<&str> = messages
            .iter()
            .map(|m| m["content"].as_str().expect("content string"))
            .collect();
        assert_eq!(
            messages.len(),
            4,
            "narration + card + two plain: {contents:?}"
        );
        assert!(contents.contains(&"読みますね"));
        assert!(contents.contains(&"[tool_call] write"));
        assert!(contents.contains(&"hello there"));
        assert!(!contents.contains(&"[tool_result]: file contents"));
        assert!(!contents.contains(&"[tool_error]: boom"));
        assert!(
            messages
                .iter()
                .any(|m| m["message_kind"] == "tool_call" && m["id"] == "tool:call-narration")
        );
    }

    #[tokio::test]
    async fn api_history_leaves_unrelated_tool_call_mentions_untouched() {
        // An ordinary answer that merely mentions the `[tool_call]` format —
        // without ever issuing a tool call — must survive the refetch
        // verbatim. The narration strip applies only to messages that
        // actually own tool calls.
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);

        let chat_id = insert_web_chat(&db, "web:session-mention:agent:lyre", "lyre");
        db.store_message_only(&StoredMessage::assistant(
            chat_id,
            "lyre".to_string(),
            "内部形式は [tool_call] read のようになります".to_string(),
        ))
        .expect("store mentioning assistant");
        db.store_message_only(&StoredMessage::user(
            chat_id,
            "user:web".to_string(),
            "メモ: [tool_call] write を試す".to_string(),
        ))
        .expect("store mentioning user");

        let query = Query(super::HistoryQuery {
            session_key: Some(format!("chat:{chat_id}")),
            limit: None,
            before_seq: None,
        });
        let result = get_history(State(web_state), query).await.expect("ok");
        let body = result.0;
        let messages = body["messages"].as_array().expect("messages array");

        let contents: Vec<&str> = messages
            .iter()
            .map(|m| m["content"].as_str().expect("content string"))
            .collect();
        assert_eq!(messages.len(), 2);
        assert!(contents.contains(&"内部形式は [tool_call] read のようになります"));
        assert!(contents.contains(&"メモ: [tool_call] write を試す"));
    }

    #[tokio::test]
    async fn api_history_keeps_ordinary_answers_starting_with_markers() {
        // An ordinary final answer that merely starts with a preview marker —
        // without ever issuing a tool call — must stay visible. Preview rows
        // are identified by structure (attached tool calls, or a parent link
        // for result summaries), never by text alone.
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);

        let chat_id = insert_web_chat(&db, "web:session-leading-marker:agent:lyre", "lyre");
        db.store_message_only(&StoredMessage::assistant(
            chat_id,
            "lyre".to_string(),
            "[tool_call] read は内部で使われる表現です。".to_string(),
        ))
        .expect("store leading-marker assistant");
        db.store_message_only(&StoredMessage::assistant(
            chat_id,
            "lyre".to_string(),
            "[tool_result]: ただの説明文です".to_string(),
        ))
        .expect("store leading-marker result-like");

        let query = Query(super::HistoryQuery {
            session_key: Some(format!("chat:{chat_id}")),
            limit: None,
            before_seq: None,
        });
        let result = get_history(State(web_state), query).await.expect("ok");
        let body = result.0;
        let messages = body["messages"].as_array().expect("messages array");

        let contents: Vec<&str> = messages
            .iter()
            .map(|m| m["content"].as_str().expect("content string"))
            .collect();
        assert_eq!(messages.len(), 2, "both answers stay: {contents:?}");
        assert!(contents.contains(&"[tool_call] read は内部で使われる表現です。"));
        assert!(contents.contains(&"[tool_result]: ただの説明文です"));
    }

    #[tokio::test]
    async fn api_history_anchors_tool_calls_to_parent_message() {
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);

        let chat_id = insert_web_chat(&db, "web:session-anchor:agent:lyre", "lyre");

        let user_msg = StoredMessage::user(chat_id, "user:web".to_string(), "やって".to_string());
        db.store_message_only(&user_msg).expect("store user");

        let assistant_msg =
            StoredMessage::assistant(chat_id, "lyre".to_string(), "やります".to_string());
        db.store_message_only(&assistant_msg)
            .expect("store assistant");

        // Persist the tool call with a timestamp earlier than its parent to
        // model timestamp skew; the card must still land right after the parent.
        insert_tool_call_for_test(
            &db,
            "call-1",
            chat_id,
            &assistant_msg.id,
            "read",
            r#"{"path":"a.txt"}"#,
            Some(r#"{"result":"ok","status":"success"}"#),
            "2020-01-01T00:00:00Z",
        )
        .expect("store tool call");

        let query = Query(super::HistoryQuery {
            session_key: Some(format!("chat:{chat_id}")),
            limit: None,
            before_seq: None,
        });
        let result = get_history(State(web_state), query).await.expect("ok");
        let body = result.0;
        let messages = body["messages"].as_array().expect("messages array");

        assert_eq!(messages.len(), 3, "user + assistant + tool card");
        assert_eq!(messages[0]["content"], "やって");
        assert_eq!(messages[1]["content"], "やります");
        assert_eq!(messages[2]["message_kind"], "tool_call");
        assert_eq!(messages[2]["id"], "tool:call-1");
    }

    #[tokio::test]
    async fn api_history_omits_empty_tool_anchor_parents() {
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);
        let chat_id = insert_web_chat(&db, "web:session-empty-anchor:agent:lyre", "lyre");

        let user_msg = StoredMessage::user(chat_id, "user:web".to_string(), "やって".to_string());
        db.store_message_only(&user_msg).expect("store user");

        let first_parent = StoredMessage::assistant(chat_id, "lyre".to_string(), String::new());
        db.store_message_only(&first_parent)
            .expect("store first parent");
        for call_id in ["call-1", "call-2"] {
            insert_tool_call_for_test(
                &db,
                call_id,
                chat_id,
                &first_parent.id,
                "bash",
                r#"{"command":"true"}"#,
                Some(r#"{"result":"ok","status":"success"}"#),
                "2024-01-01T00:00:01Z",
            )
            .expect("store first-step tool call");
        }

        let second_parent = StoredMessage::assistant(chat_id, "lyre".to_string(), String::new());
        db.store_message_only(&second_parent)
            .expect("store second parent");
        insert_tool_call_for_test(
            &db,
            "call-3",
            chat_id,
            &second_parent.id,
            "bash",
            r#"{"command":"true"}"#,
            Some(r#"{"result":"ok","status":"success"}"#),
            "2024-01-01T00:00:02Z",
        )
        .expect("store second-step tool call");

        let final_msg = StoredMessage::assistant(chat_id, "lyre".to_string(), "終わり".to_string());
        db.store_message_only(&final_msg)
            .expect("store final answer");

        let query = Query(super::HistoryQuery {
            session_key: Some(format!("chat:{chat_id}")),
            limit: None,
            before_seq: None,
        });
        let result = get_history(State(web_state), query).await.expect("ok");
        let messages = result.0["messages"]
            .as_array()
            .expect("messages array")
            .clone();

        let kinds: Vec<&str> = messages
            .iter()
            .map(|m| m["message_kind"].as_str().expect("kind"))
            .collect();
        assert_eq!(
            kinds,
            ["message", "tool_call", "tool_call", "tool_call", "message"]
        );
        assert!(
            messages
                .iter()
                .all(|m| !m["content"].as_str().is_some_and(|c| c.trim().is_empty()))
        );
    }

    #[tokio::test]
    async fn api_history_tags_pulse_rows_with_run_role_and_intention() {
        // Arrange: an ordinary tool turn followed by a notified Pulse
        // activation (synthetic input, narrated tool phase, final output).
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);
        let chat_id = insert_web_chat(&db, "web:session-pulse:agent:lyre", "lyre");

        let user_msg = StoredMessage::user(chat_id, "user:web".to_string(), "読んで".to_string());
        db.store_message_only(&user_msg).expect("store user");
        let assistant_msg =
            StoredMessage::assistant(chat_id, "lyre".to_string(), "読みます".to_string());
        db.store_message_only(&assistant_msg)
            .expect("store assistant");
        insert_tool_call_for_test(
            &db,
            "call-user",
            chat_id,
            &assistant_msg.id,
            "read",
            r#"{"path":"a.txt"}"#,
            Some(r#"{"result":"ok","status":"success"}"#),
            "2024-01-01T00:00:01Z",
        )
        .expect("store user tool call");

        let run_id = "run-1";
        db.try_create_pulse_run(run_id, "lyre", "morning_review", "2026-10-30", "attention")
            .expect("create pulse run");
        let pulse_input = StoredMessage {
            id: egopulse_storage::pulse_core::message_id::input(run_id),
            sender_id: "pulse".to_string(),
            message_kind: MessageKind::SystemEvent,
            ..StoredMessage::user(chat_id, "pulse".to_string(), "[Pulse: test]".to_string())
        };
        db.store_message_only(&pulse_input)
            .expect("store pulse input");
        let pulse_step = StoredMessage {
            id: egopulse_storage::pulse_core::message_id::step(run_id),
            ..StoredMessage::assistant(chat_id, "lyre".to_string(), "確認します".to_string())
        };
        db.store_message_only(&pulse_step)
            .expect("store pulse step");
        insert_tool_call_for_test(
            &db,
            "call-pulse",
            chat_id,
            &pulse_step.id,
            "read",
            r#"{"path":"b.txt"}"#,
            Some(r#"{"result":"ok","status":"success"}"#),
            "2024-01-01T00:00:02Z",
        )
        .expect("store pulse tool call");
        let pulse_output = StoredMessage {
            id: egopulse_storage::pulse_core::message_id::output(run_id),
            ..StoredMessage::assistant(chat_id, "lyre".to_string(), "お知らせです".to_string())
        };
        db.store_message_only(&pulse_output)
            .expect("store pulse output");

        // Act
        let query = Query(super::HistoryQuery {
            session_key: Some(format!("chat:{chat_id}")),
            limit: None,
            before_seq: None,
        });
        let result = get_history(State(web_state), query).await.expect("ok");

        // Assert
        let messages = result.0["messages"]
            .as_array()
            .expect("messages array")
            .clone();
        let pulse_of = |id: &str| {
            messages
                .iter()
                .find(|m| m["id"] == id)
                .unwrap_or_else(|| panic!("entry {id} present"))["pulse"]
                .clone()
        };
        let tagged = |role: &str| {
            serde_json::json!({
                "run_id": run_id,
                "role": role,
                "intention_id": "morning_review",
            })
        };
        assert_eq!(pulse_of(&user_msg.id), serde_json::Value::Null);
        assert_eq!(pulse_of(&assistant_msg.id), serde_json::Value::Null);
        assert_eq!(pulse_of("tool:call-user"), serde_json::Value::Null);
        assert_eq!(pulse_of(&pulse_input.id), tagged("input"));
        assert_eq!(pulse_of(&pulse_step.id), tagged("step"));
        assert_eq!(pulse_of("tool:call-pulse"), tagged("step"));
        assert_eq!(pulse_of(&pulse_output.id), tagged("output"));
    }

    #[tokio::test]
    async fn api_history_drops_tool_calls_outside_message_window() {
        let dir = tempfile::tempdir().expect("tempdir");
        let web_state = test_web_state(&dir);
        let db = Arc::clone(&web_state.turn.db);

        let chat_id = insert_web_chat(&db, "web:session-window:agent:lyre", "lyre");

        // An older assistant turn with its tool call, then several newer
        // messages that push it out of a small history window.
        let old_assistant =
            StoredMessage::assistant(chat_id, "lyre".to_string(), "古いやります".to_string());
        db.store_message_only(&old_assistant)
            .expect("store old assistant");
        insert_tool_call_for_test(
            &db,
            "old-tool",
            chat_id,
            &old_assistant.id,
            "read",
            r#"{"path":"old.txt"}"#,
            Some(r#"{"result":"old","status":"success"}"#),
            "2020-01-01T00:00:00Z",
        )
        .expect("store old tool");
        for i in 0..3 {
            db.store_message_only(&StoredMessage::user(
                chat_id,
                "user:web".to_string(),
                format!("recent {i}"),
            ))
            .expect("store recent");
        }

        // limit=1 keeps only the newest message; the old turn (and its tool
        // card) is outside the window and must not surface.
        let query = Query(super::HistoryQuery {
            session_key: Some(format!("chat:{chat_id}")),
            limit: Some(1),
            before_seq: None,
        });
        let result = get_history(State(web_state), query).await.expect("ok");
        let messages = result.0["messages"].as_array().expect("messages array");

        let tool_ids: Vec<&str> = messages
            .iter()
            .filter(|m| m["message_kind"] == "tool_call")
            .map(|m| m["id"].as_str().unwrap_or(""))
            .collect();
        assert!(
            !tool_ids.contains(&"tool:old-tool"),
            "tool call outside the message window must not appear: {tool_ids:?}"
        );
    }

    #[test]
    fn parses_chat_session_keys() {
        assert_eq!(parse_chat_id_from_session_key("chat:42"), Some(42));
        assert_eq!(parse_chat_id_from_session_key("chat:-7"), Some(-7));
    }

    #[test]
    fn rejects_non_chat_session_keys() {
        assert_eq!(parse_chat_id_from_session_key("main"), None);
        assert_eq!(parse_chat_id_from_session_key("web:main"), None);
        assert_eq!(parse_chat_id_from_session_key("chat:"), None);
        assert_eq!(parse_chat_id_from_session_key("chat:abc"), None);
    }

    #[test]
    fn api_messages_returns_sender_id() {
        let message = egopulse_storage::storage::StoredMessage::user(
            1,
            "user:discord:123".to_string(),
            "hello".to_string(),
        );
        let json = serde_json::json!({
            "id": message.id,
            "sender_id": message.sender_id,
            "sender_kind": message.sender_kind.to_string(),
            "content": message.content,
            "timestamp": message.timestamp,
        });
        assert_eq!(json["sender_id"], "user:discord:123");
    }

    #[test]
    fn api_messages_returns_sender_kind() {
        let message = egopulse_storage::storage::StoredMessage::user(
            1,
            "user:discord:123".to_string(),
            "hello".to_string(),
        );
        let json = serde_json::json!({
            "id": message.id,
            "sender_id": message.sender_id,
            "sender_kind": message.sender_kind.to_string(),
            "content": message.content,
            "timestamp": message.timestamp,
        });
        assert_eq!(json["sender_kind"], "user");
    }

    #[test]
    fn api_messages_excludes_sender_name() {
        let message = egopulse_storage::storage::StoredMessage::user(
            1,
            "user:discord:123".to_string(),
            "hello".to_string(),
        );
        let json = serde_json::json!({
            "id": message.id,
            "sender_id": message.sender_id,
            "sender_kind": message.sender_kind.to_string(),
            "content": message.content,
            "timestamp": message.timestamp,
        });
        assert!(json.get("sender_name").is_none());
    }

    #[test]
    fn api_messages_excludes_is_from_bot() {
        let message = egopulse_storage::storage::StoredMessage::user(
            1,
            "user:discord:123".to_string(),
            "hello".to_string(),
        );
        let json = serde_json::json!({
            "id": message.id,
            "sender_id": message.sender_id,
            "sender_kind": message.sender_kind.to_string(),
            "content": message.content,
            "timestamp": message.timestamp,
        });
        assert!(json.get("is_from_bot").is_none());
    }
}
