use std::collections::{BTreeMap, HashMap};
use std::ops::RangeInclusive;
use std::path::Path;

use secrecy::SecretString;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use url::Url;

use crate::error::ConfigError;
use crate::ports::speech::ResolvedVoice;

use super::model_metadata::ModelMetadata;
use super::secret_ref::ResolvedValue;

// ---------------------------------------------------------------------------
// Lowercase newtype macro
// ---------------------------------------------------------------------------

/// Declares a trim + lowercase string newtype with standard trait impls.
macro_rules! define_lowercase_id {
    (
        $(#[$struct_meta:meta])*
        $vis:vis struct $name:ident
    ) => {
        $(#[$struct_meta])*
        #[derive(Clone, Debug, Hash, Eq, PartialEq, Ord, PartialOrd)]
        $vis struct $name(String);

        impl $name {
            /// Creates a new identifier after trimming whitespace and lowercasing.
            $vis fn new(s: &str) -> Self {
                Self(s.trim().to_ascii_lowercase())
            }

            /// Returns the identifier as a string slice.
            $vis fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl std::borrow::Borrow<str> for $name {
            fn borrow(&self) -> &str {
                &self.0
            }
        }

        impl From<&str> for $name {
            fn from(s: &str) -> Self {
                Self::new(s)
            }
        }
    };
}

define_lowercase_id! {
    /// 小文字正規化済みのプロバイダー識別子。
    pub struct ProviderId
}

define_lowercase_id! {
    /// トリム + 小文字正規化済みのチャネル名。
    pub struct ChannelName
}

define_lowercase_id! {
    /// Trimmed + lowercased TTS provider identifier.
    pub struct TtsProviderId
}

define_lowercase_id! {
    /// Trimmed + lowercased agent identifier.
    pub struct AgentId
}

define_lowercase_id! {
    /// Trimmed + lowercased Discord bot identifier.
    pub struct BotId
}

define_lowercase_id! {
    /// Trimmed + lowercased webhook receiver identifier.
    pub struct WebhookReceiverId
}

#[derive(Clone, Debug, Default)]
pub struct DiscordChannelConfig {
    pub require_mention: bool,
    pub agents: Vec<AgentId>,
    pub multi_agent: bool,
    /// Whether this channel routes conversations to the isolated `secret.db`.
    pub secret: bool,
    /// Whether long-running turns post an editable tool-progress log.
    pub tool_progress: bool,
}

/// Per-chat Telegram configuration stored inside `ChannelConfig.telegram_channels`.
#[derive(Clone, Debug, Default)]
pub struct TelegramChatConfig {
    /// Whether this chat requires an explicit @mention to trigger the bot.
    pub require_mention: bool,
    /// Agents assigned to this chat.
    pub agents: Vec<AgentId>,
    /// Whether this chat operates as a multi-agent room.
    pub multi_agent: bool,
    /// Whether this chat routes conversations to the isolated `secret.db`.
    pub secret: bool,
    /// Whether long-running turns post an editable tool-progress log.
    pub tool_progress: bool,
}

/// Per-bot Telegram configuration stored under `channels.telegram.telegram_bots.<bot_id>`.
///
/// Each bot connects to Telegram with its own token and routes messages to agents
/// based on shared channel config or falls back to the global `default_agent`.
/// Channel-to-agent mappings live at the Telegram level (`channels.telegram.telegram_channels`).
#[derive(Clone)]
pub struct TelegramBotConfig {
    pub token: Option<ResolvedValue>,
    pub file_token: Option<yaml_serde::Value>,
}

impl std::fmt::Debug for TelegramBotConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramBotConfig")
            .field("token", &debug_secret(self.token.as_ref()))
            .finish()
    }
}

/// Per-bot Discord configuration stored under `channels.discord.bots.<bot_id>`.
///
/// Each bot connects to Discord with its own token and routes messages to agents
/// based on shared channel config or falls back to the global `default_agent`.
/// Channel-to-agent mappings live at the Discord level (`channels.discord.channels`).
#[derive(Clone)]
pub struct DiscordBotConfig {
    pub token: Option<ResolvedValue>,
    pub file_token: Option<yaml_serde::Value>,
}

impl std::fmt::Debug for DiscordBotConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscordBotConfig")
            .field("token", &debug_secret(self.token.as_ref()))
            .finish()
    }
}

