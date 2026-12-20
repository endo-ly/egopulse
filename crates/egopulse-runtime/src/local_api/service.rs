//! Runtime-owned handlers for local API operations.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, WriteHalf};
use tokio::net::UnixStream;

use crate::agent_loop;
use crate::agent_loop::TurnDependencies;
use crate::agent_loop::event::AgentEvent;
use crate::agent_loop::message_format::{is_tool_error_message, tool_result_body};
use crate::config::Config;
use crate::conversation::SurfaceContext;
use crate::error::EgoPulseError;
use crate::slash_commands::{SlashCommandOutcome, SlashDeps};
use crate::storage::Database;
use crate::storage::{SessionSummary as StoredSessionSummary, call_blocking};
use crate::turn::context::TurnContext;
use crate::turn::{ToolFollowupOutcome, submit_observed_agent_turn, try_stage_tool_followup};
use tokio_util::sync::CancellationToken;

use super::PROTOCOL_VERSION;
use super::protocol::{
    CommandOutcome, FollowupOutcome, Request, RequestEnvelope, Response, ResponseEnvelope,
    SessionReference, SessionSummary, SessionView, TranscriptEntry, TurnEvent,
};

/// Dependency surface used by local API request handlers.
pub trait LocalApiContext: Send + Sync {
    fn turn_context(&self) -> Arc<TurnContext>;
    fn db(&self) -> &Arc<Database>;
    fn current_config(&self) -> Arc<Config>;
    fn turn_dependencies(&self) -> TurnDependencies;
    fn accepting_inputs(&self) -> bool;
}

/// Concrete context assembled by the composition root.
pub struct LocalApiDeps {
    turn: Arc<TurnContext>,
}

impl LocalApiDeps {
    pub fn new(turn: Arc<TurnContext>) -> Self {
        Self { turn }
    }
}

impl LocalApiContext for LocalApiDeps {
    fn turn_context(&self) -> Arc<TurnContext> {
        Arc::clone(&self.turn)
    }

    fn db(&self) -> &Arc<Database> {
        &self.turn.db
    }

    fn current_config(&self) -> Arc<Config> {
        self.turn.current_config()
    }

    fn turn_dependencies(&self) -> TurnDependencies {
        self.turn.turn_dependencies()
    }

    fn accepting_inputs(&self) -> bool {
        self.turn.supervisor.accepting_inputs()
    }
}

pub(crate) async fn handle_connection(
    stream: UnixStream,
    state: Arc<dyn LocalApiContext>,
    shutdown: CancellationToken,
) -> Result<(), EgoPulseError> {
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut lines = BufReader::new(read_half).lines();
    let line = tokio::select! {
        _ = shutdown.cancelled() => return Ok(()),
        line = lines.next_line() => line
            .map_err(|error| EgoPulseError::RuntimeLocalApi(error.to_string()))?,
    };
    let Some(line) = line else {
        return Ok(());
    };

    let envelope: RequestEnvelope = match serde_json::from_str(&line) {
        Ok(envelope) => envelope,
        Err(error) => {
            write_response(
                &mut write_half,
                Response::Error {
                    message: format!("invalid request: {error}"),
                },
            )
            .await?;
            return Ok(());
        }
    };

    if envelope.protocol_version != PROTOCOL_VERSION {
        write_response(
            &mut write_half,
            Response::ProtocolMismatch {
                expected: PROTOCOL_VERSION,
                actual: envelope.protocol_version,
            },
        )
        .await?;
        return Ok(());
    }

    if shutdown.is_cancelled() {
        return Ok(());
    }

    match envelope.request {
        Request::RuntimeInfo => {
            write_response(
                &mut write_half,
                Response::RuntimeInfo {
                    egopulse_version: env!("CARGO_PKG_VERSION").to_string(),
                },
            )
            .await?;
        }
        Request::ListSessions => match list_sessions(state.as_ref()).await {
            Ok(sessions) => {
                write_response(&mut write_half, Response::Sessions { sessions }).await?
            }
            Err(error) => write_error(&mut write_half, error).await?,
        },
        Request::OpenSession { session } => match open_session(state.as_ref(), session).await {
            Ok(session) => write_response(&mut write_half, Response::Session { session }).await?,
            Err(error) => write_error(&mut write_half, error).await?,
        },
        Request::ExecuteCommand {
            session,
            text,
            sender_id,
        } => match execute_command(state.as_ref(), session, &text, sender_id.as_deref()).await {
            Ok((outcome, provider, model)) => {
                write_response(
                    &mut write_half,
                    Response::CommandFinished {
                        outcome,
                        effective_provider: provider,
                        effective_model: model,
                    },
                )
                .await?;
            }
            Err(error) => write_error(&mut write_half, error).await?,
        },
        Request::StageFollowup { session, input } => {
            match stage_followup(&state, session, input).await {
                Ok(outcome) => {
                    write_response(&mut write_half, Response::FollowupFinished { outcome }).await?
                }
                Err(error) => write_error(&mut write_half, error).await?,
            }
        }
        Request::ExecuteTurn { session, prompt } => {
            execute_turn(&state, &mut write_half, &shutdown, session, prompt).await?;
        }
    }
    Ok(())
}

