//! Composition root: wires the runtime together and keeps it running.

mod config_reload;
mod supervisor;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use egopulse_channels::ChannelRegistry;
use egopulse_channels::voice::VoiceAdapter;
use egopulse_channels::web::{self, WebAdapter};
use egopulse_core::assets::AssetStore;
use egopulse_core::builtin_skills::expand_builtin_skills;
#[cfg(any(feature = "channel-discord", feature = "channel-telegram"))]
use egopulse_core::config::BotId;
use egopulse_core::config::{Config, ConfigManager};
use egopulse_core::conversation::{ConversationEventBus, NotificationEventBus};
use egopulse_core::error::{ChannelError, EgoPulseError};
use egopulse_core::observability::metrics;
use egopulse_core::observability::status::{ChannelState, RuntimeStatus};
use egopulse_core::ports::channel::ChannelDirectory;
use egopulse_core::ports::{CalibrationObservation, TurnSupervisor};
use egopulse_core::skills::SkillManager;
use egopulse_core::turn_contract::{RejectReason, ScheduledTurn, SubmitOutcome, TurnSubmitter};
use egopulse_runtime::agent_loop::prompt::SoulAgentsLoader;
use egopulse_runtime::llm::calibration::{CalibrationKey, UsageCalibrator};
use egopulse_runtime::llm::{PROVIDER_CACHE_CAP, ProviderCache};
use egopulse_runtime::speech::SpeechService;
use egopulse_runtime::tools::mcp::{self, McpManager};
use egopulse_runtime::tools::{
    AgentSendTool, BashSandbox, MemoryRecallTool, ProtectedPaths, PulseTool, RuntimePathPolicy,
    SendAttachmentTool, SpeakTool, ToolRegistry,
};
use egopulse_runtime::turn::{
    ActiveTurnTracker, TurnContext, TurnObserverRegistry, TurnScheduler, TurnTracker, dispatch,
};
use egopulse_runtime::{backup_scheduler, local_api, pulse, sleep};
use egopulse_storage::memory::MemoryLoader;
use egopulse_storage::storage::{BackupSettings, Database, call_blocking};
#[cfg(any(feature = "channel-discord", feature = "channel-telegram"))]
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use self::supervisor::{InstanceGuard, RuntimeSupervisor, TaskKind};

type SharedMcpManager = Arc<McpManager>;

/// Everything a running EgoPulse process owns.
pub(crate) struct AppState {
    /// Dependencies shared with turns, channels, and schedulers.
    pub(crate) turn: Arc<TurnContext>,
    supervisor: Arc<RuntimeSupervisor>,
    /// Absent when the process executes no agent tools.
    mcp_manager: Option<SharedMcpManager>,
}

// ---------------------------------------------------------------------------
// Composition
// ---------------------------------------------------------------------------

impl AppState {
    /// Builds the full runtime: recovers interrupted work, then starts turn
    /// dispatch and MCP reconnection.
    ///
    /// # Errors
    ///
    /// Returns [`EgoPulseError::RuntimeAlreadyRunning`] when another process
    /// holds the state root, and other errors when storage, MCP configuration,
    /// or recovery fails.
    pub(crate) async fn build(
        config: Config,
        config_path: Option<PathBuf>,
    ) -> Result<Self, EgoPulseError> {
        metrics::init_metrics();
        let foundation = Foundation::open(config, config_path)?;
        if let Err(error) = foundation.soul_agents.provision_default_soul() {
            warn!(%error, "failed to provision default SOUL.md");
        }

        let workspace_dir = foundation.config.workspace_dir()?;
        let mcp = McpManager::new(&workspace_dir, foundation.config_manager.dotenv()).await?;
        let mcp_secrets = mcp.secrets();
        let mcp_manager = Arc::new(mcp);
        warn_unknown_agent_mcp_servers(&foundation.config, &workspace_dir);

        let channels: Arc<dyn ChannelDirectory> =
            Arc::new(build_channel_registry(&foundation.config_manager));
        let state = foundation.into_state(
            Arc::clone(&channels),
            Some(Arc::clone(&mcp_manager)),
            |foundation, turn| {
                let mut tools = foundation.base_tools();
                tools.set_mcp_manager(mcp_manager, mcp_secrets);
                foundation.register_runtime_tools(&mut tools, &workspace_dir, channels, turn);
                tools
            },
        );

        state.recover().await?;
        state.spawn_turn_dispatcher();
        state.spawn_mcp_reconnect(workspace_dir);
        Ok(state)
    }