#[derive(Clone, Default)]
pub struct ChannelConfig {
    pub enabled: Option<bool>,
    pub port: Option<u16>,
    pub host: Option<String>,
    pub auth_token: Option<ResolvedValue>,
    pub file_auth_token: Option<yaml_serde::Value>,
    pub allowed_origins: Option<Vec<String>>,
    pub default_surface: Option<String>,
    pub default_session: Option<String>,
    pub allowed_surfaces: Option<Vec<String>>,
    pub discord_bots: Option<HashMap<BotId, DiscordBotConfig>>,
    /// Shared Discord channel configs at the channel level (`channels.discord.channels`).
    /// Each bot determines channel membership by checking which agents in each
    /// channel's `agents` list have `discord_bot` set to the bot's ID.
    pub discord_channels: Option<HashMap<u64, DiscordChannelConfig>>,
    /// Telegram bot configs under `channels.telegram.telegram_bots`.
    pub telegram_bots: Option<HashMap<BotId, TelegramBotConfig>>,
    /// Telegram channel (group/supergroup) configs under `channels.telegram.telegram_channels`.
    pub telegram_channels: Option<HashMap<i64, TelegramChatConfig>>,
}

impl std::fmt::Debug for ChannelConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelConfig")
            .field("enabled", &self.enabled)
            .field("port", &self.port)
            .field("host", &self.host)
            .field("auth_token", &debug_secret(self.auth_token.as_ref()))
            .field("allowed_origins", &self.allowed_origins)
            .field("default_surface", &self.default_surface)
            .field("default_session", &self.default_session)
            .field("allowed_surfaces", &self.allowed_surfaces)
            .field("discord_bots", &self.discord_bots)
            .field("discord_channels", &self.discord_channels)
            .field("telegram_bots", &self.telegram_bots)
            .field("telegram_channels", &self.telegram_channels)
            .finish()
    }
}

/// Per-model metadata stored inside `ProviderConfig.models`.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ModelConfig {
    /// Maximum context window in tokens for this model.
    ///
    /// When `None`, the bundled model catalog resolves the value, and a model
    /// the catalog does not know uses the custom-model default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<usize>,

    /// Maximum output tokens for this model.
    ///
    /// When `None`, the bundled model catalog resolves the value, and a model
    /// the catalog does not know uses the custom-model default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<usize>,

    /// Optional inline model-specific instructions injected into the system
    /// prompt between SOUL and Core Instructions (wrapped in
    /// `<model-instructions>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_instructions: Option<String>,

    /// Optional path to a file whose contents are used as model-specific
    /// instructions. Relative paths resolve against the config file directory.
    /// Mutually exclusive with [`ModelConfig::model_instructions`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_instructions_file: Option<String>,
}

/// Value of one extra provider header.
///
/// YAML represents a literal value as a string and a generated value as a
/// valueless key (`null`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ProviderHeaderValue {
    /// Sent verbatim.
    Literal(String),
    /// Filled at request time with the identifier of the request scope.
    Generated,
}

impl Serialize for ProviderHeaderValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Literal(value) => serializer.serialize_str(value),
            Self::Generated => serializer.serialize_none(),
        }
    }
}

impl<'de> Deserialize<'de> for ProviderHeaderValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Option::<String>::deserialize(deserializer)? {
            Some(value) => Ok(Self::Literal(value)),
            None => Ok(Self::Generated),
        }
    }
}

#[derive(Clone)]
pub struct ProviderConfig {
    pub label: String,
    pub base_url: String,
    pub api_key: Option<ResolvedValue>,
    pub default_model: String,
    pub models: HashMap<String, ModelConfig>,
    /// Extra HTTP headers sent with every request to this provider.
    ///
    /// A [`ProviderHeaderValue::Generated`] header is filled with a value
    /// derived from the request scope, so each conversation keeps its own
    /// upstream routing and cache identity.
    pub headers: BTreeMap<String, ProviderHeaderValue>,
}

impl ProviderConfig {
    /// Creates a provider definition without extra request headers.
    pub fn new(
        label: String,
        base_url: String,
        api_key: Option<ResolvedValue>,
        default_model: String,
        models: HashMap<String, ModelConfig>,
    ) -> Self {
        Self {
            label,
            base_url,
            api_key,
            default_model,
            models,
            headers: BTreeMap::new(),
        }
    }

    /// Adds extra HTTP headers to this provider definition.
    pub fn with_headers(mut self, headers: BTreeMap<String, ProviderHeaderValue>) -> Self {
        self.headers = headers;
        self
    }
}

impl std::fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderConfig")
            .field("label", &self.label)
            .field("base_url", &self.base_url)
            .field("api_key", &debug_secret(self.api_key.as_ref()))
            .field("default_model", &self.default_model)
            .field("models", &self.models)
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Text-to-speech section of the configuration (`speech:` in YAML).
#[derive(Clone, Debug, Default)]
pub struct SpeechConfig {
    pub tts: Option<TtsConfig>,
}

