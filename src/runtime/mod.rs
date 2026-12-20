//! EgoPulse ランタイム全体の依存を組み立てるモジュール。
//!
//! `AppState` の構築、単発 LLM 実行、各チャネルの起動と監視を提供する。

pub(crate) mod config_reload;
pub(crate) mod gateway;
pub(crate) mod supervisor;

pub(crate) use supervisor::Criticality;
pub(crate) use supervisor::RuntimeSupervisor;
pub(crate) use supervisor::TaskKind;
pub(crate) use supervisor::TaskSpec;

use fs2::FileExt;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tracing::{info, warn};

use egopulse_channels::ChannelRegistry;
use egopulse_channels::voice::VoiceAdapter;
use egopulse_channels::web::WebAdapter;
use egopulse_runtime::agent_loop::prompt::SoulAgentsLoader;
use egopulse_runtime::assets::AssetStore;
use egopulse_runtime::config::{Config, ConfigManager};
use egopulse_runtime::conversation::{ConversationEventBus, ConversationScope};
use egopulse_runtime::error::{ChannelError, EgoPulseError};
use egopulse_runtime::llm::calibration::{CalibrationKey, UsageCalibrator};
use egopulse_runtime::llm::{Message, create_provider};
use egopulse_runtime::memory::MemoryLoader;
use egopulse_runtime::observability::metrics;
use egopulse_runtime::observability::status::{ChannelState, RuntimeStatus};
use egopulse_runtime::ports::CalibrationObservation;
use egopulse_runtime::ports::TurnSupervisor;
use egopulse_runtime::ports::channel::ChannelDirectory;
use egopulse_runtime::skills::SkillManager;
use egopulse_runtime::storage::Database;
use egopulse_runtime::storage::call_blocking;
use egopulse_runtime::tools::ToolRegistry;
use egopulse_runtime::turn::TurnContext;
use egopulse_runtime::turn_contract::{RejectReason, ScheduledTurn, SubmitOutcome, TurnSubmitter};

// ---------------------------------------------------------------------------
// Shared state and dependency construction
// ---------------------------------------------------------------------------

const INSTANCE_LOCK_FILE_NAME: &str = "runtime-instance.lock";

/// Holds an exclusive advisory lock for a single state root.
///
/// The lock is bound to the underlying file descriptor, which stays open for
/// as long as this guard is alive. Dropping the guard — or the process
/// exiting, normally or abnormally — closes the descriptor and releases the
/// lock.
#[derive(Debug)]
pub(crate) struct InstanceGuard {
    _file: std::fs::File,
}

impl InstanceGuard {
    /// Acquires the exclusive instance lock for `state_root`.
    pub(crate) fn acquire(state_root: &Path) -> Result<Arc<Self>, EgoPulseError> {
        let lock_path = state_root.join(INSTANCE_LOCK_FILE_NAME);
        Self::open_and_lock(&lock_path)
    }

    fn open_and_lock(lock_path: &Path) -> Result<Arc<Self>, EgoPulseError> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
            .map_err(|e| {
                EgoPulseError::Internal(format!(
                    "failed to open runtime instance lock {}: {e}",
                    lock_path.display()
                ))
            })?;
        file.try_lock_exclusive().map_err(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                EgoPulseError::RuntimeAlreadyRunning(lock_path.display().to_string())
            } else {
                EgoPulseError::Internal(format!(
                    "failed to acquire runtime instance lock {}: {e}",
                    lock_path.display()
                ))
            }
        })?;
        Ok(Arc::new(Self { _file: file }))
    }
}

/// Holds the shared runtime dependencies used across all channels.
pub(crate) struct AppState {
    pub(crate) db: Arc<Database>,
    /// Secret DB for isolated secret-mode storage. `None` when no secret channels are configured.
    pub(crate) secret_db: Option<Arc<Database>>,
    pub(crate) config: Config,
    pub(crate) config_manager: Arc<ConfigManager>,
    pub(crate) config_path: Option<PathBuf>,
    pub(crate) llm_override: Option<Arc<dyn egopulse_runtime::llm::LlmProvider>>,
    pub(crate) channels: Arc<ChannelRegistry>,
    pub(crate) skills: Arc<SkillManager>,
    pub(crate) tools: Arc<ToolRegistry>,
    pub(crate) mcp_manager:
        Option<Arc<tokio::sync::RwLock<egopulse_runtime::tools::mcp::McpManager>>>,
    pub(crate) assets: Arc<AssetStore>,
    pub(crate) soul_agents: Arc<SoulAgentsLoader>,
    pub(crate) memory_loader: Arc<MemoryLoader>,
    pub(crate) llm_cache: Arc<Mutex<egopulse_runtime::llm::ProviderCache>>,
    /// Tracks in-flight conversation turns per agent for scheduler active-agent detection.
    pub(crate) active_turns: Arc<egopulse_runtime::turn::ActiveTurnTracker>,
    /// Per-session turn scheduler for concurrency control and ordered execution.
    pub(crate) turn_scheduler: Arc<egopulse_runtime::turn::TurnScheduler>,
    /// Per-origin turn counter for runaway prevention.
    pub(crate) turn_tracker: Arc<egopulse_runtime::turn::TurnTracker>,
    /// Live client observers for turns submitted through a transport adapter.
    pub(crate) turn_observers: Arc<egopulse_runtime::turn::TurnObserverRegistry>,
    /// In-memory runtime health summary for observability.
    pub(crate) runtime_status: Arc<RuntimeStatus>,
    /// In-process fan-out for durable conversation changes.
    pub(crate) conversation_events: Arc<ConversationEventBus>,
    /// Owns long-lived tasks and in-flight turns; orchestrates shutdown.
    pub(crate) supervisor: Arc<RuntimeSupervisor>,
    /// Learns prompt-token estimate correction factors from observed LLM usage.
    pub(crate) usage_calibrator: Arc<UsageCalibrator>,
    _sealed: (),
}

pub(crate) struct AppStateParts {
    pub(crate) db: Arc<Database>,
    pub(crate) secret_db: Option<Arc<Database>>,
    pub(crate) config: Config,
    pub(crate) config_manager: Arc<ConfigManager>,
    pub(crate) config_path: Option<PathBuf>,
    pub(crate) llm_override: Option<Arc<dyn egopulse_runtime::llm::LlmProvider>>,
    pub(crate) channels: Arc<ChannelRegistry>,
    pub(crate) skills: Arc<SkillManager>,
    pub(crate) tools: Arc<ToolRegistry>,
    pub(crate) mcp_manager:
        Option<Arc<tokio::sync::RwLock<egopulse_runtime::tools::mcp::McpManager>>>,
    pub(crate) assets: Arc<AssetStore>,
    pub(crate) soul_agents: Arc<SoulAgentsLoader>,
    pub(crate) memory_loader: Arc<MemoryLoader>,
    pub(crate) runtime_status: Arc<RuntimeStatus>,
    pub(crate) instance_guard: Arc<InstanceGuard>,
}

struct AppStateDependencies {
    db: Arc<Database>,
    secret_db: Option<Arc<Database>>,
    assets: Arc<AssetStore>,
    skills: Arc<SkillManager>,
    soul_agents: Arc<SoulAgentsLoader>,
    memory_loader: Arc<MemoryLoader>,
}

struct RuntimeTooling {
    tools: Arc<ToolRegistry>,
    mcp_manager: Arc<tokio::sync::RwLock<egopulse_runtime::tools::mcp::McpManager>>,
    agent_send_intake: Arc<TurnIntake>,
    workspace_dir: PathBuf,
}