async fn list_sessions(state: &dyn LocalApiContext) -> Result<Vec<SessionSummary>, EgoPulseError> {
    let sessions = call_blocking(Arc::clone(state.db()), |db| db.list_sessions()).await?;
    Ok(sessions.into_iter().map(session_summary).collect())
}

async fn open_session(
    state: &dyn LocalApiContext,
    reference: SessionReference,
) -> Result<SessionView, EgoPulseError> {
    let resolved = resolve_session(state, reference).await?;
    let messages = match &resolved.reference {
        SessionReference::Existing { .. } => {
            agent_loop::load_transcript_history(&state.turn_dependencies(), &resolved.context)
                .await?
        }
        SessionReference::Named { .. } => Vec::new(),
    };
    Ok(SessionView {
        reference: resolved.reference,
        channel: resolved.context.channel,
        surface_thread: resolved.display_surface_thread,
        chat_type: resolved.context.chat_type,
        agent_id: resolved.context.agent_id,
        chat_title: resolved.chat_title,
        effective_provider: resolved.provider,
        effective_model: resolved.model,
        transcript: messages_to_entries(&messages),
    })
}

async fn execute_command(
    state: &dyn LocalApiContext,
    reference: SessionReference,
    text: &str,
    sender_id: Option<&str>,
) -> Result<(CommandOutcome, String, String), EgoPulseError> {
    ensure_runtime_accepting(state)?;
    let resolved = resolve_session(state, reference).await?;
    let slash = SlashDeps::new(state.turn_context());
    let outcome =
        crate::slash_commands::process_slash_command(&slash, &resolved.context, text, sender_id)
            .await;
    let outcome = match outcome {
        SlashCommandOutcome::Respond(text) => CommandOutcome::Respond { text },
        SlashCommandOutcome::Error(message) => CommandOutcome::Error { message },
        SlashCommandOutcome::NotHandled => CommandOutcome::NotHandled,
    };
    let (provider, model) = effective_model(state, &resolved.context)?;
    Ok((outcome, provider, model))
}

async fn stage_followup(
    state: &Arc<dyn LocalApiContext>,
    reference: SessionReference,
    input: String,
) -> Result<FollowupOutcome, EgoPulseError> {
    let resolved = resolve_session(state.as_ref(), reference).await?;
    let mut context = resolved.context;
    context.request_key = format!("tui:{}", uuid::Uuid::new_v4());
    let turn = state.turn_context();
    match try_stage_tool_followup(&turn, context, input).await? {
        ToolFollowupOutcome::Accepted => Ok(FollowupOutcome::Accepted),
        ToolFollowupOutcome::NoToolPhase => Ok(FollowupOutcome::NoToolPhase),
    }
}

async fn execute_turn(
    state: &Arc<dyn LocalApiContext>,
    writer: &mut WriteHalf<UnixStream>,
    shutdown: &CancellationToken,
    reference: SessionReference,
    prompt: String,
) -> Result<(), EgoPulseError> {
    let resolved = resolve_session(state.as_ref(), reference).await?;
    let turn = state.turn_context();
    let observer = submit_observed_agent_turn(&turn, resolved.context, prompt)
        .await
        .map_err(|reason| EgoPulseError::RuntimeLocalApi(reason.message().to_string()))?;
    let mut events_rx = observer.events;
    let mut completion_rx = observer.completion;

    loop {
        tokio::select! {
            Some(event) = events_rx.recv() => {
                write_response(writer, Response::TurnEvent { event: map_agent_event(event) }).await?;
            }
            result = &mut completion_rx => {
                while let Ok(event) = events_rx.try_recv() {
                    write_response(writer, Response::TurnEvent { event: map_agent_event(event) }).await?;
                }
                match result {
                    Ok(()) => write_response(writer, Response::TurnFinished).await?,
                    Err(_) => write_response(writer, Response::Error { message: "runtime turn ended unexpectedly".to_string() }).await?,
                }
                return Ok(());
            }
            _ = shutdown.cancelled() => return Ok(()),
        }
    }
}

struct ResolvedSession {
    reference: SessionReference,
    context: SurfaceContext,
    display_surface_thread: String,
    chat_title: Option<String>,
    provider: String,
    model: String,
}