/// TTS runtime limits and provider definitions (`speech.tts:` in YAML).
#[derive(Clone, Debug, PartialEq)]
pub struct TtsConfig {
    pub default_provider: Option<TtsProviderId>,
    pub max_concurrency: usize,
    pub max_chunk_chars: usize,
    pub cache_max_bytes: u64,
    pub providers: HashMap<TtsProviderId, TtsProviderConfig>,
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            default_provider: None,
            max_concurrency: 1,
            max_chunk_chars: 220,
            cache_max_bytes: 512 * 1024 * 1024,
            providers: HashMap::new(),
        }
    }
}

/// Allowed values for `speech.tts.max_concurrency`.
pub const TTS_MAX_CONCURRENCY_RANGE: RangeInclusive<usize> = 1..=32;
/// Allowed values for `speech.tts.max_chunk_chars`.
pub const TTS_MAX_CHUNK_CHARS_RANGE: RangeInclusive<usize> = 20..=4096;
/// Minimum size of the synthesized audio cache.
pub const TTS_CACHE_MIN_BYTES: u64 = 1024 * 1024;

/// Synthesis timeout applied when a provider does not set one.
pub const DEFAULT_TTS_TIMEOUT_SECS: u64 = 60;
/// Idle time after which a worker process is stopped by default.
pub const DEFAULT_TTS_IDLE_TIMEOUT_SECS: u64 = 300;
/// Audio format requested from OpenAI-compatible providers by default.
pub const DEFAULT_TTS_RESPONSE_FORMAT: &str = "wav";

/// One TTS provider definition, selected by its `kind`.
#[derive(Clone, PartialEq)]
pub enum TtsProviderConfig {
    /// One-shot command provider.
    Command {
        command: Vec<String>,
        timeout_secs: u64,
        options: BTreeMap<String, serde_json::Value>,
    },
    /// Resident worker process provider.
    Worker {
        command: Vec<String>,
        idle_timeout_secs: u64,
        timeout_secs: u64,
        options: BTreeMap<String, serde_json::Value>,
    },
    /// OpenAI-compatible speech HTTP provider.
    OpenaiSpeech {
        base_url: String,
        model: String,
        api_key: Option<ResolvedValue>,
        response_format: String,
        timeout_secs: u64,
        options: BTreeMap<String, serde_json::Value>,
    },
}

impl TtsProviderConfig {
    /// Returns the synthesis timeout shared by every provider kind.
    pub fn timeout_secs(&self) -> u64 {
        match self {
            Self::Command { timeout_secs, .. }
            | Self::Worker { timeout_secs, .. }
            | Self::OpenaiSpeech { timeout_secs, .. } => *timeout_secs,
        }
    }
}

impl std::fmt::Debug for TtsProviderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Command {
                command,
                timeout_secs,
                options,
            } => f
                .debug_struct("Command")
                .field("command", command)
                .field("timeout_secs", timeout_secs)
                .field("options", options)
                .finish(),
            Self::Worker {
                command,
                idle_timeout_secs,
                timeout_secs,
                options,
            } => f
                .debug_struct("Worker")
                .field("command", command)
                .field("idle_timeout_secs", idle_timeout_secs)
                .field("timeout_secs", timeout_secs)
                .field("options", options)
                .finish(),
            Self::OpenaiSpeech {
                base_url,
                model,
                api_key,
                response_format,
                timeout_secs,
                options,
            } => f
                .debug_struct("OpenaiSpeech")
                .field("base_url", base_url)
                .field("model", model)
                .field("api_key", &debug_secret(api_key.as_ref()))
                .field("response_format", response_format)
                .field("timeout_secs", timeout_secs)
                .field("options", options)
                .finish(),
        }
    }
}

/// Voice assigned to one agent (`agents.<id>.voice:` in YAML).
///
/// Exactly one of `file` and `preset` must be set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentVoiceConfig {
    /// Voice model file name placed under the agent voice directory.
    pub file: Option<String>,
    /// Provider preset name.
    pub preset: Option<String>,
    /// TTS provider override; falls back to `speech.tts.default_provider`.
    pub provider: Option<TtsProviderId>,
}

/// The speech provider and voice resolved for one agent.
#[derive(Clone, Debug)]
pub struct ResolvedAgentSpeech {
    /// Selected TTS provider.
    pub provider_id: TtsProviderId,
    /// Selected TTS provider definition.
    pub provider: TtsProviderConfig,
    /// Selected voice.
    pub voice: ResolvedVoice,
}