impl AppState {
    pub(crate) fn from_parts(parts: AppStateParts) -> Self {
        let llm_cache = Arc::new(Mutex::new(egopulse_runtime::llm::ProviderCache::new(
            egopulse_runtime::llm::PROVIDER_CACHE_CAP,
        )));
        let active_turns = Arc::new(egopulse_runtime::turn::ActiveTurnTracker::new());
        let turn_scheduler = Arc::new(egopulse_runtime::turn::TurnScheduler::new());
        let turn_tracker = Arc::new(egopulse_runtime::turn::TurnTracker::new());
        let turn_observers = Arc::new(egopulse_runtime::turn::TurnObserverRegistry::new());
        let conversation_events = Arc::new(ConversationEventBus::default());
        let usage_calibrator = Arc::new(UsageCalibrator::new());
        let runtime_status = parts.runtime_status;
        let supervisor = Arc::new(RuntimeSupervisor::with_instance_guard(
            Arc::clone(&runtime_status),
            Arc::clone(&parts.instance_guard),
        ));
        Self {
            db: parts.db,
            secret_db: parts.secret_db,
            config: parts.config,
            config_manager: parts.config_manager,
            config_path: parts.config_path,
            llm_override: parts.llm_override,
            channels: parts.channels,
            skills: parts.skills,
            tools: parts.tools,
            mcp_manager: parts.mcp_manager,
            assets: parts.assets,
            soul_agents: parts.soul_agents,
            memory_loader: parts.memory_loader,
            llm_cache,
            active_turns,
            turn_scheduler,
            turn_tracker,
            turn_observers,
            runtime_status,
            conversation_events,
            supervisor,
            usage_calibrator,
            _sealed: (),
        }
    }

    /// Builds the shared turn-service context from this state.
    pub(crate) fn turn_context(&self) -> Arc<TurnContext> {
        let channels: Arc<dyn ChannelDirectory> = self.channels.clone();
        let supervisor: Arc<dyn TurnSupervisor> = self.supervisor.clone();
        Arc::new(TurnContext {
            db: Arc::clone(&self.db),
            secret_db: self.secret_db.clone(),
            config: self.config.clone(),
            config_manager: Arc::clone(&self.config_manager),
            config_path: self.config_path.clone(),
            llm_override: self.llm_override.clone(),
            llm_cache: Arc::clone(&self.llm_cache),
            tools: Arc::clone(&self.tools),
            skills: Arc::clone(&self.skills),
            soul_agents: Arc::clone(&self.soul_agents),
            memory_loader: Arc::clone(&self.memory_loader),
            assets: Arc::clone(&self.assets),
            usage_calibrator: Arc::clone(&self.usage_calibrator),
            active_turns: Arc::clone(&self.active_turns),
            conversation_events: Arc::clone(&self.conversation_events),
            turn_scheduler: Arc::clone(&self.turn_scheduler),
            turn_tracker: Arc::clone(&self.turn_tracker),
            turn_observers: Arc::clone(&self.turn_observers),
            runtime_status: Arc::clone(&self.runtime_status),
            channels,
            supervisor,
        })
    }

    /// Builds a narrow dependency bundle for agent-loop turn execution.
    pub(crate) fn turn_dependencies(&self) -> egopulse_runtime::agent_loop::TurnDependencies {
        self.turn_context().turn_dependencies()
    }

    /// Returns an owned handle to the appropriate database for `scope`.
    ///
    /// # Panics
    ///
    /// Panics if `scope` is `Secret` but `secret_db` was not initialized
    /// (i.e., no secret channels in config).
    pub(crate) fn db_for(&self, scope: ConversationScope) -> Arc<Database> {
        match scope {
            ConversationScope::Normal => Arc::clone(&self.db),
            ConversationScope::Secret => Arc::clone(
                self.secret_db
                    .as_ref()
                    .expect("secret db required but not initialized"),
            ),
        }
    }

    /// Returns every initialized conversation scope with its database handle.
    ///
    /// Keeping scope enumeration here prevents startup and dispatcher code
    /// from growing separate normal/secret branches whenever a new database
    /// operation is added.
    pub(crate) fn scoped_databases(
        &self,
    ) -> impl Iterator<Item = (ConversationScope, Arc<Database>)> + '_ {
        std::iter::once((ConversationScope::Normal, Arc::clone(&self.db))).chain(
            self.secret_db
                .iter()
                .map(|db| (ConversationScope::Secret, Arc::clone(db))),
        )
    }

    /// Rebuilds calibration factors from persisted usage observations.
    ///
    /// Loads recent observations from both normal and secret databases and
    /// replays them through the calibrator so learned factors survive restarts.
    /// Observations are merged in chronological order so shared
    /// `CalibrationKey`s replay their
    /// true history. Load failures fall back to whatever was loaded (possibly
    /// empty), leaving unmeasured keys at `DEFAULT_FACTOR`.
    pub(crate) async fn warm_up_calibrator(&self) {
        const REPLAY_LIMIT_PER_KEY: usize = 30;
        let mut observations = Vec::new();
        for (scope, db) in self.scoped_databases() {
            match call_blocking(db, |db| {
                db.load_calibration_observations(REPLAY_LIMIT_PER_KEY)
            })
            .await
            {
                Ok(o) => observations.extend(o),
                Err(e) => {
                    warn!(scope = %scope, error = %e, "calibration load failed; using defaults")
                }
            }
        }
        // Each database already applied the per-key cap; re-cap after merging
        // so a key present in both databases still replays at most N.
        Self::cap_observations_per_key(&mut observations, REPLAY_LIMIT_PER_KEY);
        self.usage_calibrator.replay(&observations).await;
    }

    /// Keeps at most `limit_per_key` observations per [`CalibrationKey`], then
    /// restores oldest-first order for chronological EMA replay. Applied after
    /// merging normal and secret observations so a key present in both still
    /// replays at most N entries.
    fn cap_observations_per_key(
        observations: &mut Vec<CalibrationObservation>,
        limit_per_key: usize,
    ) {
        use std::collections::HashMap;
        observations.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        let mut counts: HashMap<CalibrationKey, usize> = HashMap::new();
        observations.retain(|o| {
            let key = CalibrationKey {
                provider: o.provider.clone(),
                model: o.model.clone(),
                request_kind: o.request_kind.clone(),
                has_tools: o.has_tools,
            };
            let count = counts.entry(key).or_insert(0);
            if *count < limit_per_key {
                *count += 1;
                true
            } else {
                false
            }
        });
        observations.reverse();
    }

    /// 現在の設定スナップショットを返す。
    pub(crate) fn current_config(&self) -> Arc<Config> {
        Arc::new(self.config_manager.current_blocking().config.clone())
    }
}

fn acquire_instance_guard(state_root: &str) -> Result<Arc<InstanceGuard>, EgoPulseError> {
    std::fs::create_dir_all(Path::new(state_root))
        .map_err(|e| EgoPulseError::Internal(format!("failed to create state root: {e}")))?;
    let instance_guard = InstanceGuard::acquire(Path::new(state_root))?;
    metrics::set_instance_lock_held(true);
    Ok(instance_guard)
}

fn build_channel_registry(
    config: &Config,
    config_manager: &Arc<ConfigManager>,
) -> Arc<ChannelRegistry> {
    let mut channels = ChannelRegistry::new();
    // Web delivery is conversation persistence, so the adapter only makes sense
    // while the Web UI is enabled. Registering it unconditionally would let
    // Pulse resolve web sessions on a runtime where nobody can read them.
    if config.web_enabled() {
        channels.register(Arc::new(WebAdapter::new(config.attachments_dir())));
    }
    if config.voice_enabled() {
        channels.register(Arc::new(VoiceAdapter));
    }

    #[cfg(feature = "channel-discord")]
    if !config.discord_bots().is_empty() {
        channels.register(Arc::new(
            egopulse_channels::discord::DiscordAdapter::new_for_bots_with_manager(Arc::clone(
                config_manager,
            )),
        ));
    }

    #[cfg(feature = "channel-telegram")]
    if !config.telegram_bots().is_empty() {
        channels.register(Arc::new(
            egopulse_channels::telegram::TelegramAdapter::new_multi_with_manager(Arc::clone(
                config_manager,
            )),
        ));
    }

    Arc::new(channels)
}

