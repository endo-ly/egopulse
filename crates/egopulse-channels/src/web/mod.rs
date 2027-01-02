//! Web UI サーバーと共有状態を提供するモジュール。
//!
//! HTTP API、静的アセット配信、SSE / WebSocket 用の実行状態を束ねる。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use async_trait::async_trait;
use axum::Json;
use axum::extract::{DefaultBodyLimit, OriginalUri};
use axum::http::{HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Router, body::Body};
use tokio::sync::{Mutex, broadcast};

use egopulse_core::attachment::AttachmentInfo;
use egopulse_core::error::EgoPulseError;
use egopulse_core::ports::channel::{ChannelAdapter, PreparedAttachment};
use egopulse_runtime::turn::TurnContext;
use egopulse_storage::storage::RunCursor;

mod agent_profile;
mod agents;
mod attachments;
pub(crate) mod auth;
mod config;
pub(crate) mod health;
mod metrics;
mod pulse;
mod push;
mod sessions;
mod sleep;
mod speech;
#[cfg(test)]
mod speech_tests;
mod stream;
pub(crate) mod webhooks;
mod ws;

include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));

/// Identifies messages initiated from the web surface.
pub(crate) const WEB_ACTOR: &str = "web-user";
/// Caps the number of events retained per streaming run.
pub(crate) const RUN_HISTORY_LIMIT: usize = 2048;
/// Caps the number of live events buffered for a slow run subscriber before
/// it starts missing them. Matches the replay retention window.
const RUN_BROADCAST_CAPACITY: usize = RUN_HISTORY_LIMIT;
/// Defines how long completed runs remain replayable.
pub(crate) const RUN_TTL_SECONDS: u64 = 300;
/// Run listings return this many rows when the request does not say otherwise.
const DEFAULT_RUN_LIMIT: usize = 20;
/// Upper bound on rows a run listing returns, whatever the request asks for.
const MAX_RUN_LIMIT: usize = 200;

/// Clamps a requested run listing page size to the supported range.
pub(super) fn clamp_run_limit(limit: Option<usize>) -> usize {
    limit.unwrap_or(DEFAULT_RUN_LIMIT).clamp(1, MAX_RUN_LIMIT)
}

/// JSON error body of a Web API handler.
pub(super) type ApiError = (StatusCode, Json<serde_json::Value>);
/// Result of a Web API handler that answers with a JSON object.
pub(super) type ApiResult = Result<Json<serde_json::Value>, ApiError>;

/// Builds the error body `{"ok": false, "error": code}`.
pub(super) fn api_error(status: StatusCode, code: &str) -> ApiError {
    (
        status,
        Json(serde_json::json!({"ok": false, "error": code})),
    )
}

/// A `400` carrying the reason as its error code.
pub(super) fn bad_request(code: &str) -> ApiError {
    api_error(StatusCode::BAD_REQUEST, code)
}

/// A `404` carrying what was not found as its error code.
pub(super) fn not_found(code: &str) -> ApiError {
    api_error(StatusCode::NOT_FOUND, code)
}

/// A `500` that does not reveal the internal failure.
pub(super) fn internal_error() -> ApiError {
    api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
}

/// Parses a `before` paging cursor: the `started_at` and id of the oldest run
/// already returned, joined by `|`. `None` starts from the newest run.
///
/// The timestamp is normalized to the format `started_at` is written in
/// (RFC 3339, UTC), because the cursor is compared as text. Any other spelling
/// of the same instant (e.g. `Z` instead of `+00:00`) would compare as a
/// different time.
pub(super) fn parse_before(raw: Option<&str>) -> Result<Option<RunCursor>, ApiError> {
    raw.map(|before| {
        let (started_at, id) = before
            .split_once('|')
            .ok_or_else(|| bad_request("invalid_before"))?;
        if id.is_empty() {
            return Err(bad_request("invalid_before"));
        }
        let started_at = chrono::DateTime::parse_from_rfc3339(started_at)
            .map(|instant| instant.with_timezone(&chrono::Utc).to_rfc3339())
            .map_err(|_| bad_request("invalid_before"))?;
        Ok(RunCursor {
            started_at,
            id: id.to_string(),
        })
    })
    .transpose()
}

/// Parses a comma-separated `status` query value; `None` keeps every status.
pub(super) fn parse_statuses<T: FromStr>(raw: Option<&str>) -> Result<Vec<T>, ApiError> {
    raw.into_iter()
        .flat_map(|raw| raw.split(','))
        .filter(|status| !status.is_empty())
        .map(|status| status.parse().map_err(|_| bad_request("invalid_status")))
        .collect()
}

/// Adapts the local web surface to the shared channel interface.
pub struct WebAdapter {
    attachments_dir: PathBuf,
}

impl WebAdapter {
    /// Creates a Web adapter that snapshots delivered files under
    /// `attachments_dir`.
    pub fn new(attachments_dir: PathBuf) -> Self {
        Self { attachments_dir }
    }
}

#[async_trait]
impl ChannelAdapter for WebAdapter {
    fn name(&self) -> &str {
        "web"
    }

    async fn send_text(&self, _external_chat_id: &str, _text: &str) -> Result<(), String> {
        Ok(())
    }

    /// Snapshots the attachment so the Web UI can fetch it after a reload.
    ///
    /// The returned id is a UUID plus the normalized extension. The original
    /// file name is kept only as display metadata; the stored file is named by
    /// the opaque id so it cannot escape `attachments_dir`.
    async fn send_attachment(
        &self,
        _external_chat_id: &str,
        _text: Option<&str>,
        attachment: &PreparedAttachment,
    ) -> Result<Option<AttachmentInfo>, String> {
        attachments::store_attachment(&self.attachments_dir, attachment)
            .await
            .map(Some)
    }
}

#[derive(Clone)]
/// Holds shared state for the web server and its live transports.
pub(crate) struct WebState {
    pub(crate) turn: Arc<TurnContext>,
    pub(crate) mcp_manager: Option<Arc<egopulse_runtime::tools::mcp::McpManager>>,
    pub(crate) instance_lock_held: bool,
    pub(crate) config_path: Option<PathBuf>,
    pub(crate) run_hub: RunHub,
    pub(crate) active_ws_connections: Arc<AtomicUsize>,
    push: push::PushTransport,
}

#[derive(Clone, Debug)]
/// Represents one replayable SSE event emitted for a run.
pub(crate) struct RunEvent {
    pub(crate) id: u64,
    pub(crate) event: String,
    pub(crate) data: String,
    pub(crate) terminal: bool,
}

#[derive(Clone, Default)]
/// Tracks active streaming runs and their replay buffers.
pub(crate) struct RunHub {
    channels: Arc<Mutex<HashMap<String, RunChannel>>>,
}

#[derive(Clone)]
struct RunChannel {
    sender: broadcast::Sender<RunEvent>,
    history: VecDeque<RunEvent>,
    next_id: u64,
    done: bool,
    owner_actor: String,
    // The canonical session the run belongs to, stamped on every forwarded
    // event. Normal turns and slash commands register it here at creation,
    // so resubscription never depends on client-supplied labels.
    session_key: String,
}