#[derive(Clone)]
pub struct ResolvedLlmConfig {
    pub provider: String,
    pub label: String,
    pub base_url: String,
    pub api_key: Option<SecretString>,
    pub model: String,
    /// Resolved context window and output limit of `model`.
    pub model_metadata: ModelMetadata,
    pub reasoning_effort: Option<String>,
    pub headers: BTreeMap<String, ProviderHeaderValue>,
}

/// Where a resolved provider or model value came from in the resolution chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LlmSettingSource {
    /// `agents.<id>.profiles.<channel>`
    Profile,
    /// `agents.<id>`
    Agent,
    /// `default_provider` / `default_model`
    GlobalDefault,
    /// `providers.<id>.default_model`
    ProviderDefault,
}

/// Resolution sources of the provider and model in a [`ResolvedLlmConfig`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LlmOrigin {
    pub provider: LlmSettingSource,
    pub model: LlmSettingSource,
}

impl std::fmt::Debug for ResolvedLlmConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedLlmConfig")
            .field("provider", &self.provider)
            .field("label", &self.label)
            .field("base_url", &self.base_url)
            .field("api_key", &debug_secret(self.api_key.as_ref()))
            .field("model", &self.model)
            .field("model_metadata", &self.model_metadata)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl PartialEq for ResolvedLlmConfig {
    fn eq(&self, other: &Self) -> bool {
        self.provider == other.provider
            && self.label == other.label
            && self.base_url == other.base_url
            && self.model == other.model
            && self.model_metadata == other.model_metadata
            && self.reasoning_effort == other.reasoning_effort
            && self.headers == other.headers
    }
}

impl Eq for ResolvedLlmConfig {}

impl ResolvedLlmConfig {
    /// Builds a resolved config from a provider definition and the selected model.
    pub(crate) fn from_provider(
        provider_id: String,
        provider: &ProviderConfig,
        model: String,
        reasoning_effort: Option<String>,
    ) -> Self {
        let model_metadata =
            super::model_metadata::resolve_for_provider(&provider_id, provider, &model);
        Self {
            provider: provider_id,
            label: provider.label.clone(),
            base_url: provider.base_url.clone(),
            api_key: provider
                .api_key
                .as_ref()
                .map(ResolvedValue::to_secret_string),
            model,
            model_metadata,
            reasoning_effort,
            headers: provider.headers.clone(),
        }
    }

    /// Returns `true` when any header requires a request-scope value.
    ///
    /// Such a configuration needs the durable installation identity; every
    /// other configuration keeps the provider cache independent of it.
    pub fn has_generated_headers(&self) -> bool {
        self.headers
            .values()
            .any(|value| matches!(value, ProviderHeaderValue::Generated))
    }

    /// Cache key that mixes in the `ConfigSnapshot` revision.
    ///
    /// A credential change produces a new revision, so it never reuses a
    /// provider created under an old config generation.
    pub fn cache_key_with_revision(&self, revision: u64) -> u64 {
        use std::hash::{Hash, Hasher};

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        revision.hash(&mut hasher);
        self.provider.hash(&mut hasher);
        self.label.hash(&mut hasher);
        self.base_url.hash(&mut hasher);
        self.model.hash(&mut hasher);
        self.reasoning_effort.hash(&mut hasher);
        self.headers.hash(&mut hasher);
        if let Some(key) = &self.api_key {
            secrecy::ExposeSecret::expose_secret(key).hash(&mut hasher);
        }
        hasher.finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SleepBatchConfig {
    pub provider: Option<ProviderId>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub enabled: bool,
    pub schedule: Option<String>,
    pub agents: Option<Vec<AgentId>>,
    pub retry_max_attempts: u32,
    pub retry_interval_minutes: u32,
}

impl Default for SleepBatchConfig {
    fn default() -> Self {
        Self {
            provider: None,
            model: None,
            reasoning_effort: None,
            enabled: false,
            schedule: None,
            agents: None,
            retry_max_attempts: 3,
            retry_interval_minutes: 5,
        }
    }
}

impl SleepBatchConfig {
    pub fn scheduler_enabled(&self) -> bool {
        self.enabled
    }

    /// Whether every setting equals its default.
    pub(super) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Whether any retry setting differs from its default.
    pub(super) fn has_custom_retry(&self) -> bool {
        let defaults = Self::default();
        self.retry_max_attempts != defaults.retry_max_attempts
            || self.retry_interval_minutes != defaults.retry_interval_minutes
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PulseConfig {
    pub tick_interval_secs: u64,
}

impl Default for PulseConfig {
    fn default() -> Self {
        Self {
            tick_interval_secs: 60,
        }
    }
}

/// Backup schedule and retention settings for the SQLite DB.
///
/// `interval_days` expresses the cadence in days between periodic backups,
/// and `time` is an `HH:MM` string interpreted in `Config::timezone`. The
/// startup backup always runs (when `enabled`) and is independent of
/// `interval_days`. `max_generations` bounds the number of `egopulse-*.db`
/// snapshots retained on disk.
#[derive(Clone, Debug, PartialEq)]
pub struct BackupConfig {
    pub enabled: bool,
    pub interval_days: u32,
    pub time: String,
    pub max_generations: u32,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_days: 7,
            time: "03:00".to_string(),
            max_generations: 12,
        }
    }
}

impl BackupConfig {
    pub fn scheduler_enabled(&self) -> bool {
        self.enabled
    }
}

/// Database-specific configuration section (`db:` in YAML).
#[derive(Clone, Debug, Default)]
pub struct DatabaseConfig {
    pub backup: BackupConfig,
}

/// Parse a human-friendly duration string into seconds.
///
/// Supported formats: `30s`, `5m`, `1h`, or combinations like `1h30m`.
///
/// # Errors
///
/// Returns a descriptive error string if the format is invalid or the value is zero.
pub fn parse_duration(input: &str) -> Result<u64, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("empty duration".to_string());
    }