async fn resolve_session(
    state: &dyn LocalApiContext,
    reference: SessionReference,
) -> Result<ResolvedSession, EgoPulseError> {
    let (context, display_surface_thread, chat_title) = match &reference {
        SessionReference::Existing { chat_id } => {
            let sessions = call_blocking(Arc::clone(state.db()), |db| db.list_sessions()).await?;
            let summary = sessions
                .into_iter()
                .find(|summary| summary.chat_id == *chat_id)
                .ok_or_else(|| EgoPulseError::Internal("session chat was not found".to_string()))?;
            let chat_id = *chat_id;
            let chat = call_blocking(Arc::clone(state.db()), move |db| db.get_chat_by_id(chat_id))
                .await?
                .ok_or_else(|| EgoPulseError::Internal("session chat was not found".to_string()))?;
            let agent_id = if chat.agent_id.is_empty() {
                if summary.agent_id.is_empty() {
                    state.current_config().default_agent.to_string()
                } else {
                    summary.agent_id.clone()
                }
            } else {
                chat.agent_id.clone()
            };
            let context_thread = SurfaceContext::surface_thread_from_session_key(
                &chat.channel,
                &chat.external_chat_id,
                &agent_id,
            );
            (
                SurfaceContext::new(
                    chat.channel,
                    "local_user".to_string(),
                    context_thread,
                    chat.chat_type,
                    agent_id,
                ),
                summary.surface_thread,
                summary.chat_title,
            )
        }
        SessionReference::Named { name } => (
            SurfaceContext::new(
                "tui".to_string(),
                "local_user".to_string(),
                name.clone(),
                "tui".to_string(),
                state.current_config().default_agent.to_string(),
            ),
            name.clone(),
            None,
        ),
    };
    let (provider, model) = effective_model(state, &context)?;
    Ok(ResolvedSession {
        reference,
        context,
        display_surface_thread,
        chat_title,
        provider,
        model,
    })
}

fn effective_model(
    state: &dyn LocalApiContext,
    context: &SurfaceContext,
) -> Result<(String, String), EgoPulseError> {
    let config = state.current_config();
    let resolved = match config.resolve_llm_for_agent_channel(
        &crate::config::AgentId::new(&context.agent_id),
        &context.channel,
    ) {
        Ok(resolved) => resolved,
        Err(_) => config.resolve_global_llm(),
    };
    Ok((resolved.provider, resolved.model))
}

fn ensure_runtime_accepting(state: &dyn LocalApiContext) -> Result<(), EgoPulseError> {
    if state.accepting_inputs() {
        Ok(())
    } else {
        Err(EgoPulseError::ShutdownRequested)
    }
}

fn session_summary(summary: StoredSessionSummary) -> SessionSummary {
    SessionSummary {
        chat_id: summary.chat_id,
        channel: summary.channel,
        surface_thread: summary.surface_thread,
        chat_title: summary.chat_title,
        last_message_time: summary.last_message_time,
        last_message_preview: summary.last_message_preview,
        agent_id: summary.agent_id,
        archived: summary.archived,
        pinned: summary.pinned,
    }
}

fn messages_to_entries(messages: &[crate::llm::Message]) -> Vec<TranscriptEntry> {
    let mut entries = Vec::new();
    let mut tools = HashMap::new();
    for message in messages {
        let text = message.content.as_text_lossy();
        match message.role.as_str() {
            "user" => entries.push(TranscriptEntry::User { text }),
            "assistant" => {
                if !text.trim().is_empty() {
                    entries.push(TranscriptEntry::Assistant { text });
                }
                for call in &message.tool_calls {
                    tools.insert(call.id.clone(), (call.name.clone(), call.arguments.clone()));
                    entries.push(TranscriptEntry::ToolStarted {
                        call_id: call.id.clone(),
                        name: call.name.clone(),
                        input: call.arguments.clone(),
                    });
                }
            }
            "tool" => {
                let call_id = message.tool_call_id.clone().unwrap_or_default();
                let (name, _) = tools
                    .get(&call_id)
                    .cloned()
                    .unwrap_or_else(|| ("tool".to_string(), serde_json::Value::Null));
                entries.push(TranscriptEntry::ToolFinished {
                    call_id,
                    name,
                    is_error: is_tool_error_message(message),
                    preview: crate::util::text::truncate_by_chars(&tool_result_body(&text), 120),
                    duration_ms: None,
                });
            }
            "system" => entries.push(TranscriptEntry::System { text }),
            _ => entries.push(TranscriptEntry::Assistant { text }),
        }
    }
    entries
}