impl RunChannel {
    fn new(owner_actor: String, session_key: String) -> Self {
        let (sender, _) = broadcast::channel(RUN_BROADCAST_CAPACITY);
        Self {
            sender,
            history: VecDeque::new(),
            next_id: 1,
            done: false,
            owner_actor,
            session_key,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Describes why a run subscription lookup failed.
pub(crate) enum RunLookupError {
    NotFound,
    Forbidden,
}

impl RunHub {
    pub(crate) async fn create(&self, run_id: &str, owner_actor: String, session_key: String) {
        let mut guard = self.channels.lock().await;
        guard.insert(
            run_id.to_string(),
            RunChannel::new(owner_actor, session_key),
        );
    }

    /// Creates a run channel without replacing one that is already being
    /// observed. Durable Turn ids are reused as Web run ids for idempotent
    /// requests and Tool follow-ups.
    pub(crate) async fn create_if_absent(
        &self,
        run_id: &str,
        owner_actor: String,
        session_key: String,
    ) {
        let mut guard = self.channels.lock().await;
        guard
            .entry(run_id.to_string())
            .or_insert_with(|| RunChannel::new(owner_actor, session_key));
    }

    pub(crate) async fn publish(&self, run_id: &str, event: &str, data: String) {
        let mut guard = self.channels.lock().await;
        let Some(channel) = guard.get_mut(run_id) else {
            return;
        };
        if channel.done {
            return;
        }

        publish_locked(channel, event, data, event == "done" || event == "error");
    }

    /// Publishes a final response with terminality supplied by the shared
    /// runtime observer interaction.
    pub(crate) async fn publish_agent_response(&self, run_id: &str, data: String, terminal: bool) {
        let mut guard = self.channels.lock().await;
        let Some(channel) = guard.get_mut(run_id) else {
            return;
        };
        if channel.done {
            return;
        }

        publish_locked(channel, "done", data, terminal);
    }

    /// Publishes an agent error while preserving the interaction when a
    /// staged follow-up remains assigned to the same observer.
    pub(crate) async fn publish_agent_error(&self, run_id: &str, data: String, terminal: bool) {
        let mut guard = self.channels.lock().await;
        let Some(channel) = guard.get_mut(run_id) else {
            return;
        };
        if channel.done {
            return;
        }

        publish_locked(channel, "error", data, terminal);
    }

    /// Publishes a durable terminal result without replacing an existing run.
    ///
    /// This is used when a request is re-delivered after the in-memory RunHub
    /// entry expired or the process restarted. The persisted Turn remains the
    /// source of truth, so a terminal replay must never leave an empty channel.
    pub(crate) async fn publish_terminal_if_absent(
        &self,
        run_id: &str,
        owner_actor: String,
        session_key: String,
        event: &str,
        data: String,
    ) {
        let mut guard = self.channels.lock().await;
        let channel = guard
            .entry(run_id.to_string())
            .or_insert_with(|| RunChannel::new(owner_actor, session_key));
        if !channel.done {
            publish_locked(channel, event, data, true);
        }
    }

    /// Subscribes to a run and returns any replayable events after `last_event_id`.
    pub(crate) async fn subscribe_with_replay(
        &self,
        run_id: &str,
        last_event_id: Option<u64>,
        requester_actor: &str,
        is_admin: bool,
    ) -> Result<
        (
            broadcast::Receiver<RunEvent>,
            Vec<RunEvent>,
            bool,
            bool,
            Option<u64>,
            String,
        ),
        RunLookupError,
    > {
        let guard = self.channels.lock().await;
        let Some(channel) = guard.get(run_id) else {
            return Err(RunLookupError::NotFound);
        };
        if !is_admin && channel.owner_actor != requester_actor {
            return Err(RunLookupError::Forbidden);
        }
        let oldest_event_id = channel.history.front().map(|event| event.id);
        let replay_truncated = matches!(
            (last_event_id, oldest_event_id),
            (Some(last), Some(oldest)) if last.saturating_add(1) < oldest
        );
        let replay = channel
            .history
            .iter()
            .filter(|event| last_event_id.is_none_or(|id| event.id > id))
            .cloned()
            .collect::<Vec<_>>();
        Ok((
            channel.sender.subscribe(),
            replay,
            channel.done,
            replay_truncated,
            oldest_event_id,
            channel.session_key.clone(),
        ))
    }

    pub(crate) async fn remove_later(&self, run_id: String, after_seconds: u64) {
        let channels = self.channels.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(after_seconds)).await;
            let mut guard = channels.lock().await;
            guard.remove(&run_id);
        });
    }
}

fn publish_locked(channel: &mut RunChannel, event: &str, data: String, terminal: bool) {
    let evt = RunEvent {
        id: channel.next_id,
        event: event.to_string(),
        data,
        terminal,
    };
    channel.next_id = channel.next_id.saturating_add(1);
    if channel.history.len() >= RUN_HISTORY_LIMIT {
        let _ = channel.history.pop_front();
    }
    channel.history.push_back(evt.clone());
    if terminal {
        channel.done = true;
    }
    let _ = channel.sender.send(evt);
}

/// Normalizes a raw web session identifier into its storage key.
pub(crate) fn web_session_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "main".to_string();
    }
    let stripped = trimmed.strip_prefix("web:").unwrap_or(trimmed).trim();
    if stripped.is_empty() {
        return "main".to_string();
    }
    stripped.to_string()
}

/// Formats the external chat identifier used for persisted web sessions.
pub(crate) fn web_external_chat_id(session_key: &str) -> String {
    format!("web:{}", web_session_key(session_key))
}

/// Lists the embedded asset paths a request path can resolve to.
fn web_asset_candidates(path: &str) -> [String; 3] {
    let normalized = path.trim_start_matches('/');
    [
        normalized.to_string(),
        format!("assets/{normalized}"),
        normalized
            .strip_prefix("assets/")
            .unwrap_or(normalized)
            .to_string(),
    ]
}

/// Serves an embedded static asset response for the requested path.
pub(crate) fn web_asset_response(path: &str) -> Response {
    let normalized = path.trim_start_matches('/');
    let candidates = web_asset_candidates(path);

    let file = candidates
        .iter()
        .find_map(|candidate| WEB_ASSETS.get_file(candidate));
    let Some(file) = file else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let mime = match normalized.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("svg") => "image/svg+xml",
        Some("webmanifest") => "application/manifest+json",
        Some("json") => "application/json; charset=utf-8",
        _ => "application/octet-stream",
    };

    let mut response = Response::new(Body::from(file.contents().to_vec()));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    response
}

