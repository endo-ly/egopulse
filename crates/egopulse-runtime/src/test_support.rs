//! テスト全体で共有されるヘルパー関数。
//!
//! 各モジュールの `#[cfg(test)]` ブロックから `crate::test_support::*` で利用する。

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::agent_loop::prompt::SoulAgentsLoader;
use crate::llm::calibration::UsageCalibrator;
use crate::llm::{PROVIDER_CACHE_CAP, ProviderCache};
use crate::tools::ToolRegistry;
use crate::turn::TurnContext;
use crate::turn::observer::TurnObserverRegistry;
use crate::turn::scheduler::{ActiveTurnTracker, TurnScheduler, TurnTracker};
use egopulse_core::assets::AssetStore;
use egopulse_core::config::{Config, ConfigManager};
use egopulse_core::conversation::{ConversationEventBus, ConversationScope, NotificationEventBus};
use egopulse_core::observability::status::RuntimeStatus;
use egopulse_core::ports::TurnSupervisor;
use egopulse_core::ports::channel::{ChannelAdapter, ChannelDirectory};
use egopulse_core::skills::SkillManager;
use egopulse_core::turn_contract::{ScheduledTurn, SubmitOutcome, TurnSubmitter};
use egopulse_storage::memory::MemoryLoader;
use egopulse_storage::storage::Database;

/// Whether `pid` is still executing; a killed, unreaped process is not.
#[cfg(target_os = "linux")]
pub fn process_running(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(") ")
            .is_some_and(|(_, rest)| !rest.starts_with('Z'))
    })
}

/// Lightweight channel directory used by runtime unit tests.
#[derive(Default)]
pub struct TestChannelRegistry {
    adapters: HashMap<String, Arc<dyn ChannelAdapter>>,
}

impl TestChannelRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, adapter: Arc<dyn ChannelAdapter>) {
        self.adapters.insert(adapter.name().to_string(), adapter);
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn ChannelAdapter>> {
        self.adapters.get(name)
    }

    pub fn names(&self) -> Vec<&str> {
        self.adapters.keys().map(String::as_str).collect()
    }
}

impl ChannelDirectory for TestChannelRegistry {
    fn get(&self, name: &str) -> Option<Arc<dyn ChannelAdapter>> {
        TestChannelRegistry::get(self, name).cloned()
    }

    fn names(&self) -> Vec<String> {
        TestChannelRegistry::names(self)
            .into_iter()
            .map(str::to_owned)
            .collect()
    }
}

/// Minimal supervisor used by runtime tests without the composition root.
pub struct TestSupervisor {
    accepting: AtomicBool,
    shutting_down: AtomicBool,
    token: CancellationToken,
    turns: Mutex<Vec<JoinHandle<()>>>,
}

impl TestSupervisor {
    pub fn new() -> Self {
        Self {
            accepting: AtomicBool::new(true),
            shutting_down: AtomicBool::new(false),
            token: CancellationToken::new(),
            turns: Mutex::new(Vec::new()),
        }
    }
}

impl Default for TestSupervisor {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl TurnSupervisor for TestSupervisor {
    fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    fn accepting_inputs(&self) -> bool {
        self.accepting.load(Ordering::Acquire)
    }

    fn start_accepting(&self) {
        self.accepting.store(true, Ordering::Release);
    }

    fn shutdown_token(&self) -> CancellationToken {
        self.token.clone()
    }

    fn spawn_turn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) {
        let handle = tokio::spawn(future);
        self.turns.lock().expect("turns").push(handle);
    }

    async fn shutdown(&self) {
        self.accepting.store(false, Ordering::Release);
        self.shutting_down.store(true, Ordering::Release);
        self.token.cancel();
        let handles = {
            let mut turns = self.turns.lock().expect("turns");
            std::mem::take(&mut *turns)
        };
        for handle in handles {
            let _ = handle.await;
        }
    }
}

/// テスト用のワークスペースと `RuntimePathPolicy` を生成する。
#[cfg(test)]
pub(crate) fn test_policy(
    state_root: &std::path::Path,
) -> (
    crate::tools::path_guard::RuntimePathPolicy,
    std::path::PathBuf,
) {
    let config = egopulse_core::test_support::test_config(state_root.to_str().expect("utf8"));
    let workspace = config.workspace_dir().expect("workspace_dir");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    (
        crate::tools::path_guard::RuntimePathPolicy::new(
            config.runtime_dir(),
            config.agents_dir(),
            workspace.clone(),
        ),
        workspace,
    )
}

/// Test turn submitter bound to a `TurnContext` rather than the binary's `AppState`.
pub struct TestTurnIntake {
    runtime: OnceLock<Weak<TurnContext>>,
}

impl TestTurnIntake {
    pub fn new() -> Self {
        Self {
            runtime: OnceLock::new(),
        }
    }

    pub fn bind(&self, state: &Arc<TurnContext>) {
        self.runtime
            .set(Arc::downgrade(state))
            .expect("TestTurnIntake must be bound exactly once");
    }
}