async fn build_runtime_tooling(
    config: &Config,
    deps: &AppStateDependencies,
    config_manager: &Arc<ConfigManager>,
    channels: &Arc<ChannelRegistry>,
) -> Result<RuntimeTooling, EgoPulseError> {
    let workspace_dir = config.workspace_dir()?;
    let mcp =
        egopulse_runtime::tools::mcp::McpManager::new(&workspace_dir, config_manager.dotenv())
            .await?;
    let mcp_secrets = mcp.secrets();
    let mcp_manager = Arc::new(tokio::sync::RwLock::new(mcp));
    warn_unknown_agent_mcp_servers(config, &workspace_dir);

    let mut tools = build_tool_registry(config, &deps.skills, config_manager);
    tools.set_mcp_manager(Arc::clone(&mcp_manager), mcp_secrets);
    let channel_directory: Arc<dyn ChannelDirectory> = channels.clone();
    tools.register_tool(Box::new(egopulse_runtime::tools::SendAttachmentTool::new(
        workspace_dir.clone(),
        Arc::clone(&channel_directory),
        Arc::clone(&deps.db),
        deps.secret_db.clone(),
    )));

    let agent_send_intake = Arc::new(TurnIntake::new());
    tools.register_tool(Box::new(
        egopulse_runtime::tools::AgentSendTool::new_with_manager(
            Arc::clone(&deps.db),
            deps.secret_db.clone(),
            Arc::clone(&channel_directory),
            Arc::clone(&agent_send_intake) as Arc<dyn TurnSubmitter>,
            Arc::clone(config_manager),
        ),
    ));

    tools.register_tool(Box::new(egopulse_runtime::tools::PulseTool::new(
        Arc::clone(config_manager),
        Arc::clone(&deps.db),
    )));

    tools.register_tool(Box::new(egopulse_runtime::tools::MemoryRecallTool::new(
        Arc::clone(config_manager),
        Arc::clone(&deps.db),
        deps.secret_db.clone(),
    )));

    Ok(RuntimeTooling {
        tools: Arc::new(tools),
        mcp_manager,
        agent_send_intake,
        workspace_dir,
    })
}

/// Logs `agents.<id>.mcp_servers` entries that match no configured server.
///
/// A typo would otherwise silently remove tools from an agent. The runtime
/// keeps running because MCP configuration problems are never fatal.
fn warn_unknown_agent_mcp_servers(config: &Config, workspace_dir: &Path) {
    let known: HashSet<String> =
        match egopulse_runtime::tools::mcp::configured_server_definitions(workspace_dir) {
            Ok(definitions) => definitions.into_iter().map(|(name, _)| name).collect(),
            Err(error) => {
                warn!(
                    %error,
                    "failed to read MCP server definitions for allowlist validation"
                );
                return;
            }
        };
    for (agent_id, server) in unknown_mcp_server_references(config, &known) {
        warn!(
            agent_id = %agent_id,
            server = %server,
            known = ?known,
            "agent references an unknown MCP server"
        );
    }
}

/// Returns every `(agent_id, server)` pair whose server is not configured.
fn unknown_mcp_server_references(
    config: &Config,
    known: &HashSet<String>,
) -> Vec<(String, String)> {
    let mut unknown: Vec<(String, String)> = config
        .agents
        .iter()
        .flat_map(|(agent_id, agent)| {
            agent
                .mcp_servers
                .iter()
                .flatten()
                .filter(|server| !known.contains(*server))
                .map(move |server| (agent_id.to_string(), server.clone()))
        })
        .collect();
    unknown.sort();
    unknown.dedup();
    unknown
}

fn build_tool_registry(
    config: &Config,
    skills: &Arc<SkillManager>,
    config_manager: &Arc<ConfigManager>,
) -> ToolRegistry {
    let dotenv = config_manager.dotenv();
    let bash_sandbox =
        egopulse_runtime::tools::BashSandbox::detect(egopulse_runtime::tools::ProtectedPaths {
            runtime_dir: config.runtime_dir(),
            secrets_file: dotenv.path().map(std::path::Path::to_path_buf),
        });
    let mut tools = ToolRegistry::new(config, Arc::clone(skills), dotenv, bash_sandbox);
    tools.set_config_manager(Arc::clone(config_manager));
    tools
}

/// Builds the application state and keeps the config path for later saves.
///
/// # Errors
/// Returns `EgoPulseError` when any startup dependency fails:
/// - the exclusive instance lock cannot be acquired ([`egopulse_runtime::error::EgoPulseError::RuntimeAlreadyRunning`]),
///   checked before the database is opened;
/// - storage initialization or migration fails;
/// - configuration, soul-file, or skill loading fails;
/// - an LLM provider cannot be resolved.
pub(crate) async fn build_app_state_with_path(
    config: Config,
    config_path: Option<PathBuf>,
) -> Result<Arc<AppState>, EgoPulseError> {
    metrics::init_metrics();

    // Acquire the lock before opening storage so concurrent runtimes are
    // rejected before any database side effects occur.
    let instance_guard = acquire_instance_guard(&config.state_root)?;

    let deps = build_app_state_dependencies(&config, ProvisionDefaultSoul::Yes)?;
    let config_manager = Arc::new(ConfigManager::new(config.clone(), config_path.as_deref()));
    let channels = build_channel_registry(&config, &config_manager);
    let tooling = build_runtime_tooling(&config, &deps, &config_manager, &channels).await?;

    let runtime_status = Arc::new(RuntimeStatus::new());

    let state = Arc::new(AppState::from_parts(AppStateParts {
        db: deps.db,
        secret_db: deps.secret_db,
        config,
        config_manager,
        config_path,
        llm_override: None,
        channels,
        skills: deps.skills,
        tools: tooling.tools,
        mcp_manager: Some(Arc::clone(&tooling.mcp_manager)),
        assets: deps.assets,
        soul_agents: deps.soul_agents,
        memory_loader: deps.memory_loader,
        runtime_status: Arc::clone(&runtime_status),
        instance_guard: Arc::clone(&instance_guard),
    }));

    tooling.agent_send_intake.bind(&state);
    recover_runtime_state(&state).await?;
    spawn_runtime_background_tasks(&state, tooling.workspace_dir);

    Ok(state)
}

// ---------------------------------------------------------------------------
// Startup recovery and background services
// ---------------------------------------------------------------------------

async fn recover_runtime_state(state: &Arc<AppState>) -> Result<(), EgoPulseError> {
    state.warm_up_calibrator().await;
    let turn = state.turn_context();
    egopulse_runtime::turn::dispatch::recover_durable_state(&turn).await?;
    egopulse_runtime::turn::dispatch::rehydrate_origin_tracker(&turn)?;
    let sleep_deps = egopulse_runtime::sleep::SleepDeps::new(turn);
    egopulse_runtime::sleep::recover_memory_publication(&sleep_deps)?;
    Ok(())
}

fn spawn_runtime_background_tasks(state: &Arc<AppState>, workspace_dir: PathBuf) {
    // Spawn order is part of the startup contract: recovered turns must be
    // dispatched before MCP reconnect work begins.
    state.supervisor.spawn_long_lived(
        TaskSpec::new(
            TaskKind::TurnDispatcher,
            "turn-dispatcher",
            Criticality::Critical,
        ),
        egopulse_runtime::turn::dispatch::run_turn_dispatcher(
            state.turn_context(),
            state.supervisor.shutdown_token(),
        ),
    );

    let mcp_manager = state
        .mcp_manager
        .as_ref()
        .expect("mcp manager initialized")
        .clone();
    state.supervisor.spawn_long_lived(
        TaskSpec::new(
            TaskKind::McpReconnect,
            "mcp-reconnect",
            Criticality::NonCritical,
        ),
        egopulse_runtime::tools::mcp::run_reconnect_loop(
            mcp_manager,
            workspace_dir,
            state.supervisor.shutdown_token(),
        ),
    );
}

/// Builds the minimal application state needed for manual sleep batch execution.
///
/// Sleep batch does not execute agent tools or channels, so this intentionally
/// avoids MCP initialization and the reconnect loop.
pub(crate) fn build_sleep_app_state_with_path(
    config: Config,
    config_path: Option<PathBuf>,
) -> Result<AppState, EgoPulseError> {
    let instance_guard = acquire_instance_guard(&config.state_root)?;

    let deps = build_app_state_dependencies(&config, ProvisionDefaultSoul::No)?;
    let channels = Arc::new(ChannelRegistry::new());
    let config_manager = Arc::new(ConfigManager::new(config.clone(), config_path.as_deref()));
    let tools = Arc::new(build_tool_registry(&config, &deps.skills, &config_manager));

    let runtime_status = Arc::new(RuntimeStatus::new());

    let state = AppState::from_parts(AppStateParts {
        db: deps.db,
        secret_db: deps.secret_db,
        config,
        config_manager,
        config_path,
        llm_override: None,
        channels,
        skills: deps.skills,
        tools,
        mcp_manager: None,
        assets: deps.assets,
        soul_agents: deps.soul_agents,
        memory_loader: deps.memory_loader,
        runtime_status,
        instance_guard,
    });
    // Re-drive memory publication for sleep runs interrupted mid-publication
    // before any new batch starts. The instance lock guarantees this process
    // is the sole writer.
    let sleep_deps = egopulse_runtime::sleep::SleepDeps::new(state.turn_context());
    egopulse_runtime::sleep::recover_memory_publication(&sleep_deps)?;
    Ok(state)
}

