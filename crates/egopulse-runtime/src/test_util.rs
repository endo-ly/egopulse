//! テスト全体で共有されるヘルパー関数。
//!
//! 各モジュールの `#[cfg(test)]` ブロックから `crate::test_util::*` で利用する。

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::agent_loop::prompt::SoulAgentsLoader;
use crate::assets::AssetStore;
use crate::config::{
    AgentConfig, AgentId, ChannelConfig, ChannelName, Config, ConfigManager, ProviderConfig,
    ProviderId, secret_ref::ResolvedValue,
};
use crate::conversation::{ConversationEventBus, ConversationScope};
use crate::llm::calibration::UsageCalibrator;
use crate::llm::{PROVIDER_CACHE_CAP, ProviderCache};
use crate::memory::MemoryLoader;
use crate::observability::status::RuntimeStatus;
use crate::ports::TurnSupervisor;
use crate::ports::channel::{ChannelAdapter, ChannelDirectory};
use crate::skills::SkillManager;
use crate::storage::Database;
use crate::tools::ToolRegistry;
use crate::turn::TurnContext;
use crate::turn::observer::TurnObserverRegistry;
use crate::turn::scheduler::{ActiveTurnTracker, TurnScheduler, TurnTracker};
use crate::turn_contract::{ScheduledTurn, SubmitOutcome, TurnSubmitter};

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

/// Wraps a legacy message-array JSON body in the session snapshot envelope.
use std::sync::{LazyLock, MutexGuard};

static ENV_MUTEX: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// 環境変数のスコープガード。Drop時に元の値を復元する。
pub struct EnvVarGuard {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    _lock: MutexGuard<'static, ()>,
}

impl EnvVarGuard {
    /// 環境変数を設定し、元の値を保持するガードを作成する。
    pub fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let original = std::env::var_os(key);
        unsafe {
            std::env::set_var(key, value);
        }
        Self {
            saved: vec![(key, original)],
            _lock: lock,
        }
    }

    /// 追加の環境変数を同じガード内で設定する。
    ///
    /// 同一ガード内で複数の環境変数を管理できるため、ミューテックスの再取得不要。
    pub fn also_set(mut self, key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        if self.saved.iter().any(|(k, _)| *k == key) {
            unsafe {
                std::env::set_var(key, value);
            }
            return self;
        }
        let original = std::env::var_os(key);
        unsafe {
            std::env::set_var(key, value);
        }
        self.saved.push((key, original));
        self
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        for (key, original) in self.saved.iter().rev() {
            match original {
                Some(value) => unsafe {
                    std::env::set_var(key, value);
                },
                None => unsafe {
                    std::env::remove_var(key);
                },
            }
        }
    }
}