    let mut total_secs: u64 = 0;
    let mut chars = input.chars().peekable();
    let mut parsed_something = false;

    while chars.peek().is_some() {
        let mut num_buf = String::new();
        while let Some(c) = chars.peek() {
            if c.is_ascii_digit() {
                num_buf.push(chars.next().unwrap());
            } else {
                break;
            }
        }
        let value: u64 = num_buf
            .parse()
            .map_err(|_| format!("invalid number in duration: {input}"))?;

        let unit = chars
            .next()
            .ok_or_else(|| format!("missing unit after {value} in duration: {input}"))?;

        let factor: u64 = match unit {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            _ => return Err(format!("unknown unit '{unit}' in duration: {input}")),
        };
        let seconds = value
            .checked_mul(factor)
            .ok_or_else(|| format!("duration overflows: {input}"))?;
        total_secs = total_secs
            .checked_add(seconds)
            .ok_or_else(|| format!("duration overflows: {input}"))?;
        parsed_something = true;
    }

    if !parsed_something || total_secs == 0 {
        return Err(format!("duration must be positive: {input}"));
    }

    Ok(total_secs)
}

/// Per-channel profile override within an agent definition.
/// Keyed by channel name (e.g. "voice") to override provider/model per channel.
#[derive(Clone, Debug, Default)]
pub struct AgentProfileConfig {
    pub provider: Option<String>,
    pub model: Option<String>,
}

#[derive(Clone, Default)]
pub struct AgentConfig {
    pub label: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub discord_bot: Option<BotId>,
    pub telegram_bot: Option<BotId>,
    /// MCP server names this agent may use. `None` means every configured
    /// server; `Some([])` hides all MCP tools from the agent.
    pub mcp_servers: Option<Vec<String>>,
    pub profiles: HashMap<String, AgentProfileConfig>,
    pub voice: Option<AgentVoiceConfig>,
}

impl std::fmt::Debug for AgentConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentConfig")
            .field("label", &self.label)
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("discord_bot", &self.discord_bot)
            .field("telegram_bot", &self.telegram_bot)
            .field("mcp_servers", &self.mcp_servers)
            .field("profiles", &self.profiles)
            .field("voice", &self.voice)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct WebhookTargetConfig {
    pub channel: ChannelName,
    pub thread: String,
    pub agent: Option<AgentId>,
}

#[derive(Clone)]
pub struct WebhookReceiverConfig {
    pub token: Option<ResolvedValue>,
    pub file_token: Option<yaml_serde::Value>,
    pub target: WebhookTargetConfig,
}

impl std::fmt::Debug for WebhookReceiverConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookReceiverConfig")
            .field("token", &debug_secret(self.token.as_ref()))
            .field("target", &self.target)
            .finish()
    }
}

#[derive(Clone, Debug, Default)]
pub struct WebhooksConfig {
    pub receivers: HashMap<WebhookReceiverId, WebhookReceiverConfig>,
}

/// Context-window compaction settings for one agent turn.
///
/// The values mirror the reference algorithm: compaction triggers when the
/// projected prompt exceeds `context_window - reserve_tokens`, and the
/// retained history covers at least `keep_recent_tokens`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionConfig {
    /// Whether automatic compaction runs. Manual and overflow compaction do
    /// not depend on it.
    pub enabled: bool,
    /// Context window headroom that must stay unused by the conversation.
    pub reserve_tokens: usize,
    /// Recent history kept verbatim after compaction.
    pub keep_recent_tokens: usize,
    /// Per-model token settings, keyed by exact `provider/model`.
    pub model_overrides: HashMap<String, CompactionModelOverride>,
}