enum ProvisionDefaultSoul {
    Yes,
    No,
}

fn build_app_state_dependencies(
    config: &Config,
    provision_default_soul: ProvisionDefaultSoul,
) -> Result<AppStateDependencies, EgoPulseError> {
    let backup_settings = egopulse_runtime::storage::BackupSettings {
        enabled: config.db.backup.enabled,
        dest_dir: config.backup_dir(),
        max_generations: config.db.backup.max_generations,
        tz: config.timezone.clone(),
        now: chrono::Utc::now(),
    };
    let db = Arc::new(Database::new_with_backup(
        &config.db_path(),
        &backup_settings,
    )?);

    let secret_db = if config.needs_secret_db() {
        Some(Arc::new(Database::new_secret_with_backup(
            &config.secret_db_path(),
            &backup_settings,
        )?))
    } else {
        None
    };
    let assets = Arc::new(AssetStore::new(&config.assets_dir())?);

    if let Err(error) =
        egopulse_runtime::builtin_skills::expand_builtin_skills(Path::new(&config.state_root))
    {
        tracing::warn!("failed to expand built-in skills: {error}");
    }

    let skills = Arc::new(SkillManager::from_dirs(
        config.user_skills_dir()?,
        config.skills_dir()?,
    ));
    let soul_agents = Arc::new(SoulAgentsLoader::new(config));
    if matches!(provision_default_soul, ProvisionDefaultSoul::Yes) {
        if let Err(error) = soul_agents.provision_default_soul() {
            tracing::warn!("failed to provision default SOUL.md: {error}");
        }
    }
    let memory_loader = Arc::new(MemoryLoader::new(config.agents_dir()));

    Ok(AppStateDependencies {
        db,
        secret_db,
        assets,
        skills,
        soul_agents,
        memory_loader,
    })
}

// ---------------------------------------------------------------------------
// Public entry points and channel lifecycle
// ---------------------------------------------------------------------------

/// Total time a one-shot `ask` may take, including retries and waits.
///
/// This preserves the command's pre-existing response cap; retries share it
/// instead of extending the worst case. The transport allows a longer request
/// for Sleep, so the policy deadline is what bounds ask.
const ASK_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Sends a single prompt to the configured LLM without session state.
pub(crate) async fn ask(config: Config, prompt: &str) -> Result<String, EgoPulseError> {
    let llm = create_provider(
        &config.resolve_global_llm(),
        &egopulse_runtime::llm::HeaderContext::process_global(),
    )?;
    let messages = Arc::new(vec![Message::text("user", prompt)]);
    // Bound the whole request (attempts and waits included) so retries restore
    // transient failures without extending the command's worst case.
    let policy =
        egopulse_runtime::llm::RetryPolicy::new(tokio::time::Instant::now() + ASK_REQUEST_TIMEOUT);

    tokio::select! {
        response = egopulse_runtime::llm::complete_response(
            policy,
            || llm.send_message("", Arc::clone(&messages), None),
            |attempt, delay, error| {
                tracing::warn!(
                    attempt,
                    delay_ms = delay.as_millis() as u64,
                    error = %error,
                    "ask LLM request failed; retrying"
                );
            },
        ) => Ok(response.map_err(egopulse_runtime::llm::RetryFailure::into_llm_error)?.content),
        _ = tokio::signal::ctrl_c() => Err(EgoPulseError::ShutdownRequested),
    }
}

/// Returns the logical session names ordered from most recently updated to oldest.
///
/// # Errors
/// Returns [`EgoPulseError`] when the session database cannot be queried.
pub(crate) async fn list_session_names(state: &AppState) -> Result<Vec<String>, EgoPulseError> {
    let sessions = call_blocking(Arc::clone(&state.db), |db| db.list_sessions()).await?;
    Ok(sessions
        .into_iter()
        .map(|session| session.surface_thread)
        .collect())
}

/// Runs a manual or backfill sleep batch against an initialized state.
pub(crate) async fn run_sleep_batch(
    state: &AppState,
    agent_id: Option<&str>,
    trigger: egopulse_runtime::storage::SleepRunTrigger,
) -> Result<(), egopulse_runtime::sleep::SleepBatchError> {
    let deps = egopulse_runtime::sleep::SleepDeps::new(state.turn_context());
    egopulse_runtime::sleep::run_sleep_batch(&deps, agent_id, trigger).await
}

