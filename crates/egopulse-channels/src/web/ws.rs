//! WebSocket ゲートウェイを実装するモジュール。
//!
//! 接続ハンドシェイク、chat.send の受付、RunHub からのイベント転送を担う。

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc};
use tokio::time::{Instant, sleep_until, timeout};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::auth;
use super::stream::{SendRequest, accept_web_input};
use super::{RunEvent, RunLookupError, WEB_ACTOR, WebState};
use egopulse_core::conversation::{ConversationChanged, ConversationScope};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeltaData {
    message_id: String,
    delta: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DoneData {
    response: String,
    message_id: String,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ErrorData {
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssistantDiscardedData {
    message_id: String,
}

const PROTOCOL_VERSION: u64 = 2;
const MAX_WS_CONNECTIONS: usize = 64;
/// Transport limit for one frame. It matches the default HTTP body limit and
/// stays above the chat message limit, so an oversized message is answered with
/// an error instead of a dropped connection.
const MAX_WS_FRAME_BYTES: usize = 2 * 1024 * 1024;
/// Time an unauthenticated connection may stay open, counted from the upgrade.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Outbound frames queued per connection before senders wait for the client.
/// Sized independently of the run replay buffer so a slow client cannot make
/// the queue grow with replay retention.
const WS_OUTBOUND_CAPACITY: usize = 512;
/// Time the client may take to accept one frame before it is disconnected.
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

type SendResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum ClientFrame {
    #[serde(rename = "req")]
    Request {
        id: String,
        method: String,
        #[serde(default)]
        params: serde_json::Value,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ChallengePayload {
    protocol: u64,
    conn_id: String,
}

#[derive(Debug, Serialize)]
struct ErrorShape {
    code: &'static str,
    message: String,
}

#[derive(Debug, Serialize)]
struct ResponseFrame<T: Serialize> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: String,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    payload: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ErrorShape>,
}

#[derive(Debug, Serialize)]
struct EventFrame<T: Serialize> {
    #[serde(rename = "type")]
    kind: &'static str,
    event: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    payload: Option<T>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConnectParams {
    min_protocol: u64,
    max_protocol: u64,
    #[serde(default)]
    auth_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChatSendParams {
    #[serde(alias = "session_key", alias = "key")]
    session_key: String,
    message: String,
    /// Agent selected by the WebUI when the session key is not yet persisted.
    agent_id: Option<String>,
    /// Canonical client-issued message id (`web:<uuid>`). It is the
    /// optimistic entry, the Turn's `request_key`, and the persisted
    /// `messages.id` at once; the Web runtime validates the format and a
    /// re-delivered `chat.send` maps to the same Turn instead of a
    /// duplicate. Independent from the enclosing frame's RPC id.
    message_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunSubscribeParams {
    run_id: String,
    /// Last gateway `seq` the client already applied; replay starts after it.
    last_seq: Option<u64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RunSubscribePayload {
    run_id: String,
    /// Number of replayed events actually forwarded by this request. Zero
    /// when the run was already being forwarded on this connection.
    replayed: usize,
    /// True when the replay buffer no longer holds every event after the
    /// client's `lastSeq` (TTL eviction). The resumed stream then starts
    /// mid-run, so the client must reconcile the transcript from history.
    replay_truncated: bool,
    done: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ConnectPayload {
    protocol: u64,
    server: ConnectServer,
    features: ConnectFeatures,
}

#[derive(Debug, Serialize)]
struct ConnectServer {
    version: String,
    conn_id: String,
}

#[derive(Debug, Serialize)]
struct ConnectFeatures {
    methods: Vec<&'static str>,
    events: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ChatAckPayload {
    run_id: String,
    session_key: String,
    status: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GatewayChatEvent {
    run_id: String,
    session_key: String,
    seq: u64,
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<GatewayChatMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_message: Option<String>,
    terminal: bool,
}

#[derive(Debug, Serialize)]
struct GatewayChatMessage {
    id: String,
    role: &'static str,
    content: Vec<GatewayChatContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    finish_reason: Option<String>,
}

#[derive(Debug, Serialize)]
struct GatewayChatContent {
    #[serde(rename = "type")]
    kind: &'static str,
    text: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionUpdatedPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_key: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    resync: bool,
}

struct SocketRequestContext<'a> {
    tx: &'a mpsc::Sender<Message>,
    connected: &'a AtomicBool,
    conn_id: &'a str,
    forwarded_runs: &'a Arc<Mutex<HashSet<String>>>,
    /// Cancelled when the connection ends; cancelling it closes the connection.
    connection_cancel: &'a CancellationToken,
}

/// Upgrades an authenticated request into the web gateway WebSocket.
pub(super) async fn ws_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<WebState>,
) -> impl IntoResponse {
    let snapshot = state.turn.config_manager.current_blocking();
    if !auth::is_ws_origin_allowed(&headers, &snapshot.config) {
        return (
            StatusCode::FORBIDDEN,
            "invalid_origin: websocket origin not allowed",
        )
            .into_response();
    }

    let Some(permit) = ConnectionPermit::try_acquire(&state.active_ws_connections) else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_connections: websocket connection limit exceeded",
        )
            .into_response();
    };

    ws.max_message_size(MAX_WS_FRAME_BYTES)
        .max_frame_size(MAX_WS_FRAME_BYTES)
        .on_upgrade(move |socket| handle_socket(socket, state, permit))
        .into_response()
}

async fn handle_socket<S>(socket: S, state: WebState, _permit: ConnectionPermit)
where
    S: Stream<Item = Result<Message, axum::Error>> + Sink<Message> + Send + 'static,
{
    let connect_deadline = Instant::now() + CONNECT_TIMEOUT;
    let (mut sender, mut receiver) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);
    let writer = tokio::spawn(async move {
        while let Some(message) = out_rx.recv().await {
            match timeout(WS_WRITE_TIMEOUT, sender.send(message)).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => break,
                Err(_) => {
                    tracing::warn!("websocket client stopped reading; closing connection");
                    break;
                }
            }
        }
    });

    let connection_cancel = CancellationToken::new();
    serve_connection(
        &state,
        &mut receiver,
        &out_tx,
        connect_deadline,
        &connection_cancel,
    )
    .await;

    // 転送タスクは out_tx の複製を持ち続けるため、writer の自然終了を待たずに切断する。
    connection_cancel.cancel();
    writer.abort();
}

/// Runs the handshake and the request loop until the connection must close.
async fn serve_connection<R>(
    state: &WebState,
    receiver: &mut R,
    out_tx: &mpsc::Sender<Message>,
    connect_deadline: Instant,
    connection_cancel: &CancellationToken,
) where
    R: Stream<Item = Result<Message, axum::Error>> + Unpin,
{
    let conn_id = Uuid::new_v4().to_string();
    if send_event(
        out_tx,
        "connect.challenge",
        ChallengePayload {
            protocol: PROTOCOL_VERSION,
            conn_id: conn_id.clone(),
        },
    )
    .await
    .is_err()
    {
        return;
    }

    let connected = AtomicBool::new(false);
    let forwarded_runs = Arc::new(Mutex::new(HashSet::new()));
    let mut session_events_started = false;
    loop {
        // 期限の判定を受信より先に行い、受信が途切れない未認証接続も期限で閉じる。
        let received = tokio::select! {
            biased;
            () = connection_cancel.cancelled() => break,
            () = out_tx.closed() => break,
            () = sleep_until(connect_deadline), if !connected.load(Ordering::SeqCst) => break,
            received = receiver.next() => received,
        };
        let Some(Ok(message)) = received else {
            break;
        };
        let Message::Text(text) = message else {
            continue;
        };

        let frame = match serde_json::from_str::<ClientFrame>(&text) {
            Ok(frame) => frame,
            Err(error) => {
                if send_error(out_tx, "invalid", "invalid_frame", error.to_string())
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };

        match frame {
            ClientFrame::Request { id, method, params } => {
                let request_context = SocketRequestContext {
                    tx: out_tx,
                    connected: &connected,
                    conn_id: &conn_id,
                    forwarded_runs: &forwarded_runs,
                    connection_cancel,
                };
                if handle_request(state, request_context, id, method, params).await {
                    break;
                }
                if !session_events_started && connected.load(Ordering::SeqCst) {
                    session_events_started = true;
                    spawn_session_event_forwarder(state, out_tx.clone(), connection_cancel.clone());
                }
            }
        }
    }
}

async fn handle_request(
    state: &WebState,
    context: SocketRequestContext<'_>,
    id: String,
    method: String,
    params: serde_json::Value,
) -> bool {
    match method.as_str() {
        "connect" => handle_connect(state, context, &id, params).await,
        "chat.send" => handle_chat_send(state, context, &id, params).await,
        "run.subscribe" => handle_run_subscribe(state, context, &id, params).await,
        _ => send_error(
            context.tx,
            &id,
            "unknown_method",
            format!("unknown method: {method}"),
        )
        .await
        .is_err(),
    }
}

async fn handle_connect(
    state: &WebState,
    context: SocketRequestContext<'_>,
    id: &str,
    params: serde_json::Value,
) -> bool {
    if context.connected.load(Ordering::SeqCst) {
        return send_error(
            context.tx,
            id,
            "already_connected",
            "connection already established".to_string(),
        )
        .await
        .is_err();
    }

    let payload = match serde_json::from_value::<ConnectParams>(params) {
        Ok(payload) => payload,
        Err(error) => {
            return send_error(context.tx, id, "invalid_params", error.to_string())
                .await
                .is_err();
        }
    };

    if payload.min_protocol > PROTOCOL_VERSION || payload.max_protocol < PROTOCOL_VERSION {
        return send_error(
            context.tx,
            id,
            "unsupported_protocol",
            format!("server supports protocol {PROTOCOL_VERSION}"),
        )
        .await
        .is_err();
    }

    let snapshot = state.turn.config_manager.current_blocking();
    if !auth::is_valid_ws_token(&snapshot.config, payload.auth_token.as_deref()) {
        return send_error(
            context.tx,
            id,
            "unauthorized",
            "invalid web auth token".to_string(),
        )
        .await
        .is_err();
    }

    context.connected.store(true, Ordering::SeqCst);
    send_response(
        context.tx,
        id,
        ConnectPayload {
            protocol: PROTOCOL_VERSION,
            server: ConnectServer {
                version: env!("CARGO_PKG_VERSION").to_string(),
                conn_id: context.conn_id.to_string(),
            },
            features: ConnectFeatures {
                methods: vec!["connect", "chat.send", "run.subscribe"],
                events: vec![
                    "connect.challenge",
                    "chat",
                    "session_updated",
                    "tool_start",
                    "tool_result",
                    "user_input",
                    "assistant_discarded",
                ],
            },
        },
    )
    .await
    .is_err()
}

fn spawn_session_event_forwarder(
    state: &WebState,
    tx: mpsc::Sender<Message>,
    cancel: CancellationToken,
) {
    let events = state.turn.conversation_events.subscribe();
    tokio::spawn(forward_session_events(events, tx, cancel));
}

async fn forward_session_events(
    mut events: broadcast::Receiver<ConversationChanged>,
    tx: mpsc::Sender<Message>,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            received = events.recv() => match received {
                Ok(event) => {
                    // Secret-scope conversations never surface on the Web UI.
                    if event.scope != ConversationScope::Normal {
                        continue;
                    }
                    let payload = SessionUpdatedPayload {
                        chat_id: Some(event.chat_id),
                        session_key: Some(format!("chat:{}", event.chat_id)),
                        resync: false,
                    };
                    if send_event(&tx, "session_updated", payload).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // Events were dropped; the client must reconcile from the
                    // persisted session list instead of missing an update.
                    let payload = SessionUpdatedPayload {
                        chat_id: None,
                        session_key: None,
                        resync: true,
                    };
                    if send_event(&tx, "session_updated", payload).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
        }
    }
}

async fn handle_chat_send(
    state: &WebState,
    context: SocketRequestContext<'_>,
    id: &str,
    params: serde_json::Value,
) -> bool {
    if !context.connected.load(Ordering::SeqCst) {
        return send_error(context.tx, id, "not_connected", "connect first".to_string())
            .await
            .is_err();
    }

    let payload = match serde_json::from_value::<ChatSendParams>(params) {
        Ok(payload) => payload,
        Err(error) => {
            return send_error(context.tx, id, "invalid_params", error.to_string())
                .await
                .is_err();
        }
    };

    let request = SendRequest {
        session_key: Some(payload.session_key),
        message: payload.message,
        agent_id: payload.agent_id,
        message_id: payload.message_id,
    };

    let accepted = match accept_web_input(state.clone(), request, WEB_ACTOR).await {
        Ok(accepted) => accepted,
        Err((status, message)) => {
            return send_error(
                context.tx,
                id,
                match status {
                    StatusCode::BAD_REQUEST => "invalid_params",
                    StatusCode::PAYLOAD_TOO_LARGE => "message_too_large",
                    StatusCode::TOO_MANY_REQUESTS => "busy",
                    StatusCode::CONFLICT => "request_conflict",
                    _ => "internal_error",
                },
                message,
            )
            .await
            .is_err();
        }
    };
    let super::stream::AcceptedWebInput { started, status } = accepted;

    if send_response(
        context.tx,
        id,
        ChatAckPayload {
            run_id: started.run_id.clone(),
            session_key: started.session_key.clone(),
            status,
        },
    )
    .await
    .is_err()
    {
        return true;
    }

    let should_forward = context
        .forwarded_runs
        .lock()
        .expect("forwarded runs lock")
        .insert(started.run_id.clone());
    if should_forward {
        spawn_chat_stream_forwarder(
            state.clone(),
            context.tx.clone(),
            started.run_id,
            started.session_key,
            None,
            Arc::clone(context.forwarded_runs),
            context.connection_cancel.clone(),
        );
    }
    false
}

/// Re-attaches a reconnecting client to a still-running run.
///
/// Replays the events after the client's last applied `seq` and keeps
/// forwarding live events until the run terminates. Missing runs (TTL expiry,
/// restart, non-terminal history) fail with `run_not_found`, which tells the
/// client to reconcile from persisted history instead.
async fn handle_run_subscribe(
    state: &WebState,
    context: SocketRequestContext<'_>,
    id: &str,
    params: serde_json::Value,
) -> bool {
    if !context.connected.load(Ordering::SeqCst) {
        return send_error(context.tx, id, "not_connected", "connect first".to_string())
            .await
            .is_err();
    }

    let payload = match serde_json::from_value::<RunSubscribeParams>(params) {
        Ok(payload) => payload,
        Err(error) => {
            return send_error(context.tx, id, "invalid_params", error.to_string())
                .await
                .is_err();
        }
    };

    // The run's session is owned by the server: the RunHub entry was created
    // with the canonical session key (normal turns and slash commands alike),
    // so a reconnecting client's stale label never leaks into the forwarding.
    let (rx, replay, done, replay_truncated, _, session_key) = match state
        .run_hub
        .subscribe_with_replay(&payload.run_id, payload.last_seq, WEB_ACTOR, false)
        .await
    {
        Ok(value) => value,
        Err(RunLookupError::NotFound) => {
            return send_error(
                context.tx,
                id,
                "run_not_found",
                "run is gone or not replayable".to_string(),
            )
            .await
            .is_err();
        }
        Err(RunLookupError::Forbidden) => {
            return send_error(
                context.tx,
                id,
                "forbidden",
                "run belongs to another actor".to_string(),
            )
            .await
            .is_err();
        }
    };

    let should_forward = context
        .forwarded_runs
        .lock()
        .expect("forwarded runs lock")
        .insert(payload.run_id.clone());
    let replayed = if should_forward { replay.len() } else { 0 };
    if send_response(
        context.tx,
        id,
        RunSubscribePayload {
            run_id: payload.run_id.clone(),
            replayed,
            replay_truncated,
            done,
        },
    )
    .await
    .is_err()
    {
        return true;
    }
    if !should_forward {
        // The run is already forwarded on this connection (e.g. started by
        // chat.send); a second forwarder would duplicate every event.
        return false;
    }

    let forwarded_runs = Arc::clone(context.forwarded_runs);
    let tx = context.tx.clone();
    let connection_cancel = context.connection_cancel.clone();
    let run_id = payload.run_id;
    tokio::spawn(async move {
        let _registration = ForwardedRunRegistration {
            run_id: run_id.clone(),
            forwarded_runs,
        };
        forward_run_subscription(
            &tx,
            &run_id,
            &session_key,
            rx,
            replay,
            done,
            &connection_cancel,
        )
        .await;
    });
    false
}

fn spawn_chat_stream_forwarder(
    state: WebState,
    tx: mpsc::Sender<Message>,
    run_id: String,
    session_key: String,
    last_event_id: Option<u64>,
    forwarded_runs: Arc<Mutex<HashSet<String>>>,
    connection_cancel: CancellationToken,
) {
    tokio::spawn(async move {
        forward_chat_stream(
            state,
            tx,
            run_id,
            session_key,
            last_event_id,
            forwarded_runs,
            connection_cancel,
        )
        .await;
    });
}

async fn forward_chat_stream(
    state: WebState,
    tx: mpsc::Sender<Message>,
    run_id: String,
    session_key: String,
    last_event_id: Option<u64>,
    forwarded_runs: Arc<Mutex<HashSet<String>>>,
    connection_cancel: CancellationToken,
) {
    let _registration = ForwardedRunRegistration {
        run_id: run_id.clone(),
        forwarded_runs,
    };
    let Ok((rx, replay, done, _, _, _)) = state
        .run_hub
        .subscribe_with_replay(&run_id, last_event_id, WEB_ACTOR, false)
        .await
    else {
        return;
    };
    forward_run_subscription(
        &tx,
        &run_id,
        &session_key,
        rx,
        replay,
        done,
        &connection_cancel,
    )
    .await;
}

/// Streams one subscription's replay plus live events until the run ends.
///
/// A subscriber that lags behind closes the connection: forwarding past the gap
/// would advance the client's `lastSeq` beyond the missing events, while a
/// reconnect resumes from the last contiguous event via `run.subscribe`.
async fn forward_run_subscription(
    tx: &mpsc::Sender<Message>,
    run_id: &str,
    session_key: &str,
    mut rx: tokio::sync::broadcast::Receiver<RunEvent>,
    replay: Vec<RunEvent>,
    done: bool,
    connection_cancel: &CancellationToken,
) {
    // まず保持済みイベントを流し、その後に live イベントへ追従する。
    for event in replay {
        if forward_run_event(tx, run_id, session_key, event).await {
            return;
        }
    }

    if done {
        return;
    }

    loop {
        match rx.recv().await {
            Ok(event) => {
                if forward_run_event(tx, run_id, session_key, event).await {
                    break;
                }
            }
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::warn!(run_id = %run_id, skipped, "run event subscriber lagged; closing connection");
                connection_cancel.cancel();
                break;
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

struct ForwardedRunRegistration {
    run_id: String,
    forwarded_runs: Arc<Mutex<HashSet<String>>>,
}

impl Drop for ForwardedRunRegistration {
    fn drop(&mut self) {
        self.forwarded_runs
            .lock()
            .expect("forwarded runs lock")
            .remove(&self.run_id);
    }
}

async fn forward_run_event(
    tx: &mpsc::Sender<Message>,
    run_id: &str,
    session_key: &str,
    event: RunEvent,
) -> bool {
    match event.event.as_str() {
        "delta" => {
            let Ok(data) = serde_json::from_str::<DeltaData>(&event.data) else {
                return false;
            };
            if data.delta.is_empty() {
                return false;
            }
            let gateway_event = GatewayChatEvent {
                run_id: run_id.to_string(),
                session_key: session_key.to_string(),
                seq: event.id,
                state: "delta",
                message: Some(GatewayChatMessage {
                    id: data.message_id,
                    role: "assistant",
                    content: vec![GatewayChatContent {
                        kind: "text",
                        text: data.delta,
                    }],
                    finish_reason: None,
                }),
                error_message: None,
                terminal: event.terminal,
            };
            send_event(tx, "chat", gateway_event).await.is_err()
        }
        "done" => {
            // Every legitimate done names its stable message id; a payload
            // that fails to parse is dropped instead of rendered anonymously.
            let data = match serde_json::from_str::<DoneData>(&event.data) {
                Ok(data) => data,
                Err(error) => {
                    tracing::error!(%error, run_id, "done event carries malformed data");
                    return false;
                }
            };
            // The final id is the stable id the response streamed under, so
            // the client upserts by id instead of adopting a draft.
            let message = if data.response.is_empty() {
                None
            } else {
                Some(GatewayChatMessage {
                    id: data.message_id,
                    role: "assistant",
                    content: vec![GatewayChatContent {
                        kind: "text",
                        text: data.response,
                    }],
                    finish_reason: data.finish_reason,
                })
            };
            let gateway_event = GatewayChatEvent {
                run_id: run_id.to_string(),
                session_key: session_key.to_string(),
                seq: event.id,
                state: "done",
                message,
                error_message: None,
                terminal: event.terminal,
            };
            if send_event(tx, "chat", gateway_event).await.is_err() {
                return true;
            }
            event.terminal
        }
        "error" => {
            let data = match serde_json::from_str::<ErrorData>(&event.data) {
                Ok(data) => data,
                Err(error) => {
                    tracing::error!(%error, run_id, "error event carries malformed data");
                    ErrorData { error: None }
                }
            };
            let gateway_event = GatewayChatEvent {
                run_id: run_id.to_string(),
                session_key: session_key.to_string(),
                seq: event.id,
                state: "error",
                message: None,
                error_message: Some(data.error.unwrap_or_else(|| "stream error".to_string())),
                terminal: event.terminal,
            };
            if send_event(tx, "chat", gateway_event).await.is_err() {
                return true;
            }
            event.terminal
        }
        "assistant_discarded" => {
            let Ok(data) = serde_json::from_str::<AssistantDiscardedData>(&event.data) else {
                return false;
            };
            send_event(
                tx,
                "assistant_discarded",
                routed_event_payload(
                    run_id,
                    session_key,
                    serde_json::json!({ "messageId": data.message_id }),
                ),
            )
            .await
            .is_err()
        }
        "tool_start" => {
            let Ok(payload) = serde_json::from_str::<serde_json::Value>(&event.data) else {
                return false;
            };
            send_event(
                tx,
                "tool_start",
                routed_event_payload(run_id, session_key, payload),
            )
            .await
            .is_err()
        }
        "tool_result" => {
            let Ok(payload) = serde_json::from_str::<serde_json::Value>(&event.data) else {
                return false;
            };
            send_event(
                tx,
                "tool_result",
                routed_event_payload(run_id, session_key, payload),
            )
            .await
            .is_err()
        }
        "user_input" => {
            let Ok(payload) = serde_json::from_str::<serde_json::Value>(&event.data) else {
                return false;
            };
            send_event(
                tx,
                "user_input",
                routed_event_payload(run_id, session_key, payload),
            )
            .await
            .is_err()
        }
        _ => false,
    }
}

fn routed_event_payload(
    run_id: &str,
    session_key: &str,
    payload: serde_json::Value,
) -> serde_json::Value {
    let mut object = payload.as_object().cloned().unwrap_or_default();
    object.insert("runId".to_string(), serde_json::json!(run_id));
    object.insert("sessionKey".to_string(), serde_json::json!(session_key));
    serde_json::Value::Object(object)
}

async fn send_response<T: Serialize>(
    tx: &mpsc::Sender<Message>,
    id: &str,
    payload: T,
) -> SendResult {
    send_frame(
        tx,
        &ResponseFrame {
            kind: "res",
            id: id.to_string(),
            ok: true,
            payload: Some(payload),
            error: None,
        },
    )
    .await
}

async fn send_error(
    tx: &mpsc::Sender<Message>,
    id: &str,
    code: &'static str,
    message: String,
) -> SendResult {
    send_frame(
        tx,
        &ResponseFrame::<()> {
            kind: "res",
            id: id.to_string(),
            ok: false,
            payload: None,
            error: Some(ErrorShape { code, message }),
        },
    )
    .await
}

async fn send_event<T: Serialize>(
    tx: &mpsc::Sender<Message>,
    event: &'static str,
    payload: T,
) -> SendResult {
    send_frame(
        tx,
        &EventFrame {
            kind: "event",
            event,
            payload: Some(payload),
        },
    )
    .await
}

/// Queues one frame, waiting while the outbound queue is full. Fails once the
/// writer has stopped.
async fn send_frame<T: Serialize>(tx: &mpsc::Sender<Message>, frame: &T) -> SendResult {
    let text = serde_json::to_string(frame)?;
    tx.send(Message::Text(text.into())).await?;
    Ok(())
}

/// Holds one slot of [`MAX_WS_CONNECTIONS`] and returns it on drop.
struct ConnectionPermit {
    active_ws_connections: Arc<AtomicUsize>,
}

impl ConnectionPermit {
    /// Takes a slot, or returns `None` when every slot is in use.
    fn try_acquire(active_ws_connections: &Arc<AtomicUsize>) -> Option<Self> {
        active_ws_connections
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                (current < MAX_WS_CONNECTIONS).then_some(current + 1)
            })
            .ok()?;
        Some(Self {
            active_ws_connections: Arc::clone(active_ws_connections),
        })
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.active_ws_connections.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ws::Message;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio_util::sync::{PollSendError, PollSender};

    use crate::web::RUN_HISTORY_LIMIT;
    use crate::web::RunHub;
    use crate::web::stream::resolve_send_request;
    use egopulse_core::config::secret_ref::ResolvedValue;
    use egopulse_core::error::LlmError;
    use egopulse_core::messages::Message as LlmMessage;
    use egopulse_core::test_support::test_config;
    use egopulse_runtime::llm::{LlmProvider, MessagesResponse};
    use egopulse_runtime::test_support::build_state_with_config;

    fn collect_text_messages(rx: &mut mpsc::Receiver<Message>) -> Vec<String> {
        let mut result = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let Message::Text(text) = msg {
                result.push(text.to_string());
            }
        }
        result
    }

    /// Collects up to `limit` text frames without draining the channel.
    fn collect_text_messages_with_limit(
        rx: &mut mpsc::Receiver<Message>,
        limit: usize,
    ) -> Vec<String> {
        let mut result = Vec::new();
        while result.len() < limit {
            match rx.try_recv() {
                Ok(Message::Text(text)) => result.push(text.to_string()),
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        result
    }

    struct StubLlm;

    #[async_trait::async_trait]
    impl LlmProvider for StubLlm {
        fn provider_name(&self) -> &str {
            "stub"
        }

        fn model_name(&self) -> &str {
            "stub-model"
        }

        async fn send_message(
            &self,
            _system: &str,
            _messages: Arc<Vec<LlmMessage>>,
            _tools: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
        ) -> Result<MessagesResponse, LlmError> {
            Ok(MessagesResponse {
                content: "stub reply".to_string(),
                reasoning_content: None,
                tool_calls: Vec::new(),
                usage: None,
            })
        }

        async fn send_message_streaming(
            &self,
            system: &str,
            messages: Arc<Vec<LlmMessage>>,
            tools: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
            on_delta: &(dyn Fn(String) + Send + Sync),
        ) -> Result<MessagesResponse, LlmError> {
            let _ = on_delta;
            self.send_message(system, messages, tools).await
        }
    }

    const TEST_TOKEN: &str = "web-secret";

    fn test_web_state(dir: &tempfile::TempDir) -> WebState {
        let mut config = test_config(&dir.path().to_string_lossy());
        config
            .channels
            .get_mut("web")
            .expect("web config")
            .auth_token = Some(ResolvedValue::Literal(TEST_TOKEN.to_string()));
        let app_state = build_state_with_config(config, Some(Arc::new(StubLlm)), None, None, None);
        WebState {
            turn: Arc::new(app_state.clone()),
            mcp_manager: None,
            instance_lock_held: false,
            config_path: None,
            run_hub: RunHub::default(),
            active_ws_connections: Arc::new(AtomicUsize::new(0)),
            push: crate::web::push::test_transport(),
        }
    }

    #[tokio::test]
    async fn ws_chat_event_includes_session_key() {
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);

        let test_session = "test-session";

        let delta_event = RunEvent {
            id: 1,
            event: "delta".to_string(),
            data: r#"{"messageId":"turn:t1:assistant:1","delta":"chunk"}"#.to_string(),
            terminal: false,
        };
        forward_run_event(&tx, "run-1", test_session, delta_event).await;

        let done_event = RunEvent {
            id: 2,
            event: "done".to_string(),
            data: r#"{"response":"final","messageId":"turn:t1:assistant:1"}"#.to_string(),
            terminal: true,
        };
        forward_run_event(&tx, "run-1", test_session, done_event).await;

        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 2);

        for msg in &messages {
            let parsed: serde_json::Value = serde_json::from_str(msg).unwrap();
            assert_eq!(parsed["event"], "chat");
            assert_eq!(
                parsed["payload"]["sessionKey"], "test-session",
                "sessionKey must be present in every chat event"
            );
        }

        let (tx2, mut rx2) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);
        let error_event = RunEvent {
            id: 1,
            event: "error".to_string(),
            data: r#"{"error":"fail"}"#.to_string(),
            terminal: true,
        };
        forward_run_event(&tx2, "run-2", test_session, error_event).await;

        let error_messages = collect_text_messages(&mut rx2);
        assert_eq!(error_messages.len(), 1);
        let parsed: serde_json::Value = serde_json::from_str(&error_messages[0]).unwrap();
        assert_eq!(parsed["payload"]["sessionKey"], "test-session");
    }

    #[tokio::test]
    async fn ws_delta_without_intermediate_value() {
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);

        let delta_event = RunEvent {
            id: 1,
            event: "delta".to_string(),
            data: r#"{"messageId":"turn:t1:assistant:1","delta":"hello world"}"#.to_string(),
            terminal: false,
        };

        let should_stop = forward_run_event(&tx, "run-1", "sess-1", delta_event).await;
        assert!(!should_stop, "delta event should not terminate the stream");

        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 1);

        let parsed: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        assert_eq!(parsed["type"], "event");
        assert_eq!(parsed["event"], "chat");

        let payload = &parsed["payload"];
        assert_eq!(payload["runId"], "run-1");
        assert_eq!(payload["sessionKey"], "sess-1");
        assert_eq!(payload["seq"], 1, "seq must mirror the RunHub event id");
        assert_eq!(payload["state"], "delta");
        assert_eq!(payload["message"]["id"], "turn:t1:assistant:1");
        assert_eq!(payload["message"]["role"], "assistant");
        assert_eq!(payload["message"]["content"][0]["type"], "text");
        assert_eq!(payload["message"]["content"][0]["text"], "hello world");
        assert!(payload.get("errorMessage").is_none());
    }

    #[tokio::test]
    async fn ws_delta_without_message_id_is_skipped() {
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);

        // A delta without a stable message id cannot be addressed by the
        // client, so it is dropped instead of rendered anonymously.
        let delta_event = RunEvent {
            id: 1,
            event: "delta".to_string(),
            data: r#"{"delta":"orphan"}"#.to_string(),
            terminal: false,
        };

        let should_stop = forward_run_event(&tx, "run-1", "sess-1", delta_event).await;
        assert!(!should_stop);
        let messages = collect_text_messages(&mut rx);
        assert!(messages.is_empty());
    }

    #[tokio::test]
    async fn ws_delta_with_empty_text_is_skipped() {
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);

        let delta_event = RunEvent {
            id: 1,
            event: "delta".to_string(),
            data: r#"{"messageId":"turn:t1:assistant:1","delta":""}"#.to_string(),
            terminal: false,
        };

        let should_stop = forward_run_event(&tx, "run-1", "sess-1", delta_event).await;
        assert!(!should_stop);
        let messages = collect_text_messages(&mut rx);
        assert!(messages.is_empty());
    }

    #[tokio::test]
    async fn ws_done_event_structure() {
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);

        let done_event = RunEvent {
            id: 10,
            event: "done".to_string(),
            data: r#"{"response":"final answer","messageId":"turn:t1:assistant:2","finishReason":"max_output_tokens"}"#.to_string(),
            terminal: true,
        };

        let should_stop = forward_run_event(&tx, "run-42", "sess-done", done_event).await;
        assert!(should_stop, "done event should terminate the stream");

        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 1);

        let parsed: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        assert_eq!(parsed["type"], "event");
        assert_eq!(parsed["event"], "chat");

        let payload = &parsed["payload"];
        assert_eq!(payload["runId"], "run-42");
        assert_eq!(payload["sessionKey"], "sess-done");
        assert_eq!(payload["seq"], 10, "seq must mirror the RunHub event id");
        assert_eq!(payload["state"], "done");
        assert_eq!(payload["message"]["id"], "turn:t1:assistant:2");
        assert_eq!(payload["message"]["role"], "assistant");
        assert_eq!(payload["message"]["content"][0]["text"], "final answer");
        assert_eq!(
            payload["message"]["finish_reason"], "max_output_tokens",
            "the truncation state must reach the WebSocket client"
        );
    }

    #[tokio::test]
    async fn ws_done_event_forwards_the_stable_final_id() {
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);

        let done_event = RunEvent {
            id: 11,
            event: "done".to_string(),
            data: r#"{"response":"final answer","messageId":"turn:t1:assistant:2","finishReason":"max_output_tokens"}"#.to_string(),
            terminal: true,
        };

        let should_stop = forward_run_event(&tx, "run-42", "sess-done", done_event).await;
        assert!(should_stop, "done event should terminate the stream");

        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 1);

        let parsed: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        let payload = &parsed["payload"];
        assert_eq!(payload["state"], "done");
        assert_eq!(payload["message"]["id"], "turn:t1:assistant:2");
        assert!(payload.get("userMessageId").is_none());
        assert!(payload.get("assistantMessageId").is_none());
    }

    #[tokio::test]
    async fn ws_done_without_response_has_no_message() {
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);

        let done_event = RunEvent {
            id: 1,
            event: "done".to_string(),
            data: r#"{"response":"","messageId":"turn:t1:assistant:1"}"#.to_string(),
            terminal: true,
        };

        let should_stop = forward_run_event(&tx, "run-1", "sess-1", done_event).await;
        assert!(should_stop);

        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 1);

        let parsed: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        let payload = &parsed["payload"];
        assert!(payload.get("message").is_none());
    }

    #[tokio::test]
    async fn ws_malformed_done_is_dropped() {
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);

        // A done without its stable message id cannot be addressed by the
        // client, so it is dropped (and must not terminate the stream)
        // instead of rendered anonymously.
        let done_event = RunEvent {
            id: 1,
            event: "done".to_string(),
            data: r#"{"response":"orphan"}"#.to_string(),
            terminal: true,
        };

        let should_stop = forward_run_event(&tx, "run-1", "sess-1", done_event).await;
        assert!(!should_stop);

        let messages = collect_text_messages(&mut rx);
        assert!(messages.is_empty());
    }

    #[tokio::test]
    async fn ws_error_event_structure() {
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);

        let error_event = RunEvent {
            id: 1,
            event: "error".to_string(),
            data: r#"{"error":"something went wrong"}"#.to_string(),
            terminal: true,
        };

        let should_stop = forward_run_event(&tx, "run-1", "sess-1", error_event).await;
        assert!(should_stop, "error event should terminate the stream");

        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 1);

        let parsed: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        let payload = &parsed["payload"];
        assert_eq!(payload["state"], "error");
        assert_eq!(payload["errorMessage"], "something went wrong");
        assert!(payload.get("message").is_none());
    }

    #[tokio::test]
    async fn ws_nonterminal_error_does_not_stop_the_shared_run() {
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);

        let error_event = RunEvent {
            id: 1,
            event: "error".to_string(),
            data: r#"{"error":"parent failed"}"#.to_string(),
            terminal: false,
        };
        assert!(!forward_run_event(&tx, "run-shared", "sess-1", error_event).await);

        let done_event = RunEvent {
            id: 2,
            event: "done".to_string(),
            data: r#"{"response":"follow-up response","messageId":"turn:child:assistant:1"}"#
                .to_string(),
            terminal: true,
        };
        assert!(forward_run_event(&tx, "run-shared", "sess-1", done_event).await);

        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 2);
        let parent_error: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        assert_eq!(parent_error["payload"]["terminal"], false);
        let child_done: serde_json::Value = serde_json::from_str(&messages[1]).unwrap();
        assert_eq!(child_done["payload"]["terminal"], true);
        assert_eq!(
            child_done["payload"]["message"]["id"],
            "turn:child:assistant:1"
        );
        assert_eq!(
            child_done["payload"]["message"]["content"][0]["text"],
            "follow-up response"
        );
    }

    #[tokio::test]
    async fn ws_nonterminal_done_does_not_stop_the_shared_run() {
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);

        assert!(
            !forward_run_event(
                &tx,
                "run-shared",
                "sess-1",
                RunEvent {
                    id: 1,
                    event: "done".to_string(),
                    data: r#"{"response":"follow-up A","messageId":"turn:parent:assistant:2"}"#
                        .to_string(),
                    terminal: false,
                }
            )
            .await
        );
        assert!(
            !forward_run_event(
                &tx,
                "run-shared",
                "sess-1",
                RunEvent {
                    id: 2,
                    event: "error".to_string(),
                    data: r#"{"error":"follow-up A failed later"}"#.to_string(),
                    terminal: false,
                }
            )
            .await
        );
        assert!(
            forward_run_event(
                &tx,
                "run-shared",
                "sess-1",
                RunEvent {
                    id: 3,
                    event: "done".to_string(),
                    data: r#"{"response":"follow-up B","messageId":"turn:child:assistant:1"}"#
                        .to_string(),
                    terminal: true,
                }
            )
            .await
        );

        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 3);
        let first_done: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        assert_eq!(first_done["payload"]["terminal"], false);
        assert_eq!(
            first_done["payload"]["message"]["id"],
            "turn:parent:assistant:2"
        );
        let last_done: serde_json::Value = serde_json::from_str(&messages[2]).unwrap();
        assert_eq!(last_done["payload"]["terminal"], true);
        assert_eq!(
            last_done["payload"]["message"]["id"],
            "turn:child:assistant:1"
        );
    }

    #[tokio::test]
    async fn ws_replays_parent_error_and_child_events_from_one_run() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_web_state(&dir);
        state
            .run_hub
            .create("shared-replay", WEB_ACTOR.to_string(), "chat:9".to_string())
            .await;
        state
            .run_hub
            .publish_agent_error(
                "shared-replay",
                r#"{"error":"parent failed"}"#.to_string(),
                false,
            )
            .await;
        state
            .run_hub
            .publish(
                "shared-replay",
                "user_input",
                r#"{"messageId":"follow-up","senderId":"web-user","text":"continue","timestamp":"2026-09-09T00:00:00Z"}"#.to_string(),
            )
            .await;
        state
            .run_hub
            .publish(
                "shared-replay",
                "done",
                r#"{"response":"continued","messageId":"turn:child:assistant:1"}"#.to_string(),
            )
            .await;
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);

        // Act
        forward_chat_stream(
            state,
            tx,
            "shared-replay".to_string(),
            "sess-1".to_string(),
            None,
            Arc::new(Mutex::new(HashSet::new())),
            CancellationToken::new(),
        )
        .await;

        // Assert
        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 3);
        let parent_error: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        assert_eq!(parent_error["payload"]["terminal"], false);
        let user_input: serde_json::Value = serde_json::from_str(&messages[1]).unwrap();
        assert_eq!(user_input["event"], "user_input");
        let child_done: serde_json::Value = serde_json::from_str(&messages[2]).unwrap();
        assert_eq!(child_done["payload"]["terminal"], true);
        assert_eq!(
            child_done["payload"]["message"]["id"],
            "turn:child:assistant:1"
        );
    }

    #[tokio::test]
    async fn ws_chat_send_accepts_message_and_returns_run_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_web_state(&dir);

        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);
        let connected = AtomicBool::new(true);
        let connection_cancel = CancellationToken::new();
        let forwarded_runs = Arc::new(Mutex::new(HashSet::new()));

        let context = SocketRequestContext {
            tx: &tx,
            connected: &connected,
            conn_id: "test-conn",
            forwarded_runs: &forwarded_runs,
            connection_cancel: &connection_cancel,
        };

        let params = serde_json::json!({
            "sessionKey": "main",
            "agentId": "default",
            "message": "hello",
            "messageId": "web:11111111-1111-1111-1111-111111111111"
        });

        let _ = handle_chat_send(&state, context, "rpc-attempt-1", params).await;

        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 1, "exactly one response frame expected");

        let parsed: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        assert_eq!(parsed["type"], "res");
        assert_eq!(parsed["id"], "rpc-attempt-1");
        assert_eq!(parsed["ok"], true);

        let payload = &parsed["payload"];
        assert!(payload["runId"].as_str().is_some(), "runId must be present");
        assert_eq!(payload["status"], "accepted");
    }

    #[tokio::test]
    async fn ws_chat_send_rejects_a_noncanonical_message_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_web_state(&dir);

        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);
        let connected = AtomicBool::new(true);
        let connection_cancel = CancellationToken::new();
        let forwarded_runs = Arc::new(Mutex::new(HashSet::new()));

        // Missing and malformed ids never reach the Turn boundary.
        for (index, params) in [
            serde_json::json!({
                "sessionKey": "main",
                "agentId": "default",
                "message": "hello",
            }),
            serde_json::json!({
                "sessionKey": "main",
                "agentId": "default",
                "message": "hello",
                "messageId": "not-a-canonical-id",
            }),
            serde_json::json!({
                "sessionKey": "main",
                "agentId": "default",
                "message": "hello",
                "messageId": "web:not-a-uuid",
            }),
        ]
        .into_iter()
        .enumerate()
        {
            let context = SocketRequestContext {
                tx: &tx,
                connected: &connected,
                conn_id: "test-conn",
                forwarded_runs: &forwarded_runs,
                connection_cancel: &connection_cancel,
            };
            let _ = handle_chat_send(&state, context, &format!("rpc-bad-{index}"), params).await;
        }

        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 3);
        for message in &messages {
            let parsed: serde_json::Value = serde_json::from_str(message).unwrap();
            assert_eq!(parsed["ok"], false);
            assert_eq!(parsed["error"]["code"], "invalid_params");
        }
    }

    #[tokio::test]
    async fn ws_chat_send_forwards_one_run_once_per_connection() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_web_state(&dir);
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);
        let connected = AtomicBool::new(true);
        let connection_cancel = CancellationToken::new();
        let forwarded_runs = Arc::new(Mutex::new(HashSet::new()));
        let params = serde_json::json!({
            "sessionKey": "duplicate-forward-session",
            "agentId": "default",
            "message": "hello",
            "messageId": "web:22222222-2222-2222-2222-222222222222"
        });

        // Act: the second delivery is idempotent and must reuse the same
        // connection-local forwarding registration.
        let first_context = SocketRequestContext {
            tx: &tx,
            connected: &connected,
            conn_id: "test-conn",
            forwarded_runs: &forwarded_runs,
            connection_cancel: &connection_cancel,
        };
        handle_chat_send(&state, first_context, "req-1", params.clone()).await;
        let second_context = SocketRequestContext {
            tx: &tx,
            connected: &connected,
            conn_id: "test-conn",
            forwarded_runs: &forwarded_runs,
            connection_cancel: &connection_cancel,
        };
        handle_chat_send(&state, second_context, "req-2", params).await;

        // Assert
        assert_eq!(forwarded_runs.lock().unwrap().len(), 1);
        let responses = collect_text_messages(&mut rx)
            .into_iter()
            .filter_map(|message| {
                let parsed: serde_json::Value = serde_json::from_str(&message).unwrap();
                (parsed["type"] == "res").then_some(parsed)
            })
            .collect::<Vec<_>>();
        assert_eq!(responses.len(), 2);
        assert_eq!(
            responses[0]["payload"]["runId"],
            responses[1]["payload"]["runId"]
        );
    }

    #[tokio::test]
    async fn ws_chat_send_queues_ordinary_message_behind_active_turn() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_web_state(&dir);
        let active_context = resolve_send_request(
            &state,
            &SendRequest {
                session_key: Some("queued-session".to_string()),
                message: "active".to_string(),
                agent_id: Some("default".to_string()),
                message_id: Some("web:33333333-3333-3333-3333-333333333333".to_string()),
            },
            WEB_ACTOR,
        )
        .await
        .expect("resolve active turn")
        .context;
        assert_eq!(
            active_context.session_key(),
            "web:queued-session:agent:default"
        );
        assert!(matches!(
            state
                .turn
                .turn_scheduler
                .submit(egopulse_core::turn_contract::ScheduledTurn {
                    turn_id: "active-turn".to_string(),
                    origin_id: "active-origin".to_string(),
                    context: active_context,
                    input: "active".to_string(),
                    input_kind: egopulse_core::turn_contract::TurnInputKind::Direct,
                    config_snapshot: None,
                    received_at: None,
                    response_delivery: egopulse_core::turn_contract::ResponseDelivery::Channel,
                }),
            egopulse_core::turn_contract::ScheduleResult::Started(_)
        ));

        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);
        let connected = AtomicBool::new(true);
        let connection_cancel = CancellationToken::new();
        let forwarded_runs = Arc::new(Mutex::new(HashSet::new()));
        let context = SocketRequestContext {
            tx: &tx,
            connected: &connected,
            conn_id: "test-conn",
            forwarded_runs: &forwarded_runs,
            connection_cancel: &connection_cancel,
        };

        // Act
        let stopped = handle_chat_send(
            &state,
            context,
            "req-queued",
            serde_json::json!({
                "sessionKey": "queued-session",
                "agentId": "default",
                "message": "queued message",
                "messageId": "web:44444444-4444-4444-4444-444444444444"
            }),
        )
        .await;

        // Assert
        assert!(!stopped);
        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 1);
        let response: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        assert_eq!(response["ok"], true);
        assert_eq!(response["payload"]["status"], "queued");
        assert_ne!(response["payload"]["runId"], "active-run");
    }

    #[tokio::test]
    async fn ws_chat_send_stages_same_session_follow_up_with_raw_session_key() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_web_state(&dir);
        let chat_id = state
            .turn
            .db
            .resolve_or_create_chat_id(
                "web",
                "web:active-follow-up:agent:default",
                "web",
                "default",
            )
            .expect("create chat");
        let turn_id = match state
            .turn
            .db
            .accept_or_get_turn(egopulse_storage::storage::AcceptTurnParams {
                chat_id,
                request_key: "active-turn-request",
                config_revision: 1,
                config_fingerprint: Some("fingerprint"),
                request_payload_hash: "payload",
                origin_id: None,
                scheduled_request_json: None,
            })
            .expect("accept active turn")
        {
            egopulse_storage::storage::AcceptOutcome::Created(run) => run.turn_id,
            egopulse_storage::storage::AcceptOutcome::Existing(_) => panic!("expected new turn"),
        };
        egopulse_storage::test_support::connection(&state.turn.db)
            .expect("connection")
            .execute(
                "UPDATE turn_runs SET state = 'tools_pending' WHERE turn_id = ?1",
                rusqlite::params![&turn_id],
            )
            .expect("seed tools pending state");

        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);
        let connected = AtomicBool::new(true);
        let connection_cancel = CancellationToken::new();
        let forwarded_runs = Arc::new(Mutex::new(HashSet::new()));
        let context = SocketRequestContext {
            tx: &tx,
            connected: &connected,
            conn_id: "test-conn",
            forwarded_runs: &forwarded_runs,
            connection_cancel: &connection_cancel,
        };
        let resolved = resolve_send_request(
            &state,
            &SendRequest {
                session_key: Some("active-follow-up".to_string()),
                message: "follow-up".to_string(),
                agent_id: Some("default".to_string()),
                message_id: Some("web:55555555-5555-5555-5555-555555555555".to_string()),
            },
            WEB_ACTOR,
        )
        .await
        .expect("resolve follow-up");
        assert_eq!(resolved.session_key, format!("chat:{chat_id}"));

        // Act
        let stopped = handle_chat_send(
            &state,
            context,
            "req-follow-up",
            serde_json::json!({
                "sessionKey": "active-follow-up",
                "agentId": "default",
                "message": "follow-up",
                "messageId": "web:55555555-5555-5555-5555-555555555555"
            }),
        )
        .await;

        // Assert
        assert!(!stopped);
        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 1);
        let response: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        assert_eq!(response["ok"], true, "response={response}");
        assert_eq!(response["payload"]["runId"], turn_id);
        assert_eq!(response["payload"]["status"], "queued");
        let staged = state
            .turn
            .db
            .list_staged_user_messages(&turn_id)
            .expect("staged message");
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].id, "web:55555555-5555-5555-5555-555555555555");
        assert_eq!(staged[0].content, "follow-up");
    }

    #[tokio::test]
    async fn ws_chat_send_accepts_unknown_session_while_another_session_runs() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_web_state(&dir);
        let chat_count = |state: &WebState| {
            egopulse_storage::test_support::connection(&state.turn.db)
                .expect("connection")
                .query_row("SELECT COUNT(*) FROM chats", [], |row| row.get::<_, i64>(0))
                .expect("count chats")
        };
        let before = chat_count(&state);
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);
        let connected = AtomicBool::new(true);
        let connection_cancel = CancellationToken::new();
        let forwarded_runs = Arc::new(Mutex::new(HashSet::new()));
        let context = SocketRequestContext {
            tx: &tx,
            connected: &connected,
            conn_id: "test-conn",
            forwarded_runs: &forwarded_runs,
            connection_cancel: &connection_cancel,
        };

        // Act
        let stopped = handle_chat_send(
            &state,
            context,
            "req-unknown-session",
            serde_json::json!({
                "sessionKey": "not-yet-created",
                "agentId": "default",
                "message": "follow-up",
                "messageId": "web:66666666-6666-6666-6666-666666666666"
            }),
        )
        .await;

        // Assert
        assert!(!stopped);
        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 1);
        let response: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        assert_eq!(response["ok"], true);
        assert_eq!(response["payload"]["status"], "accepted");
        assert_eq!(chat_count(&state), before + 1);
    }

    #[tokio::test]
    async fn ws_forwards_user_input_events() {
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);
        let event = RunEvent {
            id: 1,
            event: "user_input".to_string(),
            data: serde_json::json!({
                "messageId": "web:req-2",
                "senderId": "web-user",
                "text": "follow-up",
                "timestamp": "2026-08-28T12:00:00Z"
            })
            .to_string(),
            terminal: false,
        };

        assert!(!forward_run_event(&tx, "run-1", "sess-1", event).await);

        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 1);
        let parsed: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        assert_eq!(parsed["event"], "user_input");
        assert_eq!(parsed["payload"]["messageId"], "web:req-2");
        assert_eq!(parsed["payload"]["runId"], "run-1");
        assert_eq!(parsed["payload"]["sessionKey"], "sess-1");
    }

    #[tokio::test]
    async fn ws_forwards_tool_start_and_result_events() {
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);

        let start_event = RunEvent {
            id: 1,
            event: "tool_start".to_string(),
            data: serde_json::to_string(&serde_json::json!({
                "callId": "call-1",
                "name": "read",
                "input": {"path": "a.txt"}
            }))
            .unwrap(),
            terminal: false,
        };
        assert!(!forward_run_event(&tx, "run-1", "sess-1", start_event).await);

        let result_event = RunEvent {
            id: 2,
            event: "tool_result".to_string(),
            data: serde_json::to_string(&serde_json::json!({
                "callId": "call-1",
                "name": "read",
                "isError": false,
                "preview": "done",
                "durationMs": 42
            }))
            .unwrap(),
            terminal: false,
        };
        assert!(!forward_run_event(&tx, "run-1", "sess-1", result_event).await);

        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 2);

        let start: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        assert_eq!(start["type"], "event");
        assert_eq!(start["event"], "tool_start");
        assert_eq!(start["payload"]["callId"], "call-1");
        assert_eq!(start["payload"]["input"]["path"], "a.txt");
        assert_eq!(start["payload"]["runId"], "run-1");
        assert_eq!(start["payload"]["sessionKey"], "sess-1");

        let result: serde_json::Value = serde_json::from_str(&messages[1]).unwrap();
        assert_eq!(result["event"], "tool_result");
        assert_eq!(result["payload"]["isError"], false);
        assert_eq!(result["payload"]["durationMs"], 42);
        assert_eq!(result["payload"]["runId"], "run-1");
        assert_eq!(result["payload"]["sessionKey"], "sess-1");
    }

    #[tokio::test]
    async fn ws_forwards_assistant_discarded_events() {
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);
        let event = RunEvent {
            id: 3,
            event: "assistant_discarded".to_string(),
            data: r#"{"messageId":"turn:t1:assistant:1"}"#.to_string(),
            terminal: false,
        };

        assert!(!forward_run_event(&tx, "run-1", "sess-1", event).await);

        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 1);
        let parsed: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        assert_eq!(parsed["event"], "assistant_discarded");
        assert_eq!(parsed["payload"]["messageId"], "turn:t1:assistant:1");
        assert_eq!(parsed["payload"]["runId"], "run-1");
        assert_eq!(parsed["payload"]["sessionKey"], "sess-1");
    }

    #[tokio::test]
    async fn ws_run_subscribe_replays_after_last_seq_and_reports_done() {
        // Arrange: a run with two persisted events, already terminal. The
        // session comes from the run's hub entry, not from any durable turn.
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_web_state(&dir);
        state
            .run_hub
            .create(
                "resubscribe-run",
                WEB_ACTOR.to_string(),
                "chat:42".to_string(),
            )
            .await;
        state
            .run_hub
            .publish(
                "resubscribe-run",
                "delta",
                r#"{"messageId":"turn:t9:assistant:1","delta":"Hello"}"#.to_string(),
            )
            .await;
        state
            .run_hub
            .publish(
                "resubscribe-run",
                "done",
                r#"{"response":"Hello world","messageId":"turn:t9:assistant:1"}"#.to_string(),
            )
            .await;

        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);
        let connected = AtomicBool::new(true);
        let connection_cancel = CancellationToken::new();
        let forwarded_runs = Arc::new(Mutex::new(HashSet::new()));
        let context = SocketRequestContext {
            tx: &tx,
            connected: &connected,
            conn_id: "test-conn",
            forwarded_runs: &forwarded_runs,
            connection_cancel: &connection_cancel,
        };

        // Act: the client already holds seq 1 (the first delta).
        let stopped = handle_run_subscribe(
            &state,
            context,
            "resubscribe-1",
            serde_json::json!({
                "runId": "resubscribe-run",
                "lastSeq": 1
            }),
        )
        .await;

        // Assert: ack reports exactly the replayed remainder, and the
        // forwarded events carry the canonical session resolved from the
        // durable turn — not a client-supplied label. The forwarder runs on
        // a spawned task; yield until it flushes the replay.
        assert!(!stopped);
        let messages = loop {
            tokio::task::yield_now().await;
            let messages = collect_text_messages(&mut rx);
            if messages.len() >= 2 {
                break messages;
            }
        };
        assert_eq!(messages.len(), 2, "ack plus the replayed done event");
        let ack: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        assert_eq!(ack["type"], "res");
        assert_eq!(ack["id"], "resubscribe-1");
        assert_eq!(ack["ok"], true);
        assert_eq!(ack["payload"]["runId"], "resubscribe-run");
        assert_eq!(ack["payload"]["replayed"], 1);
        assert_eq!(ack["payload"]["replayTruncated"], false);
        assert_eq!(ack["payload"]["done"], true);

        let done: serde_json::Value = serde_json::from_str(&messages[1]).unwrap();
        assert_eq!(done["event"], "chat");
        assert_eq!(done["payload"]["seq"], 2);
        assert_eq!(done["payload"]["state"], "done");
        assert_eq!(
            done["payload"]["sessionKey"], "chat:42",
            "forwarded events carry the canonical session"
        );
        assert_eq!(
            done["payload"]["message"]["content"][0]["text"],
            "Hello world"
        );
    }

    #[tokio::test]
    async fn ws_run_subscribe_replays_a_slash_command_run_after_reconnect() {
        // Arrange: a slash command run lives only in the RunHub (no durable
        // turn backs it). The client received the ack, the socket dropped,
        // and it resubscribes on reconnect.
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_web_state(&dir);
        state
            .run_hub
            .create("slash-run", WEB_ACTOR.to_string(), "chat:7".to_string())
            .await;
        state
            .run_hub
            .publish(
                "slash-run",
                "done",
                r#"{"response":"/status result","messageId":"web:slash:slash-run"}"#.to_string(),
            )
            .await;

        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);
        let connected = AtomicBool::new(true);
        let connection_cancel = CancellationToken::new();
        let forwarded_runs = Arc::new(Mutex::new(HashSet::new()));
        let context = SocketRequestContext {
            tx: &tx,
            connected: &connected,
            conn_id: "test-conn",
            forwarded_runs: &forwarded_runs,
            connection_cancel: &connection_cancel,
        };

        // Act
        let stopped = handle_run_subscribe(
            &state,
            context,
            "resubscribe-slash",
            serde_json::json!({
                "runId": "slash-run",
                "lastSeq": null
            }),
        )
        .await;

        // Assert: the response the client missed is replayed under the
        // canonical session even though no turn was ever persisted.
        assert!(!stopped);
        let messages = loop {
            tokio::task::yield_now().await;
            let messages = collect_text_messages(&mut rx);
            if messages.len() >= 2 {
                break messages;
            }
        };
        assert_eq!(messages.len(), 2, "ack plus the replayed done event");
        let ack: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        assert_eq!(ack["type"], "res");
        assert_eq!(ack["ok"], true);
        assert_eq!(ack["payload"]["runId"], "slash-run");
        assert_eq!(ack["payload"]["replayed"], 1);
        assert_eq!(ack["payload"]["done"], true);

        let done: serde_json::Value = serde_json::from_str(&messages[1]).unwrap();
        assert_eq!(done["event"], "chat");
        assert_eq!(done["payload"]["state"], "done");
        assert_eq!(done["payload"]["sessionKey"], "chat:7");
        assert_eq!(
            done["payload"]["message"]["content"][0]["text"],
            "/status result"
        );
        // The slash stable id survives the replay verbatim: the client
        // upserts the same message instead of duplicating it.
        assert_eq!(done["payload"]["message"]["id"], "web:slash:slash-run");
    }

    #[tokio::test]
    async fn ws_run_subscribe_reports_missing_run_as_run_not_found() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_web_state(&dir);
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);
        let connected = AtomicBool::new(true);
        let connection_cancel = CancellationToken::new();
        let forwarded_runs = Arc::new(Mutex::new(HashSet::new()));
        let context = SocketRequestContext {
            tx: &tx,
            connected: &connected,
            conn_id: "test-conn",
            forwarded_runs: &forwarded_runs,
            connection_cancel: &connection_cancel,
        };

        // Act
        let stopped = handle_run_subscribe(
            &state,
            context,
            "resubscribe-missing",
            serde_json::json!({
                "runId": "gone-run",
                "lastSeq": 7
            }),
        )
        .await;

        // Assert: the client is told to reconcile from persisted history.
        assert!(!stopped);
        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 1);
        let parsed: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        assert_eq!(parsed["type"], "res");
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["error"]["code"], "run_not_found");
    }

    #[tokio::test]
    async fn ws_run_subscribe_does_not_duplicate_an_active_forward() {
        // Arrange: a forwarding task already streams this run (chat.send path).
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_web_state(&dir);
        state
            .run_hub
            .create(
                "already-forwarded",
                WEB_ACTOR.to_string(),
                "chat:42".to_string(),
            )
            .await;
        state
            .run_hub
            .publish(
                "already-forwarded",
                "delta",
                r#"{"delta":"chunk"}"#.to_string(),
            )
            .await;

        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);
        let connected = AtomicBool::new(true);
        let connection_cancel = CancellationToken::new();
        let forwarded_runs = Arc::new(Mutex::new(HashSet::new()));
        forwarded_runs
            .lock()
            .unwrap()
            .insert("already-forwarded".to_string());
        let context = SocketRequestContext {
            tx: &tx,
            connected: &connected,
            conn_id: "test-conn",
            forwarded_runs: &forwarded_runs,
            connection_cancel: &connection_cancel,
        };

        // Act
        let stopped = handle_run_subscribe(
            &state,
            context,
            "resubscribe-dup",
            serde_json::json!({
                "runId": "already-forwarded",
                "lastSeq": 1
            }),
        )
        .await;

        // Assert: ack only; no second forwarder replays the events.
        assert!(!stopped);
        let messages = collect_text_messages(&mut rx);
        assert_eq!(messages.len(), 1);
        let parsed: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        assert_eq!(parsed["type"], "res");
        assert_eq!(parsed["ok"], true);
        // The ack must not claim a replay that will never arrive.
        assert_eq!(parsed["payload"]["replayed"], 0);
    }

    #[tokio::test]
    async fn ws_run_subscribe_reports_replay_truncation() {
        // Arrange: the replay buffer only keeps the last RUN_HISTORY_LIMIT
        // events, so a client holding an older seq cannot recover a gapless
        // transcript from the replay alone.
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_web_state(&dir);
        state
            .run_hub
            .create(
                "truncated-run",
                WEB_ACTOR.to_string(),
                "chat:42".to_string(),
            )
            .await;
        for seq in 1..=RUN_HISTORY_LIMIT + 2 {
            state
                .run_hub
                .publish(
                    "truncated-run",
                    "delta",
                    format!(r#"{{"delta":"chunk-{seq}"}}"#),
                )
                .await;
        }

        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);
        let connected = AtomicBool::new(true);
        let connection_cancel = CancellationToken::new();
        let forwarded_runs = Arc::new(Mutex::new(HashSet::new()));
        let context = SocketRequestContext {
            tx: &tx,
            connected: &connected,
            conn_id: "test-conn",
            forwarded_runs: &forwarded_runs,
            connection_cancel: &connection_cancel,
        };

        // Act: the client's last applied seq (1) was already evicted from
        // the replay buffer, which now starts at event 3.
        let stopped = handle_run_subscribe(
            &state,
            context,
            "resubscribe-truncated",
            serde_json::json!({
                "runId": "truncated-run",
                "lastSeq": 1
            }),
        )
        .await;

        // Assert: the ack flags the gap so the client reconciles from
        // history instead of trusting the resumed stream. The ack is sent
        // before the forwarder starts, so it is the first buffered frame.
        assert!(!stopped);
        let messages = collect_text_messages_with_limit(&mut rx, 1);
        assert_eq!(messages.len(), 1, "ack arrives before the replay");
        drop(rx);
        let ack: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        assert_eq!(ack["type"], "res");
        assert_eq!(ack["ok"], true);
        assert_eq!(ack["payload"]["replayTruncated"], true);
    }

    #[tokio::test]
    async fn ws_forwards_normal_scope_session_events() {
        // Arrange
        let bus = egopulse_core::conversation::ConversationEventBus::new(4);
        let events = bus.subscribe();
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);
        let cancel = CancellationToken::new();
        let forwarder = tokio::spawn(forward_session_events(events, tx, cancel.clone()));

        // Act: a secret-scope event is invisible to the Web UI, while a
        // normal-scope event must be forwarded.
        bus.publish(egopulse_core::conversation::ConversationChanged {
            scope: ConversationScope::Secret,
            chat_id: 1,
        });
        bus.publish(egopulse_core::conversation::ConversationChanged {
            scope: ConversationScope::Normal,
            chat_id: 42,
        });

        // Assert
        let message = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("event timeout")
            .expect("session event");
        let text = match message {
            Message::Text(text) => text,
            other => panic!("expected text frame, got {other:?}"),
        };
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["type"], "event");
        assert_eq!(parsed["event"], "session_updated");
        assert_eq!(parsed["payload"]["chatId"], 42);
        assert_eq!(parsed["payload"]["sessionKey"], "chat:42");
        assert!(parsed["payload"].get("resync").is_none());

        cancel.cancel();
        forwarder.await.expect("forwarder");
    }

    #[tokio::test]
    async fn ws_requests_resync_when_session_events_lag() {
        // Arrange: leave the receiver behind so the first recv reports the gap.
        let bus = egopulse_core::conversation::ConversationEventBus::new(1);
        let events = bus.subscribe();
        for chat_id in 0..3 {
            bus.publish(egopulse_core::conversation::ConversationChanged {
                scope: ConversationScope::Normal,
                chat_id,
            });
        }
        let (tx, mut rx) = mpsc::channel::<Message>(WS_OUTBOUND_CAPACITY);
        let cancel = CancellationToken::new();
        let forwarder = tokio::spawn(forward_session_events(events, tx, cancel.clone()));

        // Act
        let message = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("event timeout")
            .expect("session event");

        // Assert
        let text = match message {
            Message::Text(text) => text,
            other => panic!("expected text frame, got {other:?}"),
        };
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["event"], "session_updated");
        assert_eq!(parsed["payload"]["resync"], true);

        cancel.cancel();
        forwarder.await.expect("forwarder");
    }

    /// Server side of an in-memory connection, so the connection lifecycle can
    /// run on a paused clock.
    struct TestSocket {
        incoming: mpsc::UnboundedReceiver<Message>,
        outgoing: PollSender<Message>,
    }

    impl Stream for TestSocket {
        type Item = Result<Message, axum::Error>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.incoming.poll_recv(cx).map(|message| message.map(Ok))
        }
    }

    impl Sink<Message> for TestSocket {
        type Error = PollSendError<Message>;

        fn poll_ready(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            self.outgoing.poll_ready_unpin(cx)
        }

        fn start_send(mut self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            self.outgoing.start_send_unpin(item)
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            self.outgoing.poll_flush_unpin(cx)
        }

        fn poll_close(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            self.outgoing.poll_close_unpin(cx)
        }
    }

    /// Client side of a [`TestSocket`]. The transport buffers a single frame,
    /// so a client that stops reading stalls the server's writer.
    struct TestClient {
        tx: mpsc::UnboundedSender<Message>,
        rx: mpsc::Receiver<Message>,
        connection: tokio::task::JoinHandle<()>,
    }

    impl TestClient {
        fn open(state: &WebState) -> Self {
            let (tx, incoming) = mpsc::unbounded_channel();
            let (outgoing, rx) = mpsc::channel(1);
            let permit =
                ConnectionPermit::try_acquire(&state.active_ws_connections).expect("permit");
            let socket = TestSocket {
                incoming,
                outgoing: PollSender::new(outgoing),
            };
            let connection = tokio::spawn(handle_socket(socket, state.clone(), permit));
            Self { tx, rx, connection }
        }

        async fn connect(state: &WebState) -> Self {
            let mut client = Self::open(state);
            assert_eq!(
                client.receive().await.expect("challenge")["event"],
                "connect.challenge"
            );
            let ack = client.request(connect_request()).await;
            assert_eq!(ack["ok"], true, "{ack}");
            client
        }

        async fn receive(&mut self) -> Option<serde_json::Value> {
            let message = self.rx.recv().await?;
            let text = message.to_text().expect("text frame");
            Some(serde_json::from_str(text).expect("json frame"))
        }

        async fn request(&mut self, request: serde_json::Value) -> serde_json::Value {
            self.tx
                .send(Message::Text(request.to_string().into()))
                .expect("send request");
            self.receive().await.expect("response")
        }
    }

    fn connect_request() -> serde_json::Value {
        serde_json::json!({
            "type": "req",
            "id": "connect",
            "method": "connect",
            "params": { "minProtocol": 2, "maxProtocol": 2, "authToken": TEST_TOKEN },
        })
    }

    fn subscribe_request(run_id: &str, last_seq: u64) -> serde_json::Value {
        serde_json::json!({
            "type": "req",
            "id": "subscribe",
            "method": "run.subscribe",
            "params": { "runId": run_id, "lastSeq": last_seq },
        })
    }

    #[tokio::test(start_paused = true)]
    async fn unauthenticated_frames_do_not_extend_the_connect_deadline() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_web_state(&dir);
        let started = Instant::now();
        let mut client = TestClient::open(&state);
        client.receive().await.expect("challenge");

        // Act: keep sending well within the timeout of each other.
        while client.tx.send(Message::Text("not a frame".into())).is_ok() {
            if client.receive().await.is_none() || started.elapsed() > CONNECT_TIMEOUT * 3 {
                break;
            }
            tokio::time::sleep(CONNECT_TIMEOUT / 4).await;
        }

        // Assert
        timeout(Duration::from_secs(1), client.connection)
            .await
            .expect("connection must be closed")
            .expect("connection task");
        assert!(started.elapsed() < CONNECT_TIMEOUT * 2);
        assert_eq!(state.active_ws_connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn client_that_stops_reading_is_disconnected() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_web_state(&dir);
        let client = TestClient::connect(&state).await;

        // Act: request more responses than the outbound queue can hold
        // without reading any of them.
        for _ in 0..WS_OUTBOUND_CAPACITY * 2 {
            client
                .tx
                .send(Message::Text("not a frame".into()))
                .expect("send");
        }

        // Assert
        timeout(WS_WRITE_TIMEOUT * 2, client.connection)
            .await
            .expect("connection must be closed")
            .expect("connection task");
        assert_eq!(state.active_ws_connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn lagging_run_closes_the_connection_and_can_be_resubscribed() {
        // Arrange: the client subscribes and then stops reading while the run
        // publishes more than the queue and the broadcast buffer can hold.
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_web_state(&dir);
        state
            .run_hub
            .create("busy-run", WEB_ACTOR.to_string(), "chat:42".to_string())
            .await;
        let mut client = TestClient::connect(&state).await;
        let ack = client.request(subscribe_request("busy-run", 0)).await;
        assert_eq!(ack["ok"], true, "{ack}");
        let published = (WS_OUTBOUND_CAPACITY + RUN_HISTORY_LIMIT) * 2;
        for _ in 0..published {
            state
                .run_hub
                .publish(
                    "busy-run",
                    "delta",
                    r#"{"messageId":"turn:t1:assistant:1","delta":"x"}"#.to_string(),
                )
                .await;
        }

        // Act
        let mut last_seq = 0;
        while let Some(event) = timeout(Duration::from_secs(5), client.receive())
            .await
            .expect("connection must be closed")
        {
            let seq = event["payload"]["seq"].as_u64().expect("seq");
            assert_eq!(seq, last_seq + 1, "events must stay contiguous");
            last_seq = seq;
        }
        client.connection.await.expect("connection task");
        let mut reconnected = TestClient::connect(&state).await;
        let ack = reconnected
            .request(subscribe_request("busy-run", last_seq))
            .await;

        // Assert: the gap is reported instead of being skipped silently.
        assert!(last_seq < published as u64);
        assert_eq!(ack["ok"], true, "{ack}");
        assert_eq!(ack["payload"]["replayTruncated"], true);
        assert_eq!(ack["payload"]["replayed"], RUN_HISTORY_LIMIT);
    }

    /// Serves `router` on a local port and returns the address.
    async fn serve(router: axum::Router) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move { axum::serve(listener, router).await });
        addr
    }

    /// Sends a WebSocket upgrade request and returns the HTTP response head.
    async fn request_upgrade(stream: &mut TcpStream, addr: std::net::SocketAddr) -> String {
        let request = format!(
            "GET /ws HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\n\
             Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .await
            .expect("send upgrade");
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.expect("response head"));
        }
        String::from_utf8(head).expect("utf-8 head")
    }

    /// Writes one masked text frame; the all-zero mask leaves the payload as is.
    async fn write_text_frame(stream: &mut TcpStream, text: &str) {
        let mut frame = vec![0x81, 0x80 | 127];
        frame.extend_from_slice(&(text.len() as u64).to_be_bytes());
        frame.extend_from_slice(&[0; 4]);
        frame.extend_from_slice(text.as_bytes());
        stream.write_all(&frame).await.expect("send frame");
    }

    async fn read_text_frame(stream: &mut TcpStream) -> serde_json::Value {
        assert_eq!(stream.read_u8().await.expect("opcode"), 0x81, "text frame");
        let len = match stream.read_u8().await.expect("length") {
            126 => u64::from(stream.read_u16().await.expect("length")),
            127 => stream.read_u64().await.expect("length"),
            len => u64::from(len),
        };
        let mut payload = vec![0; len as usize];
        stream.read_exact(&mut payload).await.expect("payload");
        serde_json::from_slice(&payload).expect("json frame")
    }

    #[tokio::test]
    async fn oversized_message_is_rejected_with_the_request_id() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let router = axum::Router::new()
            .route("/ws", axum::routing::get(ws_handler))
            .with_state(test_web_state(&dir));
        let addr = serve(router).await;
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        let head = request_upgrade(&mut stream, addr).await;
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        read_text_frame(&mut stream).await;
        write_text_frame(&mut stream, &connect_request().to_string()).await;
        assert_eq!(read_text_frame(&mut stream).await["ok"], true);

        // Act
        let request = serde_json::json!({
            "type": "req",
            "id": "oversized",
            "method": "chat.send",
            "params": {
                "sessionKey": "main",
                "agentId": "default",
                "message": "a".repeat(512 * 1024 + 1),
                "messageId": "web:11111111-1111-1111-1111-111111111111",
            },
        });
        write_text_frame(&mut stream, &request.to_string()).await;
        let response = read_text_frame(&mut stream).await;

        // Assert
        assert_eq!(response["id"], "oversized");
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"]["code"], "message_too_large");
    }

    #[tokio::test]
    async fn failed_upgrade_returns_the_connection_slot() {
        // Arrange: the handler accepts the upgrade, but the client receives
        // another response, so the connection is never switched.
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_web_state(&dir);
        let active = Arc::clone(&state.active_ws_connections);
        let router = axum::Router::new()
            .route("/ws", axum::routing::get(ws_handler))
            .layer(axum::middleware::from_fn(
                |request: axum::extract::Request, next: axum::middleware::Next| async move {
                    let response = next.run(request).await;
                    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
                        StatusCode::BAD_GATEWAY.into_response()
                    } else {
                        response
                    }
                },
            ))
            .with_state(state);
        let addr = serve(router).await;
        let mut stream = TcpStream::connect(addr).await.expect("connect");

        // Act
        let head = request_upgrade(&mut stream, addr).await;
        drop(stream);

        // Assert
        assert!(head.starts_with("HTTP/1.1 502"), "{head}");
        timeout(Duration::from_secs(5), async {
            while active.load(Ordering::SeqCst) != 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("connection slot must be returned");
    }
}
