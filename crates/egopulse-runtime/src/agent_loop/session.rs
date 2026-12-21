//! セッション履歴の解決・復元・永続化を担うモジュール。
//!
//! SQLite 上の chat/session snapshot と LLM 用の `Message` 表現を相互変換し、
//! 1 ターンごとの楽観的同時実行制御つき保存を提供する。

use std::collections::HashMap;
use std::sync::Arc;

use crate::agent_loop::TurnServices;
use crate::agent_loop::session_snapshot::{
    ContextSnapshot, SessionContext, context_from_snapshot, context_to_snapshot,
};

use egopulse_core::assets::AssetStore;
use egopulse_core::conversation::{ConversationChanged, ConversationScope, SurfaceContext};
use egopulse_core::error::{EgoPulseError, StorageError};
use egopulse_core::messages::{Message, MessageContent, ToolCall};
use egopulse_storage::storage::{
    SenderKind, SessionSnapshot, StoredMessage, ToolCall as StoredToolCall, ToolState,
    call_blocking,
};

#[derive(Debug, Clone)]
/// Holds the conversation state loaded for a turn together with the snapshot version.
pub(crate) struct LoadedSession {
    pub context: SessionContext,
    pub(crate) session_revision: Option<i64>,
}

#[derive(Debug, Clone)]
/// Represents the updated snapshot returned after persisting one phase.
pub(crate) struct PersistedTurn {
    pub(crate) revision: i64,
    pub context: SessionContext,
}

/// Resolves or creates the internal chat ID for a conversation surface.
pub async fn resolve_chat_id(
    state: &TurnServices,
    context: &SurfaceContext,
) -> Result<i64, EgoPulseError> {
    call_blocking(state.db_for(context.scope), {
        let channel = context.channel.clone();
        let session_key = context.session_key();
        let chat_type = context.chat_type.clone();
        let agent_id = context.agent_id.clone();
        move |db| db.resolve_or_create_chat_id(&channel, &session_key, &chat_type, &agent_id)
    })
    .await
    .map_err(EgoPulseError::from)
}

/// Loads the append-only conversation history used by the TUI transcript.
///
/// The display history is intentionally separate from the session snapshot
/// used to build the next LLM request. Compaction summaries and an intentional
/// session clear therefore never replace or remove the visible transcript.
pub async fn load_transcript_history(
    state: &TurnServices,
    context: &SurfaceContext,
) -> Result<Vec<Message>, EgoPulseError> {
    let chat_id = resolve_chat_id(state, context).await?;
    let (messages, tool_calls) = call_blocking(state.db_for(context.scope), move |db| {
        let messages = db.get_all_messages(chat_id)?;
        let tool_calls = db.get_tool_calls_for_chat(chat_id)?;
        Ok::<_, StorageError>((messages, tool_calls))
    })
    .await?;
    Ok(stored_history_to_messages(messages, tool_calls))
}

fn stored_history_to_messages(
    stored_messages: Vec<StoredMessage>,
    tool_calls: Vec<StoredToolCall>,
) -> Vec<Message> {
    let mut calls_by_message = HashMap::<String, Vec<StoredToolCall>>::new();
    for tool_call in tool_calls {
        calls_by_message
            .entry(tool_call.message_id.clone())
            .or_default()
            .push(tool_call);
    }

    let mut restored_calls_by_message = HashMap::<String, Vec<RestoredToolCall>>::new();
    for stored in &stored_messages {
        if stored.sender_kind == SenderKind::Assistant && stored.parent_message_id.is_none() {
            let ledger_calls = calls_by_message
                .get(&stored.id)
                .cloned()
                .unwrap_or_default();
            let restored_calls = restore_tool_calls(&stored.id, &stored.content, &ledger_calls);
            if !restored_calls.is_empty() {
                restored_calls_by_message.insert(stored.id.clone(), restored_calls);
            }
        }
    }

    let mut history = Vec::with_capacity(stored_messages.len());
    for stored in stored_messages {
        match stored.sender_kind {
            SenderKind::User => history.push(Message::text("user", stored.content)),
            SenderKind::System => history.push(Message::text("system", stored.content)),
            SenderKind::Tool => history.push(Message::text("tool", stored.content)),
            SenderKind::Assistant => {
                if let Some(parent_id) = stored.parent_message_id.as_deref() {
                    if let Some(calls) = restored_calls_by_message.get(parent_id) {
                        let restored_results = restore_tool_results(&stored.content, calls);
                        if !restored_results.is_empty() {
                            history.extend(restored_results);
                            continue;
                        }
                    }

                    // Ledger rows may be missing for some restored calls (e.g.
                    // synthetic calls without a stored row). Keep an
                    // unstructured summary rather than dropping the result
                    // when structured reconstruction is unavailable.
                    history.push(Message::text("tool", stored.content));
                    continue;
                }

                if let Some(calls) = restored_calls_by_message.get(&stored.id) {
                    let mut message =
                        Message::text("assistant", strip_tool_call_preview(&stored.content));
                    message.tool_calls = calls.iter().map(|call| call.call.clone()).collect();
                    history.push(message);
                } else {
                    history.push(Message::text("assistant", stored.content));
                }
            }
        }
    }
    history
}

#[derive(Debug, Clone)]
struct RestoredToolCall {
    call: ToolCall,
    ledger: Option<StoredToolCall>,
}

#[derive(Debug, Clone)]
struct ToolResultPreview {
    is_error: bool,
    content: String,
}

fn restore_tool_calls(
    message_id: &str,
    content: &str,
    ledger_calls: &[StoredToolCall],
) -> Vec<RestoredToolCall> {
    let preview_names = tool_call_preview_names(content);
    let mut unmatched_ledger = ledger_calls.to_vec();
    let mut restored = Vec::with_capacity(preview_names.len().max(ledger_calls.len()));

    for (index, name) in preview_names.into_iter().enumerate() {
        if let Some(ledger_index) = unmatched_ledger
            .iter()
            .position(|call| call.tool_name == name)
        {
            let ledger = unmatched_ledger.remove(ledger_index);
            restored.push(RestoredToolCall {
                call: tool_call_message(&ledger),
                ledger: Some(ledger),
            });
        } else {
            restored.push(RestoredToolCall {
                call: synthetic_tool_call(message_id, index, name),
                ledger: None,
            });
        }
    }

    restored.extend(unmatched_ledger.into_iter().map(|ledger| RestoredToolCall {
        call: tool_call_message(&ledger),
        ledger: Some(ledger),
    }));
    restored
}