    /// Builds the state for a manual sleep batch, which uses neither channels
    /// nor agent tools and therefore connects no MCP server.
    ///
    /// # Errors
    ///
    /// Fails like [`Self::build`], except that MCP is not involved.
    pub(crate) fn build_for_sleep(
        config: Config,
        config_path: Option<PathBuf>,
    ) -> Result<Self, EgoPulseError> {
        let state = Foundation::open(config, config_path)?.into_state(
            Arc::new(ChannelRegistry::new()),
            None,
            |foundation, _| foundation.base_tools(),
        );
        sleep::recover_memory_publication(&state.turn)?;
        Ok(state)
    }
}

/// Dependencies every process opens the same way, whatever it goes on to do.
struct Foundation {
    config: Config,
    config_path: Option<PathBuf>,
    config_manager: Arc<ConfigManager>,
    runtime_status: Arc<RuntimeStatus>,
    supervisor: Arc<RuntimeSupervisor>,
    db: Arc<Database>,
    secret_db: Option<Arc<Database>>,
    assets: Arc<AssetStore>,
    speech: Arc<SpeechService>,
    skills: Arc<SkillManager>,
    soul_agents: Arc<SoulAgentsLoader>,
    memory_loader: Arc<MemoryLoader>,
}

impl Foundation {
    fn open(config: Config, config_path: Option<PathBuf>) -> Result<Self, EgoPulseError> {
        // Lock before touching storage, so a rejected process has no side effects.
        let instance_guard = InstanceGuard::acquire(Path::new(&config.state_root))?;
        metrics::set_instance_lock_held(true);
        let runtime_status = Arc::new(RuntimeStatus::new());
        let supervisor = RuntimeSupervisor::new(Arc::clone(&runtime_status), instance_guard);

        let backup = BackupSettings {
            enabled: config.db.backup.enabled,
            dest_dir: config.backup_dir(),
            max_generations: config.db.backup.max_generations,
            tz: config.timezone.clone(),
            now: chrono::Utc::now(),
        };
        let db = Database::new_with_backup(&config.db_path(), &backup)?;
        let secret_db = config
            .needs_secret_db()
            .then(|| Database::new_secret_with_backup(&config.secret_db_path(), &backup))
            .transpose()?;

        if let Err(error) = expand_builtin_skills(Path::new(&config.state_root)) {
            warn!(%error, "failed to expand built-in skills");
        }
        let skills = SkillManager::from_dirs(config.user_skills_dir()?, config.skills_dir()?);

        let config_manager = Arc::new(ConfigManager::new(config.clone(), config_path.as_deref()));
        let assets = Arc::new(AssetStore::new(&config.assets_dir())?);
        let speech = Arc::new(SpeechService::new(
            Arc::clone(&config_manager),
            Arc::clone(&assets),
        ));
        Ok(Self {
            config_manager,
            runtime_status,
            supervisor: Arc::new(supervisor),
            db: Arc::new(db),
            secret_db: secret_db.map(Arc::new),
            assets,
            speech,
            skills: Arc::new(skills),
            soul_agents: Arc::new(SoulAgentsLoader::new(&config)),
            memory_loader: Arc::new(MemoryLoader::new(config.agents_dir())),
            config,
            config_path,
        })
    }

    /// Completes the state. `build_tools` receives a weak handle to the context
    /// under construction, for tools that submit turns back to it.
    fn into_state(
        self,
        channels: Arc<dyn ChannelDirectory>,
        mcp_manager: Option<SharedMcpManager>,
        build_tools: impl FnOnce(&Self, Weak<TurnContext>) -> ToolRegistry,
    ) -> AppState {
        let supervisor = Arc::clone(&self.supervisor);
        let turn = Arc::new_cyclic(|turn| TurnContext {
            tools: Arc::new(build_tools(&self, Weak::clone(turn))),
            db: self.db,
            secret_db: self.secret_db,
            config: self.config,
            config_manager: self.config_manager,
            config_path: self.config_path,
            llm_override: None,
            llm_cache: Arc::new(Mutex::new(ProviderCache::new(PROVIDER_CACHE_CAP))),
            skills: self.skills,
            soul_agents: self.soul_agents,
            memory_loader: self.memory_loader,
            assets: self.assets,
            speech: self.speech,
            usage_calibrator: Arc::new(UsageCalibrator::new()),
            active_turns: Arc::new(ActiveTurnTracker::new()),
            conversation_events: Arc::new(ConversationEventBus::default()),
            notification_events: Arc::new(NotificationEventBus::default()),
            turn_scheduler: Arc::new(TurnScheduler::new()),
            dispatcher_wake: Arc::new(tokio::sync::Notify::new()),
            turn_tracker: Arc::new(TurnTracker::new()),
            turn_observers: Arc::new(TurnObserverRegistry::new()),
            runtime_status: self.runtime_status,
            channels,
            supervisor: self.supervisor,
        });
        AppState {
            turn,
            supervisor,
            mcp_manager,
        }
    }