/// Token settings one model may override.
///
/// Each field is resolved independently: the model override wins, then the
/// top-level value. `enabled` is deliberately not part of this type because it
/// controls the runtime, not one model.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompactionModelOverride {
    pub reserve_tokens: Option<usize>,
    pub keep_recent_tokens: Option<usize>,
}

/// Token settings resolved for the model that is about to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactionTokenSettings {
    pub reserve_tokens: usize,
    pub keep_recent_tokens: usize,
}

impl CompactionConfig {
    /// Resolves the token settings that apply to one model.
    ///
    /// The key is the exact `provider/model` string, so a model identifier
    /// that contains `/` is not split further.
    pub fn for_model(&self, provider: &str, model: &str) -> CompactionTokenSettings {
        let key = format!("{provider}/{model}");
        let override_settings = self.model_overrides.get(&key);
        CompactionTokenSettings {
            reserve_tokens: override_settings
                .and_then(|settings| settings.reserve_tokens)
                .unwrap_or(self.reserve_tokens),
            keep_recent_tokens: override_settings
                .and_then(|settings| settings.keep_recent_tokens)
                .unwrap_or(self.keep_recent_tokens),
        }
    }
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            reserve_tokens: 16_384,
            keep_recent_tokens: 20_000,
            model_overrides: HashMap::new(),
        }
    }
}

/// Top-level application configuration resolved from file and environment variables.
#[derive(Clone)]
pub struct Config {
    pub default_provider: ProviderId,
    pub default_model: Option<String>,
    pub providers: HashMap<ProviderId, ProviderConfig>,
    pub state_root: String,
    pub log_level: String,
    pub compaction: CompactionConfig,
    pub max_history_messages: usize,
    pub channels: HashMap<ChannelName, ChannelConfig>,
    pub default_agent: AgentId,
    pub agents: HashMap<AgentId, AgentConfig>,
    pub timezone: String,
    pub sleep_batch: SleepBatchConfig,
    pub pulse: PulseConfig,
    pub db: DatabaseConfig,
    pub web_fetch: super::web_fetch::WebFetchConfig,
    pub webhooks: WebhooksConfig,
    pub speech: SpeechConfig,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("default_provider", &self.default_provider)
            .field("default_model", &self.default_model)
            .field("providers", &self.providers)
            .field("state_root", &self.state_root)
            .field("log_level", &self.log_level)
            .field("compaction", &self.compaction)
            .field("max_history_messages", &self.max_history_messages)
            .field("channels", &self.channels)
            .field("default_agent", &self.default_agent)
            .field("agents", &self.agents)
            .field("timezone", &self.timezone)
            .field("sleep_batch", &self.sleep_batch)
            .field("pulse", &self.pulse)
            .field("db", &self.db)
            .field("web_fetch", &self.web_fetch)
            .field("webhooks", &self.webhooks)
            .field("speech", &self.speech)
            .finish()
    }
}

impl Config {
    /// Returns the configured logging level.
    pub fn log_level(&self) -> &str {
        &self.log_level
    }

    /// Load configuration, requiring an API key for remote endpoints.
    pub fn load(config_path: Option<&Path>) -> Result<Self, ConfigError> {
        super::loader::load_config(config_path, false)
    }

    /// Load configuration, allowing a missing API key (used by setup/config editing).
    pub fn load_allow_missing_api_key(config_path: Option<&Path>) -> Result<Self, ConfigError> {
        super::loader::load_config(config_path, true)
    }

    /// Returns the configured display label for `agent_id`, falling back to the
    /// id when the agent is missing or its label is blank.
    pub fn agent_display_name(&self, agent_id: &str) -> String {
        self.agents
            .get(&AgentId::new(agent_id))
            .and_then(|agent| {
                let label = agent.label.trim();
                (!label.is_empty()).then(|| label.to_string())
            })
            .unwrap_or_else(|| agent_id.to_string())
    }