fn map_agent_event(event: AgentEvent) -> TurnEvent {
    match event {
        AgentEvent::Iteration { iteration } => TurnEvent::Iteration { iteration },
        AgentEvent::Delta { text, .. } => TurnEvent::Delta { text },
        AgentEvent::ToolStart {
            name,
            input,
            call_id,
        } => TurnEvent::ToolStart {
            name,
            input,
            call_id,
        },
        AgentEvent::ToolResult {
            name,
            is_error,
            preview,
            duration_ms,
            call_id,
            ..
        } => TurnEvent::ToolResult {
            name,
            is_error,
            preview,
            duration_ms,
            call_id,
        },
        AgentEvent::UserInputInjected {
            message_id,
            sender_id,
            text,
            timestamp,
        } => TurnEvent::UserInputInjected {
            message_id,
            sender_id,
            text,
            timestamp,
        },
        AgentEvent::AssistantMessageDiscarded { .. } => TurnEvent::AssistantDiscarded,
        AgentEvent::FinalResponse {
            text,
            finish_reason,
            ..
        } => TurnEvent::FinalResponse {
            text,
            finish_reason,
        },
        AgentEvent::Error { message, .. } => TurnEvent::Error { message },
    }
}

async fn write_response(
    writer: &mut WriteHalf<UnixStream>,
    response: Response,
) -> Result<(), EgoPulseError> {
    let envelope = ResponseEnvelope {
        protocol_version: PROTOCOL_VERSION,
        response,
    };
    let mut bytes = serde_json::to_vec(&envelope)
        .map_err(|error| EgoPulseError::RuntimeLocalApi(error.to_string()))?;
    bytes.push(b'\n');
    writer
        .write_all(&bytes)
        .await
        .map_err(|error| EgoPulseError::RuntimeLocalApi(error.to_string()))?;
    writer
        .flush()
        .await
        .map_err(|error| EgoPulseError::RuntimeLocalApi(error.to_string()))
}

async fn write_error(
    writer: &mut WriteHalf<UnixStream>,
    error: EgoPulseError,
) -> Result<(), EgoPulseError> {
    write_response(
        writer,
        Response::Error {
            message: error.user_message(),
        },
    )
    .await
}

#[cfg(test)]
mod test_support {
    use super::*;

    impl LocalApiContext for TurnContext {
        fn turn_context(&self) -> Arc<TurnContext> {
            Arc::new(self.clone())
        }

        fn db(&self) -> &Arc<Database> {
            &self.db
        }

        fn current_config(&self) -> Arc<Config> {
            TurnContext::current_config(self)
        }

        fn turn_dependencies(&self) -> TurnDependencies {
            self.turn_dependencies()
        }