    fn base_tools(&self) -> ToolRegistry {
        let dotenv = self.config_manager.dotenv();
        let bash_sandbox = BashSandbox::detect(ProtectedPaths {
            runtime_dir: self.config.runtime_dir(),
            secrets_file: dotenv.path().map(Path::to_path_buf),
        });
        let mut tools =
            ToolRegistry::new(&self.config, Arc::clone(&self.skills), dotenv, bash_sandbox);
        tools.set_config_manager(Arc::clone(&self.config_manager));
        tools
    }

    /// Registers the tools that reach beyond the workspace into the runtime.
    fn register_runtime_tools(
        &self,
        tools: &mut ToolRegistry,
        workspace_dir: &Path,
        channels: Arc<dyn ChannelDirectory>,
        turn: Weak<TurnContext>,
    ) {
        let path_policy = RuntimePathPolicy::new(
            self.config.runtime_dir(),
            self.config.agents_dir(),
            workspace_dir.to_path_buf(),
        );
        tools.register_tool(Box::new(SendAttachmentTool::new(
            workspace_dir.to_path_buf(),
            path_policy,
            Arc::clone(&channels),
            Arc::clone(&self.db),
            self.secret_db.clone(),
        )));
        tools.register_tool(Box::new(SpeakTool::new(
            Arc::clone(&self.config_manager),
            Arc::clone(&self.speech),
            Arc::clone(&channels),
            Arc::clone(&self.db),
            self.secret_db.clone(),
        )));
        tools.register_tool(Box::new(AgentSendTool::new_with_manager(
            Arc::clone(&self.db),
            self.secret_db.clone(),
            channels,
            Arc::new(TurnIntake(turn)),
            Arc::clone(&self.config_manager),
        )));
        tools.register_tool(Box::new(PulseTool::new(
            Arc::clone(&self.config_manager),
            Arc::clone(&self.db),
        )));
        tools.register_tool(Box::new(MemoryRecallTool::new(
            Arc::clone(&self.config_manager),
            Arc::clone(&self.db),
            self.secret_db.clone(),
        )));
    }
}

/// Lets tools submit turns to the runtime that owns them.
///
/// The reference is weak because the context owns the tool registry.
struct TurnIntake(Weak<TurnContext>);

#[async_trait::async_trait]
impl TurnSubmitter for TurnIntake {
    async fn submit_turn(&self, turn: ScheduledTurn) -> SubmitOutcome {
        match self.0.upgrade() {
            Some(context) => dispatch::submit_scheduled_turn(&context, turn).await,
            None => SubmitOutcome::Rejected(RejectReason::Internal),
        }
    }
}

/// Logs `agents.<id>.mcp_servers` entries that match no configured server.
///
/// A typo would otherwise silently remove tools from an agent. It is only a
/// warning because MCP configuration problems are never fatal.
fn warn_unknown_agent_mcp_servers(config: &Config, workspace_dir: &Path) {
    let known: HashSet<String> = match mcp::configured_server_definitions(workspace_dir) {
        Ok(definitions) => definitions.into_iter().map(|(name, _)| name).collect(),
        Err(error) => {
            warn!(%error, "failed to read MCP server definitions for allowlist validation");
            return;
        }
    };
    for (agent_id, server) in unknown_mcp_servers(config, &known) {
        warn!(
            agent_id,
            server,
            ?known,
            "agent references an unknown MCP server"
        );
    }
}

/// Returns the sorted `(agent_id, server)` pairs whose server is not in `known`.
fn unknown_mcp_servers<'a>(config: &'a Config, known: &HashSet<String>) -> Vec<(&'a str, &'a str)> {
    let mut unknown: Vec<_> = config
        .agents
        .iter()
        .flat_map(|(agent_id, agent)| {
            let servers = agent.mcp_servers.iter().flatten();
            servers.map(|server| (agent_id.as_str(), server.as_str()))
        })
        .filter(|(_, server)| !known.contains(*server))
        .collect();
    unknown.sort_unstable();
    unknown.dedup();
    unknown
}