pub fn session_envelope(messages: &str) -> String {
    format!(r#"{{"version":1,"messages":{messages}}}"#)
}

/// テスト用の最小 Config を生成する。
///
/// OpenAI プロバイダ (`sk-test`) を含み、`state_root` 配下に一時ディレクトリを置く。
pub fn test_config(state_root: &str) -> Config {
    Config {
        default_provider: ProviderId::new("openai"),
        default_model: Some("gpt-4o-mini".to_string()),
        providers: HashMap::from([(
            ProviderId::new("openai"),
            ProviderConfig::new(
                "OpenAI".to_string(),
                "https://api.openai.com/v1".to_string(),
                Some(ResolvedValue::Literal("sk-test".to_string())),
                "gpt-4o-mini".to_string(),
                HashMap::from([(
                    "gpt-4o-mini".to_string(),
                    crate::config::ModelConfig::default(),
                )]),
            ),
        )]),
        state_root: state_root.to_string(),
        log_level: "info".to_string(),
        compaction: crate::config::CompactionConfig::default(),
        max_history_messages: 50,
        channels: HashMap::from([(
            ChannelName::new("web"),
            ChannelConfig {
                enabled: Some(true),
                host: Some("127.0.0.1".to_string()),
                port: Some(10961),
                ..Default::default()
            },
        )]),
        default_agent: AgentId::new("default"),
        agents: HashMap::from([(
            AgentId::new("default"),
            AgentConfig {
                label: "Default Agent".to_string(),
                ..Default::default()
            },
        )]),
        timezone: "UTC".to_string(),
        sleep_batch: crate::config::SleepBatchConfig::default(),
        pulse: crate::config::PulseConfig::default(),
        db: crate::config::DatabaseConfig::default(),
        web_fetch: crate::config::web_fetch::WebFetchConfig::default(),
        webhooks: crate::config::WebhooksConfig::default(),
    }
}

use std::path::Path;

/// テスト用のワークスペースと `RuntimePathPolicy` を生成する。
pub fn test_policy(
    state_root: &Path,
) -> (
    crate::tools::test_support::RuntimePathPolicy,
    std::path::PathBuf,
) {
    let config = test_config(state_root.to_str().expect("utf8"));
    let workspace = config.workspace_dir().expect("workspace_dir");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    (
        crate::tools::test_support::RuntimePathPolicy::new(
            config.runtime_dir(),
            config.agents_dir(),
            workspace.clone(),
        ),
        workspace,
    )
}

/// 最小限のプロバイダ定義からテスト用 `ResolvedLlmConfig` を生成する。
pub fn llm_config(
    provider: &str,
    model: &str,
    base_url: impl Into<String>,
    api_key: Option<&str>,
) -> crate::config::ResolvedLlmConfig {
    let provider_config = ProviderConfig::new(
        provider.to_string(),
        base_url.into(),
        api_key.map(|value| ResolvedValue::Literal(value.to_string())),
        model.to_string(),
        HashMap::from([(model.to_string(), crate::config::ModelConfig::default())]),
    );
    crate::config::ResolvedLlmConfig::from_provider(
        provider.to_string(),
        &provider_config,
        model.to_string(),
        None,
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
            None => SubmitOutcome::Rejected(crate::turn_contract::RejectReason::Internal),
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
    let config = test_config(state_root);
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
    let db = db.unwrap_or_else(|| Arc::new(Database::new(&config.db_path()).expect("db")));
    let secret_db = if config.needs_secret_db() {
        Some(Arc::new(
            Database::new_secret(&config.secret_db_path()).expect("secret db"),
        ))
    } else {
        None
    };
    let channels: Arc<dyn ChannelDirectory> =
        channels.unwrap_or_else(|| Arc::new(TestChannelRegistry::new()));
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
        assets: Arc::new(AssetStore::new(&config.assets_dir()).expect("assets")),
        usage_calibrator: Arc::new(UsageCalibrator::new()),
        active_turns: Arc::new(ActiveTurnTracker::new()),
        conversation_events: Arc::new(ConversationEventBus::default()),
        turn_scheduler: Arc::new(TurnScheduler::new()),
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

/// テスト用 CLI SurfaceContext。
pub fn cli_context(session: &str) -> crate::conversation::SurfaceContext {
    crate::conversation::SurfaceContext {
        channel: "cli".to_string(),
        surface_user: "user".to_string(),
        surface_thread: session.to_string(),
        chat_type: "cli".to_string(),
        agent_id: "default".to_string(),
        channel_log_chat_id: None,
        chain_depth: 0,
        origin_id: String::new(),
        trace_id: String::new(),
        scope: ConversationScope::Normal,
        request_key: String::new(),
    }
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
pub fn state_root_dotenv(config: &Config) -> crate::config::secret_ref::DotenvFile {
    crate::config::secret_ref::DotenvFile::for_config(Some(
        &std::path::Path::new(&config.state_root).join("egopulse.config.yaml"),
    ))
}

/// Tests run bash directly; the sandbox has its own tests.
pub fn unisolated_bash() -> crate::tools::BashSandbox {
    crate::tools::BashSandbox::unisolated("tests run bash without a sandbox")
}

/// Shared storage fixtures for the recall engine and recall storage tests.
#[cfg(test)]
pub mod recall_fixture {
    use std::sync::Arc;

    use rusqlite::params;

    use crate::storage::{
        Database, EpisodeEventCertainty, EpisodeEventKind, EpisodeRollup, MessageKind,
        RollupGranularity, SenderKind,
    };

    pub fn test_db() -> (Arc<Database>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = Arc::new(Database::new(&db_path).expect("db"));
        (db, dir)
    }

    pub fn insert_chat(db: &Database, chat_id: i64, agent_id: &str, chat_type: &str) {
        let conn = db.get_conn().expect("conn");
        conn.execute(
            "INSERT INTO chats (chat_id, chat_title, chat_type, last_message_time, channel, external_chat_id, agent_id)
             VALUES (?1, NULL, ?2, '2026-01-01T00:00:00Z', 'web', ?3, ?4)",
            params![
                chat_id,
                chat_type,
                format!("ext-{chat_id}"),
                agent_id
            ],
        )
        .expect("insert chat");
    }

    pub struct MessageRow {
        pub id: String,
        pub chat_id: i64,
        pub seq: Option<i64>,
        pub sender_kind: SenderKind,
        pub message_kind: MessageKind,
        pub timestamp: String,
        pub content: String,
        pub parent_message_id: Option<String>,
    }

    impl Default for MessageRow {
        fn default() -> Self {
            Self {
                id: String::new(),
                chat_id: 1,
                seq: Some(1),
                sender_kind: SenderKind::User,
                message_kind: MessageKind::Message,
                timestamp: "2026-01-01T00:00:00Z".to_string(),
                content: String::new(),
                parent_message_id: None,
            }
        }
    }

    pub fn insert_message(db: &Database, row: MessageRow) {
        let conn = db.get_conn().expect("conn");
        conn.execute(
            "INSERT INTO messages
                 (id, chat_id, sender_id, content, sender_kind, timestamp, message_kind, seq,
                  parent_message_id)
             VALUES (?1, ?2, 'sender', ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                row.id,
                row.chat_id,
                row.content,
                row.sender_kind.to_string(),
                row.timestamp,
                row.message_kind.to_string(),
                row.seq,
                row.parent_message_id
            ],
        )
        .expect("insert message");
    }

    pub struct EventRow {
        pub id: String,
        pub agent_id: String,
        pub experienced_at: String,
        pub kind: EpisodeEventKind,
        pub title: String,
        pub body_md: String,
        pub ripple_strength: i64,
        pub certainty: EpisodeEventCertainty,
        pub source_refs_json: Option<String>,
    }

    impl Default for EventRow {
        fn default() -> Self {
            Self {
                id: String::new(),
                agent_id: "agent-a".to_string(),
                experienced_at: "2026-01-01T00:00:00Z".to_string(),
                kind: EpisodeEventKind::Insight,
                title: "title".to_string(),
                body_md: "body".to_string(),
                ripple_strength: 3,
                certainty: EpisodeEventCertainty::Stated,
                source_refs_json: None,
            }
        }
    }

    pub fn insert_event(db: &Database, row: EventRow) {
        let conn = db.get_conn().expect("conn");
        conn.execute(
            "INSERT INTO episode_events
                 (id, agent_id, experienced_at, encoded_at, kind, title, body_md,
                  ripple_strength, certainty, sleep_run_id, source_refs_json,
                  created_at, updated_at)
             VALUES (?1, ?2, ?3, '2026-01-01T00:00:00Z', ?4, ?5, ?6,
                     ?7, ?8, 'run-test', ?9, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            params![
                row.id,
                row.agent_id,
                row.experienced_at,
                row.kind.to_string(),
                row.title,
                row.body_md,
                row.ripple_strength,
                row.certainty.to_string(),
                row.source_refs_json
            ],
        )
        .expect("insert event");
    }

    pub struct RollupRow {
        pub id: String,
        pub agent_id: String,
        pub granularity: RollupGranularity,
        pub period_key: String,
        pub period_start: String,
        pub period_end_exclusive: String,
        pub summary_md: String,
        pub max_ripple: i64,
        pub event_count: i64,
    }

    impl Default for RollupRow {
        fn default() -> Self {
            Self {
                id: String::new(),
                agent_id: "agent-a".to_string(),
                granularity: RollupGranularity::Week,
                period_key: String::new(),
                period_start: "2026-01-01T00:00:00Z".to_string(),
                period_end_exclusive: "2026-01-08T00:00:00Z".to_string(),
                summary_md: "summary".to_string(),
                max_ripple: 3,
                event_count: 1,
            }
        }
    }

    pub fn insert_rollup(db: &Database, row: RollupRow) {
        let rollup = EpisodeRollup {
            id: row.id,
            agent_id: row.agent_id,
            granularity: row.granularity,
            period_key: row.period_key,
            period_start: row.period_start,
            period_end_exclusive: row.period_end_exclusive,
            summary_md: row.summary_md,
            max_ripple: row.max_ripple,
            event_count: row.event_count,
            source_fingerprint: None,
            generated_run_id: "run-test".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        };
        db.upsert_episode_rollup(&rollup).expect("insert rollup");
    }
}