        fn accepting_inputs(&self) -> bool {
            self.supervisor.accepting_inputs()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::{handle_connection, map_agent_event, messages_to_entries};
    use crate::agent_loop::event::AgentEvent;
    use crate::config::{AgentConfig, AgentId, AgentProfileConfig};
    use crate::llm::{LlmProvider, MessagesResponse};
    use crate::llm::{Message, MessageContent, ToolCall};
    use crate::local_api::LocalRuntimeClient;
    use crate::local_api::PROTOCOL_VERSION;
    use crate::local_api::protocol::{
        CommandOutcome, Response, ResponseEnvelope, SessionReference, TranscriptEntry, TurnEvent,
    };
    use crate::ports::channel::ChannelAdapter;
    use crate::storage::{MessageKind, SenderKind, StoredMessage};
    use crate::test_util::TestChannelRegistry;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    struct ProviderStats {
        calls: AtomicUsize,
        active: AtomicUsize,
        max_active: AtomicUsize,
        first_started: tokio::sync::Notify,
        completed: tokio::sync::Notify,
    }

    struct CountingProvider {
        delays: std::sync::Mutex<Vec<Duration>>,
        stats: Arc<ProviderStats>,
    }

    impl CountingProvider {
        fn new(delays: Vec<Duration>) -> (Self, Arc<ProviderStats>) {
            let stats = Arc::new(ProviderStats {
                calls: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                first_started: tokio::sync::Notify::new(),
                completed: tokio::sync::Notify::new(),
            });
            (
                Self {
                    delays: std::sync::Mutex::new(delays),
                    stats: Arc::clone(&stats),
                },
                stats,
            )
        }

        async fn respond(&self) -> Result<MessagesResponse, crate::error::LlmError> {
            let call = self.stats.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let active = self.stats.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.stats.max_active.fetch_max(active, Ordering::SeqCst);
            if call == 1 {
                self.stats.first_started.notify_one();
            }
            let delay = {
                let mut delays = self.delays.lock().expect("provider delays");
                if delays.is_empty() {
                    Duration::ZERO
                } else {
                    delays.remove(0)
                }
            };
            tokio::time::sleep(delay).await;
            self.stats.active.fetch_sub(1, Ordering::SeqCst);
            self.stats.completed.notify_one();
            Ok(MessagesResponse {
                content: "ok".to_string(),
                reasoning_content: None,
                tool_calls: Vec::new(),
                usage: None,
            })
        }
    }

    #[async_trait::async_trait]
    impl LlmProvider for CountingProvider {
        async fn send_message(
            &self,
            _system: &str,
            _messages: Arc<Vec<Message>>,
            _tools: Option<Arc<Vec<crate::llm::ToolDefinition>>>,
        ) -> Result<MessagesResponse, crate::error::LlmError> {
            self.respond().await
        }

        async fn send_message_streaming(
            &self,
            _system: &str,
            _messages: Arc<Vec<Message>>,
            _tools: Option<Arc<Vec<crate::llm::ToolDefinition>>>,
            on_delta: &(dyn Fn(String) + Send + Sync),
        ) -> Result<MessagesResponse, crate::error::LlmError> {
            let response = self.respond().await?;
            on_delta(response.content.clone());
            Ok(response)
        }

        fn provider_name(&self) -> &str {
            "counting"
        }

        fn model_name(&self) -> &str {
            "counting-model"
        }
    }

    struct RecordingAdapter {
        sends: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ChannelAdapter for RecordingAdapter {
        fn name(&self) -> &str {
            "discord"
        }

        async fn send_text(&self, _external_chat_id: &str, _text: &str) -> Result<(), String> {
            self.sends.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn runtime_config(dir: &tempfile::TempDir) -> crate::config::Config {
        let mut config = crate::test_util::test_config(dir.path().to_str().expect("utf8"));
        config.channels.clear();
        config.agents.insert(
            AgentId::new("special"),
            AgentConfig {
                profiles: HashMap::from([(
                    "discord".to_string(),
                    AgentProfileConfig {
                        model: Some("discord-model".to_string()),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            },
        );
        config
    }

    fn runtime_state(dir: &tempfile::TempDir) -> Arc<crate::turn::TurnContext> {
        let config = runtime_config(dir);
        Arc::new(crate::test_util::build_state_with_config(
            config, None, None, None, None,
        ))
    }

    async fn wait_for_provider_idle(stats: &ProviderStats) {
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if stats.calls.load(Ordering::SeqCst) >= 2
                    && stats.active.load(Ordering::SeqCst) == 0
                {
                    return;
                }
                stats.completed.notified().await;
            }
        })
        .await
        .expect("provider did not finish queued turns");
    }

    async fn start_runtime(
        dir: &tempfile::TempDir,
    ) -> (Arc<crate::turn::TurnContext>, LocalRuntimeClient) {
        let state = runtime_state(dir);
        crate::local_api::server::start_local_api_for_test(&state).expect("start local API");
        let path = super::super::socket_path(std::path::Path::new(&state.config.state_root));
        let client = LocalRuntimeClient::connect(path)
            .await
            .expect("connect local API");
        (state, client)
    }

    #[test]
    fn maps_internal_agent_event_to_local_event() {
        let event = map_agent_event(AgentEvent::Delta {
            message_id: "turn:t1:assistant:1".to_string(),
            text: "hello".to_string(),
        });

        assert_eq!(
            event,
            TurnEvent::Delta {
                text: "hello".to_string()
            }
        );

        assert_eq!(
            map_agent_event(AgentEvent::AssistantMessageDiscarded {
                message_id: "turn:t1:assistant:1".to_string(),
            }),
            TurnEvent::AssistantDiscarded
        );
    }

    #[tokio::test]
    async fn runtime_api_lists_and_opens_cross_channel_session() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, client) = start_runtime(&dir).await;
        let chat_id = state
            .db
            .resolve_or_create_chat_id("discord", "discord:42:agent:special", "dm", "special")
            .expect("create chat");
        let message = StoredMessage {
            id: "message-1".to_string(),
            chat_id,
            sender_id: "user".to_string(),
            content: "hello".to_string(),
            sender_kind: SenderKind::User,
            timestamp: "2026-08-29T00:00:00Z".to_string(),
            message_kind: MessageKind::Message,
            recipient_agent_id: None,
            seq: None,
            turn_id: None,
            parent_message_id: None,
            finish_reason: None,
        };
        state
            .db
            .store_message_with_session(&message, r#"[{"role":"user","content":"hello"}]"#, None)
            .expect("store message");
        state
            .db
            .update_chat_display_meta(
                chat_id,
                Some(Some("設計相談".to_string())),
                Some(true),
                Some(true),
            )
            .expect("rename chat");

        // Act
        let sessions = client.list_sessions().await.expect("list sessions");
        let loaded = client
            .open_session(SessionReference::Existing { chat_id })
            .await
            .expect("open session");

        // Assert
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].channel, "discord");
        assert_eq!(sessions[0].agent_id, "special");
        assert_eq!(sessions[0].chat_title.as_deref(), Some("設計相談"));
        assert_eq!(sessions[0].surface_thread, "42");
        assert!(sessions[0].archived);
        assert!(sessions[0].pinned);
        assert_eq!(loaded.chat_title.as_deref(), Some("設計相談"));
        assert_eq!(loaded.surface_thread, "42");
        assert_eq!(loaded.channel, "discord");
        assert_eq!(loaded.agent_id, "special");
        assert_eq!(loaded.effective_provider, "openai");
        assert_eq!(loaded.effective_model, "discord-model");
        assert_eq!(
            loaded.transcript,
            vec![TranscriptEntry::User {
                text: "hello".to_string()
            }]
        );

        state.supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn runtime_api_opens_new_named_session_without_creating_it() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, client) = start_runtime(&dir).await;

        // Act
        let loaded = client
            .open_session(SessionReference::Named {
                name: "new-session".to_string(),
            })
            .await
            .expect("open named session");

        // Assert
        assert_eq!(loaded.channel, "tui");
        assert_eq!(loaded.surface_thread, "new-session");
        assert!(loaded.transcript.is_empty());
        assert!(
            client
                .list_sessions()
                .await
                .expect("list sessions")
                .is_empty()
        );

        state.supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn runtime_api_executes_shared_commands() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, client) = start_runtime(&dir).await;
        let session = SessionReference::Named {
            name: "command-session".to_string(),
        };

        // Act
        let model = client
            .execute_command(session.clone(), "/model".to_string())
            .await
            .expect("execute model command");
        let new_session = client
            .execute_command(session, "/new".to_string())
            .await
            .expect("execute new command");

        // Assert
        assert!(matches!(model.outcome, CommandOutcome::Respond { .. }));
        assert_eq!(model.effective_provider, "openai");
        assert_eq!(model.effective_model, "gpt-4o-mini");
        assert!(
            matches!(new_session.outcome, CommandOutcome::Respond { ref text } if text == "Session cleared.")
        );

        state.supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn client_disconnect_does_not_stop_runtime() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, client) = start_runtime(&dir).await;
        let path = super::super::socket_path(std::path::Path::new(&state.config.state_root));

