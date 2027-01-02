use std::collections::{BTreeMap, HashMap};
use std::env;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use url::Url;

use super::MAX_CONFIG_FILE_BYTES;
use super::ModelConfig;
use super::secret_ref::{
    ResolvedValue, SecretSource, StringOrRef, WEB_AUTH_TOKEN_ENV_NAME, resolve_string_or_ref,
};
use super::source::ConfigSource;
use super::types::{
    DEFAULT_TTS_IDLE_TIMEOUT_SECS, DEFAULT_TTS_RESPONSE_FORMAT, DEFAULT_TTS_TIMEOUT_SECS,
    TTS_CACHE_MIN_BYTES, TTS_MAX_CHUNK_CHARS_RANGE, TTS_MAX_CONCURRENCY_RANGE,
};
use super::{
    AgentConfig, AgentId, AgentVoiceConfig, BotId, ChannelConfig, ChannelName, CompactionConfig,
    Config, DatabaseConfig, DiscordBotConfig, DiscordChannelConfig, ProviderConfig,
    ProviderHeaderValue, ProviderId, PulseConfig, SleepBatchConfig, SpeechConfig,
    TelegramBotConfig, TelegramChatConfig, TtsConfig, TtsProviderConfig, TtsProviderId,
    WebhookReceiverConfig, WebhookReceiverId, WebhookTargetConfig, WebhooksConfig,
    web_fetch::WebFetchConfig,
};
use crate::error::ConfigError;
use crate::util::fs::read_to_string_bounded;