    /// Counts secret fields that reference `env_id` as an `env` SecretRef.
    ///
    /// Used to keep shared references from receiving different values in the
    /// same `.env` key.
    pub fn env_secret_reference_count(&self, env_id: &str) -> usize {
        fn count(secret: Option<&ResolvedValue>, env_id: &str) -> usize {
            usize::from(matches!(
                secret,
                Some(ResolvedValue::EnvRef { id, .. }) if id == env_id
            ))
        }

        let providers = self
            .providers
            .values()
            .map(|provider| count(provider.api_key.as_ref(), env_id))
            .sum::<usize>();
        let channels = self
            .channels
            .values()
            .map(|channel| {
                count(channel.auth_token.as_ref(), env_id)
                    + channel.discord_bots.as_ref().map_or(0, |bots| {
                        bots.values()
                            .map(|bot| count(bot.token.as_ref(), env_id))
                            .sum()
                    })
                    + channel.telegram_bots.as_ref().map_or(0, |bots| {
                        bots.values()
                            .map(|bot| count(bot.token.as_ref(), env_id))
                            .sum()
                    })
            })
            .sum::<usize>();
        let webhooks = self
            .webhooks
            .receivers
            .values()
            .map(|receiver| count(receiver.token.as_ref(), env_id))
            .sum::<usize>();
        let speech = self.speech.tts.as_ref().map_or(0, |tts| {
            tts.providers
                .values()
                .map(|provider| match provider {
                    TtsProviderConfig::OpenaiSpeech { api_key, .. } => {
                        count(api_key.as_ref(), env_id)
                    }
                    TtsProviderConfig::Command { .. } | TtsProviderConfig::Worker { .. } => 0,
                })
                .sum::<usize>()
        });
        providers + channels + webhooks + speech
    }
}

/// Formats an optional secret value for Debug output.
fn debug_secret<T>(opt: Option<&T>) -> &'static str {
    match opt {
        Some(_) => "<redacted>",
        None => "<none>",
    }
}

/// OpenAI Codex プロバイダーの識別子。
const CODEX_PROVIDER: &str = "openai-codex";

/// `openai-codex` プロバイダーかどうかを判定する。
pub fn is_codex_provider(provider: &str) -> bool {
    provider.eq_ignore_ascii_case(CODEX_PROVIDER)
}

/// api_key 未設定を許容するプロバイダーかどうかを判定する。
///
/// ローカルホスト向けプロバイダーに加えて、`openai-codex` もトークンを
/// `~/.codex/auth.json` から読み取るため api_key 不要。
pub fn provider_allows_empty_api_key(provider: &str, base_url: &str) -> bool {
    if is_codex_provider(provider) {
        return true;
    }
    is_local_url(base_url)
}