        // Act
        drop(client);
        let reconnected = LocalRuntimeClient::connect(path).await;

        // Assert
        assert!(reconnected.is_ok());
        state.supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn active_local_api_turn_is_drained_by_runtime_shutdown() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (provider, stats) = CountingProvider::new(vec![Duration::from_millis(100)]);
        let state = Arc::new(crate::test_util::build_state_with_config(
            runtime_config(&dir),
            Some(Arc::new(provider)),
            None,
            None,
            None,
        ));
        crate::local_api::server::start_local_api_for_test(&state).expect("start local API");
        let path = super::super::socket_path(std::path::Path::new(&state.config.state_root));
        let client = LocalRuntimeClient::connect(path)
            .await
            .expect("connect client");

        // Act
        let turn = tokio::spawn(async move {
            client
                .execute_turn(
                    SessionReference::Named {
                        name: "shutdown-session".to_string(),
                    },
                    "hello".to_string(),
                    |_| {},
                )
                .await
        });
        stats.first_started.notified().await;
        let shutdown =
            tokio::time::timeout(Duration::from_secs(1), state.supervisor.shutdown()).await;
        let turn_result = tokio::time::timeout(Duration::from_secs(1), turn)
            .await
            .expect("local API connection timeout")
            .expect("local API task");