// ---------------------------------------------------------------------------
// Startup recovery
// ---------------------------------------------------------------------------

impl AppState {
    async fn recover(&self) -> Result<(), EgoPulseError> {
        warm_up_calibrator(&self.turn).await;
        dispatch::recover_durable_state(&self.turn).await?;
        dispatch::rehydrate_origin_tracker(&self.turn)?;
        sleep::recover_memory_publication(&self.turn)
    }
}

/// Replays recent usage observations so learned factors survive restarts.
///
/// A database that cannot be read is skipped; its keys start from the default
/// factor.
async fn warm_up_calibrator(turn: &TurnContext) {
    const LIMIT_PER_KEY: usize = 30;

    let mut observations = Vec::new();
    for (scope, db) in turn.scoped_databases() {
        match call_blocking(db, |db| db.load_calibration_observations(LIMIT_PER_KEY)).await {
            Ok(loaded) => observations.extend(loaded),
            Err(error) => warn!(%scope, %error, "calibration load failed; using defaults"),
        }
    }
    let observations = newest_per_key(observations, LIMIT_PER_KEY);
    turn.usage_calibrator.replay(&observations).await;
}

/// Keeps the newest `limit` observations of each key, oldest first.
///
/// Each database applies the limit on its own, so a key present in both can
/// exceed it once merged.
fn newest_per_key(
    mut observations: Vec<CalibrationObservation>,
    limit: usize,
) -> Vec<CalibrationObservation> {
    let mut kept: HashMap<CalibrationKey, usize> = HashMap::new();
    observations.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    observations.retain(|observation| {
        let key = CalibrationKey {
            provider: observation.provider.clone(),
            model: observation.model.clone(),
            request_kind: observation.request_kind.clone(),
            has_tools: observation.has_tools,
        };
        let count = kept.entry(key).or_default();
        *count += 1;
        *count <= limit
    });
    observations.reverse();
    observations
}

// ---------------------------------------------------------------------------
// Serving and shutdown
// ---------------------------------------------------------------------------

impl AppState {
    /// Starts every enabled channel and scheduler, then serves until SIGINT,
    /// SIGTERM, or the exit of a critical task.
    ///
    /// # Errors
    ///
    /// Returns an error when the local API socket cannot be bound or when a
    /// critical task exits. A shutdown signal is a successful end.
    pub(crate) async fn serve(&self) -> Result<(), EgoPulseError> {
        self.spawn_channels()?;
        self.spawn_config_reload();
        self.reap_orphaned_pulse_runs().await;
        self.spawn_schedulers();
        self.supervise().await
    }

    /// Channels never listen for OS signals themselves, so their exit during
    /// shutdown is never mistaken for a failure.
    async fn supervise(&self) -> Result<(), EgoPulseError> {
        const POLL_INTERVAL: Duration = Duration::from_millis(500);

        self.supervisor.start_accepting();
        info!("Runtime active; waiting for a shutdown signal or channel failure");
        let shutdown_signal = os_shutdown_signal();
        tokio::pin!(shutdown_signal);

        loop {
            if let Some(exit) = self.supervisor.reap_critical_exit() {
                let summary = exit.to_string();
                self.turn
                    .runtime_status
                    .record_critical_task_failure(&summary);
                warn!(%summary, "critical task exited; initiating shutdown");
                self.shutdown().await;
                let detail = format!("critical task '{}' exited unexpectedly", exit.name());
                return Err(ChannelError::SendFailed(detail).into());
            }

            tokio::select! {
                () = &mut shutdown_signal => {
                    info!("shutdown signal received");
                    self.shutdown().await;
                    return Ok(());
                }
                () = tokio::time::sleep(POLL_INTERVAL) => {}
            }
        }
    }

    /// MCP servers close last because draining turns may still call their tools.
    async fn shutdown(&self) {
        self.supervisor.shutdown().await;
        self.turn.speech.shutdown().await;
        if let Some(mcp_manager) = &self.mcp_manager {
            mcp_manager.shutdown().await;
        }
    }
}

/// Resolves on SIGINT (Ctrl-C) or SIGTERM (`systemctl stop`).
async fn os_shutdown_signal() {
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                tracing::error!(%error, "failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = terminate => {}
    }
}

// ---------------------------------------------------------------------------
// Channels
// ---------------------------------------------------------------------------