/// Runs event extraction for a time window against an initialized state.
pub(crate) async fn run_events_extract(
    state: &AppState,
    agent_id: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<(), egopulse_runtime::sleep::SleepBatchError> {
    let deps = egopulse_runtime::sleep::SleepDeps::new(state.turn_context());
    egopulse_runtime::sleep::run_events_extract(&deps, agent_id, from, to).await
}

/// Resolves the local runtime socket without loading the full configuration.
pub(crate) fn resolve_runtime_socket_path(
    config_path: Option<&Path>,
) -> Result<PathBuf, egopulse_runtime::error::ConfigError> {
    egopulse_runtime::local_api::resolve_socket_path(config_path)
}

fn spawn_web_channel(state: &Arc<AppState>) {
    if !state.config.web_enabled() {
        return;
    }

    state
        .runtime_status
        .update_channel("web", ChannelState::Starting);
    let web_deps = Arc::new(egopulse_channels::web::WebDeps::new(
        state.turn_context(),
        state.mcp_manager.clone(),
        state.supervisor.instance_lock_held(),
    ));
    let host = state.config.web_host().to_owned();
    let port = state.config.web_port();
    let token = state.supervisor.shutdown_token();
    info!("Starting Web UI server on {host}:{port}");
    state.supervisor.spawn_long_lived(
        TaskSpec::new(TaskKind::Channel, "web", Criticality::Critical),
        async move { egopulse_channels::web::run_server(web_deps, &host, port, token).await },
    );
}

#[cfg(feature = "channel-discord")]
fn spawn_discord_channels(state: &Arc<AppState>) {
    let bot_configs: Vec<_> = state
        .config
        .discord_bots()
        .into_iter()
        .map(|bot| (bot.bot_id.clone(), bot.token.to_string()))
        .collect();

    if bot_configs.is_empty() {
        tracing::warn!(
            "Discord channel is enabled but no bots have a token configured. \
             Set channels.discord.bots.<id>.token in egopulse.config.yaml."
        );
        return;
    }

    state
        .runtime_status
        .update_channel("discord", ChannelState::Starting);
    let shared_chain_state = Arc::new(egopulse_channels::discord::BotChainState::new());
    let discord_deps = Arc::new(egopulse_channels::discord::DiscordDeps::new(
        state.turn_context(),
    ));
    for (bot_id, token) in bot_configs {
        info!("Starting Discord bot '{bot_id}'...");
        let bot_id_for_task = bot_id.clone();
        let chain_state = Arc::clone(&shared_chain_state);
        let deps = Arc::clone(&discord_deps);
        let shutdown = state.supervisor.shutdown_token();
        let handle_name = format!("discord[{bot_id}]");
        state.supervisor.spawn_long_lived(
            TaskSpec::new(TaskKind::Channel, handle_name, Criticality::Critical),
            async move {
                egopulse_channels::discord::start_discord_bot_for_bot(
                    deps,
                    &token,
                    &bot_id_for_task,
                    chain_state,
                    shutdown,
                )
                .await
                .map_err(|error| {
                    EgoPulseError::Channel(ChannelError::SendFailed(format!(
                        "discord bot ({bot_id_for_task}) failed: {error}",
                    )))
                })
            },
        );
    }
}

#[cfg(feature = "channel-telegram")]
fn spawn_telegram_channels(state: &Arc<AppState>) {
    let bot_configs: Vec<_> = state
        .config
        .telegram_bots()
        .into_iter()
        .map(|bot| (bot.bot_id.clone(), bot.token.to_string()))
        .collect();

    if bot_configs.is_empty() {
        if state.config.channel_enabled("telegram") {
            tracing::warn!(
                "Telegram channel is enabled but no bots have a token configured. \
                 Set channels.telegram.bots.<id>.token in egopulse.config.yaml."
            );
        }
        return;
    }

    state
        .runtime_status
        .update_channel("telegram", ChannelState::Starting);
    let shared_chain_state = Arc::new(egopulse_channels::telegram::BotChainState::new());
    let telegram_deps = Arc::new(egopulse_channels::telegram::TelegramDeps::new(
        state.turn_context(),
    ));
    for (bot_id, token) in bot_configs {
        info!("Starting Telegram bot '{bot_id}'...");
        let bot_id_for_task = bot_id.clone();
        let chain_state = Arc::clone(&shared_chain_state);
        let deps = Arc::clone(&telegram_deps);
        let shutdown = state.supervisor.shutdown_token();
        let handle_name = format!("telegram[{bot_id}]");
        state.supervisor.spawn_long_lived(
            TaskSpec::new(TaskKind::Channel, handle_name, Criticality::Critical),
            async move {
                egopulse_channels::telegram::start_telegram_bot_for_bot(
                    deps,
                    &token,
                    &bot_id_for_task,
                    chain_state,
                    shutdown,
                )
                .await
                .map_err(|error| {
                    EgoPulseError::Channel(ChannelError::SendFailed(format!(
                        "telegram bot ({bot_id_for_task}) failed: {error}",
                    )))
                })
            },
        );
    }
}

async fn spawn_runtime_services(state: &Arc<AppState>) {
    if state.config_path.is_some() {
        let reload_state = Arc::clone(state);
        let token = state.supervisor.shutdown_token();
        state.supervisor.spawn_long_lived(
            TaskSpec::new(
                TaskKind::ConfigReload,
                "config-reload",
                Criticality::NonCritical,
            ),
            async move { config_reload::run_config_reload_loop(reload_state, token).await },
        );
    }

    let scheduler_state = Arc::clone(state);
    let token = state.supervisor.shutdown_token();
    info!("Starting sleep batch scheduler");
    state.supervisor.spawn_long_lived(
        TaskSpec::new(
            TaskKind::SleepScheduler,
            "sleep-scheduler",
            Criticality::NonCritical,
        ),
        async move {
            let deps: Arc<dyn egopulse_runtime::sleep::SleepContext> = Arc::new(
                egopulse_runtime::sleep::SleepDeps::new(scheduler_state.turn_context()),
            );
            egopulse_runtime::sleep::scheduler::run_scheduler_loop(deps, token).await
        },
    );

    match call_blocking(state.db_for(ConversationScope::Normal), |db| {
        db.reap_orphaned_pulse_runs()
    })
    .await
    {
        Ok(n) if n > 0 => info!("reaped {n} orphaned pulse_runs on startup"),
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "failed to reap orphaned pulse_runs on startup"),
    }

    let pulse_state = Arc::clone(state);
    let token = state.supervisor.shutdown_token();
    info!("Starting pulse scheduler");
    state.supervisor.spawn_long_lived(
        TaskSpec::new(
            TaskKind::PulseScheduler,
            "pulse-scheduler",
            Criticality::NonCritical,
        ),
        async move {
            let deps: Arc<dyn egopulse_runtime::pulse_runtime::PulseContext> = Arc::new(
                egopulse_runtime::pulse_runtime::PulseDeps::new(pulse_state.turn_context()),
            );
            egopulse_runtime::pulse_runtime::scheduler::run_pulse_scheduler(deps, token).await;
            Ok(())
        },
    );

    if state.config.db.backup.scheduler_enabled() {
        let backup_state = Arc::clone(state);
        let token = state.supervisor.shutdown_token();
        info!("Starting backup scheduler");
        state.supervisor.spawn_long_lived(
            TaskSpec::new(
                TaskKind::BackupScheduler,
                "backup-scheduler",
                Criticality::NonCritical,
            ),
            async move {
                let deps: Arc<dyn egopulse_runtime::backup_scheduler::BackupContext> =
                    Arc::new(egopulse_runtime::backup_scheduler::BackupDeps::new(
                        backup_state.turn_context(),
                    ));
                egopulse_runtime::backup_scheduler::run_backup_scheduler_loop(deps, token).await
            },
        );
    }
}

async fn supervise_runtime(state: &AppState) -> Result<(), EgoPulseError> {
    supervise_runtime_until(state, os_shutdown_signal()).await
}

/// Waits for SIGINT (Ctrl-C) or, on Unix, SIGTERM (sent by `systemctl stop`).
async fn os_shutdown_signal() {
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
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
        _ = tokio::signal::ctrl_c() => {},
        _ = terminate => {},
    }
}

/// Stops the supervisor, then closes MCP servers.
///
/// MCP servers are closed after in-flight turns have drained because those
/// turns may still call MCP tools.
async fn shutdown_runtime(state: &AppState) {
    state.turn_context().supervisor.shutdown().await;
    if let Some(mcp_manager) = &state.mcp_manager {
        mcp_manager.write().await.shutdown().await;
    }
}