fn tool_call_preview_names(content: &str) -> Vec<String> {
    content
        .split_once("[tool_call]")
        .map(|(_, names)| {
            names
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn synthetic_tool_call(message_id: &str, index: usize, name: String) -> ToolCall {
    ToolCall {
        id: format!("restored:{message_id}:{index}"),
        name,
        arguments: serde_json::json!({}),
        invalid_arguments: None,
    }
}

fn restore_tool_results(summary: &str, calls: &[RestoredToolCall]) -> Vec<Message> {
    let previews = tool_result_previews(summary);
    calls
        .iter()
        .enumerate()
        .map(|(index, call)| match call.ledger.as_ref() {
            Some(ledger) => persisted_tool_result_message(ledger),
            None => {
                let preview = previews.get(index).cloned().unwrap_or(ToolResultPreview {
                    is_error: true,
                    content: "tool result was not persisted".to_string(),
                });
                preview_tool_result_message(&call.call, preview)
            }
        })
        .collect()
}

fn tool_result_previews(summary: &str) -> Vec<ToolResultPreview> {
    let mut previews = Vec::new();
    for line in summary.lines() {
        let line = line.trim_end_matches('\r');
        let parsed = line
            .strip_prefix("[tool_result]: ")
            .map(|content| ToolResultPreview {
                is_error: false,
                content: content.to_string(),
            })
            .or_else(|| {
                line.strip_prefix("[tool_error]: ")
                    .map(|content| ToolResultPreview {
                        is_error: true,
                        content: content.to_string(),
                    })
            });

        if let Some(preview) = parsed {
            previews.push(preview);
        } else if let Some(previous) = previews.last_mut() {
            previous.content.push('\n');
            previous.content.push_str(line);
        }
    }

    if previews.is_empty() && !summary.trim().is_empty() {
        previews.push(ToolResultPreview {
            is_error: false,
            content: summary.to_string(),
        });
    }
    previews
}

fn tool_call_message(call: &StoredToolCall) -> ToolCall {
    ToolCall {
        id: call.id.clone(),
        name: call.tool_name.clone(),
        arguments: serde_json::from_str(&call.tool_input)
            .unwrap_or_else(|_| serde_json::Value::String(call.tool_input.clone())),
        invalid_arguments: None,
    }
}

fn tool_result_message(call_id: &str, output: &str) -> Message {
    Message {
        role: "tool".to_string(),
        content: MessageContent::text(output),
        reasoning_content: None,
        tool_calls: Vec::new(),
        tool_call_id: Some(call_id.to_string()),
        finish_reason: None,
    }
}

fn persisted_tool_result_message(call: &StoredToolCall) -> Message {
    if call.state == ToolState::Succeeded {
        if let Some(output) = call.tool_output.as_deref() {
            return tool_result_message(&call.id, output);
        }
    }

    let error = call.error_message.as_deref().unwrap_or_else(|| {
        if call.state == ToolState::Succeeded {
            "tool result is missing from the persisted ledger"
        } else {
            "tool call did not complete"
        }
    });
    let error = call
        .error_kind
        .as_deref()
        .map_or_else(|| error.to_string(), |kind| format!("{kind}: {error}"));
    let payload = serde_json::json!({
        "tool": call.tool_name,
        "status": "error",
        "result": error,
    });
    tool_result_message(&call.id, &payload.to_string())
}

fn preview_tool_result_message(call: &ToolCall, preview: ToolResultPreview) -> Message {
    let payload = serde_json::json!({
        "tool": call.name,
        "status": if preview.is_error { "error" } else { "success" },
        "result": preview.content,
    });
    tool_result_message(&call.id, &payload.to_string())
}

fn strip_tool_call_preview(content: &str) -> String {
    content.split_once("[tool_call]").map_or_else(
        || content.to_string(),
        |(text, _)| text.trim_end().to_string(),
    )
}

/// Loads the trimmed session snapshot used as input for the next agent turn.
pub(crate) async fn load_messages_for_turn(
    state: &TurnServices,
    scope: ConversationScope,
    chat_id: i64,
) -> Result<LoadedSession, EgoPulseError> {
    let max_history_messages = state.current_config().max_history_messages;
    let snapshot = call_blocking(state.db_for(scope), move |db| {
        db.load_session_snapshot(chat_id, max_history_messages)
    })
    .await?;

    snapshot_to_loaded(snapshot, Arc::clone(&state.assets)).await
}

/// Like [`load_messages_for_turn`], but uses an explicit `max_history_messages`
/// so the Turn can stick to the Config generation it started with.
pub(crate) async fn load_messages_for_turn_with_limit(
    state: &TurnServices,
    scope: ConversationScope,
    chat_id: i64,
    max_history_messages: usize,
) -> Result<LoadedSession, EgoPulseError> {
    let snapshot = call_blocking(state.db_for(scope), move |db| {
        db.load_session_snapshot(chat_id, max_history_messages)
    })
    .await?;

    snapshot_to_loaded(snapshot, Arc::clone(&state.assets)).await
}

/// Commits the user-input message, the session snapshot, and the
/// `accepted → input_committed` Turn transition in a single database
/// transaction.
///
/// Turn phases normally persist through [`persist_phase`], which retries once
/// after a snapshot conflict. The ingress instead shares its transaction with
/// the Turn state advance so a crash between them cannot leave a saved user
/// message behind a Turn that recovery still considers unstarted.
///
/// # Errors
///
/// Returns [`EgoPulseError::Storage`] when the combined commit fails.
pub(crate) async fn commit_user_turn_input(
    state: &TurnServices,
    scope: ConversationScope,
    message: StoredMessage,
    context: SessionContext,
    session_revision: Option<i64>,
    turn_id: &str,
    config_snapshot: &egopulse_core::config::manager::ConfigSnapshot,
) -> Result<PersistedTurn, EgoPulseError> {
    store_phase_snapshot_with_turn_input(
        state,
        scope,
        message,
        context,
        session_revision,
        turn_id,
        config_snapshot,
    )
    .await
    .map_err(EgoPulseError::Storage)
}

/// Persists one turn phase with optimistic concurrency and a single conflict retry.
pub(crate) async fn persist_phase(
    state: &TurnServices,
    scope: ConversationScope,
    message: StoredMessage,
    phase_message: Message,
    context: SessionContext,
    session_revision: Option<i64>,
) -> Result<PersistedTurn, EgoPulseError> {
    persist_phase_messages(
        state,
        scope,
        message,
        vec![phase_message],
        context,
        session_revision,
    )
    .await
}

/// Persists one phase, keeping the checkpoint and usage anchor of `context`.
///
/// When the snapshot was updated by a concurrent writer, the phase messages are
/// appended to the refreshed conversation. The usage anchor is dropped in that
/// case because its message index no longer describes the refreshed context.
pub(crate) async fn persist_phase_messages(
    state: &TurnServices,
    scope: ConversationScope,
    message: StoredMessage,
    phase_messages: Vec<Message>,
    context: SessionContext,
    session_revision: Option<i64>,
) -> Result<PersistedTurn, EgoPulseError> {
    let persisted =
        store_phase_snapshot(state, scope, message.clone(), context, session_revision).await;
    if let Some(turn) = persisted_turn_or_retry(persisted)? {
        return Ok(turn);
    }

    // 同じ session に別ターンが先に保存された場合は、最新 snapshot を読み直して
    // 今回の phase 群だけを末尾に積み直し、競合解消後の 1 回だけ再試行する。
    let LoadedSession {
        context: refreshed,
        session_revision: refreshed_revision,
    } = load_messages_for_turn(state, scope, message.chat_id).await?;
    let mut all_messages = Arc::try_unwrap(refreshed.messages).unwrap_or_else(|arc| (*arc).clone());
    all_messages.extend(phase_messages);

    store_phase_snapshot(
        state,
        scope,
        message,
        SessionContext {
            checkpoint: refreshed.checkpoint,
            messages: Arc::new(all_messages),
            last_usage: None,
        },
        refreshed_revision,
    )
    .await
    .map_err(EgoPulseError::Storage)
}

fn persisted_turn_or_retry(
    persisted: Result<PersistedTurn, StorageError>,
) -> Result<Option<PersistedTurn>, EgoPulseError> {
    match persisted {
        Ok(turn) => Ok(Some(turn)),
        Err(StorageError::SessionSnapshotConflict) => Ok(None),
        Err(error) => Err(EgoPulseError::Storage(error)),
    }
}

async fn snapshot_to_loaded(
    snapshot: SessionSnapshot,
    assets: Arc<AssetStore>,
) -> Result<LoadedSession, EgoPulseError> {
    let Some(json) = snapshot.messages_json.as_ref() else {
        return Ok(loaded_from_recent(&snapshot));
    };

    let restored = tokio::task::spawn_blocking({
        let assets = Arc::clone(&assets);
        let json = json.clone();
        move || restore_snapshot_messages(&assets, &json)
    })
    .await
    .map_err(|error| EgoPulseError::Storage(StorageError::TaskJoin(error.to_string())))?
    // A snapshot that exists but cannot be read is corrupt persisted data. It
    // must not be silently replaced with a short history fallback.
    .map_err(EgoPulseError::Storage)?;

    Ok(LoadedSession {
        context: repair_context(restored),
        session_revision: snapshot.session_revision,
    })
}

/// Repairs orphaned tool outputs and invalidates a usage anchor whose message
/// indices no longer describe the repaired conversation.
fn repair_context(context: SessionContext) -> SessionContext {
    let original_len = context.messages.len();
    let repaired = repair_orphan_tool_outputs((*context.messages).clone());
    let last_usage = if repaired.len() == original_len {
        context.last_usage
    } else {
        None
    };
    SessionContext {
        checkpoint: context.checkpoint,
        messages: Arc::new(repaired),
        last_usage,
    }
}

fn repair_orphan_tool_outputs(messages: Vec<Message>) -> Vec<Message> {
    let mut repaired = Vec::with_capacity(messages.len());
    let mut iter = messages.into_iter().peekable();

    while let Some(message) = iter.next() {
        if message.role == "assistant" && !message.tool_calls.is_empty() {
            let expected_ids = message
                .tool_calls
                .iter()
                .map(|tool_call| tool_call.id.clone())
                .collect::<Vec<_>>();
            repaired.push(message);

            let mut seen_ids = std::collections::HashSet::new();
            while iter
                .peek()
                .is_some_and(|candidate| candidate.role == "tool")
            {
                let tool_message = iter.next().expect("peeked tool message exists");
                if let Some(id) = &tool_message.tool_call_id {
                    seen_ids.insert(id.clone());
                }
                repaired.push(tool_message);
            }

            for missing_id in expected_ids.into_iter().filter(|id| !seen_ids.contains(id)) {
                repaired.push(orphan_tool_output_message(missing_id));
            }
        } else {
            repaired.push(message);
        }
    }

    repaired
}

fn orphan_tool_output_message(tool_call_id: String) -> Message {
    Message {
        role: "tool".to_string(),
        content: MessageContent::text(
            r#"{"status":"error","error":"tool output was missing from the restored session snapshot"}"#,
        ),
        reasoning_content: None,
        tool_calls: Vec::new(),
        tool_call_id: Some(tool_call_id),
        finish_reason: None,
    }
}

fn loaded_from_recent(snapshot: &SessionSnapshot) -> LoadedSession {
    LoadedSession {
        context: SessionContext {
            checkpoint: None,
            messages: Arc::new(
                snapshot
                    .recent_messages
                    .iter()
                    .map(|message| {
                        let role = match message.sender_kind {
                            SenderKind::Assistant | SenderKind::Tool => "assistant",
                            SenderKind::User => "user",
                            SenderKind::System => "system",
                        };
                        Message::text(role, message.content.clone())
                    })
                    .collect(),
            ),
            last_usage: None,
        },
        session_revision: snapshot.session_revision,
    }
}

/// Persists a context that was compacted before a model request.
///
/// The checkpoint and the retained messages replace the snapshot in one CAS
/// update, so a crash between compaction and the next model call can never
/// leave a checkpoint that only exists in memory.
///
/// Returns the new `chats.revision`, or `None` when another writer changed the
/// session first.
///
/// # Errors
///
/// Returns [`EgoPulseError::Storage`] when serialization or the update fails.
pub(crate) async fn persist_compacted_context(
    state: &TurnServices,
    scope: ConversationScope,
    chat_id: i64,
    context: SessionContext,
    session_revision: Option<i64>,
) -> Result<Option<i64>, EgoPulseError> {
    let session_json = serialize_snapshot(Arc::clone(&state.assets), context).await?;
    let revision = call_blocking(state.db_for(scope), move |db| {
        db.replace_session_snapshot(chat_id, &session_json, session_revision)
    })
    .await?;
    if revision.is_some() {
        state
            .conversation_events
            .publish(ConversationChanged { scope, chat_id });
    }
    Ok(revision)
}

pub(crate) async fn serialize_snapshot(
    assets: Arc<AssetStore>,
    context: SessionContext,
) -> Result<String, EgoPulseError> {
    tokio::task::spawn_blocking(move || {
        let snapshot = context_to_snapshot(&assets, &context)?;
        serde_json::to_string(&snapshot).map_err(StorageError::SessionSerialize)
    })
    .await
    .map_err(|error| EgoPulseError::Storage(StorageError::TaskJoin(error.to_string())))?
    .map_err(EgoPulseError::Storage)
}

/// Seeds a session snapshot from hydrated messages (tests only).
#[cfg(test)]
pub(crate) fn save_test_session(
    assets: &AssetStore,
    db: &egopulse_storage::storage::Database,
    chat_id: i64,
    messages: Vec<Message>,
) {
    let context = SessionContext {
        checkpoint: None,
        messages: Arc::new(messages),
        last_usage: None,
    };
    let snapshot = context_to_snapshot(assets, &context).expect("snapshot");
    db.replace_session_snapshot(
        chat_id,
        &serde_json::to_string(&snapshot).expect("json"),
        None,
    )
    .expect("save session");
}

/// Deserialize snapshot JSON and hydrate image references for LLM input.
fn restore_snapshot_messages(
    assets: &AssetStore,
    json: &str,
) -> Result<SessionContext, StorageError> {
    let snapshot: ContextSnapshot =
        serde_json::from_str(json).map_err(StorageError::SessionSerialize)?;

    context_from_snapshot(assets, snapshot)
}

async fn store_phase_snapshot(
    state: &TurnServices,
    scope: ConversationScope,
    message: StoredMessage,
    context: SessionContext,
    session_revision: Option<i64>,
) -> Result<PersistedTurn, StorageError> {
    let session_json = serialize_snapshot(Arc::clone(&state.assets), context.clone())
        .await
        .map_err(|error| match error {
            EgoPulseError::Storage(storage) => storage,
            other => StorageError::TaskJoin(other.to_string()),
        })?;
    let chat_id = message.chat_id;
    let revision = call_blocking(state.db_for(scope), move |db| {
        db.store_message_with_session(&message, &session_json, session_revision)
    })
    .await?;
    state
        .conversation_events
        .publish(ConversationChanged { scope, chat_id });
    Ok(PersistedTurn { revision, context })
}

async fn store_phase_snapshot_with_turn_input(
    state: &TurnServices,
    scope: ConversationScope,
    message: StoredMessage,
    context: SessionContext,
    session_revision: Option<i64>,
    turn_id: &str,
    config_snapshot: &egopulse_core::config::manager::ConfigSnapshot,
) -> Result<PersistedTurn, StorageError> {
    let session_json = serialize_snapshot(Arc::clone(&state.assets), context.clone())
        .await
        .map_err(|error| match error {
            EgoPulseError::Storage(storage) => storage,
            other => StorageError::TaskJoin(other.to_string()),
        })?;
    let turn_id_owned = turn_id.to_string();
    let config_revision = config_snapshot.revision as i64;
    let config_fingerprint_owned = config_snapshot.fingerprint.clone();
    let chat_id = message.chat_id;
    let revision = call_blocking(state.db_for(scope), move |db| {
        db.commit_turn_input_with_conversation(
            &message,
            &session_json,
            session_revision,
            &turn_id_owned,
            config_revision,
            Some(config_fingerprint_owned.as_str()),
        )
    })
    .await?;
    state
        .conversation_events
        .publish(ConversationChanged { scope, chat_id });
    Ok(PersistedTurn { revision, context })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;

    use super::{
        load_messages_for_turn, load_transcript_history, persist_phase, resolve_chat_id,
        stored_history_to_messages,
    };
    use crate::agent_loop::session_snapshot::SessionContext;

    fn context_of(messages: Vec<Message>) -> SessionContext {
        SessionContext {
            checkpoint: None,
            messages: Arc::new(messages),
            last_usage: None,
        }
    }
    use crate::llm::{LlmProvider, MessagesResponse};
    use crate::turn::TurnContext;
    use egopulse_core::config::Config;
    use egopulse_core::conversation::{ConversationScope, SurfaceContext};
    use egopulse_core::error::LlmError;
    use egopulse_core::messages::{Message, MessageContent, MessageContentPart, ToolCall};
    use egopulse_storage::storage::{
        MessageKind, SenderKind, StoredMessage, ToolCall as StoredToolCall, ToolState,
        call_blocking,
    };

    struct FakeProvider {
        response: String,
    }

    #[async_trait]
    impl LlmProvider for FakeProvider {
        fn provider_name(&self) -> &str {
            "test"
        }

        fn model_name(&self) -> &str {
            "test-model"
        }

        async fn send_message(
            &self,
            _system: &str,
            messages: Arc<Vec<Message>>,
            _tools: Option<std::sync::Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
        ) -> Result<MessagesResponse, LlmError> {
            let prompt = messages
                .iter()
                .map(|message| format!("{}:{}", message.role, message.content.as_text_lossy()))
                .collect::<Vec<_>>()
                .join("|");
            Ok(MessagesResponse {
                content: format!("{} [{prompt}]", self.response),
                reasoning_content: None,
                tool_calls: Vec::new(),
                usage: None,
            })
        }

        async fn send_message_streaming(
            &self,
            system: &str,
            messages: Arc<Vec<Message>>,
            tools: Option<std::sync::Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
            on_delta: &(dyn Fn(String) + Send + Sync),
        ) -> Result<MessagesResponse, LlmError> {
            let _ = on_delta;
            self.send_message(system, messages, tools).await
        }
    }

    fn test_config(state_root: String) -> Config {
        egopulse_core::test_support::test_config(&state_root)
    }

    fn cli_context(session: &str) -> SurfaceContext {
        egopulse_core::test_support::cli_context(session)
    }

    fn build_state_with_provider(state_root: String, llm: Box<dyn LlmProvider>) -> TurnContext {
        crate::test_support::build_state_with_provider(&state_root, llm)
    }

    fn count_rows(conn: &rusqlite::Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap_or_else(|error| panic!("count {table}: {error}"))
    }

    fn stored_tool_call(
        id: &str,
        message_id: &str,
        tool_name: &str,
        state: ToolState,
        tool_output: Option<&str>,
        error_kind: Option<&str>,
        error_message: Option<&str>,
    ) -> StoredToolCall {
        StoredToolCall {
            id: id.to_string(),
            message_id: message_id.to_string(),
            tool_name: tool_name.to_string(),
            tool_input: "{}".to_string(),
            tool_output: tool_output.map(ToString::to_string),
            timestamp: format!("2024-01-01T00:00:0{id}Z"),
            started_at: None,
            finished_at: None,
            state,
            error_kind: error_kind.map(ToString::to_string),
            error_message: error_message.map(ToString::to_string),
        }
    }

    #[test]
    fn transcript_history_reconstructs_tool_cards_from_messages_and_ledger() {
        // Arrange
        let mut user = StoredMessage::user(1, "local_user".to_string(), "inspect".to_string());
        user.id = "user-1".to_string();
        let mut assistant = StoredMessage::assistant(
            1,
            "default".to_string(),
            "checking [tool_call] shell".to_string(),
        );
        assistant.id = "assistant-1".to_string();
        let mut tool_summary =
            StoredMessage::assistant(1, "default".to_string(), "[tool_result]: /tmp".to_string());
        tool_summary.id = "tool-summary-1".to_string();
        tool_summary.parent_message_id = Some(assistant.id.clone());
        let final_message = StoredMessage::assistant(
            1,
            "default".to_string(),
            "The working directory is /tmp.".to_string(),
        );
        let calls = vec![StoredToolCall {
            id: "call-1".to_string(),
            message_id: assistant.id.clone(),
            tool_name: "shell".to_string(),
            tool_input: r#"{"command":"pwd"}"#.to_string(),
            tool_output: Some(r#"{"tool":"shell","status":"success","result":"/tmp"}"#.to_string()),
            timestamp: "2024-01-01T00:00:01Z".to_string(),
            started_at: None,
            finished_at: None,
            state: ToolState::Succeeded,
            error_kind: None,
            error_message: None,
        }];

        // Act
        let history =
            stored_history_to_messages(vec![user, assistant, tool_summary, final_message], calls);

        // Assert
        assert_eq!(history.len(), 4);
        assert_eq!(history[0].role, "user");
        assert_eq!(history[1].content.as_text_lossy(), "checking");
        assert_eq!(history[1].tool_calls[0].name, "shell");
        assert_eq!(history[2].role, "tool");
        assert_eq!(history[2].tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(
            history[3].content.as_text_lossy(),
            "The working directory is /tmp."
        );
    }

    #[test]
    fn transcript_history_reconstructs_failed_tool_as_error() {
        // Arrange
        let mut assistant = StoredMessage::assistant(
            1,
            "default".to_string(),
            "running [tool_call] shell".to_string(),
        );
        assistant.id = "assistant-failed".to_string();
        let mut tool_summary = StoredMessage::assistant(
            1,
            "default".to_string(),
            "[tool_error]: permission denied".to_string(),
        );
        tool_summary.parent_message_id = Some(assistant.id.clone());
        let calls = vec![stored_tool_call(
            "failed-call",
            &assistant.id,
            "shell",
            ToolState::Failed,
            None,
            Some("tool_error"),
            Some("permission denied"),
        )];

        // Act
        let history = stored_history_to_messages(vec![assistant, tool_summary], calls);

        // Assert
        assert_eq!(history[0].tool_calls[0].id, "failed-call");
        assert_eq!(history[1].tool_call_id.as_deref(), Some("failed-call"));
        assert!(crate::agent_loop::message_format::is_tool_error_message(
            &history[1]
        ));
        assert!(
            history[1]
                .content
                .as_text_lossy()
                .contains("permission denied")
        );
    }

    #[test]
    fn transcript_history_reconstructs_read_only_tool_from_preview() {
        // Arrange
        let mut assistant = StoredMessage::assistant(
            1,
            "default".to_string(),
            "checking [tool_call] read".to_string(),
        );
        assistant.id = "assistant-read-only".to_string();
        let mut tool_summary = StoredMessage::assistant(
            1,
            "default".to_string(),
            "[tool_result]: file contents".to_string(),
        );
        tool_summary.parent_message_id = Some(assistant.id.clone());

        // Act
        let history = stored_history_to_messages(vec![assistant, tool_summary], Vec::new());

        // Assert
        assert_eq!(history.len(), 2, "read-only tool must remain visible");
        assert_eq!(history[0].tool_calls.len(), 1);
        assert_eq!(history[0].tool_calls[0].name, "read");
        assert_eq!(history[1].role, "tool");
        assert_eq!(
            history[1].tool_call_id.as_deref(),
            Some("restored:assistant-read-only:0")
        );
        assert!(!crate::agent_loop::message_format::is_tool_error_message(
            &history[1]
        ));
        assert!(history[1].content.as_text_lossy().contains("file contents"));
    }

    #[test]
    fn transcript_history_reconstructs_mixed_read_only_and_ledger_tools() {
        // Arrange
        let mut assistant = StoredMessage::assistant(
            1,
            "default".to_string(),
            "checking [tool_call] read, write".to_string(),
        );
        assistant.id = "assistant-mixed".to_string();
        let mut tool_summary = StoredMessage::assistant(
            1,
            "default".to_string(),
            "[tool_result]: file contents\n[tool_result]: written".to_string(),
        );
        tool_summary.parent_message_id = Some(assistant.id.clone());
        let calls = vec![stored_tool_call(
            "write-call",
            &assistant.id,
            "write",
            ToolState::Succeeded,
            Some(r#"{"tool":"write","status":"success","result":"written"}"#),
            None,
            None,
        )];

        // Act
        let history = stored_history_to_messages(vec![assistant, tool_summary], calls);

        // Assert
        assert_eq!(
            history[0]
                .tool_calls
                .iter()
                .map(|call| call.name.as_str())
                .collect::<Vec<_>>(),
            vec!["read", "write"]
        );
        assert_eq!(
            history[1].tool_call_id.as_deref(),
            Some("restored:assistant-mixed:0")
        );
        assert_eq!(history[2].tool_call_id.as_deref(), Some("write-call"));
        assert!(history[1].content.as_text_lossy().contains("file contents"));
        assert!(history[2].content.as_text_lossy().contains("written"));
    }

    #[test]
    fn transcript_history_matches_success_and_failure_to_each_call() {
        // Arrange
        let mut assistant = StoredMessage::assistant(
            1,
            "default".to_string(),
            "attempt [tool_call] write, shell".to_string(),
        );
        assistant.id = "assistant-success-failure".to_string();
        let mut tool_summary = StoredMessage::assistant(
            1,
            "default".to_string(),
            "[tool_result]: written\n[tool_error]: permission denied".to_string(),
        );
        tool_summary.parent_message_id = Some(assistant.id.clone());
        let calls = vec![
            stored_tool_call(
                "success-call",
                &assistant.id,
                "write",
                ToolState::Succeeded,
                Some(r#"{"tool":"write","status":"success","result":"written"}"#),
                None,
                None,
            ),
            stored_tool_call(
                "failure-call",
                &assistant.id,
                "shell",
                ToolState::Failed,
                None,
                Some("tool_error"),
                Some("permission denied"),
            ),
        ];

        // Act
        let history = stored_history_to_messages(vec![assistant, tool_summary], calls);

        // Assert
        assert_eq!(history[1].tool_call_id.as_deref(), Some("success-call"));
        assert_eq!(history[2].tool_call_id.as_deref(), Some("failure-call"));
        assert!(!crate::agent_loop::message_format::is_tool_error_message(
            &history[1]
        ));
        assert!(crate::agent_loop::message_format::is_tool_error_message(
            &history[2]
        ));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn transcript_history_ignores_cleared_session_snapshot() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_state_with_provider(
            dir.path().to_str().expect("utf8").to_string(),
            Box::new(FakeProvider {
                response: "unused".to_string(),
            }),
        );
        let context = cli_context("display-history");
        let chat_id = resolve_chat_id(&state.turn_services(), &context)
            .await
            .expect("chat id");
        let mut user = StoredMessage::user(
            chat_id,
            context.surface_user.clone(),
            "before clear".to_string(),
        );
        user.id = "history-user".to_string();
        let mut assistant =
            StoredMessage::assistant(chat_id, context.agent_id.clone(), "after clear".to_string());
        assistant.id = "history-assistant".to_string();
        call_blocking(Arc::clone(&state.db), {
            let user = user.clone();
            move |db| {
                db.store_message_with_session(
                    &user,
                    &egopulse_storage::test_support::session_envelope("[]"),
                    None,
                )
                .map(|_| ())
            }
        })
        .await
        .expect("seed history");
        call_blocking(Arc::clone(&state.db), {
            let assistant = assistant.clone();
            move |db| {
                db.store_message_with_session(
                    &assistant,
                    &egopulse_storage::test_support::session_envelope("[]"),
                    Some(1),
                )
                .map(|_| ())
            }
        })
        .await
        .expect("append history");

        // Act
        let history = load_transcript_history(&state.turn_services(), &context)
            .await
            .expect("display history");

        // Assert
        assert_eq!(
            history
                .iter()
                .map(|message| message.content.as_text_lossy())
                .collect::<Vec<_>>(),
            vec!["before clear", "after clear"]
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn secret_chat_routes_to_secret_db_not_egopulse() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = build_state_with_provider(
            dir.path().to_str().expect("utf8").to_string(),
            Box::new(FakeProvider {
                response: "unused".to_string(),
            }),
        );
        let secret_path = dir.path().join("runtime").join("secret.db");
        state.secret_db = Some(Arc::new(
            egopulse_storage::test_support::open_secret_database(&secret_path).expect("secret db"),
        ));
        let mut context = cli_context("secret-routing");
        context.scope = ConversationScope::Secret;

        // Act
        let chat_id = resolve_chat_id(&state.turn_services(), &context)
            .await
            .expect("resolve chat id");

        // Assert
        assert!(chat_id > 0, "secret chat should resolve to a positive id");
        let ego_conn =
            egopulse_storage::test_support::connection(&state.db).expect("egopulse conn");
        for table in [
            "chats",
            "messages",
            "sessions",
            "tool_calls",
            "llm_usage_logs",
        ] {
            assert_eq!(
                count_rows(&ego_conn, table),
                0,
                "egopulse.db.{table} must be empty when the turn is secret"
            );
        }
        let secret_conn = egopulse_storage::test_support::connection(
            state.secret_db.as_ref().expect("secret db"),
        )
        .expect("secret conn");
        assert_eq!(count_rows(&secret_conn, "chats"), 1);
    }

    #[tokio::test]
    async fn persist_phase_returns_refreshed_snapshot_after_conflict() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_state_with_provider(
            dir.path().to_str().expect("utf8").to_string(),
            Box::new(FakeProvider {
                response: "ok".to_string(),
            }),
        );
        let context = cli_context("conflict");

        let chat_id = call_blocking(Arc::clone(&state.db), {
            let channel = context.channel.clone();
            let session_key = context.session_key();
            let chat_type = context.chat_type.clone();
            let agent_id = context.agent_id.clone();
            move |db| db.resolve_or_create_chat_id(&channel, &session_key, &chat_type, &agent_id)
        })
        .await
        .expect("chat id");

        let seed_message = StoredMessage {
            id: "seed-user".to_string(),
            chat_id,
            sender_id: context.surface_user.clone(),
            content: "hello".to_string(),
            sender_kind: SenderKind::User,
            timestamp: "2024-01-01T00:00:00Z".to_string(),
            message_kind: MessageKind::Message,
            recipient_agent_id: None,
            seq: None,
            turn_id: None,
            parent_message_id: None,
            finish_reason: None,
        };
        call_blocking(Arc::clone(&state.db), {
            let message = seed_message.clone();
            move |db| {
                db.store_message_with_session(
                    &message,
                    &egopulse_storage::test_support::session_envelope(
                        r#"[{"role":"user","content":"hello"}]"#,
                    ),
                    None,
                )
                .map(|_| ())
            }
        })
        .await
        .expect("seed session");

        let stale_session_revision = call_blocking(Arc::clone(&state.db), move |db| {
            db.load_session_snapshot(chat_id, 1)
                .map(|snapshot| snapshot.session_revision.expect("session revision"))
        })
        .await
        .expect("stale revision");

        let concurrent_message = StoredMessage {
            id: "seed-assistant".to_string(),
            chat_id,
            sender_id: "egopulse".to_string(),
            content: "hi".to_string(),
            sender_kind: SenderKind::Assistant,
            timestamp: "2024-01-01T00:00:01Z".to_string(),
            message_kind: MessageKind::Message,
            recipient_agent_id: None,
            seq: None,
            turn_id: None,
            parent_message_id: None,
            finish_reason: None,
        };
        call_blocking(Arc::clone(&state.db), {
            let message = concurrent_message.clone();
            let expected_revision = stale_session_revision;
            move |db| {
                db.store_message_with_session(
                    &message,
                    &egopulse_storage::test_support::session_envelope(
                        r#"[{"role":"user","content":"hello"},{"role":"assistant","content":"hi"}]"#,
                    ),
                    Some(expected_revision),
                )
                .map(|_| ())
            }
        })
        .await
        .expect("advance session");

        let persisted = persist_phase(
            &state.turn_services(),
            ConversationScope::Normal,
            StoredMessage {
                id: "new-user".to_string(),
                chat_id,
                sender_id: context.surface_user.clone(),
                content: "next".to_string(),
                sender_kind: SenderKind::User,
                timestamp: "2024-01-01T00:00:02Z".to_string(),
                message_kind: MessageKind::Message,
                recipient_agent_id: None,
                seq: None,
                turn_id: None,
                parent_message_id: None,
                finish_reason: None,
            },
            Message::text("user", "next"),
            context_of(vec![Message::text("user", "hello")]),
            Some(stale_session_revision),
        )
        .await
        .expect("persist turn");

        assert_eq!(persisted.context.messages.len(), 3);
        assert_eq!(persisted.context.messages[1].content.as_text_lossy(), "hi");
        assert_eq!(
            persisted.context.messages[2].content.as_text_lossy(),
            "next"
        );
    }

    #[tokio::test]
    async fn persists_image_refs_and_rehydrates_them_for_next_turn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_state_with_provider(
            dir.path().to_str().expect("utf8").to_string(),
            Box::new(FakeProvider {
                response: "ok".to_string(),
            }),
        );
        let context = cli_context("images");
        let chat_id = super::resolve_chat_id(&state.turn_services(), &context)
            .await
            .expect("chat id");
        let data_url = "data:image/png;base64,AAAA";

        let messages = vec![Message {
            role: "tool".to_string(),
            content: MessageContent::parts(vec![
                MessageContentPart::InputText {
                    text: "Read image file [image/png]".to_string(),
                },
                MessageContentPart::InputImage {
                    image_url: data_url.to_string(),
                    detail: Some("auto".to_string()),
                },
            ]),
            reasoning_content: None,
            tool_calls: Vec::new(),
            tool_call_id: Some("call_1".to_string()),
            finish_reason: None,
        }];

        persist_phase(
            &state.turn_services(),
            ConversationScope::Normal,
            StoredMessage {
                id: "tool-msg".to_string(),
                chat_id,
                sender_id: "egopulse".to_string(),
                content: "Read image file [image/png]".to_string(),
                sender_kind: SenderKind::Assistant,
                timestamp: "2024-01-01T00:00:00Z".to_string(),
                message_kind: MessageKind::Message,
                recipient_agent_id: None,
                seq: None,
                turn_id: None,
                parent_message_id: None,
                finish_reason: None,
            },
            messages[0].clone(),
            context_of(messages),
            None,
        )
        .await
        .expect("persist image turn");

        let (session_json, _) = call_blocking(Arc::clone(&state.db), move |db| {
            db.load_session_snapshot(chat_id, 10).map(|snapshot| {
                (
                    snapshot.messages_json.expect("session json"),
                    snapshot.session_revision.expect("session revision"),
                )
            })
        })
        .await
        .expect("load session row");
        assert!(!session_json.contains("data:image/png;base64"));
        assert!(session_json.contains("\"type\":\"input_image_ref\""));

        let loaded =
            load_messages_for_turn(&state.turn_services(), ConversationScope::Normal, chat_id)
                .await
                .expect("load messages");
        match &loaded.context.messages[0].content {
            MessageContent::Parts(parts) => {
                assert!(matches!(
                    parts[1],
                    MessageContentPart::InputImage { ref image_url, .. } if image_url == data_url
                ));
            }
            other => panic!("expected multimodal content, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn missing_image_refs_turn_into_explicit_text_notes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_state_with_provider(
            dir.path().to_str().expect("utf8").to_string(),
            Box::new(FakeProvider {
                response: "ok".to_string(),
            }),
        );
        let context = cli_context("missing-image");
        let chat_id = super::resolve_chat_id(&state.turn_services(), &context)
            .await
            .expect("chat id");

        call_blocking(Arc::clone(&state.db), move |db| {
            db.replace_session_snapshot(
                chat_id,
                &egopulse_storage::test_support::session_envelope(
                    r#"[{"role":"tool","content":[{"type":"input_text","text":"Read image file [image/png]"},{"type":"input_image_ref","image_ref":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","mime_type":"image/png","detail":"auto"}],"tool_call_id":"call_1"}]"#,
                ),
                None,
            )
        })
        .await
        .expect("save snapshot");

        let loaded =
            load_messages_for_turn(&state.turn_services(), ConversationScope::Normal, chat_id)
                .await
                .expect("load messages");
        match &loaded.context.messages[0].content {
            MessageContent::Parts(parts) => {
                assert!(matches!(
                    parts[1],
                    MessageContentPart::InputText { ref text }
                    if text.contains("missing image_ref aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                ));
            }
            other => panic!("expected restored parts, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn load_messages_for_turn_repairs_orphan_tool_outputs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_state_with_provider(
            dir.path().to_str().expect("utf8").to_string(),
            Box::new(FakeProvider {
                response: "ok".to_string(),
            }),
        );
        let context = cli_context("orphan-tool-output");
        let chat_id = super::resolve_chat_id(&state.turn_services(), &context)
            .await
            .expect("chat id");
        let snapshot = vec![
            Message::text("user", "please inspect"),
            Message {
                role: "assistant".to_string(),
                content: MessageContent::text("I will inspect."),
                reasoning_content: None,
                tool_calls: vec![ToolCall {
                    id: "call-missing".to_string(),
                    name: "read".to_string(),
                    arguments: serde_json::json!({"path": "Cargo.toml"}),
                    invalid_arguments: None,
                }],
                tool_call_id: None,
                finish_reason: None,
            },
            Message::text("user", "what happened?"),
        ];
        super::save_test_session(&state.assets, &state.db, chat_id, snapshot);

        let loaded =
            load_messages_for_turn(&state.turn_services(), ConversationScope::Normal, chat_id)
                .await
                .expect("load messages");

        assert_eq!(loaded.context.messages.len(), 4);
        assert_eq!(loaded.context.messages[2].role, "tool");
        assert_eq!(
            loaded.context.messages[2].tool_call_id.as_deref(),
            Some("call-missing")
        );
        assert!(
            loaded.context.messages[2]
                .content
                .as_text_lossy()
                .contains("tool output was missing")
        );
        assert_eq!(
            loaded.context.messages[3].content.as_text_lossy(),
            "what happened?"
        );
    }

    #[tokio::test]
    async fn load_messages_for_turn_restores_full_snapshot_without_fixed_trim() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_state_with_provider(
            dir.path().to_str().expect("utf8").to_string(),
            Box::new(FakeProvider {
                response: "ok".to_string(),
            }),
        );
        let context = cli_context("full-snapshot");
        let chat_id = super::resolve_chat_id(&state.turn_services(), &context)
            .await
            .expect("chat id");
        let snapshot = (0..55)
            .map(|index| {
                Message::text(
                    if index % 2 == 0 { "user" } else { "assistant" },
                    format!("message-{index}"),
                )
            })
            .collect::<Vec<_>>();
        super::save_test_session(&state.assets, &state.db, chat_id, snapshot);

        let loaded =
            load_messages_for_turn(&state.turn_services(), ConversationScope::Normal, chat_id)
                .await
                .expect("load messages");
        assert_eq!(loaded.context.messages.len(), 55);
        assert_eq!(
            loaded.context.messages[0].content.as_text_lossy(),
            "message-0"
        );
        assert_eq!(
            loaded.context.messages[54].content.as_text_lossy(),
            "message-54"
        );
    }

    #[tokio::test]
    async fn persist_phase_conflict_retry_keeps_full_refreshed_snapshot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_state_with_provider(
            dir.path().to_str().expect("utf8").to_string(),
            Box::new(FakeProvider {
                response: "ok".to_string(),
            }),
        );
        let context = cli_context("conflict-full");
        let chat_id = super::resolve_chat_id(&state.turn_services(), &context)
            .await
            .expect("chat id");
        let seed_messages = (0..51)
            .map(|index| {
                Message::text(
                    if index % 2 == 0 { "user" } else { "assistant" },
                    format!("seed-{index}"),
                )
            })
            .collect::<Vec<_>>();
        super::save_test_session(&state.assets, &state.db, chat_id, seed_messages.clone());

        let stale_session_revision = call_blocking(Arc::clone(&state.db), move |db| {
            db.load_session_snapshot(chat_id, 1)
                .map(|snapshot| snapshot.session_revision.expect("session revision"))
        })
        .await
        .expect("stale revision");

        let concurrent_message = StoredMessage {
            id: "concurrent-assistant".to_string(),
            chat_id,
            sender_id: "egopulse".to_string(),
            content: "concurrent".to_string(),
            sender_kind: SenderKind::Assistant,
            timestamp: "2024-01-01T00:00:52Z".to_string(),
            message_kind: MessageKind::Message,
            recipient_agent_id: None,
            seq: None,
            turn_id: None,
            parent_message_id: None,
            finish_reason: None,
        };
        let mut latest_messages = seed_messages.clone();
        latest_messages.push(Message::text("assistant", "concurrent"));
        let latest_json = egopulse_storage::test_support::session_envelope(
            &serde_json::to_string(&latest_messages).expect("latest json"),
        );

        call_blocking(Arc::clone(&state.db), {
            let message = concurrent_message.clone();
            let latest_json = latest_json.clone();
            let expected_revision = stale_session_revision;
            move |db| {
                db.store_message_with_session(&message, &latest_json, Some(expected_revision))
                    .map(|_| ())
            }
        })
        .await
        .expect("advance session");

        let mut stale_messages = seed_messages.clone();
        stale_messages.push(Message::text("user", "next"));
        let persisted = persist_phase(
            &state.turn_services(),
            ConversationScope::Normal,
            StoredMessage {
                id: "new-user-full".to_string(),
                chat_id,
                sender_id: context.surface_user.clone(),
                content: "next".to_string(),
                sender_kind: SenderKind::User,
                timestamp: "2024-01-01T00:00:53Z".to_string(),
                message_kind: MessageKind::Message,
                recipient_agent_id: None,
                seq: None,
                turn_id: None,
                parent_message_id: None,
                finish_reason: None,
            },
            Message::text("user", "next"),
            context_of(stale_messages),
            Some(stale_session_revision),
        )
        .await
        .expect("persist turn");

        assert_eq!(persisted.context.messages.len(), 53);
        assert_eq!(
            persisted.context.messages[0].content.as_text_lossy(),
            "seed-0"
        );
        assert_eq!(
            persisted.context.messages[51].content.as_text_lossy(),
            "concurrent"
        );
        assert_eq!(
            persisted.context.messages[52].content.as_text_lossy(),
            "next"
        );
    }

    #[test]
    fn surface_context_defaults_to_default_agent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = test_config(dir.path().to_str().expect("utf8").to_string());

        let context = SurfaceContext {
            channel: "cli".to_string(),
            surface_user: "local_user".to_string(),
            surface_thread: "s1".to_string(),
            chat_type: "cli".to_string(),
            agent_id: config.default_agent.to_string(),
            channel_log_chat_id: None,
            chain_depth: 0,
            origin_id: String::new(),
            trace_id: String::new(),
            scope: ConversationScope::Normal,

            request_key: String::new(),
        };

        assert_eq!(context.agent_id, "default");
    }

    #[tokio::test]
    async fn same_discord_thread_different_agents_create_different_chats() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_state_with_provider(
            dir.path().to_str().expect("utf8").to_string(),
            Box::new(FakeProvider {
                response: "ok".to_string(),
            }),
        );

        let ctx_a = SurfaceContext {
            channel: "discord".to_string(),
            surface_user: "user".to_string(),
            surface_thread: "ch999:bot:bot1".to_string(),
            chat_type: "discord".to_string(),
            agent_id: "agent_a".to_string(),
            channel_log_chat_id: None,
            chain_depth: 0,
            origin_id: String::new(),
            trace_id: String::new(),
            scope: ConversationScope::Normal,

            request_key: String::new(),
        };
        let ctx_b = SurfaceContext {
            channel: "discord".to_string(),
            surface_user: "user".to_string(),
            surface_thread: "ch999:bot:bot1".to_string(),
            chat_type: "discord".to_string(),
            agent_id: "agent_b".to_string(),
            channel_log_chat_id: None,
            chain_depth: 0,
            origin_id: String::new(),
            trace_id: String::new(),
            scope: ConversationScope::Normal,

            request_key: String::new(),
        };

        let chat_a = super::resolve_chat_id(&state.turn_services(), &ctx_a)
            .await
            .expect("chat_a");
        let chat_b = super::resolve_chat_id(&state.turn_services(), &ctx_b)
            .await
            .expect("chat_b");

        assert_ne!(
            chat_a, chat_b,
            "different agents must produce different chat ids"
        );
    }

    #[tokio::test]
    async fn same_discord_thread_same_agent_reuses_chat() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_state_with_provider(
            dir.path().to_str().expect("utf8").to_string(),
            Box::new(FakeProvider {
                response: "ok".to_string(),
            }),
        );

        let ctx = SurfaceContext {
            channel: "discord".to_string(),
            surface_user: "user".to_string(),
            surface_thread: "ch555:bot:bot1".to_string(),
            chat_type: "discord".to_string(),
            agent_id: "agent_a".to_string(),
            channel_log_chat_id: None,
            chain_depth: 0,
            origin_id: String::new(),
            trace_id: String::new(),
            scope: ConversationScope::Normal,

            request_key: String::new(),
        };

        let chat_first = super::resolve_chat_id(&state.turn_services(), &ctx)
            .await
            .expect("first");
        let chat_second = super::resolve_chat_id(&state.turn_services(), &ctx)
            .await
            .expect("second");

        assert_eq!(chat_first, chat_second, "same agent must reuse chat id");
    }

    #[test]
    fn web_and_telegram_keep_existing_identity_with_default_agent() {
        let web_ctx = SurfaceContext {
            channel: "web".to_string(),
            surface_user: "user".to_string(),
            surface_thread: "s1".to_string(),
            chat_type: "web".to_string(),
            agent_id: "default".to_string(),
            channel_log_chat_id: None,
            chain_depth: 0,
            origin_id: String::new(),
            trace_id: String::new(),
            scope: ConversationScope::Normal,

            request_key: String::new(),
        };
        let telegram_ctx = SurfaceContext {
            channel: "telegram".to_string(),
            surface_user: "user".to_string(),
            surface_thread: "s2".to_string(),
            chat_type: "telegram".to_string(),
            agent_id: "default".to_string(),
            channel_log_chat_id: None,
            chain_depth: 0,
            origin_id: String::new(),
            trace_id: String::new(),
            scope: ConversationScope::Normal,

            request_key: String::new(),
        };

        assert_eq!(web_ctx.session_key(), "web:s1:agent:default");
        assert_eq!(telegram_ctx.session_key(), "telegram:s2:agent:default");
    }

    #[tokio::test]
    async fn web_chat_id_reentry_preserves_existing_external_chat_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_state_with_provider(
            dir.path().to_str().expect("utf8").to_string(),
            Box::new(FakeProvider {
                response: "ok".to_string(),
            }),
        );

        let ctx = SurfaceContext {
            channel: "web".to_string(),
            surface_user: "user".to_string(),
            surface_thread: "chat:abc123".to_string(),
            chat_type: "web".to_string(),
            agent_id: "default".to_string(),
            channel_log_chat_id: None,
            chain_depth: 0,
            origin_id: String::new(),
            trace_id: String::new(),
            scope: ConversationScope::Normal,

            request_key: String::new(),
        };

        let first = super::resolve_chat_id(&state.turn_services(), &ctx)
            .await
            .expect("first");
        let second = super::resolve_chat_id(&state.turn_services(), &ctx)
            .await
            .expect("second");

        assert_eq!(first, second, "reentry must preserve existing chat id");
    }

    // -- Step 4: SenderKind role mapping tests ----------------------------------

    #[test]
    fn load_session_maps_assistant_to_assistant() {
        let message = StoredMessage::assistant(1, "lyre".to_string(), "hello".to_string());
        assert_eq!(message.sender_kind, SenderKind::Assistant);
        let role = match message.sender_kind {
            SenderKind::Assistant | SenderKind::Tool => "assistant",
            SenderKind::User => "user",
            SenderKind::System => "system",
        };
        assert_eq!(role, "assistant");
    }

    #[test]
    fn load_session_maps_user_to_user() {
        let message = StoredMessage::user(1, "user:cli:default".to_string(), "hi".to_string());
        assert_eq!(message.sender_kind, SenderKind::User);
        let role = match message.sender_kind {
            SenderKind::Assistant | SenderKind::Tool => "assistant",
            SenderKind::User => "user",
            SenderKind::System => "system",
        };
        assert_eq!(role, "user");
    }

    #[test]
    fn load_session_maps_system_to_system() {
        let message = StoredMessage::system(1, "boot complete".to_string());
        assert_eq!(message.sender_kind, SenderKind::System);
        let role = match message.sender_kind {
            SenderKind::Assistant | SenderKind::Tool => "assistant",
            SenderKind::User => "user",
            SenderKind::System => "system",
        };
        assert_eq!(role, "system");
    }

    #[test]
    fn load_session_maps_tool_to_assistant() {
        let message = StoredMessage::tool(
            1,
            "lyre".to_string(),
            "vega".to_string(),
            "hello".to_string(),
        );
        assert_eq!(message.sender_kind, SenderKind::Tool);
        let role = match message.sender_kind {
            SenderKind::Assistant | SenderKind::Tool => "assistant",
            SenderKind::User => "user",
            SenderKind::System => "system",
        };
        assert_eq!(role, "assistant");
    }

    #[tokio::test]
    async fn loaded_from_recent_preserves_sender_kind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_state_with_provider(
            dir.path().to_str().expect("utf8").to_string(),
            Box::new(FakeProvider {
                response: "ok".to_string(),
            }),
        );
        let context = cli_context("sender-kind");
        let chat_id = super::resolve_chat_id(&state.turn_services(), &context)
            .await
            .expect("chat id");

        call_blocking(Arc::clone(&state.db), {
            move |db| {
                db.store_message_only(&StoredMessage {
                    id: "msg-user".to_string(),
                    chat_id,
                    sender_id: "user:cli:default".to_string(),
                    content: "hello".to_string(),
                    sender_kind: SenderKind::User,
                    timestamp: "2024-01-01T00:00:00Z".to_string(),
                    message_kind: MessageKind::Message,
                    recipient_agent_id: None,
                    seq: None,
                    turn_id: None,
                    parent_message_id: None,
                    finish_reason: None,
                })
            }
        })
        .await
        .expect("store user message");

        call_blocking(Arc::clone(&state.db), {
            move |db| {
                db.store_message_only(&StoredMessage {
                    id: "msg-assistant".to_string(),
                    chat_id,
                    sender_id: "lyre".to_string(),
                    content: "response".to_string(),
                    sender_kind: SenderKind::Assistant,
                    timestamp: "2024-01-01T00:00:01Z".to_string(),
                    message_kind: MessageKind::Message,
                    recipient_agent_id: None,
                    seq: None,
                    turn_id: None,
                    parent_message_id: None,
                    finish_reason: None,
                })
            }
        })
        .await
        .expect("store assistant message");

        let loaded =
            load_messages_for_turn(&state.turn_services(), ConversationScope::Normal, chat_id)
                .await
                .expect("load messages");

        assert_eq!(loaded.context.messages.len(), 2);
        assert_eq!(loaded.context.messages[0].role, "user");
        assert_eq!(loaded.context.messages[0].content.as_text_lossy(), "hello");
        assert_eq!(loaded.context.messages[1].role, "assistant");
        assert_eq!(
            loaded.context.messages[1].content.as_text_lossy(),
            "response"
        );
    }

    /// Verifies that `persist_phase` borrows `&[Message]` for serialization,
    /// so the caller retains ownership of the `Arc<Vec<Message>>`.
    #[tokio::test]
    async fn persist_phase_borrows_messages() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_state_with_provider(
            dir.path().to_str().expect("utf8").to_string(),
            Box::new(FakeProvider {
                response: "ok".to_string(),
            }),
        );
        let context = cli_context("borrow-test");
        let chat_id = super::resolve_chat_id(&state.turn_services(), &context)
            .await
            .expect("chat id");

        let messages: Arc<Vec<Message>> = Arc::new(vec![
            Message::text("user", "hello"),
            Message::text("assistant", "hi"),
        ]);

        let _persisted = persist_phase(
            &state.turn_services(),
            ConversationScope::Normal,
            StoredMessage {
                id: "borrow-msg".to_string(),
                chat_id,
                sender_id: "user".to_string(),
                content: "test".to_string(),
                sender_kind: SenderKind::User,
                timestamp: "2024-01-01T00:00:00Z".to_string(),
                message_kind: MessageKind::Message,
                recipient_agent_id: None,
                seq: None,
                turn_id: None,
                parent_message_id: None,
                finish_reason: None,
            },
            Message::text("user", "test"),
            context_of((*messages).clone()),
            None,
        )
        .await
        .expect("persist");

        assert_eq!(Arc::strong_count(&messages), 1);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content.as_text_lossy(), "hello");
    }

    #[tokio::test]
    async fn persist_phase_publishes_conversation_changed() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_state_with_provider(
            dir.path().to_string_lossy().to_string(),
            Box::new(FakeProvider {
                response: "ok".to_string(),
            }),
        );
        let mut events = state.conversation_events.subscribe();
        let context = cli_context("conversation-events");
        let chat_id = resolve_chat_id(&state.turn_services(), &context)
            .await
            .expect("chat id");
        let stored = StoredMessage::assistant(chat_id, "default".to_string(), "hello".to_string());

        // Act
        persist_phase(
            &state.turn_services(),
            ConversationScope::Normal,
            stored,
            Message::text("assistant", "hello"),
            context_of(Vec::new()),
            None,
        )
        .await
        .expect("persist");

        // Assert
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
            .await
            .expect("event timeout")
            .expect("bus open");
        assert_eq!(event.chat_id, chat_id);
        assert_eq!(event.scope, ConversationScope::Normal);
    }
}