fn deserialize_null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de> + Default,
{
    Option::<T>::deserialize(deserializer).map(|opt| opt.unwrap_or_default())
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileProviderConfig {
    label: Option<String>,
    base_url: Option<String>,
    api_key: Option<StringOrRef>,
    default_model: Option<String>,
    models: Option<HashMap<String, Option<ModelConfig>>>,
    headers: Option<HashMap<String, ProviderHeaderValue>>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileChannelConfig {
    enabled: Option<bool>,
    port: Option<u16>,
    host: Option<String>,
    auth_token: Option<StringOrRef>,
    allowed_origins: Option<Vec<String>>,
    default_surface: Option<String>,
    default_session: Option<String>,
    allowed_surfaces: Option<Vec<String>>,
    /// Discord bot configs (`channels.discord.bots`).
    bots: Option<HashMap<String, FileDiscordBotConfig>>,
    /// Discord channel configs (`channels.discord.channels`).
    channels: Option<HashMap<String, FileDiscordChannelConfig>>,
    /// Telegram bot configs (`channels.telegram.telegram_bots`).
    telegram_bots: Option<HashMap<String, FileTelegramBotConfig>>,
    /// Telegram channel (group/supergroup) configs (`channels.telegram.telegram_channels`).
    telegram_channels: Option<HashMap<String, FileTelegramChatConfig>>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileDiscordBotConfig {
    token: Option<StringOrRef>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileDiscordChannelConfig {
    #[serde(default, deserialize_with = "deserialize_null_as_default")]
    require_mention: bool,
    #[serde(default)]
    agents: Option<Vec<String>>,
    #[serde(default)]
    multi_agent: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_null_as_default")]
    secret: bool,
    #[serde(default)]
    tool_progress: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileTelegramChatConfig {
    #[serde(default, deserialize_with = "deserialize_null_as_default")]
    require_mention: bool,
    #[serde(default)]
    agents: Option<Vec<String>>,
    #[serde(default)]
    multi_agent: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_null_as_default")]
    secret: bool,
    #[serde(default)]
    tool_progress: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileTelegramBotConfig {
    token: Option<StringOrRef>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileAgentProfileConfig {
    provider: Option<String>,
    model: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileAgentConfig {
    label: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<String>,
    discord_bot: Option<String>,
    telegram_bot: Option<String>,
    mcp_servers: Option<Vec<String>>,
    profiles: Option<HashMap<String, FileAgentProfileConfig>>,
    voice: Option<FileAgentVoiceConfig>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileAgentVoiceConfig {
    file: Option<String>,
    preset: Option<String>,
    provider: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileSleepBatchConfig {
    provider: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<String>,
    enabled: Option<bool>,
    schedule: Option<String>,
    agents: Option<Vec<String>>,
    retry: Option<FileRetryConfig>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileRetryConfig {
    max_attempts: Option<u32>,
    interval_minutes: Option<u32>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FilePulseConfig {
    tick_interval: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileWebFetchConfig {
    allowed_schemes: Option<Vec<String>>,
    timeout_secs: Option<u64>,
    max_fetch_bytes: Option<usize>,
    max_output_bytes: Option<usize>,
    allow_private_ips: Option<bool>,
    denylist: Option<Vec<String>>,
    allowlist: Option<Vec<String>>,
    content_validation: Option<FileWebFetchContentValidationConfig>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileWebFetchContentValidationConfig {
    enabled: Option<bool>,
    strict_mode: Option<bool>,
    max_scan_bytes: Option<usize>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileWebhooksConfig {
    receivers: Option<HashMap<String, FileWebhookReceiverConfig>>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileWebhookReceiverConfig {
    token: Option<StringOrRef>,
    #[serde(default)]
    target: FileWebhookTargetConfig,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileWebhookTargetConfig {
    channel: Option<String>,
    thread: Option<String>,
    agent: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileDatabaseConfig {
    #[serde(default)]
    backup: FileBackupConfig,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileBackupConfig {
    enabled: Option<bool>,
    interval_days: Option<u32>,
    time: Option<String>,
    max_generations: Option<u32>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileCompactionConfig {
    enabled: Option<bool>,
    reserve_tokens: Option<usize>,
    keep_recent_tokens: Option<usize>,
    model_overrides: Option<HashMap<String, FileCompactionModelOverride>>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileCompactionModelOverride {
    reserve_tokens: Option<usize>,
    keep_recent_tokens: Option<usize>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileSpeechConfig {
    tts: Option<FileTtsConfig>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileTtsConfig {
    default_provider: Option<String>,
    max_concurrency: Option<usize>,
    max_chunk_chars: Option<usize>,
    cache_max_bytes: Option<u64>,
    providers: Option<HashMap<String, FileTtsProviderConfig>>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum FileTtsProviderConfig {
    Command {
        #[serde(default)]
        command: Vec<String>,
        timeout_secs: Option<u64>,
        #[serde(default)]
        options: BTreeMap<String, serde_json::Value>,
    },
    Worker {
        #[serde(default)]
        command: Vec<String>,
        idle_timeout_secs: Option<u64>,
        timeout_secs: Option<u64>,
        #[serde(default)]
        options: BTreeMap<String, serde_json::Value>,
    },
    OpenaiSpeech {
        #[serde(default)]
        base_url: String,
        #[serde(default)]
        model: String,
        api_key: Option<StringOrRef>,
        #[serde(default)]
        response_format: String,
        timeout_secs: Option<u64>,
        #[serde(default)]
        options: BTreeMap<String, serde_json::Value>,
    },
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    state_root: Option<String>,
    default_provider: Option<String>,
    default_model: Option<String>,
    providers: Option<HashMap<String, FileProviderConfig>>,
    log_level: Option<String>,
    compaction: Option<FileCompactionConfig>,
    max_history_messages: Option<usize>,
    channels: Option<HashMap<String, FileChannelConfig>>,
    default_agent: Option<String>,
    agents: Option<HashMap<String, FileAgentConfig>>,
    timezone: Option<String>,
    sleep_batch: Option<FileSleepBatchConfig>,
    pulse: Option<FilePulseConfig>,
    db: Option<FileDatabaseConfig>,
    web_fetch: Option<FileWebFetchConfig>,
    webhooks: Option<FileWebhooksConfig>,
    speech: Option<FileSpeechConfig>,
}

/// Loads the configuration at `config_path`, or at the default location.
pub(super) fn load_config(
    config_path: Option<&Path>,
    allow_missing_api_key: bool,
) -> Result<Config, ConfigError> {
    let path = match config_path {
        Some(path) => Some(PathBuf::from(path)),
        None => Config::resolve_config_path()?,
    };
    let source = path.as_deref().map(read_source).transpose()?;
    build_config(source.as_ref(), allow_missing_api_key)
}

fn read_source(path: &Path) -> Result<ConfigSource, ConfigError> {
    if !path.exists() {
        return Err(ConfigError::ConfigNotFound {
            path: path.to_path_buf(),
        });
    }
    ConfigSource::read(path)
}

/// Builds the configuration that `source` describes.
pub(super) fn build_config(
    source: Option<&ConfigSource>,
    allow_missing_api_key: bool,
) -> Result<Config, ConfigError> {
    let dotenv = source.map(ConfigSource::dotenv_values).unwrap_or_default();
    let file_config = source
        .map(parse_file_config)
        .transpose()?
        .unwrap_or_default();

    let FileConfig {
        state_root: file_state_root,
        default_provider: file_default_provider,
        default_model: file_default_model,
        providers: file_providers,
        log_level: file_log_level,
        compaction: file_compaction,
        max_history_messages: file_max_history_messages,
        channels: file_channels,
        default_agent: file_default_agent,
        agents: file_agents,
        timezone: file_timezone,
        sleep_batch: file_sleep_batch,
        pulse: file_pulse,
        db: file_db,
        web_fetch: file_web_fetch,
        webhooks: file_webhooks,
        speech: file_speech,
    } = file_config;

    let default_provider =
        normalize_string(file_default_provider).ok_or(ConfigError::MissingDefaultProvider)?;
    let default_provider = ProviderId::new(&default_provider);
    let providers = normalize_provider_map(
        file_providers.ok_or(ConfigError::MissingProviders)?,
        &dotenv,
        allow_missing_api_key,
    )?;
    if !providers.contains_key(&default_provider) {
        return Err(ConfigError::InvalidProviderReference {
            provider: default_provider.to_string(),
        });
    }

    let default_model = normalize_string(file_default_model);

    let state_root = normalize_state_root(file_state_root)?;

    let log_level = first_non_empty([env_var("LOG_LEVEL"), file_log_level])
        .unwrap_or_else(|| "info".to_string());

    let compaction = normalize_compaction(file_compaction);
    let max_history_messages =
        file_max_history_messages.unwrap_or(super::DEFAULT_MAX_HISTORY_MESSAGES);

    let agents = normalize_agents(file_agents.unwrap_or_default(), &dotenv)?;
    validate_agent_provider_references(&providers, &agents)?;

    let default_agent =
        normalize_string(file_default_agent).unwrap_or_else(|| "default".to_string());
    let default_agent = AgentId::new(&default_agent);
    validate_agent_id(&default_agent)?;
    if !agents.contains_key(&default_agent) {
        return Err(ConfigError::DefaultAgentNotFound {
            agent_id: default_agent.to_string(),
        });
    }

    let mut channels =
        normalize_channels(file_channels.unwrap_or_default(), &dotenv, &default_agent)?;
    apply_web_channel_env_overrides(&mut channels);

    validate_agent_provider_references(&providers, &agents)?;

    let sleep_batch = normalize_sleep_batch(file_sleep_batch, &providers, &agents, &default_agent)?;

    let pulse = normalize_pulse(file_pulse)?;

    let timezone = normalize_string(file_timezone).unwrap_or_else(|| "UTC".to_string());
    validate_timezone(&timezone)?;

    let db = normalize_db(file_db)?;

    let web_fetch = normalize_web_fetch(file_web_fetch);

    let webhooks = normalize_webhooks(file_webhooks, &dotenv)?;

    let speech = normalize_speech(file_speech, &dotenv)?;

    let config = Config {
        default_provider,
        default_model,
        providers,
        state_root,
        log_level,
        compaction,
        max_history_messages,
        channels,
        default_agent,
        agents,
        timezone,
        sleep_batch,
        pulse,
        db,
        web_fetch,
        webhooks,
        speech,
    };

    validate_compaction_config(&config)?;

    validate_discord_bot_references(&config)?;
    validate_telegram_bot_references(&config)?;
    validate_webhook_receivers(&config)?;
    validate_speech_config(&config)?;

    if config.web_enabled() && config.web_auth_token().is_none() {
        return Err(ConfigError::MissingWebAuthToken);
    }

    if config.voice_enabled() {
        if !config.web_enabled() {
            return Err(ConfigError::VoiceRequiresWebChannel);
        }
        if config.voice_auth_token().is_none() {
            return Err(ConfigError::MissingVoiceAuthToken);
        }
    }

    Ok(config)
}

/// Resolves only the state root needed by a local runtime client.
pub fn resolve_state_root(config_path: Option<&Path>) -> Result<PathBuf, ConfigError> {
    let resolved_config_path = match config_path {
        Some(path) => PathBuf::from(path),
        None => match Config::resolve_config_path()? {
            Some(path) => path,
            None => {
                return Err(ConfigError::AutoConfigNotFound {
                    searched_paths: vec![super::resolve::default_config_path()?],
                });
            }
        },
    };
    let contents =
        read_to_string_bounded(&resolved_config_path, MAX_CONFIG_FILE_BYTES).map_err(|source| {
            ConfigError::ConfigReadFailed {
                path: resolved_config_path.clone(),
                source,
            }
        })?;
    let file_config: MinimalFileConfig =
        yaml_serde::from_str(&contents).map_err(|source| ConfigError::ConfigParseFailed {
            path: resolved_config_path,
            detail: source.to_string(),
        })?;
    Ok(PathBuf::from(normalize_state_root(file_config.state_root)?))
}

#[derive(Debug, Deserialize, Default)]
struct MinimalFileConfig {
    state_root: Option<String>,
}

fn normalize_state_root(value: Option<String>) -> Result<String, ConfigError> {
    let state_root = normalize_string(value).unwrap_or(
        super::resolve::default_state_root()?
            .to_string_lossy()
            .into_owned(),
    );
    if !Path::new(&state_root).is_absolute() {
        return Err(ConfigError::StateRootMustBeAbsolute { path: state_root });
    }
    Ok(state_root)
}

/// Validates an already-normalized candidate produced by an in-process
/// update. File loading performs the same checks while normalizing YAML, but
/// API and slash-command updates mutate the normalized representation directly.
///
/// # Errors
///
/// Returns [`ConfigError`] when provider, agent, scheduler, authentication,
/// backup, compaction, bot, webhook, or timezone constraints are violated.
pub(super) fn validate_runtime_candidate(config: &Config) -> Result<(), ConfigError> {
    if config.providers.is_empty() {
        return Err(ConfigError::MissingProviders);
    }
    if !config.providers.contains_key(&config.default_provider) {
        return Err(ConfigError::InvalidProviderReference {
            provider: config.default_provider.to_string(),
        });
    }

    for (provider_id, provider) in &config.providers {
        if provider.base_url.trim().is_empty() {
            return Err(ConfigError::MissingProviderBaseUrl {
                provider: provider_id.to_string(),
            });
        }
        validate_base_url(&provider.base_url)?;
        if provider
            .api_key
            .as_ref()
            .is_none_or(|api_key| api_key.value().trim().is_empty())
            && !super::types::provider_allows_empty_api_key(
                provider_id.as_str(),
                &provider.base_url,
            )
        {
            return Err(ConfigError::MissingProviderApiKey {
                provider: provider_id.to_string(),
            });
        }
        if provider.default_model.trim().is_empty() {
            return Err(ConfigError::MissingProviderDefaultModel {
                provider: provider_id.to_string(),
            });
        }
        validate_model_instructions(provider_id.as_str(), &provider.models)?;
    }

    validate_agent_id(&config.default_agent)?;
    if !config.agents.contains_key(&config.default_agent) {
        return Err(ConfigError::DefaultAgentNotFound {
            agent_id: config.default_agent.to_string(),
        });
    }
    for agent_id in config.agents.keys() {
        validate_agent_id(agent_id)?;
    }
    validate_agent_provider_references(&config.providers, &config.agents)?;
    validate_sleep_batch_config(&config.sleep_batch, &config.providers, &config.agents)?;
    if config.pulse.tick_interval_secs == 0 {
        return Err(ConfigError::PulseInvalidTickInterval {
            reason: "tick interval must be positive".to_string(),
        });
    }
    validate_timezone(&config.timezone)?;

    if config.web_enabled() && config.web_auth_token().is_none() {
        return Err(ConfigError::MissingWebAuthToken);
    }
    if config.voice_enabled() && !config.web_enabled() {
        return Err(ConfigError::VoiceRequiresWebChannel);
    }
    if config.voice_enabled() && config.voice_auth_token().is_none() {
        return Err(ConfigError::MissingVoiceAuthToken);
    }

    validate_backup_config(&config.db.backup)?;

    validate_compaction_config(config)?;
    validate_discord_bot_references(config)?;
    validate_telegram_bot_references(config)?;
    validate_webhook_receivers(config)?;
    validate_speech_config(config)?;

    Ok(())
}

fn parse_file_config(source: &ConfigSource) -> Result<FileConfig, ConfigError> {
    yaml_serde::from_str(source.yaml()).map_err(|error| ConfigError::ConfigParseFailed {
        path: source.path().to_path_buf(),
        detail: error.to_string(),
    })
}

fn normalize_channels(
    channels: HashMap<String, FileChannelConfig>,
    dotenv: &HashMap<String, String>,
    default_agent: &AgentId,
) -> Result<HashMap<ChannelName, ChannelConfig>, ConfigError> {
    let mut normalized = HashMap::new();
    for (name, fc) in channels {
        let key = ChannelName::new(&name);
        if key.as_str().is_empty() {
            continue;
        }

        let resolved_auth = resolve_string_or_ref(fc.auth_token, dotenv)?;

        let file_auth_token = resolved_auth.as_ref().map(|rv| {
            if matches!(rv, ResolvedValue::Literal(_)) {
                yaml_serde::Value::String(rv.value().to_string())
            } else {
                rv.to_yaml_value()
            }
        });

        let config = ChannelConfig {
            enabled: fc.enabled,
            port: fc.port,
            host: fc.host,
            auth_token: resolved_auth,
            file_auth_token,
            allowed_origins: fc.allowed_origins,
            default_surface: normalize_string(fc.default_surface),
            default_session: normalize_string(fc.default_session),
            allowed_surfaces: fc.allowed_surfaces.map(|surfaces| {
                surfaces
                    .into_iter()
                    .filter_map(|surface| normalize_string(Some(surface)))
                    .collect()
            }),
            discord_bots: None,
            discord_channels: None,
            telegram_bots: None,
            telegram_channels: None,
        };
        let was_discord = key.as_str() == "discord";
        let was_telegram = key.as_str() == "telegram";
        normalized.insert(key.clone(), config);

        if was_discord {
            if let Some(file_bots) = fc.bots {
                let bots = normalize_discord_bots(file_bots, dotenv, default_agent)?;
                let discord_channel = normalized.get_mut("discord").expect("just inserted");
                discord_channel.discord_bots = Some(bots);
            }
            let shared_channels = normalize_discord_channels(fc.channels, default_agent)?;
            let discord_channel = normalized.get_mut("discord").expect("just inserted");
            discord_channel.discord_channels = shared_channels;
        }

        if was_telegram {
            if let Some(file_bots) = fc.telegram_bots {
                let bots = normalize_telegram_bots(file_bots, dotenv)?;
                let tg = normalized.get_mut(&key).expect("just inserted");
                tg.telegram_bots = Some(bots);
            }
            let tg_channels = normalize_telegram_channels(fc.telegram_channels, default_agent)?;
            if let Some(ch) = tg_channels {
                let tg = normalized.get_mut(&key).expect("just inserted");
                tg.telegram_channels = Some(ch);
            }
        }
    }

    if let Some(web) = normalized.get_mut("web") {
        if web.host.is_none() {
            web.host = Some(super::resolve::default_web_host().to_string());
        }
        if web.port.is_none() {
            web.port = Some(super::resolve::default_web_port());
        }
    }

    Ok(normalized)
}

/// Returns whether `id` can be used as a single filesystem path component.
///
/// Rejects empty identifiers, leading or trailing whitespace, `.` and `..`
/// segments, path separators, drive separators, NUL, and other control
/// characters.
///
/// # Examples
///
/// ```
/// use egopulse_core::config::is_safe_path_identifier;
///
/// assert!(is_safe_path_identifier("researcher"));
/// assert!(!is_safe_path_identifier("../researcher"));
/// ```
pub fn is_safe_path_identifier(id: &str) -> bool {
    !id.is_empty()
        && id == id.trim()
        && id != "."
        && !id.contains("..")
        && !id.contains(['/', '\\', ':', '\0'])
        && !id.chars().any(char::is_control)
}

/// A validated single-segment path identifier guaranteed to satisfy
/// [`is_safe_path_identifier`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SafePathId(String);

impl SafePathId {
    /// Parses `raw` into a [`SafePathId`] when it is safe as a single path
    /// segment.
    pub fn parse(raw: &str) -> Option<Self> {
        is_safe_path_identifier(raw).then(|| Self(raw.to_string()))
    }

    /// Returns the validated identifier string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for SafePathId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl AsRef<Path> for SafePathId {
    fn as_ref(&self) -> &Path {
        Path::new(&self.0)
    }
}

impl std::fmt::Display for SafePathId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn validate_agent_id(id: &AgentId) -> Result<(), ConfigError> {
    if SafePathId::parse(id.as_str()).is_none() {
        return Err(ConfigError::InvalidAgentId { id: id.to_string() });
    }
    Ok(())
}

fn validate_bot_id(id: &BotId) -> Result<(), ConfigError> {
    if SafePathId::parse(id.as_str()).is_none() {
        return Err(ConfigError::InvalidBotId { id: id.to_string() });
    }
    Ok(())
}

fn normalize_discord_bots(
    file_bots: HashMap<String, FileDiscordBotConfig>,
    dotenv: &HashMap<String, String>,
    _default_agent: &AgentId,
) -> Result<HashMap<BotId, DiscordBotConfig>, ConfigError> {
    let mut bots = HashMap::new();
    for (name, fb) in file_bots {
        let bot_id = BotId::new(&name);
        validate_bot_id(&bot_id)?;

        if bots.contains_key(&bot_id) {
            return Err(ConfigError::DuplicateBotId {
                bot_id: bot_id.to_string(),
                original_key: name,
            });
        }

        let resolved_token = resolve_string_or_ref(fb.token, dotenv)?;
        let file_token = resolved_token.as_ref().map(|rv| {
            if matches!(rv, ResolvedValue::Literal(_)) {
                yaml_serde::Value::String(rv.value().to_string())
            } else {
                rv.to_yaml_value()
            }
        });

        bots.insert(
            bot_id,
            DiscordBotConfig {
                token: resolved_token,
                file_token,
            },
        );
    }
    Ok(bots)
}

fn normalize_discord_channels(
    file_channels: Option<HashMap<String, FileDiscordChannelConfig>>,
    default_agent: &AgentId,
) -> Result<Option<HashMap<u64, DiscordChannelConfig>>, ConfigError> {
    let Some(map) = file_channels else {
        return Ok(None);
    };
    let mut result = HashMap::new();
    for (k, v) in map {
        let channel_id: u64 = k
            .parse::<u64>()
            .map_err(|_| ConfigError::InvalidChannelsKey { key: k })?;
        let mut agents: Vec<AgentId> = v
            .agents
            .unwrap_or_default()
            .into_iter()
            .filter_map(|s| normalize_string(Some(s)))
            .map(|s| AgentId::new(&s))
            .collect();
        if agents.is_empty() {
            agents.push(default_agent.clone());
        }
        let multi_agent = v.multi_agent.unwrap_or(false);
        result.insert(
            channel_id,
            DiscordChannelConfig {
                require_mention: v.require_mention,
                agents,
                multi_agent,
                secret: v.secret,
                tool_progress: v.tool_progress.unwrap_or(false),
            },
        );
    }
    Ok(Some(result).filter(|m| !m.is_empty()))
}

fn normalize_telegram_bots(
    file_bots: HashMap<String, FileTelegramBotConfig>,
    dotenv: &HashMap<String, String>,
) -> Result<HashMap<BotId, TelegramBotConfig>, ConfigError> {
    use super::TelegramBotConfig;

    let mut bots = HashMap::new();
    for (name, fb) in file_bots {
        let bot_id = BotId::new(&name);
        validate_bot_id(&bot_id)?;

        if bots.contains_key(&bot_id) {
            return Err(ConfigError::DuplicateBotId {
                bot_id: bot_id.to_string(),
                original_key: name,
            });
        }

        let resolved_token = resolve_string_or_ref(fb.token, dotenv)?;
        let file_token = resolved_token.as_ref().map(|rv| {
            if matches!(rv, ResolvedValue::Literal(_)) {
                yaml_serde::Value::String(rv.value().to_string())
            } else {
                rv.to_yaml_value()
            }
        });

        bots.insert(
            bot_id,
            TelegramBotConfig {
                token: resolved_token,
                file_token,
            },
        );
    }
    Ok(bots)
}

fn normalize_telegram_channels(
    file_channels: Option<HashMap<String, FileTelegramChatConfig>>,
    default_agent: &AgentId,
) -> Result<Option<HashMap<i64, TelegramChatConfig>>, ConfigError> {
    let Some(map) = file_channels else {
        return Ok(None);
    };
    let mut result = HashMap::new();
    for (k, v) in map {
        let chat_id: i64 = k
            .parse::<i64>()
            .map_err(|_| ConfigError::InvalidChatsKey { key: k })?;
        let mut agents: Vec<AgentId> = v
            .agents
            .unwrap_or_default()
            .into_iter()
            .filter_map(|s| normalize_string(Some(s)))
            .map(|s| AgentId::new(&s))
            .collect();
        if agents.is_empty() {
            agents.push(default_agent.clone());
        }
        let multi_agent = v.multi_agent.unwrap_or(false);
        result.insert(
            chat_id,
            TelegramChatConfig {
                require_mention: v.require_mention,
                agents,
                multi_agent,
                secret: v.secret,
                tool_progress: v.tool_progress.unwrap_or(false),
            },
        );
    }
    Ok(Some(result).filter(|m| !m.is_empty()))
}

fn normalize_agents(
    agents: HashMap<String, FileAgentConfig>,
    _dotenv: &HashMap<String, String>,
) -> Result<HashMap<AgentId, AgentConfig>, ConfigError> {
    let mut normalized = HashMap::new();
    for (name, fa) in agents {
        let key = AgentId::new(&name);
        validate_agent_id(&key)?;

        let config = AgentConfig {
            label: normalize_string(fa.label).unwrap_or_else(|| key.to_string()),
            provider: normalize_string(fa.provider),
            model: normalize_string(fa.model),
            reasoning_effort: normalize_string(fa.reasoning_effort),
            discord_bot: normalize_string(fa.discord_bot).map(|s| BotId::new(&s)),
            telegram_bot: normalize_string(fa.telegram_bot).map(|s| BotId::new(&s)),
            mcp_servers: normalize_mcp_servers(fa.mcp_servers),
            profiles: fa
                .profiles
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(k, v)| {
                    let key = k.trim().to_ascii_lowercase().to_string();
                    if key.is_empty() {
                        return None;
                    }
                    Some((
                        key,
                        super::types::AgentProfileConfig {
                            provider: normalize_string(v.provider),
                            model: normalize_string(v.model),
                        },
                    ))
                })
                .collect(),
            voice: fa.voice.map(|voice| AgentVoiceConfig {
                file: normalize_string(voice.file),
                preset: normalize_string(voice.preset),
                provider: normalize_string(voice.provider).map(|p| TtsProviderId::new(&p)),
            }),
        };
        normalized.insert(key, config);
    }

    if normalized.is_empty() {
        normalized.insert(
            AgentId::new("default"),
            AgentConfig {
                label: "Default Agent".to_string(),
                ..Default::default()
            },
        );
    }

    Ok(normalized)
}

fn normalize_mcp_servers(servers: Option<Vec<String>>) -> Option<Vec<String>> {
    servers.map(|servers| {
        servers
            .into_iter()
            .filter_map(|server| normalize_string(Some(server)))
            .collect()
    })
}

fn normalize_sleep_batch(
    file: Option<FileSleepBatchConfig>,
    providers: &HashMap<ProviderId, ProviderConfig>,
    agents: &HashMap<AgentId, AgentConfig>,
    default_agent: &AgentId,
) -> Result<SleepBatchConfig, ConfigError> {
    let defaults = SleepBatchConfig::default();
    let Some(fb) = file else {
        return Ok(defaults);
    };

    let provider = normalize_string(fb.provider).map(|p| ProviderId::new(&p));

    let enabled = fb.enabled.unwrap_or(defaults.enabled);
    let schedule = normalize_string(fb.schedule);

    let mut resolved_agents = normalize_agent_list(fb.agents, agents)?;
    if let Some(ref mut list) = resolved_agents {
        sort_agent_list(list, default_agent);
    }

    let retry = fb.retry.unwrap_or_default();
    let retry_max_attempts = retry.max_attempts.unwrap_or(defaults.retry_max_attempts);
    let retry_interval_minutes = retry
        .interval_minutes
        .unwrap_or(defaults.retry_interval_minutes);
    let config = SleepBatchConfig {
        provider,
        model: normalize_string(fb.model),
        reasoning_effort: normalize_string(fb.reasoning_effort),
        enabled,
        schedule,
        agents: resolved_agents,
        retry_max_attempts,
        retry_interval_minutes,
    };
    validate_sleep_batch_config(&config, providers, agents)?;

    Ok(config)
}

fn validate_sleep_batch_config(
    config: &SleepBatchConfig,
    providers: &HashMap<ProviderId, ProviderConfig>,
    agents: &HashMap<AgentId, AgentConfig>,
) -> Result<(), ConfigError> {
    if let Some(provider) = &config.provider
        && !providers.contains_key(provider)
    {
        return Err(ConfigError::InvalidProviderReference {
            provider: provider.to_string(),
        });
    }
    if config.enabled && config.schedule.is_none() {
        return Err(ConfigError::SleepBatchEnabledRequiresSchedule);
    }
    if let Some(schedule) = &config.schedule {
        validate_schedule(schedule)?;
    }
    if let Some(agent_ids) = &config.agents {
        for agent_id in agent_ids {
            if !agents.contains_key(agent_id) {
                return Err(ConfigError::SleepBatchUnknownAgent {
                    agent_id: agent_id.to_string(),
                });
            }
        }
    }
    if config.retry_max_attempts == 0 {
        return Err(ConfigError::SleepBatchInvalidRetry {
            detail: "max_attempts must be at least 1".to_string(),
        });
    }

    Ok(())
}

fn validate_schedule(schedule: &str) -> Result<(), ConfigError> {
    let parts: Vec<&str> = schedule.split(':').collect();
    if parts.len() != 2 {
        return Err(ConfigError::SleepBatchInvalidSchedule {
            schedule: schedule.to_string(),
        });
    }
    let hour: u32 = parts[0]
        .parse()
        .map_err(|_| ConfigError::SleepBatchInvalidSchedule {
            schedule: schedule.to_string(),
        })?;
    let minute: u32 = parts[1]
        .parse()
        .map_err(|_| ConfigError::SleepBatchInvalidSchedule {
            schedule: schedule.to_string(),
        })?;
    if hour > 23 || minute > 59 {
        return Err(ConfigError::SleepBatchInvalidSchedule {
            schedule: schedule.to_string(),
        });
    }
    Ok(())
}

fn validate_timezone(tz: &str) -> Result<(), ConfigError> {
    tz.parse::<chrono_tz::Tz>()
        .map_err(|_| ConfigError::InvalidTimezone {
            timezone: tz.to_string(),
        })?;
    Ok(())
}

fn normalize_pulse(file: Option<FilePulseConfig>) -> Result<PulseConfig, ConfigError> {
    let Some(fp) = file else {
        return Ok(PulseConfig::default());
    };

    let defaults = PulseConfig::default();
    let tick_interval_secs = match fp.tick_interval {
        Some(ref s) => super::types::parse_duration(s)
            .map_err(|e| ConfigError::PulseInvalidTickInterval { reason: e })?,
        None => defaults.tick_interval_secs,
    };

    Ok(PulseConfig { tick_interval_secs })
}

fn normalize_db(file: Option<FileDatabaseConfig>) -> Result<DatabaseConfig, ConfigError> {
    let Some(fd) = file else {
        return Ok(DatabaseConfig::default());
    };

    let defaults = super::types::BackupConfig::default();
    let backup = super::types::BackupConfig {
        enabled: fd.backup.enabled.unwrap_or(defaults.enabled),
        interval_days: fd.backup.interval_days.unwrap_or(defaults.interval_days),
        time: normalize_string(fd.backup.time).unwrap_or(defaults.time),
        max_generations: fd
            .backup
            .max_generations
            .unwrap_or(defaults.max_generations),
    };

    validate_backup_config(&backup)?;

    Ok(DatabaseConfig { backup })
}

fn validate_backup_config(backup: &super::types::BackupConfig) -> Result<(), ConfigError> {
    if backup.interval_days == 0 {
        return Err(ConfigError::InvalidBackupConfig(
            "interval_days must be at least 1".to_string(),
        ));
    }
    if backup.max_generations == 0 {
        return Err(ConfigError::InvalidBackupConfig(
            "max_generations must be at least 1".to_string(),
        ));
    }
    validate_schedule(&backup.time)
        .map_err(|_| ConfigError::InvalidBackupConfig("time must be in HH:MM format".to_string()))
}

fn normalize_agent_list(
    raw: Option<Vec<String>>,
    agents: &HashMap<AgentId, AgentConfig>,
) -> Result<Option<Vec<AgentId>>, ConfigError> {
    let Some(names) = raw else {
        return Ok(None);
    };
    let mut resolved = Vec::with_capacity(names.len());
    for name in &names {
        let id = AgentId::new(name);
        if !agents.contains_key(&id) {
            return Err(ConfigError::SleepBatchUnknownAgent {
                agent_id: id.to_string(),
            });
        }
        if !resolved.contains(&id) {
            resolved.push(id);
        }
    }
    Ok(Some(resolved))
}

fn sort_agent_list(agents: &mut [AgentId], default_agent: &AgentId) {
    agents.sort_by(|a, b| {
        let a_is_default = a == default_agent;
        let b_is_default = b == default_agent;
        b_is_default.cmp(&a_is_default).then_with(|| a.cmp(b))
    });
}

fn normalize_provider_map(
    providers: HashMap<String, FileProviderConfig>,
    dotenv: &HashMap<String, String>,
    allow_missing_api_key: bool,
) -> Result<HashMap<ProviderId, ProviderConfig>, ConfigError> {
    let mut normalized = HashMap::new();

    for (name, file_provider) in providers {
        let key =
            ProviderId::new(&normalize_string(Some(name)).ok_or(ConfigError::MissingProvider)?);
        let label = normalize_string(file_provider.label).unwrap_or_else(|| key.to_string());
        let base_url = normalize_string(file_provider.base_url)
            .or_else(|| {
                super::types::is_codex_provider(key.as_str())
                    .then_some("https://chatgpt.com/backend-api/codex".to_string())
            })
            .ok_or_else(|| ConfigError::MissingProviderBaseUrl {
                provider: key.to_string(),
            })?;
        validate_base_url(&base_url)?;

        let default_model = normalize_string(file_provider.default_model).ok_or_else(|| {
            ConfigError::MissingProviderDefaultModel {
                provider: key.to_string(),
            }
        })?;

        let models = match file_provider.models {
            Some(map) => map
                .into_iter()
                .filter_map(|(k, v)| {
                    let model = normalize_string(Some(k))?;
                    Some((model, v.unwrap_or_default()))
                })
                .collect(),
            None => HashMap::new(),
        };
        let mut models = models;
        if !models.contains_key(&default_model) {
            models.insert(default_model.clone(), ModelConfig::default());
        }

        validate_model_instructions(key.as_str(), &models)?;

        let headers = normalize_provider_headers(key.as_str(), file_provider.headers)?;

        let api_key = resolve_string_or_ref(file_provider.api_key, dotenv)?;
        if !allow_missing_api_key
            && api_key.is_none()
            && !super::types::provider_allows_empty_api_key(key.as_str(), &base_url)
        {
            return Err(ConfigError::MissingProviderApiKey {
                provider: key.to_string(),
            });
        }

        normalized.insert(
            key,
            ProviderConfig::new(label, base_url, api_key, default_model, models)
                .with_headers(headers),
        );
    }

    Ok(normalized)
}

fn normalize_provider_headers(
    provider: &str,
    headers: Option<HashMap<String, ProviderHeaderValue>>,
) -> Result<BTreeMap<String, ProviderHeaderValue>, ConfigError> {
    let mut normalized = BTreeMap::new();

    for (raw_name, value) in headers.unwrap_or_default() {
        let name =
            reqwest::header::HeaderName::from_bytes(raw_name.as_bytes()).map_err(|error| {
                ConfigError::InvalidProviderHeader {
                    provider: provider.to_string(),
                    header: raw_name.clone(),
                    reason: error.to_string(),
                }
            })?;
        if let ProviderHeaderValue::Literal(value) = &value {
            reqwest::header::HeaderValue::from_str(value).map_err(|error| {
                ConfigError::InvalidProviderHeader {
                    provider: provider.to_string(),
                    header: raw_name.clone(),
                    reason: error.to_string(),
                }
            })?;
        }

        let canonical = name.as_str().to_string();
        if normalized.insert(canonical, value).is_some() {
            return Err(ConfigError::InvalidProviderHeader {
                provider: provider.to_string(),
                header: raw_name,
                reason: "duplicate header name".to_string(),
            });
        }
    }

    Ok(normalized)
}

fn validate_model_instructions(
    provider: &str,
    models: &HashMap<String, ModelConfig>,
) -> Result<(), ConfigError> {
    for (model_name, model_config) in models {
        if model_config.model_instructions.is_some()
            && model_config.model_instructions_file.is_some()
        {
            return Err(ConfigError::ModelInstructionsConflict {
                provider: provider.to_string(),
                model: model_name.clone(),
            });
        }
    }

    Ok(())
}

fn validate_base_url(value: &str) -> Result<(), ConfigError> {
    Url::parse(value)
        .map(|_| ())
        .map_err(|_| ConfigError::InvalidBaseUrl)
}

fn normalize_compaction(file: Option<FileCompactionConfig>) -> CompactionConfig {
    let defaults = CompactionConfig::default();
    let file = file.unwrap_or_default();
    CompactionConfig {
        enabled: file.enabled.unwrap_or(defaults.enabled),
        reserve_tokens: file.reserve_tokens.unwrap_or(defaults.reserve_tokens),
        keep_recent_tokens: file
            .keep_recent_tokens
            .unwrap_or(defaults.keep_recent_tokens),
        model_overrides: file
            .model_overrides
            .unwrap_or_default()
            .into_iter()
            .map(|(key, settings)| {
                (
                    key,
                    crate::config::CompactionModelOverride {
                        reserve_tokens: settings.reserve_tokens,
                        keep_recent_tokens: settings.keep_recent_tokens,
                    },
                )
            })
            .collect(),
    }
}

fn validate_compaction_config(config: &Config) -> Result<(), ConfigError> {
    // `reserve_tokens` and `keep_recent_tokens` accept any non-negative value,
    // including zero. A reserve larger than the context window is not a
    // configuration error either: compaction then simply keeps history at or
    // above the headroom it was given.
    if config.max_history_messages == 0 {
        return Err(ConfigError::InvalidCompactionConfig(
            "max_history_messages must be at least 1".to_string(),
        ));
    }
    for (provider_id, provider) in &config.providers {
        for (model_name, model_config) in &provider.models {
            if model_config.context_window_tokens == Some(0) {
                return Err(ConfigError::InvalidCompactionConfig(format!(
                    "context_window_tokens for {provider_id}/{model_name} must be at least 1"
                )));
            }
            if model_config.max_output_tokens == Some(0) {
                return Err(ConfigError::InvalidCompactionConfig(format!(
                    "max_output_tokens for {provider_id}/{model_name} must be at least 1"
                )));
            }
        }
    }
    Ok(())
}

fn validate_discord_bot_references(config: &Config) -> Result<(), ConfigError> {
    let empty_bots = HashMap::new();
    let bots = config
        .channels
        .get("discord")
        .and_then(|ch| ch.discord_bots.as_ref())
        .unwrap_or(&empty_bots);

    for bot_id in bots.keys() {
        validate_bot_id(bot_id)?;
    }

    let discord = config.channels.get("discord");
    if let Some(channels) = discord.and_then(|ch| ch.discord_channels.as_ref()) {
        for (channel_id, channel_config) in channels {
            for agent_id in &channel_config.agents {
                if !config.agents.contains_key(agent_id) {
                    return Err(ConfigError::DiscordBotChannelAgentNotFound {
                        bot_id: "discord".to_string(),
                        channel_id: *channel_id,
                        agent_id: agent_id.to_string(),
                    });
                }
            }
            let agent_count = channel_config.agents.len();
            let multi = channel_config.multi_agent;
            if multi && agent_count < 2 {
                return Err(ConfigError::DiscordBotChannelMultiAgentMismatch {
                    bot_id: "discord".to_string(),
                    channel_id: *channel_id,
                    reason: "multi_agent is true but fewer than 2 agents specified".to_string(),
                });
            }
            if !multi && agent_count > 1 {
                return Err(ConfigError::DiscordBotChannelMultiAgentMismatch {
                    bot_id: "discord".to_string(),
                    channel_id: *channel_id,
                    reason: "multi_agent is false but multiple agents specified".to_string(),
                });
            }
        }
    }

    for (agent_id, agent_config) in &config.agents {
        if let Some(ref bot_id) = agent_config.discord_bot
            && !bots.contains_key(bot_id)
        {
            return Err(ConfigError::AgentDiscordBotNotFound {
                agent_id: agent_id.to_string(),
                bot_id: bot_id.to_string(),
            });
        }
    }

    Ok(())
}

fn validate_telegram_bot_references(config: &Config) -> Result<(), ConfigError> {
    let empty_bots = HashMap::new();
    let bots = config
        .channels
        .get("telegram")
        .and_then(|ch| ch.telegram_bots.as_ref())
        .unwrap_or(&empty_bots);

    for bot_id in bots.keys() {
        validate_bot_id(bot_id)?;
    }

    let telegram = config.channels.get("telegram");
    if let Some(channels) = telegram.and_then(|ch| ch.telegram_channels.as_ref()) {
        for (channel_id, channel_config) in channels {
            for agent_id in &channel_config.agents {
                if !config.agents.contains_key(agent_id) {
                    return Err(ConfigError::TelegramBotChannelAgentNotFound {
                        channel_id: *channel_id,
                        agent_id: agent_id.to_string(),
                    });
                }
            }
            let agent_count = channel_config.agents.len();
            let multi = channel_config.multi_agent;
            if multi && agent_count < 2 {
                return Err(ConfigError::TelegramBotChannelMultiAgentMismatch {
                    channel_id: *channel_id,
                    reason: "multi_agent is true but fewer than 2 agents specified".to_string(),
                });
            }
            if !multi && agent_count > 1 {
                return Err(ConfigError::TelegramBotChannelMultiAgentMismatch {
                    channel_id: *channel_id,
                    reason: "multi_agent is false but multiple agents specified".to_string(),
                });
            }
        }
    }

    for (agent_id, agent_config) in &config.agents {
        if let Some(ref bot_id) = agent_config.telegram_bot
            && !bots.contains_key(bot_id)
        {
            return Err(ConfigError::AgentTelegramBotNotFound {
                agent_id: agent_id.to_string(),
                bot_id: bot_id.to_string(),
            });
        }
    }

    Ok(())
}

fn validate_webhook_receivers(config: &Config) -> Result<(), ConfigError> {
    for (receiver_id, receiver) in &config.webhooks.receivers {
        if receiver.token.is_none() {
            return Err(ConfigError::WebhookReceiverTokenMissing {
                receiver_id: receiver_id.to_string(),
            });
        }

        let channel = receiver.target.channel.as_str();
        if channel.is_empty() {
            return Err(ConfigError::WebhookTargetChannelMissing {
                receiver_id: receiver_id.to_string(),
            });
        }

        if channel != "web" && receiver.target.thread.trim().is_empty() {
            return Err(ConfigError::WebhookTargetThreadRequired {
                receiver_id: receiver_id.to_string(),
                channel: channel.to_string(),
            });
        }
    }
    Ok(())
}

fn validate_provider_references<'a>(
    providers: &HashMap<ProviderId, ProviderConfig>,
    references: impl IntoIterator<Item = Option<&'a String>>,
) -> Result<(), ConfigError> {
    for provider in references.into_iter().flatten() {
        let provider_id = ProviderId::new(provider);
        if !providers.contains_key(&provider_id) {
            return Err(ConfigError::InvalidProviderReference {
                provider: provider.clone(),
            });
        }
    }
    Ok(())
}

fn validate_agent_provider_references(
    providers: &HashMap<ProviderId, ProviderConfig>,
    agents: &HashMap<AgentId, AgentConfig>,
) -> Result<(), ConfigError> {
    validate_provider_references(
        providers,
        agents.values().flat_map(|a| {
            std::iter::once(a.provider.as_ref())
                .chain(a.profiles.values().map(|p| p.provider.as_ref()))
        }),
    )
}

fn apply_web_channel_env_overrides(channels: &mut HashMap<ChannelName, ChannelConfig>) {
    let web_host = env_var("WEB_HOST");
    let web_port = env_var("WEB_PORT").and_then(|value| value.parse::<u16>().ok());
    let web_enabled = env_var("WEB_ENABLED").and_then(|value| parse_bool(&value));
    let web_auth_token = env_var(WEB_AUTH_TOKEN_ENV_NAME);
    let web_allowed_origins = env_var("WEB_ALLOWED_ORIGINS").map(|value| {
        value
            .split(',')
            .filter_map(|origin| normalize_string(Some(origin.to_string())))
            .collect::<Vec<_>>()
    });

    if web_host.is_none()
        && web_port.is_none()
        && web_enabled.is_none()
        && web_auth_token.is_none()
        && web_allowed_origins.is_none()
    {
        return;
    }

    let web = channels.entry(ChannelName::new("web")).or_default();
    if let Some(enabled) = web_enabled {
        web.enabled = Some(enabled);
    }
    if let Some(host) = web_host {
        web.host = Some(host);
    }
    if let Some(port) = web_port {
        web.port = Some(port);
    }
    if let Some(token) = web_auth_token {
        web.auth_token = Some(ResolvedValue::Literal(token));
    }
    if let Some(origins) = web_allowed_origins {
        web.allowed_origins = Some(origins);
    }

    if web.host.is_none() {
        web.host = Some(super::resolve::default_web_host().to_string());
    }
    if web.port.is_none() {
        web.port = Some(super::resolve::default_web_port());
    }
}

/// Config fields currently overridden by an environment variable, as
/// `(field path, variable name)`. Mirrors the overrides `build_config` applies.
pub fn active_env_overrides() -> Vec<(&'static str, &'static str)> {
    let mut overrides = Vec::new();
    if env_var("LOG_LEVEL").is_some() {
        overrides.push(("log_level", "LOG_LEVEL"));
    }
    if env_var("WEB_HOST").is_some() {
        overrides.push(("channels.web.host", "WEB_HOST"));
    }
    if env_var("WEB_PORT").is_some_and(|value| value.parse::<u16>().is_ok()) {
        overrides.push(("channels.web.port", "WEB_PORT"));
    }
    if env_var("WEB_ENABLED").is_some_and(|value| parse_bool(&value).is_some()) {
        overrides.push(("channels.web.enabled", "WEB_ENABLED"));
    }
    if env_var(WEB_AUTH_TOKEN_ENV_NAME).is_some() {
        overrides.push(("channels.web.auth_token", WEB_AUTH_TOKEN_ENV_NAME));
    }
    if env_var("WEB_ALLOWED_ORIGINS").is_some() {
        overrides.push(("channels.web.allowed_origins", "WEB_ALLOWED_ORIGINS"));
    }
    overrides
}

fn env_var(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .and_then(|value| normalize_string(Some(value)))
}

fn first_non_empty<const N: usize>(values: [Option<String>; N]) -> Option<String> {
    values.into_iter().find_map(normalize_string)
}

pub(super) fn normalize_string(value: Option<String>) -> Option<String> {
    value.and_then(|candidate| {
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

/// URL として有効か検証する。setup wizard からも使用。
pub fn is_valid_base_url(url: &str) -> bool {
    Url::parse(url).is_ok()
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn normalize_web_fetch(file: Option<FileWebFetchConfig>) -> WebFetchConfig {
    let defaults = WebFetchConfig::default();
    let Some(fw) = file else {
        return defaults;
    };
    let cv = fw.content_validation.unwrap_or_default();
    let cv_defaults = defaults.content_validation;

    WebFetchConfig {
        allowed_schemes: fw.allowed_schemes.unwrap_or(defaults.allowed_schemes),
        timeout_secs: fw.timeout_secs.unwrap_or(defaults.timeout_secs),
        max_fetch_bytes: fw.max_fetch_bytes.unwrap_or(defaults.max_fetch_bytes),
        max_output_bytes: fw.max_output_bytes.unwrap_or(defaults.max_output_bytes),
        allow_private_ips: fw.allow_private_ips.unwrap_or(defaults.allow_private_ips),
        denylist: fw.denylist.unwrap_or(defaults.denylist),
        allowlist: fw.allowlist.unwrap_or(defaults.allowlist),
        content_validation: super::web_fetch::WebFetchContentValidationConfig {
            enabled: cv.enabled.unwrap_or(cv_defaults.enabled),
            strict_mode: cv.strict_mode.unwrap_or(cv_defaults.strict_mode),
            max_scan_bytes: cv.max_scan_bytes.unwrap_or(cv_defaults.max_scan_bytes),
        },
    }
    .normalize()
}

fn normalize_webhooks(
    file: Option<FileWebhooksConfig>,
    dotenv: &HashMap<String, String>,
) -> Result<WebhooksConfig, ConfigError> {
    let Some(fw) = file else {
        return Ok(WebhooksConfig::default());
    };

    let mut receivers = HashMap::new();
    for (raw_id, fr) in fw.receivers.unwrap_or_default() {
        let receiver_id = WebhookReceiverId::new(&raw_id);
        if receiver_id.as_str().is_empty() {
            return Err(ConfigError::InvalidWebhookReceiverId { id: raw_id });
        }

        let resolved_token = resolve_string_or_ref(fr.token, dotenv)?;
        let file_token = resolved_token.as_ref().map(|rv| {
            if matches!(rv, ResolvedValue::Literal(_)) {
                yaml_serde::Value::String(rv.value().to_string())
            } else {
                rv.to_yaml_value()
            }
        });

        let target = WebhookTargetConfig {
            channel: ChannelName::new(&fr.target.channel.unwrap_or_default()),
            thread: normalize_string(fr.target.thread).unwrap_or_default(),
            agent: normalize_string(fr.target.agent)
                .as_deref()
                .map(AgentId::new),
        };

        receivers.insert(
            receiver_id,
            WebhookReceiverConfig {
                token: resolved_token,
                file_token,
                target,
            },
        );
    }

    Ok(WebhooksConfig { receivers })
}

fn normalize_speech(
    file: Option<FileSpeechConfig>,
    dotenv: &HashMap<String, String>,
) -> Result<SpeechConfig, ConfigError> {
    let Some(file) = file else {
        return Ok(SpeechConfig::default());
    };
    let Some(file_tts) = file.tts else {
        return Ok(SpeechConfig::default());
    };

    let defaults = TtsConfig::default();
    let mut providers = HashMap::new();
    for (name, file_provider) in file_tts.providers.unwrap_or_default() {
        let id = TtsProviderId::new(&name);
        if id.as_str().is_empty() {
            return Err(invalid_speech("speech.tts.providers has an empty id"));
        }
        if providers.contains_key(&id) {
            return Err(invalid_speech(&format!(
                "speech.tts.providers defines '{id}' more than once"
            )));
        }
        let provider = match file_provider {
            FileTtsProviderConfig::Command {
                command,
                timeout_secs,
                options,
            } => TtsProviderConfig::Command {
                command,
                timeout_secs: timeout_secs.unwrap_or(DEFAULT_TTS_TIMEOUT_SECS),
                options,
            },
            FileTtsProviderConfig::Worker {
                command,
                idle_timeout_secs,
                timeout_secs,
                options,
            } => TtsProviderConfig::Worker {
                command,
                idle_timeout_secs: idle_timeout_secs.unwrap_or(DEFAULT_TTS_IDLE_TIMEOUT_SECS),
                timeout_secs: timeout_secs.unwrap_or(DEFAULT_TTS_TIMEOUT_SECS),
                options,
            },
            FileTtsProviderConfig::OpenaiSpeech {
                base_url,
                model,
                api_key,
                response_format,
                timeout_secs,
                options,
            } => TtsProviderConfig::OpenaiSpeech {
                base_url: normalize_string(Some(base_url)).unwrap_or_default(),
                model: normalize_string(Some(model)).unwrap_or_default(),
                api_key: resolve_speech_api_key(api_key, dotenv)?,
                response_format: normalize_string(Some(response_format))
                    .unwrap_or_else(|| DEFAULT_TTS_RESPONSE_FORMAT.to_string()),
                timeout_secs: timeout_secs.unwrap_or(DEFAULT_TTS_TIMEOUT_SECS),
                options,
            },
        };
        providers.insert(id, provider);
    }

    Ok(SpeechConfig {
        tts: Some(TtsConfig {
            default_provider: normalize_string(file_tts.default_provider)
                .map(|p| TtsProviderId::new(&p)),
            max_concurrency: file_tts.max_concurrency.unwrap_or(defaults.max_concurrency),
            max_chunk_chars: file_tts.max_chunk_chars.unwrap_or(defaults.max_chunk_chars),
            cache_max_bytes: file_tts.cache_max_bytes.unwrap_or(defaults.cache_max_bytes),
            providers,
        }),
    })
}

/// Resolves a speech provider key through the same pipeline as LLM provider
/// keys, additionally accepting the `${VAR}` spelling used in examples.
fn resolve_speech_api_key(
    value: Option<StringOrRef>,
    dotenv: &HashMap<String, String>,
) -> Result<Option<ResolvedValue>, ConfigError> {
    let value = match value {
        Some(StringOrRef::Literal(literal)) => match env_var_name(&literal) {
            Some(name) => Some(StringOrRef::Ref(SecretSource::Env {
                id: Some(name.to_string()),
            })),
            None => Some(StringOrRef::Literal(literal)),
        },
        other => other,
    };
    resolve_string_or_ref(value, dotenv)
}

fn env_var_name(literal: &str) -> Option<&str> {
    let name = literal.trim().strip_prefix("${")?.strip_suffix('}')?;
    (!name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_'))
    .then_some(name)
}

fn validate_speech_config(config: &Config) -> Result<(), ConfigError> {
    if let Some(tts) = &config.speech.tts {
        if !TTS_MAX_CONCURRENCY_RANGE.contains(&tts.max_concurrency) {
            return Err(invalid_speech(&format!(
                "speech.tts.max_concurrency must be between {} and {}",
                TTS_MAX_CONCURRENCY_RANGE.start(),
                TTS_MAX_CONCURRENCY_RANGE.end()
            )));
        }
        if !TTS_MAX_CHUNK_CHARS_RANGE.contains(&tts.max_chunk_chars) {
            return Err(invalid_speech(&format!(
                "speech.tts.max_chunk_chars must be between {} and {}",
                TTS_MAX_CHUNK_CHARS_RANGE.start(),
                TTS_MAX_CHUNK_CHARS_RANGE.end()
            )));
        }
        if tts.cache_max_bytes < TTS_CACHE_MIN_BYTES {
            return Err(invalid_speech(&format!(
                "speech.tts.cache_max_bytes must be at least {TTS_CACHE_MIN_BYTES}"
            )));
        }
        if let Some(default_provider) = &tts.default_provider
            && !tts.providers.contains_key(default_provider)
        {
            return Err(invalid_speech(&format!(
                "speech.tts.default_provider references unknown provider '{default_provider}'"
            )));
        }
        for (provider_id, provider) in &tts.providers {
            validate_tts_provider(provider_id, provider)?;
        }
    }

    for (agent_id, agent) in &config.agents {
        let Some(voice) = &agent.voice else {
            continue;
        };
        match (&voice.file, &voice.preset) {
            (Some(_), Some(_)) | (None, None) => {
                return Err(invalid_speech(&format!(
                    "agents.{agent_id}.voice must set exactly one of file and preset"
                )));
            }
            (Some(file), None) => validate_voice_file(agent_id, file)?,
            (None, Some(preset)) if preset.trim().is_empty() => {
                return Err(invalid_speech(&format!(
                    "agents.{agent_id}.voice.preset must not be empty"
                )));
            }
            (None, Some(_)) => {}
        }
        if let Some(provider) = &voice.provider {
            let known = config
                .speech
                .tts
                .as_ref()
                .is_some_and(|tts| tts.providers.contains_key(provider));
            if !known {
                return Err(invalid_speech(&format!(
                    "agents.{agent_id}.voice.provider references unknown provider '{provider}'"
                )));
            }
        }
    }

    Ok(())
}

fn validate_tts_provider(
    provider_id: &TtsProviderId,
    provider: &TtsProviderConfig,
) -> Result<(), ConfigError> {
    if provider.timeout_secs() == 0 {
        return Err(invalid_speech(&format!(
            "speech.tts.providers.{provider_id}.timeout_secs must be at least 1"
        )));
    }
    match provider {
        TtsProviderConfig::Command { command, .. } => {
            validate_tts_command(provider_id, command)?;
        }
        TtsProviderConfig::Worker {
            command,
            idle_timeout_secs,
            ..
        } => {
            validate_tts_command(provider_id, command)?;
            if *idle_timeout_secs == 0 {
                return Err(invalid_speech(&format!(
                    "speech.tts.providers.{provider_id}.idle_timeout_secs must be at least 1"
                )));
            }
        }
        TtsProviderConfig::OpenaiSpeech {
            base_url,
            model,
            response_format,
            ..
        } => {
            let valid_url = Url::parse(base_url).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
            });
            if !valid_url {
                return Err(invalid_speech(&format!(
                    "speech.tts.providers.{provider_id}.base_url must be a valid http(s) URL"
                )));
            }
            if model.trim().is_empty() {
                return Err(invalid_speech(&format!(
                    "speech.tts.providers.{provider_id}.model must not be empty"
                )));
            }
            if crate::speech::media::audio_mime_for_extension(response_format).is_none() {
                return Err(invalid_speech(&format!(
                    "speech.tts.providers.{provider_id}.response_format is not a supported audio format"
                )));
            }
        }
    }
    Ok(())
}

fn validate_tts_command(
    provider_id: &TtsProviderId,
    command: &[String],
) -> Result<(), ConfigError> {
    if command
        .first()
        .is_none_or(|program| program.trim().is_empty())
    {
        return Err(invalid_speech(&format!(
            "speech.tts.providers.{provider_id}.command must not be empty"
        )));
    }
    Ok(())
}

fn validate_voice_file(agent_id: &AgentId, file: &str) -> Result<(), ConfigError> {
    if SafePathId::parse(file).is_none() || file.starts_with('.') {
        return Err(invalid_speech(&format!(
            "agents.{agent_id}.voice.file must be a plain file name"
        )));
    }
    Ok(())
}

fn invalid_speech(detail: &str) -> ConfigError {
    ConfigError::InvalidSpeechConfig(detail.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_path_identifier_accepts_plain_identifiers() {
        for id in ["default", "researcher-1", "agent_2", "名前"] {
            assert!(is_safe_path_identifier(id), "rejected {id:?}");
        }
    }

    #[test]
    fn safe_path_identifier_rejects_unsafe_identifiers() {
        let unsafe_ids = [
            "",
            " ",
            " leading",
            "trailing ",
            ".",
            "..",
            "..hidden",
            "a..b",
            "a/b",
            "a\\b",
            "a:b",
            "a\0b",
            "a\nb",
            "a\rb",
            "a\tb",
        ];
        for id in unsafe_ids {
            assert!(!is_safe_path_identifier(id), "accepted {id:?}");
        }
    }

    #[test]
    fn agent_and_bot_validation_share_the_path_identifier_rules() {
        for raw in ["../etc", "/etc", "", "foo\nbar", "."] {
            assert!(
                matches!(
                    validate_agent_id(&AgentId::new(raw)),
                    Err(ConfigError::InvalidAgentId { .. })
                ),
                "agent accepted {raw:?}"
            );
            assert!(
                matches!(
                    validate_bot_id(&BotId::new(raw)),
                    Err(ConfigError::InvalidBotId { .. })
                ),
                "bot accepted {raw:?}"
            );
        }
    }
}