fn build_channel_registry(config_manager: &Arc<ConfigManager>) -> ChannelRegistry {
    let snapshot = config_manager.current_blocking();
    let config = &snapshot.config;
    let mut channels = ChannelRegistry::new();

    // Delivering to web only stores the message, so without the Web UI Pulse
    // would resolve sessions that nobody can read.
    if config.web_enabled() {
        channels.register(Arc::new(WebAdapter::new(config.attachments_dir())));
    }
    if config.voice_enabled() {
        channels.register(Arc::new(VoiceAdapter));
    }
    #[cfg(feature = "channel-discord")]
    if !config.discord_bots().is_empty() {
        use egopulse_channels::discord::DiscordAdapter;
        channels.register(Arc::new(DiscordAdapter::new_for_bots_with_manager(
            Arc::clone(config_manager),
        )));
    }
    #[cfg(feature = "channel-telegram")]
    if !config.telegram_bots().is_empty() {
        use egopulse_channels::telegram::TelegramAdapter;
        channels.register(Arc::new(TelegramAdapter::new_multi_with_manager(
            Arc::clone(config_manager),
        )));
    }

    channels
}

impl AppState {
    fn spawn_channels(&self) -> Result<(), EgoPulseError> {
        self.spawn_local_api()?;
        self.spawn_web();
        #[cfg(feature = "channel-discord")]
        self.spawn_discord_bots();
        #[cfg(feature = "channel-telegram")]
        self.spawn_telegram_bots();
        Ok(())
    }

    fn spawn_local_api(&self) -> Result<(), EgoPulseError> {
        let path = local_api::socket_path(Path::new(&self.turn.config.state_root));
        let listener = local_api::server::bind_listener(&path)?;
        self.supervisor.spawn_task(
            TaskKind::LocalApi,
            "local-api",
            local_api::server::serve(
                listener,
                path,
                Arc::clone(&self.turn),
                self.supervisor.intake_token(),
            ),
        );
        Ok(())
    }

    fn spawn_web(&self) {
        // Composing an `AppState` requires the lock, so a served one holds it.
        const INSTANCE_LOCK_HELD: bool = true;

        let config = &self.turn.config;
        if !config.web_enabled() {
            return;
        }
        let host = config.web_host().to_owned();
        let port = config.web_port();
        info!("Starting Web UI server on {host}:{port}");
        self.mark_starting("web");

        let turn = Arc::clone(&self.turn);
        let mcp_manager = self.mcp_manager.clone();
        let shutdown = self.supervisor.shutdown_token();
        self.supervisor
            .spawn_task(TaskKind::Channel, "web", async move {
                web::run_server(turn, mcp_manager, INSTANCE_LOCK_HELD, &host, port, shutdown).await
            });
    }

    #[cfg(feature = "channel-discord")]
    fn spawn_discord_bots(&self) {
        use egopulse_channels::bot_chain::BotChainState;
        use egopulse_channels::discord::start_discord_bot_for_bot;

        let bots = self.turn.config.discord_bots();
        let bots = bots.iter().map(|bot| (bot.bot_id, bot.token)).collect();
        let chain = Arc::new(BotChainState::new());
        let token_key = "channels.discord.bots.<id>.token";
        self.spawn_bots("discord", token_key, bots, |turn, bot_id, token, shutdown| {
            let chain = Arc::clone(&chain);
            async move { start_discord_bot_for_bot(turn, &token, &bot_id, chain, shutdown).await }
        });
    }

    #[cfg(feature = "channel-telegram")]
    fn spawn_telegram_bots(&self) {
        use egopulse_channels::bot_chain::BotChainState;
        use egopulse_channels::telegram::start_telegram_bot_for_bot;

        let bots = self.turn.config.telegram_bots();
        let bots = bots.iter().map(|bot| (bot.bot_id, bot.token)).collect();
        let chain = Arc::new(BotChainState::new());
        let token_key = "channels.telegram.telegram_bots.<id>.token";
        self.spawn_bots("telegram", token_key, bots, |turn, bot_id, token, shutdown| {
            let chain = Arc::clone(&chain);
            async move { start_telegram_bot_for_bot(turn, &token, &bot_id, chain, shutdown).await }
        });
    }

