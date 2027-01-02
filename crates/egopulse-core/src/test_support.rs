//! Shared test fixtures for core types, configuration, and conversation contexts.

use std::collections::HashMap;
use std::sync::{LazyLock, MutexGuard};

use crate::config::{
    AgentConfig, AgentId, ChannelConfig, ChannelName, Config, ModelConfig, ProviderConfig,
    ProviderId, ResolvedLlmConfig, secret_ref::ResolvedValue,
};
use crate::conversation::{ConversationScope, SurfaceContext};

static ENV_MUTEX: LazyLock<std::sync::Mutex<()>> = LazyLock::new(|| std::sync::Mutex::new(()));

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
                HashMap::from([("gpt-4o-mini".to_string(), ModelConfig::default())]),
            ),
        )]),
        state_root: state_root.to_string(),
        log_level: "info".to_string(),
        compaction: crate::config::CompactionConfig::default(),
        max_history_messages: crate::config::DEFAULT_MAX_HISTORY_MESSAGES,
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
        speech: crate::config::SpeechConfig::default(),
    }
}

/// 最小限のプロバイダ定義からテスト用 `ResolvedLlmConfig` を生成する。
pub fn llm_config(
    provider: &str,
    model: &str,
    base_url: impl Into<String>,
    api_key: Option<&str>,
) -> ResolvedLlmConfig {
    let provider_config = ProviderConfig::new(
        provider.to_string(),
        base_url.into(),
        api_key.map(|value| ResolvedValue::Literal(value.to_string())),
        model.to_string(),
        HashMap::from([(model.to_string(), ModelConfig::default())]),
    );
    ResolvedLlmConfig::from_provider(
        provider.to_string(),
        &provider_config,
        model.to_string(),
        None,
    )
}

/// テスト用 CLI SurfaceContext。
pub fn cli_context(session: &str) -> SurfaceContext {
    SurfaceContext {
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

/// Sets a channel's resolved auth token together with its persisted YAML form.
pub fn set_channel_auth_token(config: &mut Config, channel: &ChannelName, token: &str) {
    let resolved = ResolvedValue::Literal(token.to_string());
    let file_value = resolved.to_yaml_value();
    let channel = config
        .channels
        .get_mut(channel)
        .expect("channel must exist in test config");
    channel.auth_token = Some(resolved);
    channel.file_auth_token = Some(file_value);
}