        // Assert
        assert!(shutdown.is_ok(), "active turn must be drained");
        assert!(
            turn_result.is_err(),
            "shutdown must close the local connection"
        );
        assert_eq!(stats.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn runtime_api_streams_turn_events() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let config = crate::test_util::test_config(dir.path().to_str().expect("utf8"));
        let provider: Arc<dyn crate::llm::LlmProvider> =
            Arc::new(crate::agent_loop::test_support::DeltaEmittingProvider {
                chunks: vec!["one".to_string(), " two".to_string()],
                final_response: "one two".to_string(),
            });
        let state = Arc::new(crate::test_util::build_state_with_config(
            config,
            Some(provider),
            None,
            None,
            None,
        ));
        crate::local_api::server::start_local_api_for_test(&state).expect("start local API");
        let path = super::super::socket_path(std::path::Path::new(&state.config.state_root));
        let client = LocalRuntimeClient::connect(path)
            .await
            .expect("connect local API");
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let received_events = Arc::clone(&events);

        // Act
        client
            .execute_turn(
                SessionReference::Named {
                    name: "turn-session".to_string(),
                },
                "hello".to_string(),
                move |event| received_events.lock().expect("events").push(event),
            )
            .await
            .expect("execute turn");

        // Assert
        assert!(
            events
                .lock()
                .expect("events")
                .iter()
                .any(|event| matches!(event, TurnEvent::Delta { text } if text == "one"))
        );
        assert!(events.lock().expect("events").iter().any(
            |event| matches!(event, TurnEvent::FinalResponse { text, .. } if text == "one two")
        ));
        state.supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn two_local_clients_are_serialized_by_the_shared_session_scheduler() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (provider, stats) =
            CountingProvider::new(vec![Duration::from_millis(80), Duration::from_millis(20)]);
        let config = runtime_config(&dir);
        let state = Arc::new(crate::test_util::build_state_with_config(
            config,
            Some(Arc::new(provider)),
            None,
            None,
            None,
        ));
        crate::local_api::server::start_local_api_for_test(&state).expect("start local API");
        let path = super::super::socket_path(std::path::Path::new(&state.config.state_root));
        let client_a = LocalRuntimeClient::connect(path.clone())
            .await
            .expect("connect client A");
        let client_b = LocalRuntimeClient::connect(path)
            .await
            .expect("connect client B");
        let session = SessionReference::Named {
            name: "shared-session".to_string(),
        };

        // Act
        let first = tokio::spawn({
            let client = client_a.clone();
            let session = session.clone();
            async move {
                client
                    .execute_turn(session, "first".to_string(), |_| {})
                    .await
            }
        });
        stats.first_started.notified().await;
        client_b
            .execute_turn(session, "second".to_string(), |_| {})
            .await
            .expect("second turn");
        first.await.expect("first task").expect("first turn");

        // Assert
        assert_eq!(stats.calls.load(Ordering::SeqCst), 2);
        assert_eq!(stats.max_active.load(Ordering::SeqCst), 1);
        let sessions = client_a.list_sessions().await.expect("list sessions");
        let transcript = client_a
            .open_session(SessionReference::Existing {
                chat_id: sessions[0].chat_id,
            })
            .await
            .expect("open session")
            .transcript;
        let inputs: Vec<_> = transcript
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::User { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(inputs, vec!["first", "second"]);
        state.supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn local_api_and_channel_input_share_session_ownership() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (provider, stats) =
            CountingProvider::new(vec![Duration::from_millis(80), Duration::from_millis(20)]);
        let state = Arc::new(crate::test_util::build_state_with_config(
            runtime_config(&dir),
            Some(Arc::new(provider)),
            None,
            None,
            None,
        ));
        crate::local_api::server::start_local_api_for_test(&state).expect("start local API");
        let chat_id = state
            .db
            .resolve_or_create_chat_id("discord", "discord:42:agent:default", "dm", "default")
            .expect("create Discord session");
        let path = super::super::socket_path(std::path::Path::new(&state.config.state_root));
        let client = LocalRuntimeClient::connect(path)
            .await
            .expect("connect client");
        let session = SessionReference::Existing { chat_id };

        // Act
        let tui_turn = tokio::spawn({
            let client = client.clone();
            let session = session.clone();
            async move {
                client
                    .execute_turn(session, "from tui".to_string(), |_| {})
                    .await
            }
        });
        stats.first_started.notified().await;
        let turn_context = state.shared();
        let channel_outcome = crate::turn::submit_agent_turn(
            &turn_context,
            crate::conversation::SurfaceContext::new(
                "discord".to_string(),
                "discord-user".to_string(),
                "42".to_string(),
                "dm".to_string(),
                "default".to_string(),
            ),
            "from discord".to_string(),
        )
        .await;
        tui_turn.await.expect("TUI task").expect("TUI turn");

        // Assert
        assert!(matches!(
            channel_outcome,
            crate::turn_contract::SubmitOutcome::Queued
                | crate::turn_contract::SubmitOutcome::Started
        ));
        assert_eq!(stats.max_active.load(Ordering::SeqCst), 1);
        wait_for_provider_idle(&stats).await;
        assert_eq!(stats.calls.load(Ordering::SeqCst), 2);
        let transcript = client
            .open_session(session)
            .await
            .expect("open session")
            .transcript;
        let inputs: Vec<_> = transcript
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::User { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(inputs, vec!["from tui", "from discord"]);
        state.supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn cross_channel_observer_does_not_send_to_the_original_channel() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (provider, _stats) = CountingProvider::new(vec![Duration::from_millis(20)]);
        let sends = Arc::new(AtomicUsize::new(0));
        let mut channels = TestChannelRegistry::new();
        channels.register(Arc::new(RecordingAdapter {
            sends: Arc::clone(&sends),
        }));
        let state = Arc::new(crate::test_util::build_state_with_config(
            runtime_config(&dir),
            Some(Arc::new(provider)),
            None,
            None,
            Some(Arc::new(channels)),
        ));
        crate::local_api::server::start_local_api_for_test(&state).expect("start local API");
        let chat_id = state
            .db
            .resolve_or_create_chat_id("discord", "discord:42:agent:special", "dm", "special")
            .expect("create Discord session");
        let path = super::super::socket_path(std::path::Path::new(&state.config.state_root));
        let client = LocalRuntimeClient::connect(path)
            .await
            .expect("connect client");
        let events = Arc::new(Mutex::new(Vec::new()));
        let received_events = Arc::clone(&events);

        // Act
        client
            .execute_turn(
                SessionReference::Existing { chat_id },
                "from tui".to_string(),
                move |event| {
                    received_events.lock().expect("event mutex").push(event);
                },
            )
            .await
            .expect("execute cross-channel turn");

        // Assert
        assert!(
            events
                .lock()
                .expect("event mutex")
                .iter()
                .any(|event| matches!(
                    event,
                    TurnEvent::FinalResponse { text, .. } if text == "ok"
                )),
            "cross-channel observer did not receive the final response"
        );
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        let session = client
            .open_session(SessionReference::Existing { chat_id })
            .await
            .expect("open original session");
        assert_eq!(session.channel, "discord");
        assert_eq!(session.agent_id, "special");
        assert_eq!(session.effective_provider, "openai");
        assert_eq!(session.effective_model, "discord-model");
        assert!(session.transcript.iter().any(|entry| matches!(
            entry,
            TranscriptEntry::User { text } if text == "from tui"
        )));
        state.supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn dispatcher_rescan_does_not_duplicate_queued_observer_turn() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (provider, stats) =
            CountingProvider::new(vec![Duration::from_secs(6), Duration::from_millis(20)]);
        let state = Arc::new(crate::test_util::build_state_with_config(
            runtime_config(&dir),
            Some(Arc::new(provider)),
            None,
            None,
            None,
        ));
        crate::local_api::server::start_local_api_for_test(&state).expect("start local API");
        let _dispatcher = tokio::spawn(crate::turn::dispatch::run_turn_dispatcher(
            state.shared(),
            state.supervisor.shutdown_token(),
        ));
        let path = super::super::socket_path(std::path::Path::new(&state.config.state_root));
        let client = LocalRuntimeClient::connect(path)
            .await
            .expect("connect client");
        let session = SessionReference::Named {
            name: "dispatcher-session".to_string(),
        };

        // Act
        let first = tokio::spawn({
            let client = client.clone();
            let session = session.clone();
            async move {
                client
                    .execute_turn(session, "first".to_string(), |_| {})
                    .await
            }
        });
        stats.first_started.notified().await;
        let second = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .execute_turn(
                        SessionReference::Named {
                            name: "dispatcher-session".to_string(),
                        },
                        "second".to_string(),
                        |_| {},
                    )
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(15), first)
            .await
            .expect("first timeout")
            .expect("first task")
            .expect("first turn");
        tokio::time::timeout(Duration::from_secs(15), second)
            .await
            .expect("second timeout")
            .expect("second task")
            .expect("second turn");

        // Assert
        assert_eq!(stats.calls.load(Ordering::SeqCst), 2);
        assert_eq!(stats.max_active.load(Ordering::SeqCst), 1);
        state.supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn malformed_request_returns_error_response() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = runtime_state(&dir);
        let (client_stream, server_stream) = UnixStream::pair().expect("unix pair");
        let server_task = tokio::spawn(handle_connection(
            server_stream,
            state,
            tokio_util::sync::CancellationToken::new(),
        ));
        let (read_half, mut write_half) = tokio::io::split(client_stream);
        let mut lines = BufReader::new(read_half).lines();

        // Act
        write_half
            .write_all(b"not-json\n")
            .await
            .expect("write request");
        let line = lines
            .next_line()
            .await
            .expect("read response")
            .expect("response line");
        let response: ResponseEnvelope = serde_json::from_str(&line).expect("decode response");
        server_task
            .await
            .expect("join server")
            .expect("handle request");

        // Assert
        assert_eq!(response.protocol_version, PROTOCOL_VERSION);
        assert!(matches!(response.response, Response::Error { .. }));
    }

    #[test]
    fn transcript_conversion_preserves_tool_lifecycle() {
        // Arrange
        let messages = vec![
            Message::text("user", "inspect"),
            Message {
                role: "assistant".to_string(),
                content: MessageContent::text(""),
                reasoning_content: None,
                tool_calls: vec![ToolCall {
                    id: "call-1".to_string(),
                    name: "shell".to_string(),
                    arguments: serde_json::json!({"command": "pwd"}),
                    invalid_arguments: None,
                }],
                tool_call_id: None,
                finish_reason: None,
            },
            Message {
                role: "tool".to_string(),
                content: MessageContent::text(
                    r#"{"tool":"shell","status":"success","result":"/tmp"}"#,
                ),
                reasoning_content: None,
                tool_calls: Vec::new(),
                tool_call_id: Some("call-1".to_string()),
                finish_reason: None,
            },
        ];

        // Act
        let entries = messages_to_entries(&messages);

        // Assert
        assert!(matches!(entries[0], TranscriptEntry::User { ref text } if text == "inspect"));
        assert!(matches!(
            entries[1],
            TranscriptEntry::ToolStarted { ref call_id, ref name, .. }
                if call_id == "call-1" && name == "shell"
        ));
        assert!(matches!(
            entries[2],
            TranscriptEntry::ToolFinished { ref call_id, ref name, is_error: false, ref preview, .. }
                if call_id == "call-1" && name == "shell" && preview == "/tmp"
        ));
    }
}