    /// Runs one supervised task per bot of `channel`, whose tokens are
    /// configured at `token_key`.
    #[cfg(any(feature = "channel-discord", feature = "channel-telegram"))]
    fn spawn_bots<Run>(
        &self,
        channel: &'static str,
        token_key: &str,
        bots: Vec<(&BotId, &str)>,
        start: impl Fn(Arc<TurnContext>, BotId, String, CancellationToken) -> Run,
    ) where
        Run: Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>> + Send + 'static,
    {
        if !self.turn.config.channel_enabled(channel) {
            return;
        }
        if bots.is_empty() {
            warn!(
                "{channel} channel is enabled but no bots have a token configured. \
                 Set {token_key} in egopulse.config.yaml."
            );
            return;
        }

        self.mark_starting(channel);
        for (bot_id, token) in bots {
            info!("Starting {channel} bot '{bot_id}'...");
            let bot_id = bot_id.clone();
            let bot = start(
                Arc::clone(&self.turn),
                bot_id.clone(),
                token.to_owned(),
                self.supervisor.shutdown_token(),
            );
            self.supervisor.spawn_task(
                TaskKind::Channel,
                format!("{channel}[{bot_id}]"),
                async move {
                    bot.await.map_err(|error| {
                        let detail = format!("{channel} bot ({bot_id}) failed: {error}");
                        ChannelError::SendFailed(detail).into()
                    })
                },
            );
        }
    }

    fn mark_starting(&self, channel: &str) {
        self.turn
            .runtime_status
            .update_channel(channel, ChannelState::Starting);
    }
}

// ---------------------------------------------------------------------------
// Background services
// ---------------------------------------------------------------------------

impl AppState {
    fn spawn_turn_dispatcher(&self) {
        self.supervisor.spawn_task(
            TaskKind::TurnDispatcher,
            "turn-dispatcher",
            dispatch::run_turn_dispatcher(Arc::clone(&self.turn), self.supervisor.shutdown_token()),
        );
    }

    fn spawn_mcp_reconnect(&self, workspace_dir: PathBuf) {
        let Some(mcp_manager) = self.mcp_manager.clone() else {
            return;
        };
        self.supervisor.spawn_task(
            TaskKind::McpReconnect,
            "mcp-reconnect",
            mcp::run_reconnect_loop(mcp_manager, workspace_dir, self.supervisor.shutdown_token()),
        );
    }

    fn spawn_config_reload(&self) {
        let Some(path) = self.turn.config_path.clone() else {
            return;
        };
        self.supervisor.spawn_task(
            TaskKind::ConfigReload,
            "config-reload",
            config_reload::run_config_reload_loop(
                path,
                Arc::clone(&self.turn.config_manager),
                self.supervisor.shutdown_token(),
            ),
        );
    }

    fn spawn_schedulers(&self) {
        info!("Starting sleep batch scheduler");
        self.supervisor.spawn_task(
            TaskKind::SleepScheduler,
            "sleep-scheduler",
            sleep::scheduler::run_scheduler_loop(
                Arc::clone(&self.turn),
                self.supervisor.shutdown_token(),
            ),
        );

        info!("Starting pulse scheduler");
        let turn = Arc::clone(&self.turn);
        let shutdown = self.supervisor.shutdown_token();
        self.supervisor
            .spawn_task(TaskKind::PulseScheduler, "pulse-scheduler", async move {
                pulse::scheduler::run_pulse_scheduler(turn, shutdown).await;
                Ok(())
            });

        if self.turn.config.db.backup.scheduler_enabled() {
            info!("Starting backup scheduler");
            self.supervisor.spawn_task(
                TaskKind::BackupScheduler,
                "backup-scheduler",
                backup_scheduler::run_backup_scheduler_loop(
                    Arc::clone(&self.turn),
                    self.supervisor.shutdown_token(),
                ),
            );
        }
    }

    async fn reap_orphaned_pulse_runs(&self) {
        let db = Arc::clone(&self.turn.db);
        match call_blocking(db, |db| db.reap_orphaned_pulse_runs()).await {
            Ok(0) => {}
            Ok(count) => info!("reaped {count} orphaned pulse_runs on startup"),
            Err(error) => warn!(%error, "failed to reap orphaned pulse_runs on startup"),
        }
    }
}

#[cfg(test)]
mod tests {
    use egopulse_core::config::{AgentConfig, AgentId, ChannelName};
    use egopulse_core::test_support::test_config;
    use egopulse_runtime::tools::mcp::McpScope;

    use super::*;

    fn config_in(state_root: &tempfile::TempDir) -> Config {
        test_config(state_root.path().to_str().expect("utf8 path"))
    }

    #[test]
    fn unknown_mcp_servers_reports_only_unconfigured_names() {
        // Arrange
        let root = tempfile::tempdir().expect("tempdir");
        let mut config = config_in(&root);
        config.agents.insert(
            AgentId::new("reviewer"),
            AgentConfig {
                mcp_servers: Some(vec!["github".to_string(), "ghost".to_string()]),
                ..Default::default()
            },
        );
        let known = HashSet::from(["github".to_string()]);

        // Act
        let unknown = unknown_mcp_servers(&config, &known);

        // Assert
        assert_eq!(unknown, [("reviewer", "ghost")]);
    }