async fn index_html() -> impl IntoResponse {
    match WEB_ASSETS.get_file("index.html") {
        Some(file) => Html(String::from_utf8_lossy(file.contents()).into_owned()).into_response(),
        None => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn index_or_asset(OriginalUri(uri): OriginalUri, method: Method) -> impl IntoResponse {
    if method != Method::GET || uri.path().starts_with("/api/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    asset_or_index(&uri)
}

fn asset_or_index(uri: &Uri) -> Response {
    if static_asset_exists(uri.path()) {
        return web_asset_response(uri.path());
    }
    match WEB_ASSETS.get_file("index.html") {
        Some(file) => Html(String::from_utf8_lossy(file.contents()).into_owned()).into_response(),
        None => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// Reports whether the request path maps to an embedded static asset.
///
/// `web/dist` 直下の公開ファイル（manifest・アイコン類・favicon 等）を
/// SPA フォールバックより優先して配信するための判定に使う。
fn static_asset_exists(path: &str) -> bool {
    if path.trim_start_matches('/').is_empty() {
        return false;
    }
    web_asset_candidates(path)
        .iter()
        .any(|candidate| WEB_ASSETS.get_file(candidate).is_some())
}

/// Starts the web server and mounts HTTP, SSE, and WebSocket routes.
pub async fn run_server(
    turn: Arc<TurnContext>,
    mcp_manager: Option<Arc<egopulse_runtime::tools::mcp::McpManager>>,
    instance_lock_held: bool,
    host: &str,
    port: u16,
    shutdown: tokio_util::sync::CancellationToken,
) -> Result<(), EgoPulseError> {
    let mut addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|error| {
            EgoPulseError::Channel(egopulse_core::error::ChannelError::SendFailed(format!(
                "failed to resolve address: {error}"
            )))
        })?;
    let addr = addrs.next().ok_or_else(|| {
        EgoPulseError::Channel(egopulse_core::error::ChannelError::SendFailed(format!(
            "no addresses resolved for {host}:{port}"
        )))
    })?;

    let listener = tokio::net::TcpListener::bind(addr).await.map_err(|error| {
        EgoPulseError::Channel(egopulse_core::error::ChannelError::SendFailed(format!(
            "failed to bind: {error}"
        )))
    })?;

    let push = push::PushTransport::http().map_err(|error| {
        EgoPulseError::Channel(egopulse_core::error::ChannelError::SendFailed(format!(
            "failed to initialize push client: {error}"
        )))
    })?;

    tracing::info!("EgoPulse server listening on http://{}", addr);
    turn.runtime_status.update_channel(
        "web",
        egopulse_core::observability::status::ChannelState::Running,
    );

    let notification_rx = turn.notification_events.subscribe();
    let dispatcher_shutdown = shutdown.child_token();
    let dispatcher_task = push::spawn_dispatcher(
        Arc::clone(&turn.db),
        Arc::clone(&turn.config_manager),
        push.clone(),
        notification_rx,
        dispatcher_shutdown.clone(),
    );

    let web_state = WebState {
        config_path: turn.config_path.clone(),
        turn,
        mcp_manager,
        instance_lock_held,
        run_hub: RunHub::default(),
        active_ws_connections: Arc::new(AtomicUsize::new(0)),
        push,
    };
    let app = build_router(web_state);

    let shutdown_signal = async move { shutdown.cancelled().await };

    let result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal)
        .await
        .map_err(|error| {
            EgoPulseError::Channel(egopulse_core::error::ChannelError::SendFailed(format!(
                "server error: {error}"
            )))
        });
    dispatcher_shutdown.cancel();
    if let Err(error) = dispatcher_task.await {
        tracing::warn!(%error, "push dispatcher task failed");
    }
    result
}

fn build_router(web_state: WebState) -> Router {
    let api_routes = Router::new()
        .route("/api/config", get(config::api_get_config))
        .route("/api/config/yaml", get(config::api_get_config_yaml))
        .route("/api/config/mcp", get(config::api_get_config_mcp))
        .route("/api/config/general", patch(config::api_patch_general))
        .route(
            "/api/config/agents/{agent_id}",
            patch(config::api_patch_agent),
        )
        .route(
            "/api/config/providers/{provider_id}",
            patch(config::api_patch_provider),
        )
        .route(
            "/api/config/speech/tts",
            patch(config::api_patch_speech_tts),
        )
        .route("/api/config/sleep", patch(config::api_patch_sleep))
        .route("/api/config/pulse", patch(config::api_patch_pulse))
        .route("/api/sessions", get(sessions::list_sessions))
        .route("/api/sessions/{chat_id}", patch(sessions::update_session))
        .route("/api/history", get(sessions::get_history))
        .route(
            "/api/sessions/{chat_id}/messages/{message_id}/speech",
            post(speech::create_message_speech_plan),
        )
        .route(
            "/api/speech/plans/{plan_id}/chunks/{index}",
            get(speech::get_speech_chunk),
        )
        .route("/api/attachments/{id}", get(attachments::get_attachment))
        .route("/api/send_stream", post(stream::api_send_stream))
        .route("/api/stream", get(stream::api_stream))
        .route("/api/agents", get(agents::list_agents))
        .route(
            "/api/agents/{agent_id}/avatar",
            get(agents::get_agent_avatar)
                .put(agents::put_agent_avatar)
                .delete(agents::delete_agent_avatar)
                .layer(DefaultBodyLimit::max(agents::MAX_AVATAR_BYTES)),
        )
        .route(
            "/api/agents/{agent_id}/memory",
            get(sleep::get_agent_memory),
        )
        .route(
            "/api/agents/{agent_id}/profile",
            get(agent_profile::get_agent_profile),
        )
        .route(
            "/api/agents/{agent_id}/files/{kind}",
            get(agent_profile::get_agent_prompt_file).put(agent_profile::put_agent_prompt_file),
        )
        .route(
            "/api/agents/{agent_id}/memory/history",
            get(agent_profile::get_agent_memory_history),
        )
        .route("/api/agents/{agent_id}/pulse", get(pulse::get_agent_pulse))
        .route(
            "/api/agents/{agent_id}/sleep/next",
            get(sleep::get_agent_sleep_outlook),
        )
        .route("/api/skills", get(agent_profile::list_skills))
        .route("/api/skills/{name}", get(agent_profile::get_skill))
        .route(
            "/api/skills/{name}/files/{*path}",
            get(agent_profile::get_skill_file),
        )
        .route("/api/sleep/runs", get(sleep::list_sleep_runs))
        .route("/api/sleep/runs/{run_id}", get(sleep::get_sleep_run_detail))
        .route("/api/pulse/runs", get(pulse::list_pulse_runs))
        .route("/api/pulse/runs/{run_id}", get(pulse::get_pulse_run_detail))
        .route("/api/metrics", get(metrics::get_metrics))
        .route("/api/status", get(health::status))
        .route("/telemetry", get(health::telemetry_handler))
        .merge(push::router())
        .route_layer(middleware::from_fn_with_state(
            web_state.clone(),
            auth::require_http_auth,
        ));

    let voice_routes = web_state.turn.config.voice_enabled().then(|| {
        Router::new()
            .route("/api/voice/turn", post(crate::voice::turn))
            .route_layer(middleware::from_fn_with_state(
                web_state.clone(),
                crate::voice::require_voice_auth,
            ))
    });

    let webhook_routes = Router::new()
        .route(
            "/api/webhooks/{receiver_id}",
            post(crate::web::webhooks::handler::receive_webhook),
        )
        .layer(DefaultBodyLimit::max(
            crate::web::webhooks::handler::MAX_WEBHOOK_PAYLOAD_BYTES,
        ));

    let mut app = Router::new()
        .route("/", get(index_html))
        .route("/ws", get(ws::ws_handler))
        .route("/health", get(health::health))
        .merge(api_routes);
    if let Some(routes) = voice_routes {
        app = app.merge(routes);
    }
    app = app.merge(webhook_routes);
    app.fallback(index_or_asset).with_state(web_state)
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use egopulse_runtime::turn::TurnContext;
    use tower::ServiceExt;

    use super::*;
    use crate::ChannelRegistry;
    use egopulse_core::config::secret_ref::ResolvedValue;
    use egopulse_core::config::{
        AgentId, ChannelConfig, ChannelName, Config, DiscordChannelConfig, TelegramChatConfig,
        WebhookReceiverConfig, WebhookReceiverId, WebhookTargetConfig, WebhooksConfig,
    };
    use egopulse_core::test_support::test_config;
    use egopulse_runtime::agent_loop::test_support::FakeProvider;
    use egopulse_runtime::llm::MessagesResponse;
    use egopulse_runtime::test_support::build_state_with_config;

    #[test]
    fn run_limit_defaults_to_twenty_and_clamps_to_one_through_two_hundred() {
        // Arrange / Act / Assert
        assert_eq!(clamp_run_limit(None), 20);
        assert_eq!(clamp_run_limit(Some(0)), 1);
        assert_eq!(clamp_run_limit(Some(1)), 1);
        assert_eq!(clamp_run_limit(Some(200)), 200);
        assert_eq!(clamp_run_limit(Some(201)), 200);
    }

    #[test]
    fn parse_before_reads_the_run_the_cursor_points_at() {
        // Arrange / Act
        let none = parse_before(None).expect("no cursor");
        let zulu = parse_before(Some("2026-10-02T09:00:00Z|run-1")).expect("zulu");
        let offset = parse_before(Some("2026-10-02T18:00:00+09:00|run-1")).expect("offset");
        let no_run = parse_before(Some("2026-10-02T09:00:00Z|"));
        let no_instant = parse_before(Some("run-1"));
        let broken = parse_before(Some("yesterday|run-1"));

        // Assert: every spelling of the instant compares like the stored value.
        assert_eq!(none, None);
        assert_eq!(
            zulu,
            Some(RunCursor {
                started_at: "2026-10-02T09:00:00+00:00".to_string(),
                id: "run-1".to_string(),
            })
        );
        assert_eq!(offset, zulu);
        for invalid in [no_run, no_instant, broken] {
            assert_eq!(
                invalid.expect_err("invalid cursor").0,
                StatusCode::BAD_REQUEST
            );
        }
    }

    struct NoopChannelAdapter(&'static str);

    #[async_trait::async_trait]
    impl ChannelAdapter for NoopChannelAdapter {
        fn name(&self) -> &str {
            self.0
        }

        async fn send_text(&self, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn session_keys_are_normalized_for_web_ui() {
        assert_eq!(web_session_key("web:main"), "main");
        assert_eq!(web_session_key("main"), "main");
        assert_eq!(web_external_chat_id("main"), "web:main");
    }

    #[test]
    fn session_key_edge_cases() {
        assert_eq!(web_session_key(""), "main");
        assert_eq!(web_session_key("   "), "main");
        assert_eq!(web_session_key("web:"), "main");
        assert_eq!(web_session_key("web:   "), "main");
        assert_eq!(web_session_key("  web:foo  "), "foo");
        assert_eq!(web_session_key("web:web:nested"), "web:nested");
    }

    #[tokio::test]
    async fn pwa_manifest_is_served_with_manifest_mime() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let app = web_only_test_router(&dir);

        // Act
        let response = app
            .oneshot(
                Request::get("/manifest.webmanifest")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .expect("content-type"),
            "application/manifest+json"
        );
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let manifest: serde_json::Value = serde_json::from_slice(&body).expect("manifest json");
        assert_eq!(manifest["display"], "standalone");
        assert_eq!(manifest["start_url"], "/");
    }

    #[tokio::test]
    async fn pwa_icons_are_served_as_png() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let app = web_only_test_router(&dir);

        // Act + Assert
        for path in [
            "/pwa-192.png",
            "/pwa-512.png",
            "/pwa-maskable-512.png",
            "/apple-touch-icon.png",
            "/favicon.ico",
        ] {
            let response = app
                .clone()
                .oneshot(Request::get(path).body(Body::empty()).expect("request"))
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::OK, "path: {path}");
            let content_type = response
                .headers()
                .get(header::CONTENT_TYPE)
                .expect("content-type")
                .to_str()
                .expect("content-type str")
                .to_string();
            let body = to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("body");
            assert!(!body.is_empty(), "path: {path}");
            if path.ends_with(".ico") {
                assert_eq!(content_type, "image/x-icon", "path: {path}");
            } else {
                assert_eq!(content_type, "image/png", "path: {path}");
            }
            assert!(
                !body.starts_with(b"<!doctype"),
                "asset must not fall back to index.html: {path}"
            );
        }
    }

    #[tokio::test]
    async fn unknown_route_falls_back_to_index_html() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let app = web_only_test_router(&dir);

        // Act
        let response = app
            .oneshot(Request::get("/chat").body(Body::empty()).expect("request"))
            .await
            .expect("response");

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains(r#"<div id="root"></div>"#));
    }

    async fn json_body(response: Response) -> serde_json::Value {
        let bytes = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("response body");
        serde_json::from_slice(&bytes).expect("json body")
    }

    fn voice_test_router(dir: &tempfile::TempDir) -> (Router, Arc<TurnContext>) {
        let mut config = test_config(dir.path().to_str().expect("state root"));
        config
            .channels
            .get_mut("web")
            .expect("web config")
            .auth_token = Some(egopulse_core::config::secret_ref::ResolvedValue::Literal(
            "web-secret".to_string(),
        ));
        config.channels.insert(
            ChannelName::new("voice"),
            ChannelConfig {
                enabled: Some(true),
                auth_token: Some(egopulse_core::config::secret_ref::ResolvedValue::Literal(
                    "voice-secret".to_string(),
                )),
                default_surface: Some("stackchan".to_string()),
                default_session: Some("main".to_string()),
                allowed_surfaces: Some(vec!["stackchan".to_string()]),
                ..Default::default()
            },
        );
        let provider = FakeProvider {
            responses: std::sync::Mutex::new(vec![MessagesResponse {
                content: "音声応答です".to_string(),
                reasoning_content: None,
                tool_calls: vec![],
                usage: None,
            }]),
        };
        let app_state = Arc::new(build_state_with_config(
            config,
            Some(Arc::new(provider)),
            None,
            None,
            None,
        ));
        let router = build_router(WebState {
            config_path: None,
            turn: Arc::clone(&app_state),
            mcp_manager: None,
            instance_lock_held: false,
            run_hub: RunHub::default(),
            active_ws_connections: Arc::new(AtomicUsize::new(0)),
            push: crate::web::push::test_transport(),
        });
        (router, app_state)
    }

    /// Builds a Web adapter whose attachment directory is never exercised by
    /// the router tests that only need the channel registered.
    fn test_web_adapter() -> WebAdapter {
        WebAdapter::new(std::env::temp_dir().join("egopulse-test-attachments"))
    }

    fn web_only_test_router(dir: &tempfile::TempDir) -> Router {
        let config = test_config(dir.path().to_str().expect("state root"));
        let state = build_state_with_config(config, None, None, None, None);
        build_router(WebState {
            config_path: None,
            turn: Arc::new(state.clone()),
            mcp_manager: None,
            instance_lock_held: false,
            run_hub: RunHub::default(),
            active_ws_connections: Arc::new(AtomicUsize::new(0)),
            push: crate::web::push::test_transport(),
        })
    }

    fn authenticated_web_test_router(dir: &tempfile::TempDir) -> (Router, Arc<TurnContext>) {
        let mut config = test_config(dir.path().to_str().expect("state root"));
        config
            .channels
            .get_mut("web")
            .expect("web config")
            .auth_token = Some(ResolvedValue::Literal("web-secret".to_string()));
        let app_state = Arc::new(build_state_with_config(config, None, None, None, None));
        let router = build_router(WebState {
            config_path: None,
            turn: Arc::clone(&app_state),
            mcp_manager: None,
            instance_lock_held: false,
            run_hub: RunHub::default(),
            active_ws_connections: Arc::new(AtomicUsize::new(0)),
            push: crate::web::push::test_transport(),
        });
        (router, app_state)
    }

    #[tokio::test]
    async fn run_server_marks_web_channel_running_once_listening() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let config = test_config(dir.path().to_str().expect("utf8"));
        let state = Arc::new(build_state_with_config(
            config,
            Some(Arc::new(FakeProvider {
                responses: std::sync::Mutex::new(vec![]),
            })),
            None,
            None,
            None,
        ));
        let shutdown = state.supervisor.shutdown_token();
        let server = tokio::spawn(crate::web::run_server(
            Arc::clone(&state),
            None,
            false,
            "127.0.0.1",
            0,
            shutdown,
        ));

        // Act: wait until the listening server marks the channel as running
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let running = loop {
            let running_now = state
                .runtime_status
                .snapshot()
                .channels
                .get("web")
                .is_some_and(|channel| {
                    matches!(
                        channel.state,
                        egopulse_core::observability::status::ChannelState::Running
                    )
                });
            if running_now {
                break true;
            }
            if tokio::time::Instant::now() > deadline {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        // Assert
        assert!(
            running,
            "web channel should be Running once the server is listening"
        );
        state.supervisor.shutdown_token().cancel();
        server.await.expect("server task").expect("server result");
    }

    #[tokio::test]
    async fn public_health_returns_only_liveness_fields() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, state) = authenticated_web_test_router(&dir);
        state.runtime_status.update_channel(
            "web",
            egopulse_core::observability::status::ChannelState::Running,
        );

        // Act
        let response = app
            .oneshot(
                Request::get("/health")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let json: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(json, serde_json::json!({"ok": true}));
    }

    #[tokio::test]
    async fn detailed_status_rejects_missing_credentials() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = authenticated_web_test_router(&dir);

        // Act
        let response = app
            .oneshot(
                Request::get("/api/status")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        // Assert
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn detailed_status_rejects_incorrect_credentials() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = authenticated_web_test_router(&dir);

        // Act
        let response = app
            .oneshot(
                Request::get("/api/status")
                    .header(header::AUTHORIZATION, "Bearer wrong-token")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        // Assert
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn detailed_status_accepts_valid_credentials() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, state) = authenticated_web_test_router(&dir);
        state.runtime_status.update_channel(
            "web",
            egopulse_core::observability::status::ChannelState::Running,
        );

        // Act
        let response = app
            .oneshot(
                Request::get("/api/status")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let json: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert!(json["pid"].as_u64().is_some());
        assert!(json["instance_lock"].get("lock_file").is_none());
    }

    #[tokio::test]
    async fn telemetry_rejects_unauthorized_requests() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = authenticated_web_test_router(&dir);

        // Act
        let response = app
            .oneshot(
                Request::get("/telemetry")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        // Assert
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn telemetry_returns_data_with_valid_credentials() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = authenticated_web_test_router(&dir);

        // Act
        let response = app
            .oneshot(
                Request::get("/telemetry")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let json: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert!(json.get("metrics").is_some());
        assert!(json.get("recent_turns").is_some());
        assert!(json.get("recent_errors").is_some());
    }

    #[tokio::test]
    async fn voice_route_requires_voice_token() {
        let dir = tempfile::tempdir().expect("tempdir");
        let response = voice_test_router(&dir)
            .0
            .oneshot(
                Request::post("/api/voice/turn")
                    .header(header::AUTHORIZATION, "Bearer wrong-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"text":"こんにちは"}"#))
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn disabled_voice_route_returns_not_found() {
        let dir = tempfile::tempdir().expect("tempdir");
        let response = web_only_test_router(&dir)
            .oneshot(
                Request::post("/api/voice/turn")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"text":"こんにちは"}"#))
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn voice_route_rejects_web_token() {
        let dir = tempfile::tempdir().expect("tempdir");
        let response = voice_test_router(&dir)
            .0
            .oneshot(
                Request::post("/api/voice/turn")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"text":"こんにちは"}"#))
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn voice_route_validates_text_and_surface() {
        let dir = tempfile::tempdir().expect("tempdir");
        let blank = voice_test_router(&dir)
            .0
            .oneshot(
                Request::post("/api/voice/turn")
                    .header(header::AUTHORIZATION, "Bearer voice-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"text":"  "}"#))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(blank.status(), StatusCode::BAD_REQUEST);

        let disallowed = voice_test_router(&dir)
            .0
            .oneshot(
                Request::post("/api/voice/turn")
                    .header(header::AUTHORIZATION, "Bearer voice-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"text":"こんにちは","surface":"phone"}"#))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(disallowed.status(), StatusCode::FORBIDDEN);

        let malformed = voice_test_router(&dir)
            .0
            .oneshot(
                Request::post("/api/voice/turn")
                    .header(header::AUTHORIZATION, "Bearer voice-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{"))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn voice_route_reports_oversized_body_as_payload_too_large() {
        // Arrange: the JSON wrapper pushes the body over the default limit.
        let dir = tempfile::tempdir().expect("tempdir");
        let text = "a".repeat(2 * 1024 * 1024);
        let request = Request::post("/api/voice/turn")
            .header(header::AUTHORIZATION, "Bearer voice-secret")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::json!({ "text": text }).to_string()))
            .expect("request");

        // Act
        let response = voice_test_router(&dir)
            .0
            .oneshot(request)
            .await
            .expect("response");

        // Assert
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(json_body(response).await["error"], "payload_too_large");
    }

    #[tokio::test]
    async fn voice_route_processes_and_persists_turn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, app_state) = voice_test_router(&dir);
        let response = app
            .oneshot(
                Request::post("/api/voice/turn")
                    .header(header::AUTHORIZATION, "Bearer voice-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"text":"こんにちは","surface":"stackchan","session_key":"main","source":"stackchan-wake"}"#,
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(body["response"], "音声応答です");
        assert_eq!(body["surface_thread"], "stackchan:main");
        assert!(body["trace_id"].as_str().is_some_and(|id| !id.is_empty()));

        let config = test_config(dir.path().to_str().expect("state root"));
        let db = egopulse_storage::test_support::open_database(&config.db_path()).expect("db");
        let session = db
            .list_sessions()
            .expect("list sessions")
            .into_iter()
            .find(|session| {
                session.channel == "voice"
                    && session.surface_thread == "stackchan:main"
                    && session.agent_id == "default"
            })
            .expect("voice session");
        let messages = db.get_all_messages(session.chat_id).expect("load messages");
        assert_eq!(messages.len(), 2);

        let turns = app_state.runtime_status.recent_turns();
        let turn = turns.last().expect("voice turn status");
        assert_eq!(turn.channel, "voice");
        assert_eq!(turn.agent_id, "default");
        assert!(turn.ok);
    }

    /// Registers a non-secret Discord channel map entry so webhook target scope
    /// resolution can resolve `thread` to a configured channel.
    fn add_discord_channel(config: &mut Config, thread: u64) {
        config.channels.insert(
            ChannelName::new("discord"),
            ChannelConfig {
                discord_channels: Some(HashMap::from([(thread, DiscordChannelConfig::default())])),
                ..Default::default()
            },
        );
    }

    /// Registers a non-secret Telegram chat map entry so webhook target scope
    /// resolution can resolve `chat_id` to a configured chat.
    fn add_telegram_channel(config: &mut Config, chat_id: i64) {
        config.channels.insert(
            ChannelName::new("telegram"),
            ChannelConfig {
                telegram_channels: Some(HashMap::from([(chat_id, TelegramChatConfig::default())])),
                ..Default::default()
            },
        );
    }

    fn webhook_test_router_with_receivers(
        dir: &tempfile::TempDir,
        receivers: HashMap<WebhookReceiverId, WebhookReceiverConfig>,
    ) -> Router {
        let mut config = test_config(dir.path().to_str().expect("state root"));
        config
            .channels
            .get_mut("web")
            .expect("web config")
            .auth_token = Some(ResolvedValue::Literal("web-secret".to_string()));
        // Default receivers target discord:123 and telegram:-100; register both
        // channel maps so scope resolution succeeds instead of failing closed.
        add_discord_channel(&mut config, 123);
        add_telegram_channel(&mut config, -100);
        config.webhooks = WebhooksConfig { receivers };
        let mut registry = ChannelRegistry::new();
        registry.register(Arc::new(test_web_adapter()));
        registry.register(Arc::new(NoopChannelAdapter("discord")));
        registry.register(Arc::new(NoopChannelAdapter("telegram")));
        let state = build_state_with_config(config, None, None, None, Some(Arc::new(registry)));
        build_router(WebState {
            config_path: None,
            turn: Arc::new(state.clone()),
            mcp_manager: None,
            instance_lock_held: false,
            run_hub: RunHub::default(),
            active_ws_connections: Arc::new(AtomicUsize::new(0)),
            push: crate::web::push::test_transport(),
        })
    }

    fn default_webhook_receivers() -> HashMap<WebhookReceiverId, WebhookReceiverConfig> {
        HashMap::from([
            (
                WebhookReceiverId::new("egograph"),
                WebhookReceiverConfig {
                    token: Some(ResolvedValue::Literal("egograph-secret".to_string())),
                    file_token: None,
                    target: WebhookTargetConfig {
                        channel: ChannelName::new("discord"),
                        thread: "123".to_string(),
                        agent: Some(AgentId::new("default")),
                    },
                },
            ),
            (
                WebhookReceiverId::new("github"),
                WebhookReceiverConfig {
                    token: Some(ResolvedValue::Literal("github-secret".to_string())),
                    file_token: None,
                    target: WebhookTargetConfig {
                        channel: ChannelName::new("telegram"),
                        thread: "-100".to_string(),
                        agent: Some(AgentId::new("default")),
                    },
                },
            ),
        ])
    }

    fn webhook_test_router(dir: &tempfile::TempDir) -> Router {
        webhook_test_router_with_receivers(dir, default_webhook_receivers())
    }

    #[tokio::test]
    async fn webhook_route_accepts_only_matching_receiver_token() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app = webhook_test_router(&dir);

        let ok = app
            .clone()
            .oneshot(
                Request::post("/api/webhooks/egograph")
                    .header(header::AUTHORIZATION, "Bearer egograph-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(ok.status(), StatusCode::ACCEPTED);

        let other_receiver_token = app
            .clone()
            .oneshot(
                Request::post("/api/webhooks/egograph")
                    .header(header::AUTHORIZATION, "Bearer github-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(other_receiver_token.status(), StatusCode::UNAUTHORIZED);

        let web_token = app
            .clone()
            .oneshot(
                Request::post("/api/webhooks/egograph")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(web_token.status(), StatusCode::UNAUTHORIZED);

        let no_token = app
            .oneshot(
                Request::post("/api/webhooks/egograph")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(no_token.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn webhook_route_rejects_unknown_receiver() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app = webhook_test_router(&dir);

        let response = app
            .oneshot(
                Request::post("/api/webhooks/unknown")
                    .header(header::AUTHORIZATION, "Bearer anything")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn webhook_route_rejects_payload_over_fixed_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app = webhook_test_router(&dir);

        let oversized = "x".repeat(64 * 1024 + 1);
        let response = app
            .oneshot(
                Request::post("/api/webhooks/egograph")
                    .header(header::AUTHORIZATION, "Bearer egograph-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(oversized))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let body = json_body(response).await;
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"], "payload_too_large");
    }

    #[tokio::test]
    async fn webhook_route_reports_conflict_for_reused_event_id() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let app = webhook_test_router(&dir);
        let post = |payload: &'static str| {
            app.clone().oneshot(
                Request::post("/api/webhooks/egograph")
                    .header(header::AUTHORIZATION, "Bearer egograph-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload))
                    .expect("request"),
            )
        };
        let first = post(r#"{"event_id":"evt-1","value":1}"#)
            .await
            .expect("response");
        assert_eq!(first.status(), StatusCode::ACCEPTED);

        // Act
        let conflict = post(r#"{"event_id":"evt-1","value":2}"#)
            .await
            .expect("response");

        // Assert
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert_eq!(json_body(conflict).await["error"], "request_conflict");
    }

    #[tokio::test]
    async fn avatar_upload_limit_is_inclusive_and_reported_as_json() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = authenticated_web_test_router(&dir);
        let put = |bytes: usize| {
            app.clone().oneshot(
                Request::put("/api/agents/default/avatar")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .header(header::CONTENT_TYPE, "image/png")
                    .body(Body::from(vec![0u8; bytes]))
                    .expect("request"),
            )
        };

        // Act
        let at_limit = put(agents::MAX_AVATAR_BYTES).await.expect("response");
        let over_limit = put(agents::MAX_AVATAR_BYTES + 1).await.expect("response");
        let over_default_limit = put(2 * 1024 * 1024 + 1).await.expect("response");

        // Assert
        assert_eq!(at_limit.status(), StatusCode::OK);
        for response in [over_limit, over_default_limit] {
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
            let body = json_body(response).await;
            assert_eq!(body["ok"], false);
            assert_eq!(body["error"], "payload_too_large");
        }
    }

    #[tokio::test]
    async fn webhook_route_rejects_unregistered_or_voice_target_channel() {
        let dir = tempfile::tempdir().expect("tempdir");
        let receivers = HashMap::from([
            (
                WebhookReceiverId::new("bad-channel"),
                WebhookReceiverConfig {
                    token: Some(ResolvedValue::Literal("secret".to_string())),
                    file_token: None,
                    target: WebhookTargetConfig {
                        channel: ChannelName::new("missing"),
                        thread: "123".to_string(),
                        agent: Some(AgentId::new("default")),
                    },
                },
            ),
            (
                WebhookReceiverId::new("voice-target"),
                WebhookReceiverConfig {
                    token: Some(ResolvedValue::Literal("secret".to_string())),
                    file_token: None,
                    target: WebhookTargetConfig {
                        channel: ChannelName::new("voice"),
                        thread: "123".to_string(),
                        agent: Some(AgentId::new("default")),
                    },
                },
            ),
        ]);
        let app = webhook_test_router_with_receivers(&dir, receivers);

        let missing = app
            .clone()
            .oneshot(
                Request::post("/api/webhooks/bad-channel")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(missing.status(), StatusCode::BAD_REQUEST);

        let voice = app
            .oneshot(
                Request::post("/api/webhooks/voice-target")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(voice.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn webhook_route_rejects_missing_agent_and_blank_thread() {
        let dir = tempfile::tempdir().expect("tempdir");
        let receivers = HashMap::from([
            (
                WebhookReceiverId::new("bad-agent"),
                WebhookReceiverConfig {
                    token: Some(ResolvedValue::Literal("secret".to_string())),
                    file_token: None,
                    target: WebhookTargetConfig {
                        channel: ChannelName::new("discord"),
                        thread: "123".to_string(),
                        agent: Some(AgentId::new("nonexistent")),
                    },
                },
            ),
            (
                WebhookReceiverId::new("blank-thread"),
                WebhookReceiverConfig {
                    token: Some(ResolvedValue::Literal("secret".to_string())),
                    file_token: None,
                    target: WebhookTargetConfig {
                        channel: ChannelName::new("discord"),
                        thread: "   ".to_string(),
                        agent: Some(AgentId::new("default")),
                    },
                },
            ),
        ]);
        let app = webhook_test_router_with_receivers(&dir, receivers);

        let bad_agent = app
            .clone()
            .oneshot(
                Request::post("/api/webhooks/bad-agent")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(bad_agent.status(), StatusCode::BAD_REQUEST);

        let blank_thread = app
            .oneshot(
                Request::post("/api/webhooks/blank-thread")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(blank_thread.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn webhook_route_accepts_and_enqueues_turn_without_waiting_for_completion() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = test_config(dir.path().to_str().expect("state root"));
        config
            .channels
            .get_mut("web")
            .expect("web config")
            .auth_token = Some(ResolvedValue::Literal("web-secret".to_string()));
        add_discord_channel(&mut config, 123456789);
        config.webhooks = WebhooksConfig {
            receivers: HashMap::from([(
                WebhookReceiverId::new("egograph"),
                WebhookReceiverConfig {
                    token: Some(ResolvedValue::Literal("egograph-secret".to_string())),
                    file_token: None,
                    target: WebhookTargetConfig {
                        channel: ChannelName::new("discord"),
                        thread: "123456789".to_string(),
                        agent: Some(AgentId::new("default")),
                    },
                },
            )]),
        };
        let mut registry = ChannelRegistry::new();
        registry.register(Arc::new(test_web_adapter()));
        registry.register(Arc::new(NoopChannelAdapter("discord")));
        let provider = FakeProvider {
            responses: std::sync::Mutex::new(vec![MessagesResponse {
                content: "Pipeline failure investigated.".to_string(),
                reasoning_content: None,
                tool_calls: vec![],
                usage: None,
            }]),
        };
        let app_state = Arc::new(build_state_with_config(
            config,
            Some(Arc::new(provider)),
            None,
            None,
            Some(Arc::new(registry)),
        ));
        let app = build_router(WebState {
            config_path: None,
            turn: Arc::clone(&app_state),
            mcp_manager: None,
            instance_lock_held: false,
            run_hub: RunHub::default(),
            active_ws_connections: Arc::new(AtomicUsize::new(0)),
            push: crate::web::push::test_transport(),
        });

        let payload = serde_json::json!({
            "source": "urn:egograph:pipelines",
            "type": "egograph.pipelines.workflow_failed",
            "data": {
                "workflow_id": "test_workflow",
                "run_id": "test_run",
                "error_message": "test error"
            }
        });
        let response = app
            .oneshot(
                Request::post("/api/webhooks/egograph")
                    .header(header::AUTHORIZATION, "Bearer egograph-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload.to_string()))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let turns = app_state.runtime_status.recent_turns();
            if turns.iter().any(|t| t.channel == "discord" && t.ok) {
                break;
            }
            if std::time::Instant::now() > deadline {
                panic!("webhook turn was not enqueued within 5 seconds");
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn webhook_route_is_not_protected_by_web_api_auth_middleware() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app = webhook_test_router(&dir);

        let response = app
            .oneshot(
                Request::post("/api/webhooks/egograph")
                    .header(header::AUTHORIZATION, "Bearer egograph-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_ne!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "webhook route must not be gated by web API auth middleware"
        );
    }

    #[tokio::test]
    async fn webhook_turn_persists_to_target_session_without_channel_log_message() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = test_config(dir.path().to_str().expect("state root"));
        config
            .channels
            .get_mut("web")
            .expect("web config")
            .auth_token = Some(ResolvedValue::Literal("web-secret".to_string()));
        add_discord_channel(&mut config, 999888777);
        config.webhooks = WebhooksConfig {
            receivers: HashMap::from([(
                WebhookReceiverId::new("egograph"),
                WebhookReceiverConfig {
                    token: Some(ResolvedValue::Literal("egograph-secret".to_string())),
                    file_token: None,
                    target: WebhookTargetConfig {
                        channel: ChannelName::new("discord"),
                        thread: "999888777".to_string(),
                        agent: Some(AgentId::new("default")),
                    },
                },
            )]),
        };
        let mut registry = ChannelRegistry::new();
        registry.register(Arc::new(test_web_adapter()));
        registry.register(Arc::new(NoopChannelAdapter("discord")));
        let provider = FakeProvider {
            responses: std::sync::Mutex::new(vec![MessagesResponse {
                content: "Investigated.".to_string(),
                reasoning_content: None,
                tool_calls: vec![],
                usage: None,
            }]),
        };
        let app_state = Arc::new(build_state_with_config(
            config,
            Some(Arc::new(provider)),
            None,
            None,
            Some(Arc::new(registry)),
        ));
        let app = build_router(WebState {
            config_path: None,
            turn: Arc::clone(&app_state),
            mcp_manager: None,
            instance_lock_held: false,
            run_hub: RunHub::default(),
            active_ws_connections: Arc::new(AtomicUsize::new(0)),
            push: crate::web::push::test_transport(),
        });

        let payload = serde_json::json!({
            "source": "urn:egograph:pipelines",
            "type": "egograph.pipelines.workflow_failed",
            "data": { "workflow_id": "wf", "error_message": "err" }
        });
        let response = app
            .oneshot(
                Request::post("/api/webhooks/egograph")
                    .header(header::AUTHORIZATION, "Bearer egograph-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload.to_string()))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let turns = app_state.runtime_status.recent_turns();
            if turns.iter().any(|t| t.channel == "discord" && t.ok) {
                break;
            }
            if std::time::Instant::now() > deadline {
                panic!("webhook turn was not enqueued within 5 seconds");
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        let sessions = app_state.db.list_sessions().expect("list sessions");
        let session = sessions
            .iter()
            .find(|s| s.channel == "discord" && s.surface_thread == "999888777")
            .expect("target session");
        let messages = app_state
            .db
            .get_all_messages(session.chat_id)
            .expect("messages");
        assert_eq!(messages.len(), 2);
        assert!(
            messages[0]
                .content
                .contains("External webhook event from egograph.")
        );
        assert_eq!(messages[1].content, "Investigated.");
    }

    #[tokio::test]
    async fn webhook_route_rejects_unresolvable_scope_without_enqueuing_turn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = test_config(dir.path().to_str().expect("state root"));
        config
            .channels
            .get_mut("web")
            .expect("web config")
            .auth_token = Some(ResolvedValue::Literal("web-secret".to_string()));
        // Discord channel 123 is registered, but the receiver targets 999 which
        // is not configured, so scope resolution must fail closed.
        add_discord_channel(&mut config, 123);
        config.webhooks = WebhooksConfig {
            receivers: HashMap::from([(
                WebhookReceiverId::new("egograph"),
                WebhookReceiverConfig {
                    token: Some(ResolvedValue::Literal("egograph-secret".to_string())),
                    file_token: None,
                    target: WebhookTargetConfig {
                        channel: ChannelName::new("discord"),
                        thread: "999".to_string(),
                        agent: Some(AgentId::new("default")),
                    },
                },
            )]),
        };
        let mut registry = ChannelRegistry::new();
        registry.register(Arc::new(test_web_adapter()));
        registry.register(Arc::new(NoopChannelAdapter("discord")));
        let app_state = Arc::new(build_state_with_config(
            config,
            None,
            None,
            None,
            Some(Arc::new(registry)),
        ));
        let app = build_router(WebState {
            config_path: None,
            turn: Arc::clone(&app_state),
            mcp_manager: None,
            instance_lock_held: false,
            run_hub: RunHub::default(),
            active_ws_connections: Arc::new(AtomicUsize::new(0)),
            push: crate::web::push::test_transport(),
        });

        let response = app
            .oneshot(
                Request::post("/api/webhooks/egograph")
                    .header(header::AUTHORIZATION, "Bearer egograph-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .expect("request"),
            )
            .await
            .expect("response");

        // The only path to 202 ACCEPTED is through `submit_agent_turn`; any other
        // status proves the turn was never enqueued.
        assert_ne!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = to_bytes(response.into_body(), 1024)
            .await
            .expect("response body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(body["error"], "invalid_target_scope");
    }

    /// LLM provider that blocks forever on each call, keeping the started turn
    /// busy so the per-session queue can be filled deterministically.
    struct BlockingProvider {
        entered: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl egopulse_runtime::llm::LlmProvider for BlockingProvider {
        async fn send_message(
            &self,
            _system: &str,
            _messages: Arc<Vec<egopulse_core::messages::Message>>,
            _tools: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
        ) -> Result<egopulse_runtime::llm::MessagesResponse, egopulse_core::error::LlmError>
        {
            // Signal that a turn has reached the provider (i.e. it is actively
            // executing and holding the session slot, not queued).
            self.entered
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::pending::<()>().await;
            unreachable!()
        }

        async fn send_message_streaming(
            &self,
            system: &str,
            messages: Arc<Vec<egopulse_core::messages::Message>>,
            tools: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
            _on_delta: &(dyn Fn(String) + Send + Sync),
        ) -> Result<egopulse_runtime::llm::MessagesResponse, egopulse_core::error::LlmError>
        {
            self.send_message(system, messages, tools).await
        }

        fn provider_name(&self) -> &str {
            "test"
        }

        fn model_name(&self) -> &str {
            "test-model"
        }
    }

    #[tokio::test]
    async fn webhook_route_rejects_past_durable_pending_capacity() {
        // Acceptance contract: durable-pending capacity (turn_runs in
        // accepted/input_committed) is enforced atomically with the accept
        // INSERT, in the same transaction. A request that would exceed the
        // per-session durable limit is rejected with 429 and leaves NO runnable
        // row behind. In-memory scheduler pressure after a successful commit is
        // a separate concern (a 202-deferred wait for the dispatcher); this test
        // exercises the durable cap, not post-commit deferral.
        let provider_entered = Arc::new(AtomicUsize::new(0));
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = test_config(dir.path().to_str().expect("state root"));
        config
            .channels
            .get_mut("web")
            .expect("web config")
            .auth_token = Some(ResolvedValue::Literal("web-secret".to_string()));
        add_discord_channel(&mut config, 123);
        config.webhooks = WebhooksConfig {
            receivers: HashMap::from([(
                WebhookReceiverId::new("egograph"),
                WebhookReceiverConfig {
                    token: Some(ResolvedValue::Literal("egograph-secret".to_string())),
                    file_token: None,
                    target: WebhookTargetConfig {
                        channel: ChannelName::new("discord"),
                        thread: "123".to_string(),
                        agent: Some(AgentId::new("default")),
                    },
                },
            )]),
        };
        let mut registry = ChannelRegistry::new();
        registry.register(Arc::new(test_web_adapter()));
        registry.register(Arc::new(NoopChannelAdapter("discord")));
        let app_state = Arc::new(build_state_with_config(
            config,
            Some(Arc::new(BlockingProvider {
                entered: Arc::clone(&provider_entered),
            })),
            None,
            None,
            Some(Arc::new(registry)),
        ));
        let app = build_router(WebState {
            config_path: None,
            turn: Arc::clone(&app_state),
            mcp_manager: None,
            instance_lock_held: false,
            run_hub: RunHub::default(),
            active_ws_connections: Arc::new(AtomicUsize::new(0)),
            push: crate::web::push::test_transport(),
        });

        // Each post carries a distinct `event_id` so it is a distinct message
        // (not a duplicate delivery).
        let post = |event_id: u64| {
            app.clone().oneshot(
                Request::post("/api/webhooks/egograph")
                    .header(header::AUTHORIZATION, "Bearer egograph-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(format!("{{\"event_id\":{event_id}}}")))
                    .expect("request"),
            )
        };

        // First request starts the turn; the blocking provider keeps it busy so
        // it stays the active (non-pending) turn holding the session slot.
        let started = post(0).await.expect("response");
        assert_eq!(started.status(), StatusCode::ACCEPTED);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while provider_entered.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            if std::time::Instant::now() > deadline {
                panic!("blocking provider was not entered within 5 seconds");
            }
            tokio::task::yield_now().await;
        }

        // Fill the per-session durable-pending queue up to the limit; each is
        // accepted (202).
        for i in 1..=egopulse_core::turn_contract::MAX_QUEUED_TURNS_PER_SESSION {
            let resp = post(i as u64).await.expect("response");
            assert_eq!(resp.status(), StatusCode::ACCEPTED);
        }

        // The next distinct request exceeds the per-session durable-pending
        // limit and is rejected with 429 (no runnable row left behind).
        let pending_before = app_state
            .db
            .count_durable_pending()
            .expect("count durable pending before rejected request");
        let beyond = post(9999).await.expect("response");
        assert_eq!(beyond.status(), StatusCode::TOO_MANY_REQUESTS);
        let pending_after = app_state
            .db
            .count_durable_pending()
            .expect("count durable pending after rejected request");
        assert_eq!(
            pending_before, pending_after,
            "rejected capacity request must not insert a durable-pending row"
        );
    }

    #[tokio::test]
    async fn webhook_route_returns_429_when_tracker_full() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = test_config(dir.path().to_str().expect("state root"));
        config
            .channels
            .get_mut("web")
            .expect("web config")
            .auth_token = Some(ResolvedValue::Literal("web-secret".to_string()));
        add_discord_channel(&mut config, 123);
        config.webhooks = WebhooksConfig {
            receivers: HashMap::from([(
                WebhookReceiverId::new("egograph"),
                WebhookReceiverConfig {
                    token: Some(ResolvedValue::Literal("egograph-secret".to_string())),
                    file_token: None,
                    target: WebhookTargetConfig {
                        channel: ChannelName::new("discord"),
                        thread: "123".to_string(),
                        agent: Some(AgentId::new("default")),
                    },
                },
            )]),
        };
        let mut registry = ChannelRegistry::new();
        registry.register(Arc::new(test_web_adapter()));
        registry.register(Arc::new(NoopChannelAdapter("discord")));
        let app_state = Arc::new(build_state_with_config(
            config,
            None,
            None,
            None,
            Some(Arc::new(registry)),
        ));
        let app = build_router(WebState {
            config_path: None,
            turn: Arc::clone(&app_state),
            mcp_manager: None,
            instance_lock_held: false,
            run_hub: RunHub::default(),
            active_ws_connections: Arc::new(AtomicUsize::new(0)),
            push: crate::web::push::test_transport(),
        });

        // Fill the origin tracker to capacity with distinct origins. No turns
        // are executed; this only occupies tracker capacity so the next fresh
        // origin must be refused at acceptance rather than accepted and later
        // dropped.
        for i in 0..egopulse_core::turn_contract::MAX_TRACKED_ORIGINS {
            app_state
                .turn_tracker
                .reserve(&format!("fill-{i}"))
                .expect("reserve distinct origin");
        }

        // The webhook handler generates a fresh origin id per request, so it
        // collides with the full tracker and must be rejected before `202
        // Accepted` is returned.
        let rejected = app
            .clone()
            .oneshot(
                Request::post("/api/webhooks/egograph")
                    .header(header::AUTHORIZATION, "Bearer egograph-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_ne!(rejected.status(), StatusCode::ACCEPTED);
        assert_eq!(rejected.status(), StatusCode::TOO_MANY_REQUESTS);
        let bytes = to_bytes(rejected.into_body(), 1024)
            .await
            .expect("response body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(body["error"], "tracker_full");

        // No agent turn was started: the rejection happened before the
        // scheduler was ever touched.
        assert_eq!(app_state.active_turns.total_active(), 0);
    }
}

#[cfg(test)]
mod web_adapter_attachment_tests {
    use super::*;

    #[tokio::test]
    async fn web_adapter_delegates_attachment_storage() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let attachments_dir = dir.path().join("attachments");
        let adapter = WebAdapter::new(attachments_dir.clone());
        let source = dir.path().join("reply.mp3");
        std::fs::write(&source, b"audio").expect("source");
        let attachment = PreparedAttachment::new(source, b"audio".to_vec());

        // Act
        let info = adapter
            .send_attachment("web:test", Some("caption"), &attachment)
            .await
            .expect("send")
            .expect("receipt");

        // Assert
        assert!(info.id.ends_with(".mp3"), "{info:?}");
        assert_eq!(info.filename, "reply.mp3");
        assert!(attachments_dir.join(&info.id).exists());
    }
}

#[cfg(test)]
mod attachment_api_tests {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode, header};
    use egopulse_runtime::turn::TurnContext;
    use tower::ServiceExt;

    use super::*;
    use egopulse_core::config::secret_ref::ResolvedValue;
    use egopulse_core::test_support::test_config;
    use egopulse_runtime::test_support::build_state_with_config;

    const ATTACHMENT_ID: &str = "00000000-0000-4000-8000-000000000000.mp3";

    fn test_router(dir: &tempfile::TempDir) -> (Router, Arc<TurnContext>) {
        let mut config = test_config(dir.path().to_str().expect("state root"));
        config
            .channels
            .get_mut("web")
            .expect("web config")
            .auth_token = Some(ResolvedValue::Literal("web-secret".to_string()));
        let app_state = Arc::new(build_state_with_config(config, None, None, None, None));
        let router = build_router(WebState {
            config_path: None,
            turn: Arc::clone(&app_state),
            mcp_manager: None,
            instance_lock_held: false,
            run_hub: RunHub::default(),
            active_ws_connections: Arc::new(AtomicUsize::new(0)),
            push: crate::web::push::test_transport(),
        });
        (router, app_state)
    }

    fn write_attachment(state: &TurnContext, id: &str, bytes: &[u8]) {
        let dir = state.config.attachments_dir();
        std::fs::create_dir_all(&dir).expect("attachments dir");
        std::fs::write(dir.join(id), bytes).expect("attachment file");
    }

    async fn get(router: Router, id: &str, authorized: bool) -> axum::response::Response {
        let mut request = Request::get(format!("/api/attachments/{id}"));
        if authorized {
            request = request.header(header::AUTHORIZATION, "Bearer web-secret");
        }
        router
            .oneshot(request.body(Body::empty()).expect("request"))
            .await
            .expect("response")
    }

    #[tokio::test]
    async fn attachment_endpoint_serves_audio_inline() {
        // Arrange: store through the real Web storage path so the id and
        // extension the endpoint receives are the ones production produces.
        let dir = tempfile::tempdir().expect("tempdir");
        let (router, state) = test_router(&dir);
        let source = dir.path().join("reply.mp3");
        std::fs::write(&source, b"audio-bytes").expect("source");
        let attachment = PreparedAttachment::new(source, b"audio-bytes".to_vec());
        let info =
            super::attachments::store_attachment(&state.config.attachments_dir(), &attachment)
                .await
                .expect("store attachment");

        // Act
        let response = get(router, &info.id, true).await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        assert_eq!(headers[header::CONTENT_TYPE], "audio/mpeg");
        assert_eq!(
            headers[header::CONTENT_DISPOSITION],
            format!("inline; filename=\"{}\"", info.id)
        );
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert_eq!(headers[header::CONTENT_LENGTH], "11");
        assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        assert_eq!(&body[..], b"audio-bytes");
    }

    #[tokio::test]
    async fn attachment_endpoint_downloads_non_audio() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (router, state) = test_router(&dir);
        let id = "00000000-0000-4000-8000-000000000001.bin";
        write_attachment(&state, id, b"opaque");

        // Act
        let response = get(router, id, true).await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/octet-stream"
        );
        assert_eq!(
            response.headers()[header::CONTENT_DISPOSITION],
            format!("attachment; filename=\"{id}\"")
        );
    }

    #[tokio::test]
    async fn attachment_endpoint_returns_404_for_invalid_or_missing_ids() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (router, _state) = test_router(&dir);

        // Act
        let missing = get(
            router.clone(),
            "00000000-0000-4000-8000-000000000002.mp3",
            true,
        )
        .await;
        let malformed = get(router, "not-an-id.mp3", true).await;

        // Assert
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(malformed.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn attachment_endpoint_requires_authentication() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (router, state) = test_router(&dir);
        write_attachment(&state, ATTACHMENT_ID, b"audio-bytes");

        // Act
        let response = get(router, ATTACHMENT_ID, false).await;

        // Assert
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
}