/// Runs the supervision loop until `shutdown_signal` resolves or a critical
/// task exits.
///
/// A shutdown signal is the only graceful stop trigger: channels do not listen
/// for OS signals themselves and stop through the supervisor's cancellation
/// token, so their exit during shutdown is never mistaken for a failure.
async fn supervise_runtime_until(
    state: &AppState,
    shutdown_signal: impl std::future::Future<Output = ()>,
) -> Result<(), EgoPulseError> {
    state.turn_context().supervisor.start_accepting();
    info!("Runtime active; waiting for a shutdown signal or channel failure");
    tokio::pin!(shutdown_signal);

    loop {
        if let Some(outcome) = state.supervisor.poll_long_lived() {
            let summary = outcome.failure_summary();
            state.runtime_status.record_critical_task_failure(&summary);
            tracing::warn!(
                task = %outcome.name(),
                result = ?outcome.result(),
                "critical task exited; initiating shutdown"
            );
            shutdown_runtime(state).await;
            return Err(EgoPulseError::Channel(ChannelError::SendFailed(format!(
                "critical task '{}' exited unexpectedly",
                outcome.name()
            ))));
        }

        tokio::select! {
            _ = &mut shutdown_signal => {
                info!("shutdown signal received");
                shutdown_runtime(state).await;
                return Ok(());
            },
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
    }
}

/// Starts all enabled channels and supervises them until shutdown or failure.
///
/// Every long-lived task (channel listeners, schedulers) is owned by the
/// runtime supervisor. The run loop watches for critical task failures and
/// Ctrl-C; on either trigger it runs `RuntimeSupervisor::shutdown`, which
/// stops accepting input, drains in-flight turns, then drains long-lived tasks
/// within bounded deadlines.
/// Starts the local API listener owned by the runtime supervisor.
pub(crate) fn start_local_api(state: &Arc<AppState>) -> Result<(), EgoPulseError> {
    let path = egopulse_runtime::local_api::socket_path(Path::new(&state.config.state_root));
    let listener = egopulse_runtime::local_api::server::bind_listener(&path)?;
    let shutdown = state.supervisor.shutdown_started_token();
    let deps: Arc<dyn egopulse_runtime::local_api::service::LocalApiContext> = Arc::new(
        egopulse_runtime::local_api::service::LocalApiDeps::new(state.turn_context()),
    );
    state.supervisor.spawn_long_lived(
        TaskSpec::new(TaskKind::LocalApi, "local-api", Criticality::Critical),
        egopulse_runtime::local_api::server::serve(listener, path, deps, shutdown),
    );
    Ok(())
}

pub(crate) async fn start_channels(state: Arc<AppState>) -> Result<(), EgoPulseError> {
    start_local_api(&state)?;

    spawn_web_channel(&state);

    #[cfg(feature = "channel-discord")]
    {
        spawn_discord_channels(&state);
    }
    #[cfg(feature = "channel-telegram")]
    {
        spawn_telegram_channels(&state);
    }

    spawn_runtime_services(&state).await;
    supervise_runtime(&state).await
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Runtime-owned implementation of the turn submitter port.
///
/// Held by tools that submit turns. Binding happens once after `AppState` is
/// constructed; the weak back-reference avoids an ownership cycle through the
/// tool registry.
pub(crate) struct TurnIntake {
    runtime: std::sync::OnceLock<std::sync::Weak<AppState>>,
}

impl TurnIntake {
    pub(crate) fn new() -> Self {
        Self {
            runtime: std::sync::OnceLock::new(),
        }
    }

    pub(crate) fn bind(&self, state: &Arc<AppState>) {
        self.runtime
            .set(Arc::downgrade(state))
            .expect("TurnIntake must be bound exactly once");
    }
}

#[async_trait::async_trait]
impl TurnSubmitter for TurnIntake {
    async fn submit_turn(&self, turn: ScheduledTurn) -> SubmitOutcome {
        match self.runtime.get().and_then(std::sync::Weak::upgrade) {
            Some(state) => {
                egopulse_runtime::turn::submit_scheduled_turn(&state.turn_context(), turn).await
            }
            None => SubmitOutcome::Rejected(RejectReason::Internal),
        }
    }
}

/// Sends a one-shot prompt within a named persistent session on an initialized state.
///
/// # Errors
/// Returns [`EgoPulseError`] when the turn cannot be processed or Ctrl-C interrupts it.
pub(crate) async fn ask_in_session_with_state(
    state: &AppState,
    session: &str,
    prompt: &str,
) -> Result<String, EgoPulseError> {
    let context = egopulse_runtime::conversation::SurfaceContext {
        channel: "cli".to_string(),
        surface_user: "local_user".to_string(),
        surface_thread: session.to_string(),
        chat_type: "cli".to_string(),
        agent_id: state.current_config().default_agent.to_string(),
        channel_log_chat_id: None,
        chain_depth: 0,
        origin_id: String::new(),
        trace_id: String::new(),
        scope: ConversationScope::Normal,
        request_key: String::new(),
    };
    let runtime = state.turn_dependencies();
    tokio::select! {
        response = egopulse_runtime::agent_loop::process_turn(&runtime, &context, prompt) => response,
        _ = tokio::signal::ctrl_c() => Err(EgoPulseError::ShutdownRequested),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rusqlite::OptionalExtension;

    use super::*;
    use egopulse_runtime::config::ResolvedLlmConfig;
    use egopulse_runtime::conversation::ConversationScope;

    fn test_config_for_runtime(state_root: String) -> egopulse_runtime::config::Config {
        egopulse_runtime::test_util::test_config(&state_root)
    }

    #[test]
    fn unknown_mcp_server_references_reports_only_unconfigured_names() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config_for_runtime(dir.path().to_string_lossy().to_string());
        config.agents.insert(
            egopulse_runtime::config::AgentId::new("reviewer"),
            egopulse_runtime::config::AgentConfig {
                label: "Reviewer".to_string(),
                mcp_servers: Some(vec!["github".to_string(), "ghost".to_string()]),
                ..Default::default()
            },
        );
        let known: HashSet<String> = HashSet::from(["github".to_string()]);

        // Act
        let unknown = unknown_mcp_server_references(&config, &known);

        // Assert
        assert_eq!(unknown, vec![("reviewer".to_string(), "ghost".to_string())]);
    }

    #[test]
    fn channel_registry_includes_web_only_when_the_web_ui_is_enabled() {
        // Arrange
        let dir = tempfile::TempDir::new().unwrap();
        let state_root = dir.path().to_string_lossy().to_string();
        let enabled = test_config_for_runtime(state_root.clone());
        let mut disabled = test_config_for_runtime(state_root);
        disabled
            .channels
            .get_mut(&egopulse_runtime::config::ChannelName::new("web"))
            .expect("web channel")
            .enabled = Some(false);
        let enabled_manager = Arc::new(ConfigManager::new(enabled.clone(), None));
        let disabled_manager = Arc::new(ConfigManager::new(disabled.clone(), None));

        // Act
        let enabled_channels = build_channel_registry(&enabled, &enabled_manager);
        let disabled_channels = build_channel_registry(&disabled, &disabled_manager);

        // Assert
        assert!(enabled_channels.get("web").is_some());
        assert!(disabled_channels.get("web").is_none());
    }

    #[test]
    fn second_acquisition_on_same_state_root_fails() {
        let dir = tempfile::TempDir::new().unwrap();
        let _g1 = InstanceGuard::acquire(dir.path()).unwrap();
        let err = InstanceGuard::acquire(dir.path()).unwrap_err();
        assert!(
            matches!(err, EgoPulseError::RuntimeAlreadyRunning(_)),
            "second runtime must be rejected: {err}"
        );
    }

    #[test]
    fn lock_is_released_after_drop() {
        let dir = tempfile::TempDir::new().unwrap();
        let g1 = InstanceGuard::acquire(dir.path()).unwrap();
        drop(g1);
        let _g2 = InstanceGuard::acquire(dir.path())
            .expect("lock should be reacquirable after the first guard is dropped");
    }

    #[test]
    fn distinct_state_roots_do_not_conflict() {
        let a = tempfile::TempDir::new().unwrap();
        let b = tempfile::TempDir::new().unwrap();
        let _g1 = InstanceGuard::acquire(a.path()).unwrap();
        let _g2 = InstanceGuard::acquire(b.path()).unwrap();
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn sigterm_drains_runtime_and_closes_mcp_process_groups() {
        const CHILD_ROOT: &str = "EGOPULSE_SIGTERM_TEST_ROOT";
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            // Child process: run the real signal handler and shutdown path.
            let root = std::path::PathBuf::from(root);
            let mut state = build_sleep_app_state_with_path(
                test_config_for_runtime(root.to_str().unwrap().to_string()),
                None,
            )
            .expect("build sleep state");
            state.mcp_manager = Some(Arc::new(tokio::sync::RwLock::new(
                egopulse_runtime::tools::mcp::McpManager::new(&root, Default::default())
                    .await
                    .unwrap(),
            )));
            assert_eq!(
                state
                    .mcp_manager
                    .as_ref()
                    .unwrap()
                    .read()
                    .await
                    .status_snapshot()
                    .connected
                    .len(),
                2
            );
            let token = state.supervisor.shutdown_token();
            let turn_supervisor = Arc::clone(&state.supervisor);
            let drain_root = root.clone();
            state.supervisor.spawn_long_lived(
                TaskSpec::new(
                    supervisor::TaskKind::Channel,
                    "test-channel",
                    Criticality::Critical,
                ),
                async move {
                    token.cancelled().await;
                    Ok(())
                },
            );
            state.supervisor.spawn_turn(async move {
                while !turn_supervisor.is_shutting_down() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                std::fs::write(drain_root.join("turn.drained"), "drained").unwrap();
            });
            // Signal registration happens when supervise_runtime is first polled.
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                std::fs::write(root.join("runtime.ready"), "ready").unwrap();
            });
            supervise_runtime(&state)
                .await
                .expect("SIGTERM is graceful shutdown");
            assert!(
                state
                    .runtime_status
                    .snapshot()
                    .critical_task_failure
                    .is_none()
            );
            return;
        }

        // Arrange: isolated runtime subprocess with a graceful server and an
        // orphan server whose launcher exits first.
        let dir = tempfile::tempdir().unwrap();
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp_stdio_server.py");
        let mut servers = serde_json::Map::new();
        for mode in ["early", "graceful"] {
            servers.insert(
                mode.to_string(),
                serde_json::json!({
                    "transport":"stdio", "command":"python3", "args":[fixture, dir.path(), mode]
                }),
            );
        }
        std::fs::write(
            dir.path().join("mcp.json"),
            serde_json::to_vec(&serde_json::json!({"mcpServers":servers})).unwrap(),
        )
        .unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                for mode in ["early", "graceful"] {
                    if let Ok(text) =
                        std::fs::read_to_string(self.0.join(format!("{mode}.launcher")))
                    {
                        if let Ok(pid) = text.trim().parse::<i32>() {
                            // SAFETY: only dedicated test server groups are targeted.
                            unsafe {
                                libc::kill(-pid, libc::SIGKILL);
                            }
                        }
                    }
                }
            }
        }
        let _cleanup = Cleanup(dir.path().to_path_buf());
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "runtime::tests::sigterm_drains_runtime_and_closes_mcp_process_groups",
                "--nocapture",
            ])
            .env(CHILD_ROOT, dir.path())
            .env("HOME", dir.path())
            .kill_on_drop(true);
        let mut child = child.spawn().unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !dir.path().join("runtime.ready").exists() {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "runtime exited before becoming ready"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("runtime must become ready");
        let pids = ["early", "graceful"].map(|mode| {
            std::fs::read_to_string(dir.path().join(format!("{mode}.pid")))
                .unwrap()
                .trim()
                .parse::<u32>()
                .unwrap()
        });

        // Act: SIGTERM must resolve the real supervisor loop, not kill the runtime.
        // SAFETY: child.id is the PID of the test runtime subprocess.
        assert_eq!(
            unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGTERM) },
            0
        );
        let status = tokio::time::timeout(Duration::from_secs(6), child.wait())
            .await
            .expect("runtime shutdown must finish")
            .unwrap();

        // Assert: clean process exit, drain-before-MCP-close, and no living server.
        assert!(status.success(), "{status}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("graceful.closed")).unwrap(),
            "drained"
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let any_alive = pids.iter().any(|pid| {
                    std::fs::read_to_string(format!("/proc/{pid}/stat"))
                        .ok()
                        .and_then(|s| s.rsplit_once(") ").map(|(_, rest)| rest.starts_with('Z')))
                        .is_some_and(|zombie| !zombie)
                });
                if !any_alive {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("MCP descendants must not outlive runtime");
    }

    #[test]
    fn build_sleep_app_state_skips_mcp_initialization() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = test_config_for_runtime(dir.path().to_str().expect("utf8").to_string());
        let config_path = dir.path().join("egopulse.config.yaml");

        let state = build_sleep_app_state_with_path(config, Some(config_path.clone()))
            .expect("build sleep state");

        assert!(
            state.mcp_manager.is_none(),
            "sleep state must not connect MCP servers"
        );
        assert_eq!(state.config_path.as_deref(), Some(config_path.as_path()));
        let snapshot = state.runtime_status.snapshot();
        assert!(!snapshot.version.is_empty());
    }

    fn resolved_config(provider: &str, model: &str, base_url: &str) -> ResolvedLlmConfig {
        egopulse_runtime::test_util::llm_config(provider, model, base_url, Some("sk-test"))
    }

    #[test]
    fn cache_key_separates_provider_model_url_and_api_key() {
        let base = resolved_config("openai", "gpt-4o", "https://api.openai.com/v1");
        let mut different_api_key = base.clone();
        different_api_key.api_key = Some(secrecy::SecretString::new(
            "sk-other".to_string().into_boxed_str(),
        ));
        let mut different_headers = base.clone();
        different_headers.headers.insert(
            "x-opencode-session".to_string(),
            egopulse_runtime::config::ProviderHeaderValue::Literal("other".to_string()),
        );

        for different in [
            resolved_config("anthropic", "gpt-4o", "https://api.openai.com/v1"),
            resolved_config("openai", "gpt-4o-mini", "https://api.openai.com/v1"),
            resolved_config("openai", "gpt-4o", "https://proxy.example.com/v1"),
            different_api_key,
            different_headers,
        ] {
            assert_ne!(
                base.cache_key_with_revision(0),
                different.cache_key_with_revision(0)
            );
        }

        let identical = resolved_config("openai", "gpt-4o", "https://api.openai.com/v1");
        assert_eq!(
            base.cache_key_with_revision(0),
            identical.cache_key_with_revision(0)
        );

        let mut different_reasoning_effort = base.clone();
        different_reasoning_effort.reasoning_effort = Some("high".to_string());
        assert_ne!(
            base.cache_key_with_revision(0),
            different_reasoning_effort.cache_key_with_revision(0)
        );
    }

    #[tokio::test]
    async fn llm_for_context_reuses_cached_provider() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = test_config_for_runtime(dir.path().to_str().expect("utf8").to_string());
        let state = build_app_state_with_path(config, None)
            .await
            .expect("build state");
        let context = egopulse_runtime::test_util::cli_context("cache-test");

        let runtime = state.turn_dependencies();
        let snapshot = state.config_manager.current_blocking();
        let a = runtime
            .llm_for_context_with_snapshot(&context, &snapshot)
            .expect("llm");
        let b = runtime
            .llm_for_context_with_snapshot(&context, &snapshot)
            .expect("llm");

        assert!(Arc::ptr_eq(&a, &b));
    }

    #[tokio::test]
    async fn llm_cache_separates_providers_per_conversation() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let config = test_config_for_runtime(dir.path().to_str().expect("utf8").to_string());
        let state = build_app_state_with_path(config, None)
            .await
            .expect("build state");
        let mut resolved = resolved_config("openai", "gpt-4o", "https://api.openai.com/v1");
        resolved.headers.insert(
            "x-session".to_string(),
            egopulse_runtime::config::ProviderHeaderValue::Generated,
        );
        let runtime = state.turn_dependencies();

        let musa = egopulse_runtime::llm::HeaderContext::for_agent("installation", "musa");
        let lyre = egopulse_runtime::llm::HeaderContext::for_agent("installation", "lyre");

        // Act
        let musa_provider = runtime
            .cached_provider(&resolved, 1, Some(&musa))
            .expect("musa provider");
        let musa_provider_again = runtime
            .cached_provider(&resolved, 1, Some(&musa))
            .expect("musa provider");
        let lyre_provider = runtime
            .cached_provider(&resolved, 1, Some(&lyre))
            .expect("lyre provider");

        // Assert
        assert!(Arc::ptr_eq(&musa_provider, &musa_provider_again));
        assert!(!Arc::ptr_eq(&musa_provider, &lyre_provider));
        assert_eq!(state.llm_cache.lock().expect("cache lock").len(), 2);
    }

    #[tokio::test]
    async fn header_context_uses_the_stored_upstream_session_override() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let config = test_config_for_runtime(dir.path().to_str().expect("utf8").to_string());
        let state = build_app_state_with_path(config, None)
            .await
            .expect("build state");
        let context = egopulse_runtime::test_util::cli_context("override-test");
        let mut resolved = resolved_config("openai", "gpt-4o", "https://api.openai.com/v1");
        resolved.headers.insert(
            "x-session".to_string(),
            egopulse_runtime::config::ProviderHeaderValue::Generated,
        );
        let chat_id = state
            .db
            .resolve_or_create_chat_id(
                &context.channel,
                &context.session_key(),
                &context.chat_type,
                &context.agent_id,
            )
            .expect("create chat");
        let override_value = "11111111-2222-4333-8444-555555555555";
        state
            .db
            .set_upstream_session_id(chat_id, override_value)
            .expect("set override");
        let runtime = state.turn_dependencies();

        // Act
        let header_context = runtime
            .header_context_for_surface(&resolved, &context)
            .expect("header context")
            .expect("generated header context");
        let rendered = egopulse_runtime::llm::rendered_config(&resolved, &header_context);

        // Assert
        assert_eq!(
            rendered.headers.get("x-session"),
            Some(&egopulse_runtime::config::ProviderHeaderValue::Literal(
                override_value.to_string()
            ))
        );
    }

    #[tokio::test]
    async fn llm_cache_shares_a_provider_across_conversations_without_auto_headers() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let config = test_config_for_runtime(dir.path().to_str().expect("utf8").to_string());
        let state = build_app_state_with_path(config, None)
            .await
            .expect("build state");
        let resolved = resolved_config("openai", "gpt-4o", "https://api.openai.com/v1");
        let runtime = state.turn_dependencies();

        // Act
        let musa = runtime
            .cached_provider(&resolved, 1, None)
            .expect("musa provider");
        let lyre = runtime
            .cached_provider(&resolved, 1, None)
            .expect("lyre provider");

        // Assert
        assert!(Arc::ptr_eq(&musa, &lyre));
        assert_eq!(state.llm_cache.lock().expect("cache lock").len(), 1);
    }

    #[tokio::test]
    async fn header_context_separates_storage_scopes() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let config = test_config_for_runtime(dir.path().to_str().expect("utf8").to_string());
        let state = build_app_state_with_path(config, None)
            .await
            .expect("build state");
        let runtime = state.turn_dependencies();
        let mut resolved = resolved_config("openai", "gpt-4o", "https://api.openai.com/v1");
        resolved.headers.insert(
            "x-session".to_string(),
            egopulse_runtime::config::ProviderHeaderValue::Generated,
        );
        let mut normal = egopulse_runtime::test_util::cli_context("scope-test");
        normal.scope = egopulse_runtime::conversation::ConversationScope::Normal;
        let mut secret = normal.clone();
        secret.scope = egopulse_runtime::conversation::ConversationScope::Secret;

        // Act
        let normal = runtime
            .header_context_for_surface(&resolved, &normal)
            .expect("normal context");
        let secret = runtime
            .header_context_for_surface(&resolved, &secret)
            .expect("secret context");

        // Assert
        assert!(normal.is_some());
        assert_ne!(normal, secret);
    }

    #[tokio::test]
    async fn header_context_skips_the_installation_identity_when_unused() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let config = test_config_for_runtime(dir.path().to_str().expect("utf8").to_string());
        let state = build_app_state_with_path(config, None)
            .await
            .expect("build state");
        let runtime = state.turn_dependencies();
        let resolved = resolved_config("openai", "gpt-4o", "https://api.openai.com/v1");
        let context = egopulse_runtime::test_util::cli_context("no-generated");

        // Act
        let headers = runtime
            .header_context_for_surface(&resolved, &context)
            .expect("context");

        // Assert
        assert!(headers.is_none(), "no generated header needs no scope");
        let conn = state.db.get_conn().expect("conn");
        let stored: Option<String> = conn
            .query_row(
                "SELECT value FROM db_meta WHERE key = 'installation_id'",
                [],
                |row| row.get(0),
            )
            .optional()
            .expect("query");
        assert!(
            stored.is_none(),
            "an unused installation identity must not be written"
        );
    }

    #[tokio::test]
    async fn llm_cache_keeps_providers_for_each_config_revision() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = test_config_for_runtime(dir.path().to_str().expect("utf8").to_string());
        let state = build_app_state_with_path(config, None)
            .await
            .expect("build state");
        let resolved = resolved_config("openai", "gpt-4o", "https://api.openai.com/v1");
        let runtime = state.turn_dependencies();

        let headers = egopulse_runtime::llm::HeaderContext::process_global();
        let newer = runtime
            .cached_provider(&resolved, 2, Some(&headers))
            .expect("newer revision provider");
        let older = runtime
            .cached_provider(&resolved, 1, Some(&headers))
            .expect("older revision provider");

        assert!(!Arc::ptr_eq(&newer, &older));
        assert_eq!(state.llm_cache.lock().expect("cache lock").len(), 2);
    }

    #[tokio::test]
    async fn llm_override_bypasses_cache() {
        let dir = tempfile::tempdir().expect("tempdir");

        let expected_provider = "override";
        let expected_model = "model-x";

        let state = egopulse_runtime::test_util::build_state_with_provider(
            dir.path().to_str().expect("utf8"),
            egopulse_runtime::llm::create_provider(
                &resolved_config(expected_provider, expected_model, "https://example.com/v1"),
                &egopulse_runtime::llm::HeaderContext::process_global(),
            )
            .expect("provider"),
        );
        let context = egopulse_runtime::test_util::cli_context("override-test");

        let snapshot = state.config_manager.current_blocking();
        let result = state
            .turn_dependencies()
            .llm_for_context_with_snapshot(&context, &snapshot)
            .expect("llm");
        assert_eq!(result.provider_name(), expected_provider);
        assert_eq!(result.model_name(), expected_model);

        let cache = state.llm_cache.lock().expect("lock");
        assert_eq!(cache.len(), 0);
    }

    #[tokio::test]
    async fn build_app_state_includes_runtime_status() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = test_config_for_runtime(dir.path().to_str().expect("utf8").to_string());
        let state = build_app_state_with_path(config, None)
            .await
            .expect("build state");
        let snap = state.runtime_status.snapshot();
        assert!(!snap.version.is_empty());
        assert!(snap.pid > 0);
        assert!(!snap.started_at.is_empty());
    }

    #[test]
    fn cap_observations_per_key_keeps_newest_n_for_shared_keys() {
        let mk = |created_at: &str, input: i64| CalibrationObservation {
            provider: "p".into(),
            model: "m".into(),
            request_kind: "agent_loop".into(),
            has_tools: true,
            estimated_tokens: 100,
            input_tokens: input,
            created_at: created_at.into(),
        };
        // Simulate two databases each contributing observations for one key,
        // already individually capped but exceeding N once merged.
        let mut observations = vec![
            mk("2026-01-01T00:00:01Z", 1),
            mk("2026-01-01T00:00:02Z", 2),
            mk("2026-01-01T00:00:03Z", 3),
            mk("2026-01-01T00:00:04Z", 4),
            mk("2026-01-01T00:00:05Z", 5),
            mk("2026-01-01T00:00:06Z", 6),
        ];

        AppState::cap_observations_per_key(&mut observations, 3);

        // Assert: only the 3 newest (4, 5, 6), oldest-first
        assert_eq!(observations.len(), 3);
        assert_eq!(observations[0].input_tokens, 4);
        assert_eq!(observations[1].input_tokens, 5);
        assert_eq!(observations[2].input_tokens, 6);
    }

    fn build_sleep_state(dir: &tempfile::TempDir) -> AppState {
        let config = test_config_for_runtime(dir.path().to_str().expect("utf8").to_string());
        build_sleep_app_state_with_path(config, None).expect("build sleep state")
    }

    #[test]
    fn db_for_routes_normal_and_secret_scopes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = build_sleep_state(&dir);
        let secret_path = dir.path().join("runtime").join("secret.db");
        let secret_db = Arc::new(Database::new_secret(&secret_path).expect("secret db"));
        state.secret_db = Some(Arc::clone(&secret_db));

        let normal_db = state.db_for(ConversationScope::Normal);
        let secret_result = state.db_for(ConversationScope::Secret);

        assert!(
            Arc::ptr_eq(&normal_db, &state.db),
            "Normal scope must return the primary database"
        );
        assert!(
            Arc::ptr_eq(&secret_result, &secret_db),
            "Secret scope must return the isolated secret database"
        );
        assert!(
            !Arc::ptr_eq(&normal_db, &secret_result),
            "Normal and Secret scopes must return different databases"
        );
    }

    #[tokio::test]
    async fn runtime_starts_with_local_api_when_external_channels_are_disabled() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = test_config_for_runtime(dir.path().to_str().expect("utf8").to_string());
        config.channels.clear();
        let socket_path =
            egopulse_runtime::local_api::socket_path(std::path::Path::new(&config.state_root));

        let state = build_app_state_with_path(config, None)
            .await
            .expect("build state");

        let runtime = tokio::spawn(start_channels(state.clone()));
        for _ in 0..20 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert!(socket_path.exists(), "runtime should expose the local API");

        state.supervisor.shutdown().await;
        runtime.abort();
        let _ = runtime.await;
        assert!(
            !socket_path.exists(),
            "runtime shutdown should remove socket"
        );
    }

    #[tokio::test]
    async fn runtime_registers_memory_recall_in_the_tool_registry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = test_config_for_runtime(dir.path().to_str().expect("utf8").to_string());
        let state = build_app_state_with_path(config, None)
            .await
            .expect("build state");
        let definitions = state
            .tools
            .definitions_async(&egopulse_runtime::tools::mcp::McpScope::all())
            .await;

        assert!(definitions.iter().any(|def| def.name == "memory_recall"));
        assert!(state.tools.is_read_only("memory_recall").await);
    }

    #[test]
    #[should_panic(expected = "secret db required but not initialized")]
    fn db_for_panics_when_secret_db_uninitialized() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = build_sleep_state(&dir);
        let _ = state.db_for(ConversationScope::Secret);
    }
}