impl Default for TestTurnIntake {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl TurnSubmitter for TestTurnIntake {
    async fn submit_turn(&self, turn: ScheduledTurn) -> SubmitOutcome {
        match self.runtime.get().and_then(Weak::upgrade) {
            Some(context) => crate::turn::submit_scheduled_turn(&context, turn).await,
            None => SubmitOutcome::Rejected(egopulse_core::turn_contract::RejectReason::Internal),
        }
    }
}

/// Builds a test context for sleep/pulse tests that need no channel registry.
pub fn build_sleep_state(config: Config, config_path: Option<std::path::PathBuf>) -> TurnContext {
    build_state_with_config(config, None, config_path, None, None)
}

/// Builds a test turn context with an injectable LLM provider.
pub fn build_state_with_provider(
    state_root: &str,
    llm: Box<dyn crate::llm::LlmProvider>,
) -> TurnContext {
    let config = egopulse_core::test_support::test_config(state_root);
    build_state_with_config(config, Some(Arc::from(llm)), None, None, None)
}

/// Builds a test turn context without the composition root's TurnContext wrapper.
pub fn build_state_with_config(
    config: Config,
    llm_override: Option<Arc<dyn crate::llm::LlmProvider>>,
    config_path: Option<std::path::PathBuf>,
    db: Option<Arc<Database>>,
    channels: Option<Arc<dyn ChannelDirectory>>,
) -> TurnContext {
    let config_manager = Arc::new(ConfigManager::new(config.clone(), config_path.as_deref()));
    let skills = Arc::new(SkillManager::from_dirs(
        config.user_skills_dir().expect("user_skills_dir"),
        config.skills_dir().expect("skills_dir"),
    ));
    let db = db.unwrap_or_else(|| {
        Arc::new(egopulse_storage::test_support::open_database(&config.db_path()).expect("db"))
    });
    let secret_db = if config.needs_secret_db() {
        Some(Arc::new(
            egopulse_storage::test_support::open_secret_database(&config.secret_db_path())
                .expect("secret db"),
        ))
    } else {
        None
    };
    let channels: Arc<dyn ChannelDirectory> =
        channels.unwrap_or_else(|| Arc::new(TestChannelRegistry::new()));
    let assets = Arc::new(AssetStore::new(&config.assets_dir()).expect("assets"));
    let speech = Arc::new(crate::speech::SpeechService::new(
        Arc::clone(&config_manager),
        Arc::clone(&assets),
    ));
    let runtime_status = Arc::new(RuntimeStatus::new());
    TurnContext {
        db,
        secret_db,
        config: config.clone(),
        config_manager,
        config_path,
        llm_override,
        llm_cache: Arc::new(Mutex::new(ProviderCache::new(PROVIDER_CACHE_CAP))),
        tools: Arc::new(ToolRegistry::new(
            &config,
            Arc::clone(&skills),
            state_root_dotenv(&config),
            unisolated_bash(),
        )),
        skills,
        soul_agents: Arc::new(SoulAgentsLoader::new(&config)),
        memory_loader: Arc::new(MemoryLoader::new(
            std::path::PathBuf::from(&config.state_root).join("agents"),
        )),
        assets,
        speech,
        usage_calibrator: Arc::new(UsageCalibrator::new()),
        active_turns: Arc::new(ActiveTurnTracker::new()),
        conversation_events: Arc::new(ConversationEventBus::default()),
        notification_events: Arc::new(NotificationEventBus::default()),
        turn_scheduler: Arc::new(TurnScheduler::new()),
        dispatcher_wake: Arc::new(tokio::sync::Notify::new()),
        turn_tracker: Arc::new(TurnTracker::new()),
        turn_observers: Arc::new(TurnObserverRegistry::new()),
        runtime_status,
        channels,
        supervisor: Arc::new(TestSupervisor::new()),
    }
}

/// Builds a second context over the same state root to simulate a restart.
pub fn build_state_for_restart_simulation(
    config: Config,
    llm_override: Option<Arc<dyn crate::llm::LlmProvider>>,
    config_path: Option<std::path::PathBuf>,
    db: Option<Arc<Database>>,
    channels: Option<Arc<dyn ChannelDirectory>>,
) -> TurnContext {
    build_state_with_config(config, llm_override, config_path, db, channels)
}

/// テスト用 ToolExecutionContext。
pub fn test_tool_context() -> crate::tools::ToolExecutionContext {
    crate::tools::ToolExecutionContext {
        chat_id: 1,
        channel: "cli".to_string(),
        surface_thread: "demo".to_string(),
        chat_type: "cli".to_string(),
        agent_id: "default".to_string(),
        channel_log_chat_id: None,
        chain_depth: 0,
        origin_id: String::new(),
        turn_id: String::new(),
        skill_env: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        scope: ConversationScope::Normal,
        config_snapshot: None,
        tool_call_id: String::new(),
    }
}

/// The secrets file of a test config, laid out as in production: the config
/// file and its `.env` live directly under the state root.
pub fn state_root_dotenv(config: &Config) -> egopulse_core::config::secret_ref::DotenvFile {
    egopulse_core::config::secret_ref::DotenvFile::for_config(Some(
        &std::path::Path::new(&config.state_root).join("egopulse.config.yaml"),
    ))
}

/// Tests run bash directly; the sandbox has its own tests.
pub fn unisolated_bash() -> crate::tools::BashSandbox {
    crate::tools::BashSandbox::unisolated("tests run bash without a sandbox")
}