    #[test]
    fn sleep_state_connects_no_mcp_server() {
        // Arrange
        let root = tempfile::tempdir().expect("tempdir");
        let config_path = root.path().join("egopulse.config.yaml");

        // Act
        let state = AppState::build_for_sleep(config_in(&root), Some(config_path.clone()))
            .expect("sleep state");

        // Assert
        assert!(state.mcp_manager.is_none());
        assert_eq!(state.turn.config_path, Some(config_path));
    }

    #[tokio::test]
    async fn runtime_registers_its_own_tools() {
        // Arrange
        let root = tempfile::tempdir().expect("tempdir");

        // Act
        let state = AppState::build(config_in(&root), None)
            .await
            .expect("app state");
        let definitions = state.turn.tools.definitions_async(&McpScope::all()).await;

        // Assert
        for name in [
            "send_attachment",
            "speak",
            "agent_send",
            "pulse",
            "memory_recall",
        ] {
            assert!(
                definitions.iter().any(|definition| definition.name == name),
                "{name} must be registered"
            );
        }
    }

    #[test]
    fn newest_per_key_limits_merged_observations() {
        // Arrange
        let observation = |model: &str, input_tokens: i64| CalibrationObservation {
            provider: "p".into(),
            model: model.into(),
            request_kind: "agent_loop".into(),
            has_tools: true,
            estimated_tokens: 100,
            input_tokens,
            created_at: format!("2026-01-01T00:00:0{input_tokens}Z"),
        };
        let merged = vec![
            observation("a", 1),
            observation("a", 3),
            observation("a", 5),
            observation("a", 2),
            observation("a", 4),
            observation("b", 0),
        ];

        // Act
        let kept = newest_per_key(merged, 3);

        // Assert
        let kept: Vec<_> = kept
            .iter()
            .map(|observation| (observation.model.as_str(), observation.input_tokens))
            .collect();
        assert_eq!(kept, [("b", 0), ("a", 3), ("a", 4), ("a", 5)]);
    }

    #[test]
    fn web_adapter_is_registered_only_while_the_web_ui_is_enabled() {
        let root = tempfile::tempdir().expect("tempdir");
        for enabled in [true, false] {
            // Arrange
            let mut config = config_in(&root);
            let web = config.channels.get_mut(&ChannelName::new("web"));
            web.expect("web channel").enabled = Some(enabled);

            // Act
            let channels = build_channel_registry(&Arc::new(ConfigManager::new(config, None)));

            // Assert
            assert_eq!(channels.get("web").is_some(), enabled);
        }
    }

    #[tokio::test]
    async fn local_api_is_served_without_external_channels_until_shutdown() {
        // Arrange
        let root = tempfile::tempdir().expect("tempdir");
        let mut config = config_in(&root);
        config.channels.clear();
        let socket_path = local_api::socket_path(root.path());
        let state = Arc::new(AppState::build(config, None).await.expect("app state"));

        // Act
        let serving = tokio::spawn({
            let state = Arc::clone(&state);
            async move { state.serve().await }
        });
        for _ in 0..100 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let served = socket_path.exists();
        state.shutdown().await;
        serving.abort();

        // Assert
        assert!(served, "the runtime must expose the local API");
        assert!(!socket_path.exists(), "shutdown must remove the socket");
    }

    /// End-to-end check that SIGTERM drains turns, then closes MCP servers.
    #[cfg(target_os = "linux")]
    mod sigterm {
        use super::*;

        const CHILD_ROOT: &str = "EGOPULSE_SIGTERM_TEST_ROOT";
        /// `early` leaves an orphan behind its launcher; `graceful` stops on request.
        const SERVER_MODES: [&str; 2] = ["early", "graceful"];