fn is_local_url(base_url: &str) -> bool {
    let Ok(url) = Url::parse(base_url) else {
        return false;
    };
    matches!(
        url.host_str(),
        Some("localhost") | Some("127.0.0.1") | Some("0.0.0.0") | Some("::1")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::llm_config;

    #[test]
    fn cache_key_covers_every_part_of_the_llm_config() {
        // Arrange
        const URL: &str = "https://api.openai.com/v1";
        let base = llm_config("openai", "gpt-4o", URL, Some("sk-test"));
        let mut reasoning_effort = base.clone();
        reasoning_effort.reasoning_effort = Some("high".to_string());
        let mut headers = base.clone();
        headers.headers.insert(
            "x-session".to_string(),
            ProviderHeaderValue::Literal("other".to_string()),
        );

        // Act
        let key = base.cache_key_with_revision(0);

        // Assert
        assert_eq!(key, base.clone().cache_key_with_revision(0));
        assert_ne!(key, base.cache_key_with_revision(1));
        for different in [
            llm_config("anthropic", "gpt-4o", URL, Some("sk-test")),
            llm_config("openai", "gpt-4o-mini", URL, Some("sk-test")),
            llm_config(
                "openai",
                "gpt-4o",
                "https://proxy.example/v1",
                Some("sk-test"),
            ),
            llm_config("openai", "gpt-4o", URL, Some("sk-other")),
            reasoning_effort,
            headers,
        ] {
            assert_ne!(key, different.cache_key_with_revision(0), "{different:?}");
        }
    }

    #[test]
    fn parse_duration_seconds() {
        assert_eq!(parse_duration("30s").unwrap(), 30);
    }

    #[test]
    fn parse_duration_minutes() {
        assert_eq!(parse_duration("5m").unwrap(), 300);
    }

    #[test]
    fn parse_duration_hours() {
        assert_eq!(parse_duration("1h").unwrap(), 3600);
    }

    #[test]
    fn parse_duration_combination() {
        assert_eq!(parse_duration("1h30m").unwrap(), 5400);
    }

    #[test]
    fn parse_duration_rejects_empty() {
        assert!(parse_duration("").is_err());
    }

    #[test]
    fn parse_duration_rejects_zero() {
        assert!(parse_duration("0s").is_err());
    }

    #[test]
    fn parse_duration_rejects_unknown_unit() {
        assert!(parse_duration("5d").is_err());
    }

    #[test]
    fn parse_duration_rejects_bare_number() {
        assert!(parse_duration("60").is_err());
    }

    #[test]
    fn parse_duration_rejects_multiplication_overflow() {
        let error = parse_duration("18446744073709551615m").expect_err("must overflow");
        assert!(error.contains("overflow"), "{error}");
    }

    #[test]
    fn parse_duration_rejects_addition_overflow() {
        let error = parse_duration("18446744073709551615s1s").expect_err("must overflow");
        assert!(error.contains("overflow"), "{error}");
    }

    #[test]
    fn env_secret_reference_count_counts_shared_providers() {
        let mut config = crate::test_support::test_config("/tmp/env-ref-count");
        let shared = crate::config::secret_ref::env_resolved_value("SHARED_KEY", "shared-secret");
        config
            .providers
            .get_mut(&ProviderId::new("openai"))
            .expect("provider")
            .api_key = Some(shared.clone());
        config.providers.insert(
            ProviderId::new("secondary"),
            ProviderConfig::new(
                "Secondary".to_string(),
                "https://api.example.com/v1".to_string(),
                Some(shared),
                "model".to_string(),
                HashMap::from([("model".to_string(), ModelConfig::default())]),
            ),
        );

        assert_eq!(config.env_secret_reference_count("SHARED_KEY"), 2);
        assert_eq!(config.env_secret_reference_count("OTHER_KEY"), 0);
    }

    #[test]
    fn env_secret_reference_count_counts_speech_providers() {
        // Arrange
        let mut config = crate::test_support::test_config("/tmp/env-ref-count-speech");
        let shared = crate::config::secret_ref::env_resolved_value("SHARED_KEY", "shared-secret");
        config
            .providers
            .get_mut(&ProviderId::new("openai"))
            .expect("provider")
            .api_key = Some(shared.clone());
        config.speech.tts = Some(TtsConfig {
            providers: HashMap::from([(
                TtsProviderId::new("compat"),
                TtsProviderConfig::OpenaiSpeech {
                    base_url: "http://127.0.0.1:8080/v1".to_string(),
                    model: "tts-1".to_string(),
                    api_key: Some(shared),
                    response_format: "wav".to_string(),
                    timeout_secs: 60,
                    options: BTreeMap::new(),
                },
            )]),
            ..Default::default()
        });

        // Act / Assert
        assert_eq!(config.env_secret_reference_count("SHARED_KEY"), 2);
        assert_eq!(config.env_secret_reference_count("OTHER_KEY"), 0);
    }

    #[test]
    fn model_config_deserializes_inline_instructions() {
        let yaml = "context_window_tokens: 200000
model_instructions: |
  Be concise.
  Avoid preamble.
";

        let config: ModelConfig = yaml_serde::from_str(yaml).expect("deserialize ModelConfig");

        assert_eq!(config.context_window_tokens, Some(200000));
        assert_eq!(
            config.model_instructions.as_deref(),
            Some("Be concise.\nAvoid preamble.\n")
        );
    }

    #[test]
    fn agent_display_name_uses_trimmed_label_and_falls_back_to_id() {
        // Arrange
        let mut config = crate::test_support::test_config("/tmp/agent-display-name");
        config
            .agents
            .get_mut(&AgentId::new("default"))
            .expect("default")
            .label = "  Default Agent  ".to_string();
        config.agents.insert(
            AgentId::new("blank"),
            AgentConfig {
                label: "   ".to_string(),
                ..Default::default()
            },
        );

        // Act / Assert
        assert_eq!(config.agent_display_name("default"), "Default Agent");
        assert_eq!(config.agent_display_name("blank"), "blank");
        assert_eq!(config.agent_display_name("missing"), "missing");
    }
}

#[cfg(test)]
mod provider_tests {
    use super::*;

    #[test]
    fn is_codex_provider_detects_codex() {
        assert!(is_codex_provider("openai-codex"));
        assert!(is_codex_provider("OPENAI-CODEX"));
        assert!(is_codex_provider("OpenAI-Codex"));
        assert!(!is_codex_provider("openai"));
        assert!(!is_codex_provider("codex"));
    }

    #[test]
    fn provider_allows_empty_api_key_includes_codex() {
        assert!(provider_allows_empty_api_key(
            "openai-codex",
            "https://chatgpt.com/backend-api/codex"
        ));
        assert!(provider_allows_empty_api_key(
            "openai-codex",
            "https://remote.example.com/v1"
        ));
        assert!(provider_allows_empty_api_key(
            "anything",
            "http://127.0.0.1:1234/v1"
        ));
        assert!(!provider_allows_empty_api_key(
            "openai",
            "https://api.openai.com/v1"
        ));
    }
}