        #[tokio::test]
        async fn drains_turns_and_closes_mcp_process_groups() {
            if let Some(root) = std::env::var_os(CHILD_ROOT) {
                return run_child_runtime(PathBuf::from(root)).await;
            }

            // Arrange
            let root = tempfile::tempdir().expect("tempdir");
            write_mcp_config(root.path());
            let _cleanup = KillServers(root.path());
            let mut runtime = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    concat!(
                        module_path!(),
                        "::drains_turns_and_closes_mcp_process_groups"
                    )
                    .split_once("::")
                    .expect("crate prefix")
                    .1,
                    "--nocapture",
                ])
                .env(CHILD_ROOT, root.path())
                .env("HOME", root.path())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            wait_until("the runtime is ready", Duration::from_secs(10), || {
                assert!(
                    runtime.try_wait().unwrap().is_none(),
                    "runtime exited before becoming ready"
                );
                root.path().join("runtime.ready").exists()
            })
            .await;
            let servers =
                SERVER_MODES.map(|mode| read_pid(&root.path().join(format!("{mode}.pid"))));

            // Act
            // SAFETY: the PID belongs to the subprocess spawned above.
            let sent = unsafe { libc::kill(runtime.id().unwrap() as i32, libc::SIGTERM) };
            let status = tokio::time::timeout(Duration::from_secs(6), runtime.wait())
                .await
                .expect("runtime shutdown must finish")
                .unwrap();

            // Assert
            assert_eq!(sent, 0);
            assert!(status.success(), "{status}");
            assert_eq!(
                std::fs::read_to_string(root.path().join("graceful.closed")).unwrap(),
                "drained",
                "MCP servers must close after turns have drained"
            );
            wait_until(
                "every MCP server has exited",
                Duration::from_secs(2),
                || !servers.iter().any(|pid| is_running(*pid)),
            )
            .await;
        }

        /// Runs the real signal handler and shutdown path in the subprocess.
        async fn run_child_runtime(root: PathBuf) {
            let mut state =
                AppState::build_for_sleep(test_config(root.to_str().unwrap()), None).unwrap();
            let mcp = McpManager::new(&root, Default::default()).await.unwrap();
            assert_eq!(mcp.status_snapshot().connected.len(), SERVER_MODES.len());
            state.mcp_manager = Some(Arc::new(mcp));

            let shutdown = state.supervisor.shutdown_token();
            state
                .supervisor
                .spawn_task(TaskKind::Channel, "test-channel", async move {
                    shutdown.cancelled().await;
                    Ok(())
                });
            let draining = state.supervisor.intake_token();
            let drained = root.join("turn.drained");
            state.supervisor.spawn_turn(Box::pin(async move {
                draining.cancelled().await;
                tokio::time::sleep(Duration::from_millis(100)).await;
                std::fs::write(drained, "drained").unwrap();
            }));
            // `supervise` registers the signal handler on its first poll.
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                std::fs::write(root.join("runtime.ready"), "ready").unwrap();
            });

            state.supervise().await.expect("SIGTERM is graceful");
            let snapshot = state.turn.runtime_status.snapshot();
            assert!(snapshot.critical_task_failure.is_none());
        }

        fn write_mcp_config(root: &Path) {
            let fixture =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp_stdio_server.py");
            let servers: serde_json::Map<_, _> = SERVER_MODES
                .iter()
                .map(|mode| {
                    let server = serde_json::json!({
                        "transport": "stdio",
                        "command": "python3",
                        "args": [fixture, root, mode],
                    });
                    (mode.to_string(), server)
                })
                .collect();
            let config = serde_json::json!({ "mcpServers": servers });
            std::fs::write(root.join("mcp.json"), config.to_string()).unwrap();
        }

        /// Kills the dedicated server process groups even when the test fails.
        struct KillServers<'a>(&'a Path);

        impl Drop for KillServers<'_> {
            fn drop(&mut self) {
                for mode in SERVER_MODES {
                    let launcher = self.0.join(format!("{mode}.launcher"));
                    let pid = std::fs::read_to_string(launcher)
                        .ok()
                        .and_then(|text| text.trim().parse::<i32>().ok());
                    if let Some(pid) = pid {
                        // SAFETY: only process groups created by this test are targeted.
                        unsafe { libc::kill(-pid, libc::SIGKILL) };
                    }
                }
            }
        }

        async fn wait_until(condition: &str, timeout: Duration, mut is_met: impl FnMut() -> bool) {
            tokio::time::timeout(timeout, async {
                while !is_met() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("timed out waiting until {condition}"));
        }

        fn read_pid(path: &Path) -> u32 {
            std::fs::read_to_string(path)
                .unwrap()
                .trim()
                .parse()
                .unwrap()
        }

        /// A zombie has exited and only awaits reaping.
        fn is_running(pid: u32) -> bool {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| {
                    stat.rsplit_once(") ")
                        .map(|(_, rest)| !rest.starts_with('Z'))
                })
                .unwrap_or(false)
        }
    }
}
