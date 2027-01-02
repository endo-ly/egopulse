use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use fs2::FileExt;
use serde::Serialize;

use super::MAX_CONFIG_FILE_BYTES;
use super::ModelConfig;
use super::ProviderHeaderValue;
use super::secret_ref::{
    CONFIG_SOURCE_GENERATION_PREFIX, DotenvFile, EnvOrigin, ResolvedValue, save_dotenv,
};
use super::{Config, TtsProviderConfig};
use crate::error::{ConfigError, EgoPulseError};
use crate::util::fs::read_to_string_bounded;
use crate::util::write_atomic_private;

static CONFIG_WRITE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

#[derive(Serialize)]
struct SerializableDiscordBot {
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_yaml_value"
    )]
    token: Option<yaml_serde::Value>,
}

#[derive(Serialize)]
struct SerializableTelegramBot {
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_yaml_value"
    )]
    token: Option<yaml_serde::Value>,
}

#[derive(Serialize)]
struct SerializableWebhookTarget {
    channel: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    thread: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
}

#[derive(Serialize)]
struct SerializableWebhookReceiver {
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_yaml_value"
    )]
    token: Option<yaml_serde::Value>,
    target: SerializableWebhookTarget,
}

#[derive(Serialize)]
struct SerializableWebhooksConfig {
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    receivers: HashMap<String, SerializableWebhookReceiver>,
}

#[derive(Serialize)]
struct SerializableDiscordChannel {
    #[serde(skip_serializing_if = "is_default")]
    require_mention: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    agents: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    multi_agent: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    secret: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    tool_progress: bool,
}

fn is_default(b: &bool) -> bool {
    !b
}

#[derive(Serialize)]
struct SerializableAgentProfile {
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
}

#[derive(Serialize)]
struct SerializableAgentVoice {
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preset: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
}

#[derive(Serialize)]
struct SerializableSpeechConfig {
    tts: SerializableTtsConfig,
}

#[derive(Serialize)]
struct SerializableTtsConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    default_provider: Option<String>,
    max_concurrency: usize,
    max_chunk_chars: usize,
    cache_max_bytes: u64,
    providers: BTreeMap<String, SerializableTtsProvider>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SerializableTtsProvider {
    Command {
        command: Vec<String>,
        timeout_secs: u64,
        options: BTreeMap<String, serde_json::Value>,
    },
    Worker {
        command: Vec<String>,
        idle_timeout_secs: u64,
        timeout_secs: u64,
        options: BTreeMap<String, serde_json::Value>,
    },
    OpenaiSpeech {
        base_url: String,
        model: String,
        #[serde(
            skip_serializing_if = "Option::is_none",
            serialize_with = "serialize_optional_yaml_value"
        )]
        api_key: Option<yaml_serde::Value>,
        response_format: String,
        timeout_secs: u64,
        options: BTreeMap<String, serde_json::Value>,
    },
}

#[derive(Serialize)]
struct SerializableAgent {
    label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    discord_bot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    telegram_bot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp_servers: Option<Vec<String>>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    profiles: HashMap<String, SerializableAgentProfile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    voice: Option<SerializableAgentVoice>,
}

#[derive(Serialize)]
struct SerializableSleepBatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    schedule: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agents: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry: Option<SerializableRetry>,
}

#[derive(Serialize)]
struct SerializableRetry {
    max_attempts: u32,
    interval_minutes: u32,
}

#[derive(Serialize)]
struct SerializablePulse {
    #[serde(skip_serializing_if = "is_default_pulse_tick_interval")]
    tick_interval: String,
}

fn is_default_pulse_tick_interval(value: &str) -> bool {
    value == "1m"
}

fn format_duration_secs(seconds: u64) -> String {
    if seconds.is_multiple_of(3600) {
        format!("{}h", seconds / 3600)
    } else if seconds.is_multiple_of(60) {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

#[derive(Serialize)]
struct SerializableBackup {
    #[serde(skip_serializing_if = "is_default_bool_true")]
    enabled: bool,
    #[serde(skip_serializing_if = "is_default_interval_days")]
    interval_days: u32,
    #[serde(skip_serializing_if = "is_default_time")]
    time: String,
    #[serde(skip_serializing_if = "is_default_max_generations")]
    max_generations: u32,
}

fn is_default_bool_true(b: &bool) -> bool {
    *b
}

fn is_default_interval_days(v: &u32) -> bool {
    *v == super::types::BackupConfig::default().interval_days
}

fn is_default_time(v: &str) -> bool {
    v == super::types::BackupConfig::default().time
}

fn is_default_max_generations(v: &u32) -> bool {
    *v == super::types::BackupConfig::default().max_generations
}

#[derive(Serialize)]
struct SerializableDb {
    #[serde(skip_serializing_if = "Option::is_none")]
    backup: Option<SerializableBackup>,
}

#[derive(Serialize)]
struct SerializableCompaction {
    /// The default is `true`, so only a disabled setting needs persisting.
    #[serde(skip_serializing_if = "is_default_bool_true")]
    enabled: bool,
    reserve_tokens: usize,
    keep_recent_tokens: usize,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    model_overrides: BTreeMap<String, SerializableCompactionModelOverride>,
}

#[derive(Serialize)]
struct SerializableCompactionModelOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    reserve_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keep_recent_tokens: Option<usize>,
}

#[derive(Serialize)]
struct SerializableConfig {
    default_provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_model: Option<String>,
    state_root: String,
    log_level: String,
    compaction: SerializableCompaction,
    max_history_messages: usize,
    providers: HashMap<String, SerializableProvider>,
    channels: HashMap<String, SerializableChannel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_agent: Option<String>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    agents: HashMap<String, SerializableAgent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timezone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sleep_batch: Option<SerializableSleepBatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pulse: Option<SerializablePulse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    db: Option<SerializableDb>,
    #[serde(skip_serializing_if = "Option::is_none")]
    web_fetch: Option<SerializableWebFetchConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    webhooks: Option<SerializableWebhooksConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    speech: Option<SerializableSpeechConfig>,
}

#[derive(Serialize)]
struct SerializableProvider {
    label: String,
    base_url: String,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_yaml_value"
    )]
    api_key: Option<yaml_serde::Value>,
    default_model: String,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    models: HashMap<String, ModelConfig>,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    headers: std::collections::BTreeMap<String, ProviderHeaderValue>,
}

#[derive(Serialize)]
struct SerializableChannel {
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    host: Option<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_yaml_value"
    )]
    auth_token: Option<yaml_serde::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_origins: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_surface: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_surfaces: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bots: Option<HashMap<String, SerializableDiscordBot>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    channels: Option<HashMap<String, SerializableDiscordChannel>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    telegram_bots: Option<HashMap<String, SerializableTelegramBot>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    telegram_channels: Option<HashMap<String, SerializableTelegramChannel>>,
}

#[derive(Serialize)]
struct SerializableTelegramChannel {
    #[serde(skip_serializing_if = "is_default")]
    require_mention: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    agents: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    multi_agent: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    secret: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    tool_progress: bool,
}

fn serialize_optional_yaml_value<S>(
    value: &Option<yaml_serde::Value>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match value {
        Some(v) => yaml_serde::Value::serialize(v, serializer),
        None => serializer.serialize_none(),
    }
}

#[derive(Serialize)]
struct SerializableWebFetchConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_schemes: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_fetch_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allow_private_ips: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    denylist: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowlist: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_validation: Option<SerializableWebFetchContentValidation>,
}

#[derive(Serialize)]
struct SerializableWebFetchContentValidation {
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    strict_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_scan_bytes: Option<usize>,
}

impl From<&Config> for SerializableConfig {
    fn from(config: &Config) -> Self {
        let providers = config
            .providers
            .iter()
            .map(|(id, p)| {
                let api_key_value = p.api_key.as_ref().map(|rv| rv.to_yaml_value());
                (
                    id.to_string(),
                    SerializableProvider {
                        label: p.label.clone(),
                        base_url: p.base_url.clone(),
                        api_key: api_key_value,
                        default_model: p.default_model.clone(),
                        models: p.models.clone(),
                        headers: p.headers.clone(),
                    },
                )
            })
            .collect();

        let channels = config
            .channels
            .iter()
            .map(|(id, c)| {
                (
                    id.to_string(),
                    SerializableChannel {
                        enabled: c.enabled,
                        port: c.port,
                        host: c.host.clone(),
                        auth_token: c.file_auth_token.clone(),
                        allowed_origins: c.allowed_origins.clone(),
                        default_surface: c.default_surface.clone(),
                        default_session: c.default_session.clone(),
                        allowed_surfaces: c.allowed_surfaces.clone(),
                        bots: c.discord_bots.as_ref().map(|bots| {
                            bots.iter()
                                .map(|(bot_id, bot)| {
                                    (
                                        bot_id.to_string(),
                                        SerializableDiscordBot {
                                            token: bot.file_token.clone(),
                                        },
                                    )
                                })
                                .collect()
                        }),
                        channels: c.discord_channels.as_ref().map(|ch_map| {
                            ch_map
                                .iter()
                                .map(|(ch_id, ch_config)| {
                                    (
                                        ch_id.to_string(),
                                        SerializableDiscordChannel {
                                            require_mention: ch_config.require_mention,
                                            agents: ch_config
                                                .agents
                                                .iter()
                                                .map(|a| a.to_string())
                                                .collect(),
                                            multi_agent: ch_config.multi_agent,
                                            secret: ch_config.secret,
                                            tool_progress: ch_config.tool_progress,
                                        },
                                    )
                                })
                                .collect()
                        }),
                        telegram_bots: c.telegram_bots.as_ref().map(|bots| {
                            bots.iter()
                                .map(|(bot_id, bot)| {
                                    (
                                        bot_id.to_string(),
                                        SerializableTelegramBot {
                                            token: bot.file_token.clone(),
                                        },
                                    )
                                })
                                .collect()
                        }),
                        telegram_channels: c.telegram_channels.as_ref().map(|ch_map| {
                            ch_map
                                .iter()
                                .map(|(ch_id, ch_config)| {
                                    (
                                        ch_id.to_string(),
                                        SerializableTelegramChannel {
                                            require_mention: ch_config.require_mention,
                                            agents: ch_config
                                                .agents
                                                .iter()
                                                .map(|a| a.to_string())
                                                .collect(),
                                            multi_agent: ch_config.multi_agent,
                                            secret: ch_config.secret,
                                            tool_progress: ch_config.tool_progress,
                                        },
                                    )
                                })
                                .collect()
                        }),
                    },
                )
            })
            .collect();

        let agents = config
            .agents
            .iter()
            .map(|(id, a)| {
                (
                    id.to_string(),
                    SerializableAgent {
                        label: a.label.clone(),
                        provider: a.provider.clone(),
                        model: a.model.clone(),
                        reasoning_effort: a.reasoning_effort.clone(),
                        discord_bot: a.discord_bot.as_ref().map(|b| b.to_string()),
                        telegram_bot: a.telegram_bot.as_ref().map(|b| b.to_string()),
                        mcp_servers: a.mcp_servers.clone(),
                        profiles: a
                            .profiles
                            .iter()
                            .map(|(k, p)| {
                                (
                                    k.clone(),
                                    SerializableAgentProfile {
                                        provider: p.provider.clone(),
                                        model: p.model.clone(),
                                    },
                                )
                            })
                            .collect(),
                        voice: a.voice.as_ref().map(|voice| SerializableAgentVoice {
                            file: voice.file.clone(),
                            preset: voice.preset.clone(),
                            provider: voice.provider.as_ref().map(|p| p.to_string()),
                        }),
                    },
                )
            })
            .collect();

        Self {
            default_provider: config.default_provider.to_string(),
            default_model: config.default_model.clone(),
            state_root: config.state_root.clone(),
            log_level: config.log_level.clone(),
            compaction: SerializableCompaction {
                enabled: config.compaction.enabled,
                reserve_tokens: config.compaction.reserve_tokens,
                keep_recent_tokens: config.compaction.keep_recent_tokens,
                model_overrides: config
                    .compaction
                    .model_overrides
                    .iter()
                    .map(|(key, settings)| {
                        (
                            key.clone(),
                            SerializableCompactionModelOverride {
                                reserve_tokens: settings.reserve_tokens,
                                keep_recent_tokens: settings.keep_recent_tokens,
                            },
                        )
                    })
                    .collect(),
            },
            max_history_messages: config.max_history_messages,
            providers,
            channels,
            default_agent: Some(config.default_agent.to_string()),
            agents,
            timezone: {
                let tz = &config.timezone;
                if tz == "UTC" { None } else { Some(tz.clone()) }
            },
            sleep_batch: {
                let sb = &config.sleep_batch;
                if sb.is_default() {
                    None
                } else {
                    Some(SerializableSleepBatch {
                        provider: sb.provider.as_ref().map(|p| p.to_string()),
                        model: sb.model.clone(),
                        reasoning_effort: sb.reasoning_effort.clone(),
                        enabled: sb.enabled,
                        schedule: sb.schedule.clone(),
                        agents: sb
                            .agents
                            .as_ref()
                            .map(|list| list.iter().map(|a| a.to_string()).collect()),
                        retry: if sb.has_custom_retry() {
                            Some(SerializableRetry {
                                max_attempts: sb.retry_max_attempts,
                                interval_minutes: sb.retry_interval_minutes,
                            })
                        } else {
                            None
                        },
                    })
                }
            },
            pulse: {
                let pulse = &config.pulse;
                if pulse.tick_interval_secs == 60 {
                    None
                } else {
                    Some(SerializablePulse {
                        tick_interval: format_duration_secs(pulse.tick_interval_secs),
                    })
                }
            },
            db: {
                let defaults = super::types::BackupConfig::default();
                let bc = &config.db.backup;
                let is_default = bc.enabled == defaults.enabled
                    && bc.interval_days == defaults.interval_days
                    && bc.time == defaults.time
                    && bc.max_generations == defaults.max_generations;
                if is_default {
                    None
                } else {
                    Some(SerializableDb {
                        backup: Some(SerializableBackup {
                            enabled: bc.enabled,
                            interval_days: bc.interval_days,
                            time: bc.time.clone(),
                            max_generations: bc.max_generations,
                        }),
                    })
                }
            },
            web_fetch: {
                let wf = &config.web_fetch;
                let wf_defaults = super::web_fetch::WebFetchConfig::default();
                if *wf == wf_defaults {
                    None
                } else {
                    let cv = &wf.content_validation;
                    let cv_defaults = &wf_defaults.content_validation;
                    Some(SerializableWebFetchConfig {
                        allowed_schemes: (wf.allowed_schemes != wf_defaults.allowed_schemes)
                            .then(|| wf.allowed_schemes.clone()),
                        timeout_secs: (wf.timeout_secs != wf_defaults.timeout_secs)
                            .then_some(wf.timeout_secs),
                        max_fetch_bytes: (wf.max_fetch_bytes != wf_defaults.max_fetch_bytes)
                            .then_some(wf.max_fetch_bytes),
                        max_output_bytes: (wf.max_output_bytes != wf_defaults.max_output_bytes)
                            .then_some(wf.max_output_bytes),
                        allow_private_ips: (wf.allow_private_ips != wf_defaults.allow_private_ips)
                            .then_some(wf.allow_private_ips),
                        denylist: (wf.denylist != wf_defaults.denylist)
                            .then(|| wf.denylist.clone()),
                        allowlist: (wf.allowlist != wf_defaults.allowlist)
                            .then(|| wf.allowlist.clone()),
                        content_validation: (cv != cv_defaults).then(|| {
                            SerializableWebFetchContentValidation {
                                enabled: (cv.enabled != cv_defaults.enabled).then_some(cv.enabled),
                                strict_mode: (cv.strict_mode != cv_defaults.strict_mode)
                                    .then_some(cv.strict_mode),
                                max_scan_bytes: (cv.max_scan_bytes != cv_defaults.max_scan_bytes)
                                    .then_some(cv.max_scan_bytes),
                            }
                        }),
                    })
                }
            },
            webhooks: {
                if config.webhooks.receivers.is_empty() {
                    None
                } else {
                    Some(SerializableWebhooksConfig {
                        receivers: config
                            .webhooks
                            .receivers
                            .iter()
                            .map(|(id, r)| {
                                (
                                    id.to_string(),
                                    SerializableWebhookReceiver {
                                        token: r.file_token.clone(),
                                        target: SerializableWebhookTarget {
                                            channel: r.target.channel.to_string(),
                                            thread: r.target.thread.clone(),
                                            agent: r.target.agent.as_ref().map(|a| a.to_string()),
                                        },
                                    },
                                )
                            })
                            .collect(),
                    })
                }
            },
            speech: config
                .speech
                .tts
                .as_ref()
                .map(|tts| SerializableSpeechConfig {
                    tts: SerializableTtsConfig {
                        default_provider: tts.default_provider.as_ref().map(|p| p.to_string()),
                        max_concurrency: tts.max_concurrency,
                        max_chunk_chars: tts.max_chunk_chars,
                        cache_max_bytes: tts.cache_max_bytes,
                        providers: tts
                            .providers
                            .iter()
                            .map(|(id, provider)| {
                                let serializable = match provider {
                                    TtsProviderConfig::Command {
                                        command,
                                        timeout_secs,
                                        options,
                                    } => SerializableTtsProvider::Command {
                                        command: command.clone(),
                                        timeout_secs: *timeout_secs,
                                        options: options.clone(),
                                    },
                                    TtsProviderConfig::Worker {
                                        command,
                                        idle_timeout_secs,
                                        timeout_secs,
                                        options,
                                    } => SerializableTtsProvider::Worker {
                                        command: command.clone(),
                                        idle_timeout_secs: *idle_timeout_secs,
                                        timeout_secs: *timeout_secs,
                                        options: options.clone(),
                                    },
                                    TtsProviderConfig::OpenaiSpeech {
                                        base_url,
                                        model,
                                        api_key,
                                        response_format,
                                        timeout_secs,
                                        options,
                                    } => SerializableTtsProvider::OpenaiSpeech {
                                        base_url: base_url.clone(),
                                        model: model.clone(),
                                        api_key: api_key.as_ref().map(|rv| rv.to_yaml_value()),
                                        response_format: response_format.clone(),
                                        timeout_secs: *timeout_secs,
                                        options: options.clone(),
                                    },
                                };
                                (id.to_string(), serializable)
                            })
                            .collect(),
                    },
                }),
        }
    }
}

fn save_yaml_locked(config: &Config, path: &Path, generation: &str) -> Result<(), ConfigError> {
    let yaml = yaml_serde::to_string(&SerializableConfig::from(config)).map_err(|error| {
        ConfigError::ConfigSerializeFailed {
            path: path.to_path_buf(),
            detail: error.to_string(),
        }
    })?;
    let contents = format!("{CONFIG_SOURCE_GENERATION_PREFIX}{generation}\n{yaml}");
    write_atomically(path, contents.as_bytes())
}

/// Saves config with SecretRef-aware YAML and .env file.
///
/// Writes the YAML with SecretRef objects for secrets, and writes actual values
/// for env-mode secrets to the .env file.
pub fn save_config_with_secrets(config: &Config, yaml_path: &Path) -> Result<(), EgoPulseError> {
    let _guard = CONFIG_WRITE_LOCK
        .lock()
        .map_err(|_| ConfigError::ConfigLockPoisoned {
            lock: "config write",
        })?;
    let _lock_file = acquire_config_lock(yaml_path)?;

    save_config_sources_locked(config, yaml_path, &[])
}

/// Saves config only if the persisted source still has the expected fingerprint.
///
/// The source check is performed while holding the same in-process and
/// cross-process locks used by the write, closing the check-then-write race
/// between concurrent ConfigManager updates. YAML and `.env` writes are
/// rolled back to their previous bytes if the second write fails.
pub fn save_config_with_secrets_if_unchanged(
    config: &Config,
    yaml_path: &Path,
    expected_fingerprint: &str,
    removed_dotenv_keys: &[String],
) -> Result<String, EgoPulseError> {
    let _guard = CONFIG_WRITE_LOCK
        .lock()
        .map_err(|_| ConfigError::ConfigLockPoisoned {
            lock: "config write",
        })?;
    let _lock_file = acquire_config_lock(yaml_path)?;

    let current_fingerprint = crate::config::manager::source_fingerprint(yaml_path)?;
    if current_fingerprint != expected_fingerprint {
        return Err(EgoPulseError::Config(ConfigError::ConfigConflict {
            expected: expected_fingerprint.to_string(),
            current: current_fingerprint,
        }));
    }

    save_config_sources_locked(config, yaml_path, removed_dotenv_keys)?;
    crate::config::manager::source_fingerprint(yaml_path).map_err(EgoPulseError::from)
}

/// Runs a read operation while excluding configuration persistence.
///
/// The same process and file locks are used by the source writer, so a reload
/// cannot observe the interval between the YAML and `.env` replacements.
pub fn with_config_lock<T, F>(yaml_path: &Path, operation: F) -> Result<T, EgoPulseError>
where
    F: FnOnce() -> Result<T, EgoPulseError>,
{
    let _guard = CONFIG_WRITE_LOCK
        .lock()
        .map_err(|_| ConfigError::ConfigLockPoisoned {
            lock: "config write",
        })?;
    let _lock_file = acquire_config_lock(yaml_path)?;
    operation()
}

fn save_config_sources_locked(
    config: &Config,
    yaml_path: &Path,
    removed_dotenv_keys: &[String],
) -> Result<(), EgoPulseError> {
    let dotenv_entries = collect_dotenv_entries(config)?;
    let removed_keys: Vec<String> = removed_dotenv_keys
        .iter()
        .filter(|key| !dotenv_entries.referenced.contains(*key))
        .cloned()
        .collect();
    let env_path = DotenvFile::for_config(Some(yaml_path))
        .path()
        .map(Path::to_path_buf);
    let generation = uuid::Uuid::new_v4().to_string();

    let yaml_backup = read_file_for_restore(yaml_path)?;
    let env_backup = env_path.as_deref().map(read_file_for_restore).transpose()?;

    // Commit YAML first. If it fails, the dotenv source is untouched. If the
    // dotenv commit fails after YAML succeeds, both files are restored below.
    save_yaml_locked(config, yaml_path, &generation)?;

    let Some(env_path) = env_path else {
        return Ok(());
    };

    if let Err(error) = save_dotenv(
        &env_path,
        &dotenv_entries.entries,
        Some(&generation),
        &removed_keys,
    ) {
        let yaml_restore = restore_file(yaml_path, yaml_backup.as_deref());
        let env_restore = restore_file(
            &env_path,
            env_backup.as_ref().and_then(|backup| backup.as_deref()),
        );
        let yaml_error = yaml_restore.err().map(Box::new);
        let env_error = env_restore.err().map(Box::new);
        if yaml_error.is_some() || env_error.is_some() {
            return Err(EgoPulseError::Config(
                ConfigError::ConfigPersistRollbackFailed {
                    cause: Box::new(error),
                    yaml_error,
                    env_error,
                },
            ));
        }
        return Err(EgoPulseError::Config(error));
    }

    Ok(())
}

fn read_source_generation(path: &Path, allow_missing: bool) -> Result<Option<String>, ConfigError> {
    let contents = match read_to_string_bounded(path, MAX_CONFIG_FILE_BYTES) {
        Ok(contents) => contents,
        Err(error) if allow_missing && error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(source) => {
            return Err(ConfigError::ConfigReadFailed {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    Ok(contents.lines().find_map(|line| {
        line.strip_prefix(CONFIG_SOURCE_GENERATION_PREFIX)
            .map(str::to_owned)
    }))
}

pub(crate) fn validate_source_generation(yaml_path: &Path) -> Result<(), ConfigError> {
    let yaml_generation = read_source_generation(yaml_path, false)?;
    let dotenv_path = DotenvFile::for_config(Some(yaml_path))
        .path()
        .map(Path::to_path_buf)
        .ok_or_else(|| ConfigError::ConfigNotFound {
            path: yaml_path.to_path_buf(),
        })?;
    let dotenv_generation = read_source_generation(&dotenv_path, true)?;

    if yaml_generation != dotenv_generation
        && (yaml_generation.is_some() || dotenv_generation.is_some())
    {
        return Err(ConfigError::ConfigSourceGenerationMismatch {
            yaml: yaml_generation,
            dotenv: dotenv_generation,
        });
    }

    Ok(())
}

fn read_file_for_restore(path: &Path) -> Result<Option<Vec<u8>>, ConfigError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ConfigError::ConfigReadFailed {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn restore_file(path: &Path, previous: Option<&[u8]>) -> Result<(), ConfigError> {
    if let Some(previous) = previous {
        return write_atomically(path, previous);
    }

    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(ConfigError::ConfigRollbackRemoveFailed {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// The `.env` values and all env references needed for an atomic config save.
struct DotenvEntries {
    entries: Vec<(String, String)>,
    referenced: HashSet<String>,
}

fn collect_dotenv_entries(config: &Config) -> Result<DotenvEntries, ConfigError> {
    let mut values = HashMap::new();
    let mut referenced = HashSet::new();

    for provider in config.providers.values() {
        collect_env_ref(&mut values, &mut referenced, provider.api_key.as_ref())?;
    }

    for channel in config.channels.values() {
        collect_env_ref(&mut values, &mut referenced, channel.auth_token.as_ref())?;
        if let Some(bots) = &channel.discord_bots {
            for bot in bots.values() {
                collect_env_ref(&mut values, &mut referenced, bot.token.as_ref())?;
            }
        }
        if let Some(bots) = &channel.telegram_bots {
            for bot in bots.values() {
                collect_env_ref(&mut values, &mut referenced, bot.token.as_ref())?;
            }
        }
    }

    for receiver in config.webhooks.receivers.values() {
        collect_env_ref(&mut values, &mut referenced, receiver.token.as_ref())?;
    }

    if let Some(tts) = &config.speech.tts {
        for provider in tts.providers.values() {
            if let TtsProviderConfig::OpenaiSpeech { api_key, .. } = provider {
                collect_env_ref(&mut values, &mut referenced, api_key.as_ref())?;
            }
        }
    }

    Ok(DotenvEntries {
        entries: values.into_iter().collect(),
        referenced,
    })
}

/// Records every env reference. Only values owned by `.env` are written there;
/// process-environment values still count when deciding whether a removed key
/// is safe to delete. Two `.env` references to the same variable must agree.
fn collect_env_ref(
    values: &mut HashMap<String, String>,
    referenced: &mut HashSet<String>,
    secret: Option<&ResolvedValue>,
) -> Result<(), ConfigError> {
    if let Some(ResolvedValue::EnvRef { value, id, origin }) = secret {
        referenced.insert(id.clone());
        if *origin == EnvOrigin::Dotenv {
            if let Some(existing) = values.get(id) {
                if existing != value {
                    return Err(ConfigError::ConfigSecretConflict { env: id.clone() });
                }
            } else {
                values.insert(id.clone(), value.clone());
            }
        }
    }
    Ok(())
}

fn acquire_config_lock(path: &Path) -> Result<File, ConfigError> {
    let lock_path = {
        let parent = path
            .parent()
            .ok_or_else(|| ConfigError::ConfigPathHasNoParent {
                path: path.to_path_buf(),
            })?;
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("egopulse.config.yaml");
        parent.join(format!(".{file_name}.lock"))
    };
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(|source| ConfigError::ConfigLockFailed {
            path: lock_path.clone(),
            source,
        })?;
    }

    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|source| ConfigError::ConfigLockFailed {
            path: lock_path.clone(),
            source,
        })?;
    lock_file
        .lock_exclusive()
        .map_err(|source| ConfigError::ConfigLockFailed {
            path: lock_path,
            source,
        })?;
    Ok(lock_file)
}

fn write_atomically(path: &Path, content: &[u8]) -> Result<(), ConfigError> {
    let parent = path
        .parent()
        .ok_or_else(|| ConfigError::ConfigPathHasNoParent {
            path: path.to_path_buf(),
        })?;
    fs::create_dir_all(parent).map_err(|source| ConfigError::ConfigWriteFailed {
        path: path.to_path_buf(),
        source,
    })?;

    write_atomic_private(path, content).map_err(|source| ConfigError::ConfigWriteFailed {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::secret_ref::{
        DISCORD_BOT_TOKEN_ENV_NAME, WEB_AUTH_TOKEN_ENV_NAME, env_resolved_value, env_yaml_value,
    };
    use crate::config::{
        BotId, ChannelConfig, ChannelName, DiscordBotConfig, ProviderConfig, ProviderId,
    };
    use serial_test::serial;

    fn sample_config() -> Config {
        use super::super::{AgentConfig, AgentId, ModelConfig};
        let mut providers = HashMap::new();
        providers.insert(
            ProviderId::new("openai"),
            ProviderConfig::new(
                "OpenAI".to_string(),
                "https://api.openai.com/v1".to_string(),
                Some(env_resolved_value("OPENAI_API_KEY", "sk-test")),
                "gpt-5".to_string(),
                HashMap::from([("gpt-5".to_string(), ModelConfig::default())]),
            ),
        );

        let mut channels = HashMap::new();
        channels.insert(
            ChannelName::new("web"),
            ChannelConfig {
                enabled: Some(true),
                host: Some("127.0.0.1".to_string()),
                port: Some(10961),
                auth_token: Some(env_resolved_value(WEB_AUTH_TOKEN_ENV_NAME, "web-token")),
                file_auth_token: Some(env_yaml_value(WEB_AUTH_TOKEN_ENV_NAME)),
                ..Default::default()
            },
        );
        channels.insert(
            ChannelName::new("discord"),
            ChannelConfig {
                enabled: Some(true),
                discord_bots: Some({
                    let mut bots = HashMap::new();
                    bots.insert(
                        super::super::BotId::new("main"),
                        super::super::DiscordBotConfig {
                            token: Some(env_resolved_value(
                                DISCORD_BOT_TOKEN_ENV_NAME,
                                "discord-token",
                            )),
                            file_token: Some(env_yaml_value(DISCORD_BOT_TOKEN_ENV_NAME)),
                        },
                    );
                    bots
                }),
                ..Default::default()
            },
        );

        let mut agents = HashMap::new();
        agents.insert(
            AgentId::new("default"),
            AgentConfig {
                label: "Default Agent".to_string(),
                ..Default::default()
            },
        );

        Config {
            default_provider: ProviderId::new("openai"),
            default_model: None,
            providers,
            state_root: "/tmp/egopulse".to_string(),
            log_level: "info".to_string(),
            compaction: crate::config::CompactionConfig::default(),
            max_history_messages: 50,
            channels,
            default_agent: AgentId::new("default"),
            agents,
            timezone: "UTC".to_string(),
            sleep_batch: crate::config::SleepBatchConfig::default(),
            pulse: crate::config::PulseConfig::default(),
            db: crate::config::DatabaseConfig::default(),
            web_fetch: crate::config::web_fetch::WebFetchConfig::default(),
            webhooks: crate::config::WebhooksConfig::default(),
            speech: crate::config::SpeechConfig::default(),
        }
    }

    #[test]
    fn save_config_with_secrets_writes_dotenv_and_secret_refs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("egopulse.config.yaml");

        save_config_with_secrets(&sample_config(), &path).expect("save config");

        let yaml = fs::read_to_string(&path).expect("yaml");
        assert!(yaml.contains("source: env"));
        assert!(yaml.contains("id: OPENAI_API_KEY"));
        assert!(yaml.contains(&format!("id: {WEB_AUTH_TOKEN_ENV_NAME}")));
        assert!(yaml.contains(&format!("id: {DISCORD_BOT_TOKEN_ENV_NAME}")));
        assert!(!yaml.contains("sk-test"));
        assert!(!yaml.contains("web-token"));
        assert!(!yaml.contains("discord-token"));

        let dotenv = fs::read_to_string(dir.path().join(".env")).expect(".env");
        assert!(dotenv.contains("OPENAI_API_KEY=sk-test"));
        assert!(dotenv.contains(&format!("{WEB_AUTH_TOKEN_ENV_NAME}=web-token")));
        assert!(dotenv.contains(&format!("{DISCORD_BOT_TOKEN_ENV_NAME}=discord-token")));
    }

    #[test]
    fn process_environment_secrets_are_not_written_to_dotenv() {
        // Arrange: the provider key resolves from the process environment.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("egopulse.config.yaml");
        let mut config = sample_config();
        let process_secret = ResolvedValue::EnvRef {
            value: "process-secret".into(),
            id: "PROCESS_ONLY_KEY".into(),
            origin: EnvOrigin::Process,
        };
        config
            .providers
            .get_mut(&ProviderId::new("openai"))
            .expect("provider")
            .api_key = Some(process_secret);

        // Act
        save_config_with_secrets(&config, &path).expect("save config");

        // Assert: the YAML keeps the reference, but the value stays outside .env.
        let yaml = fs::read_to_string(&path).expect("yaml");
        assert!(yaml.contains("id: PROCESS_ONLY_KEY"));
        let dotenv = fs::read_to_string(dir.path().join(".env")).expect(".env");
        assert!(!dotenv.contains("PROCESS_ONLY_KEY"));
        assert!(!dotenv.contains("process-secret"));
        assert!(dotenv.contains(&format!("{WEB_AUTH_TOKEN_ENV_NAME}=web-token")));
    }

    #[test]
    fn removing_a_secret_deletes_its_dotenv_entry() {
        // Arrange: start with a provider key stored in .env.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("egopulse.config.yaml");
        let config = sample_config();
        save_config_with_secrets(&config, &path).expect("save config");
        let mut candidate = config.clone();
        candidate
            .providers
            .get_mut(&ProviderId::new("openai"))
            .expect("provider")
            .api_key = Some(env_resolved_value("REPLACEMENT_KEY", "sk-replacement"));

        // Act
        save_config_sources_locked(&candidate, &path, &["OPENAI_API_KEY".into()])
            .expect("save config");

        // Assert: only the removed key is gone; the new and unrelated secrets remain.
        let dotenv = fs::read_to_string(dir.path().join(".env")).expect(".env");
        assert!(!dotenv.contains("OPENAI_API_KEY"));
        assert!(dotenv.contains("REPLACEMENT_KEY=sk-replacement"));
        assert!(dotenv.contains(&format!("{WEB_AUTH_TOKEN_ENV_NAME}=web-token")));
    }

    #[test]
    fn conflicting_values_for_the_same_env_ref_are_rejected() {
        // Arrange: two providers share an env reference but hold different values.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("egopulse.config.yaml");
        let mut config = sample_config();
        config.providers.insert(
            ProviderId::new("secondary"),
            ProviderConfig::new(
                "Secondary".to_string(),
                "https://api.example.com/v1".to_string(),
                Some(env_resolved_value("OPENAI_API_KEY", "sk-different")),
                "gpt-5".to_string(),
                HashMap::from([("gpt-5".to_string(), crate::config::ModelConfig::default())]),
            ),
        );

        // Act
        let error = save_config_with_secrets(&config, &path).expect_err("conflict");

        // Assert: the error names the variable but never exposes either value.
        assert!(matches!(
            error,
            EgoPulseError::Config(ConfigError::ConfigSecretConflict { ref env })
                if env == "OPENAI_API_KEY"
        ));
        let message = error.to_string();
        assert!(message.contains("OPENAI_API_KEY"));
        assert!(!message.contains("sk-different"));
        assert!(!message.contains("sk-test"));
        assert!(!path.exists());
    }

    #[test]
    fn shared_env_refs_with_the_same_value_are_saved_once() {
        // Arrange: two providers share an env reference with the same value.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("egopulse.config.yaml");
        let mut config = sample_config();
        config.providers.insert(
            ProviderId::new("secondary"),
            ProviderConfig::new(
                "Secondary".to_string(),
                "https://api.example.com/v1".to_string(),
                Some(env_resolved_value("OPENAI_API_KEY", "sk-test")),
                "gpt-5".to_string(),
                HashMap::from([("gpt-5".to_string(), crate::config::ModelConfig::default())]),
            ),
        );

        // Act
        save_config_with_secrets(&config, &path).expect("save config");

        // Assert: the shared key is written exactly once.
        let dotenv = fs::read_to_string(dir.path().join(".env")).expect(".env");
        assert_eq!(dotenv.matches("OPENAI_API_KEY=sk-test").count(), 1);
    }

    #[test]
    fn save_config_sources_share_a_generation_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("egopulse.config.yaml");

        save_config_with_secrets(&sample_config(), &path).expect("save config");

        let yaml = fs::read_to_string(&path).expect("yaml");
        let dotenv = fs::read_to_string(dir.path().join(".env")).expect("dotenv");
        let yaml_marker = yaml
            .lines()
            .find(|line| line.starts_with(CONFIG_SOURCE_GENERATION_PREFIX))
            .expect("yaml generation marker");
        let dotenv_marker = dotenv
            .lines()
            .find(|line| line.starts_with(CONFIG_SOURCE_GENERATION_PREFIX))
            .expect("dotenv generation marker");
        assert_eq!(yaml_marker, dotenv_marker);
        validate_source_generation(&path).expect("matching generations");
    }

    #[test]
    fn startup_rejects_mismatched_source_generations() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("egopulse.config.yaml");

        save_config_with_secrets(&sample_config(), &path).expect("save config");
        let dotenv_path = dir.path().join(".env");
        let dotenv = fs::read_to_string(&dotenv_path).expect("dotenv");
        let mismatched = dotenv.replacen(
            CONFIG_SOURCE_GENERATION_PREFIX,
            &format!("{CONFIG_SOURCE_GENERATION_PREFIX}different-generation-"),
            1,
        );
        fs::write(&dotenv_path, mismatched).expect("write mismatched dotenv");

        let error = Config::load_allow_missing_api_key(Some(&path))
            .expect_err("mixed source generations must be rejected");
        assert!(matches!(
            error,
            ConfigError::ConfigSourceGenerationMismatch { .. }
        ));
    }

    #[test]
    fn save_and_load_preserves_pulse_settings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("egopulse.config.yaml");
        let mut config = sample_config();
        config.pulse.tick_interval_secs = 120;

        save_config_with_secrets(&config, &path).expect("save config");

        let yaml = fs::read_to_string(&path).expect("yaml");
        assert!(yaml.contains("pulse:"));
        assert!(yaml.contains("tick_interval: 2m"));

        let loaded = Config::load_allow_missing_api_key(Some(&path)).expect("load config");
        assert_eq!(loaded.pulse.tick_interval_secs, 120);
    }

    #[test]
    fn save_and_load_preserves_provider_headers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("egopulse.config.yaml");
        let mut config = sample_config();
        config
            .providers
            .get_mut(&ProviderId::new("openai"))
            .expect("openai provider")
            .headers
            .insert(
                "x-opencode-session".to_string(),
                ProviderHeaderValue::Literal("egopulse-session".to_string()),
            );
        config
            .providers
            .get_mut(&ProviderId::new("openai"))
            .expect("openai provider")
            .headers
            .insert(
                "x-session-scope".to_string(),
                ProviderHeaderValue::Generated,
            );

        save_config_with_secrets(&config, &path).expect("save config");

        let yaml = fs::read_to_string(&path).expect("yaml");
        assert!(yaml.contains("x-opencode-session: egopulse-session"));
        assert!(
            yaml.contains("x-session-scope: null"),
            "valueless headers persist as explicit null:\n{yaml}"
        );

        let loaded = Config::load_allow_missing_api_key(Some(&path)).expect("load config");
        assert_eq!(
            loaded
                .providers
                .get("openai")
                .expect("openai provider")
                .headers
                .get("x-opencode-session"),
            Some(&ProviderHeaderValue::Literal(
                "egopulse-session".to_string()
            ))
        );
        assert_eq!(
            loaded
                .providers
                .get("openai")
                .expect("openai provider")
                .headers
                .get("x-session-scope"),
            Some(&ProviderHeaderValue::Generated),
            "a valueless header survives a save/load cycle"
        );
    }

    #[test]
    #[serial]
    fn save_config_with_secrets_preserves_yaml_secret_refs_during_runtime_override() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("egopulse.config.yaml");
        let initial_yaml = format!(
            r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key:
      source: env
      id: OPENAI_API_KEY
    default_model: gpt-5
channels:
  web:
    enabled: true
    auth_token:
      source: env
      id: {WEB_AUTH_TOKEN_ENV_NAME}
  discord:
    enabled: true
    bots:
      main:
        token:
          source: env
          id: {DISCORD_BOT_TOKEN_ENV_NAME}
"#
        );
        fs::write(&path, initial_yaml).expect("write yaml");
        fs::write(
            dir.path().join(".env"),
            format!(
                "OPENAI_API_KEY=sk-test\n{WEB_AUTH_TOKEN_ENV_NAME}=web-file\n{DISCORD_BOT_TOKEN_ENV_NAME}=discord-file\n"
            ),
        )
        .expect("write dotenv");

        let previous_web = std::env::var_os(WEB_AUTH_TOKEN_ENV_NAME);
        let previous_discord = std::env::var_os(DISCORD_BOT_TOKEN_ENV_NAME);
        // SAFETY: this serial test mutates process environment in isolation and restores it below.
        unsafe {
            std::env::set_var(WEB_AUTH_TOKEN_ENV_NAME, "web-override");
            std::env::set_var(DISCORD_BOT_TOKEN_ENV_NAME, "discord-override");
        }

        let config = Config::load_allow_missing_api_key(Some(&path)).expect("load config");
        save_config_with_secrets(&config, &path).expect("save config");

        // SAFETY: restore original process environment values before assertions can unwind.
        unsafe {
            match previous_web {
                Some(value) => std::env::set_var(WEB_AUTH_TOKEN_ENV_NAME, value),
                None => std::env::remove_var(WEB_AUTH_TOKEN_ENV_NAME),
            }
            match previous_discord {
                Some(value) => std::env::set_var(DISCORD_BOT_TOKEN_ENV_NAME, value),
                None => std::env::remove_var(DISCORD_BOT_TOKEN_ENV_NAME),
            }
        }

        let yaml = fs::read_to_string(&path).expect("yaml");
        assert!(yaml.contains(&format!("id: {WEB_AUTH_TOKEN_ENV_NAME}")));
        assert!(yaml.contains(&format!("id: {DISCORD_BOT_TOKEN_ENV_NAME}")));
        assert!(!yaml.contains("web-override"));
        assert!(!yaml.contains("discord-override"));
    }

    #[test]
    #[serial]
    fn save_load_round_trip_preserves_discord_bots_and_default_agent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("egopulse.config.yaml");

        // Arrange: config with discord bots and shared channels
        let mut config = sample_config();
        let discord_channel = config
            .channels
            .get_mut(&ChannelName::new("discord"))
            .expect("discord channel");
        discord_channel.discord_bots = Some({
            let mut bots = HashMap::new();
            bots.insert(
                BotId::new("main"),
                DiscordBotConfig {
                    token: Some(env_resolved_value("MY_DISCORD_BOT_TOKEN", "bot-secret-123")),
                    file_token: Some(env_yaml_value("MY_DISCORD_BOT_TOKEN")),
                },
            );
            bots
        });
        discord_channel.discord_channels = Some(
            [
                (111u64, crate::config::DiscordChannelConfig::default()),
                (222u64, crate::config::DiscordChannelConfig::default()),
            ]
            .into_iter()
            .collect(),
        );

        // Act: save → load
        save_config_with_secrets(&config, &path).expect("save");
        let loaded = Config::load_allow_missing_api_key(Some(&path)).expect("load");

        // Assert: bot is preserved
        let bots = loaded.discord_bots();
        assert_eq!(bots.len(), 1);
        assert_eq!(*bots[0].bot_id, BotId::new("main"));
        let channels = loaded.discord_channels();
        assert_eq!(channels.len(), 2);
        assert!(channels.contains_key(&111));
        assert!(channels.contains_key(&222));

        let dotenv = fs::read_to_string(dir.path().join(".env")).expect(".env");
        assert!(dotenv.contains("MY_DISCORD_BOT_TOKEN=bot-secret-123"));
    }

    #[test]
    #[serial]
    fn persist_writes_agents_field() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("egopulse.config.yaml");
        let env_path = dir.path().join(".env");
        fs::write(&env_path, "MY_DISCORD_BOT_TOKEN=tok\n").expect("write dotenv");

        let mut config = sample_config();
        let discord_channel = config
            .channels
            .get_mut(&ChannelName::new("discord"))
            .expect("discord channel");
        discord_channel.discord_bots = Some({
            let mut bots = HashMap::new();
            bots.insert(
                BotId::new("main"),
                DiscordBotConfig {
                    token: Some(env_resolved_value("MY_DISCORD_BOT_TOKEN", "tok")),
                    file_token: Some(env_yaml_value("MY_DISCORD_BOT_TOKEN")),
                },
            );
            bots
        });
        discord_channel.discord_channels = Some(
            [(
                111u64,
                crate::config::DiscordChannelConfig {
                    require_mention: false,
                    agents: vec![crate::config::AgentId::new("default")],
                    multi_agent: false,
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
        );

        save_config_with_secrets(&config, &path).expect("save");
        let yaml = fs::read_to_string(&path).expect("yaml");

        assert!(
            yaml.contains("- default"),
            "agents field should be serialized: {yaml}"
        );
    }

    #[test]
    #[serial]
    fn persist_writes_multi_agent_field() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("egopulse.config.yaml");
        let env_path = dir.path().join(".env");
        fs::write(&env_path, "MY_DISCORD_BOT_TOKEN=tok\n").expect("write dotenv");

        let mut config = sample_config();
        config.agents.insert(
            crate::config::AgentId::new("reviewer"),
            crate::config::AgentConfig {
                label: "Reviewer".to_string(),
                ..Default::default()
            },
        );
        let discord_channel = config
            .channels
            .get_mut(&ChannelName::new("discord"))
            .expect("discord channel");
        discord_channel.discord_bots = Some({
            let mut bots = HashMap::new();
            bots.insert(
                BotId::new("main"),
                DiscordBotConfig {
                    token: Some(env_resolved_value("MY_DISCORD_BOT_TOKEN", "tok")),
                    file_token: Some(env_yaml_value("MY_DISCORD_BOT_TOKEN")),
                },
            );
            bots
        });
        discord_channel.discord_channels = Some(
            [(
                111u64,
                crate::config::DiscordChannelConfig {
                    require_mention: false,
                    agents: vec![
                        crate::config::AgentId::new("default"),
                        crate::config::AgentId::new("reviewer"),
                    ],
                    multi_agent: true,
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
        );

        save_config_with_secrets(&config, &path).expect("save");
        let yaml = fs::read_to_string(&path).expect("yaml");

        assert!(
            yaml.contains("multi_agent: true"),
            "multi_agent field should be serialized: {yaml}"
        );
    }

    #[test]
    #[serial]
    fn persist_writes_discord_bot_field() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("egopulse.config.yaml");
        let env_path = dir.path().join(".env");
        fs::write(&env_path, "MY_DISCORD_BOT_TOKEN=tok\n").expect("write dotenv");

        let mut config = sample_config();
        config.agents.insert(
            crate::config::AgentId::new("reviewer"),
            crate::config::AgentConfig {
                label: "Reviewer".to_string(),
                discord_bot: Some(BotId::new("main")),
                ..Default::default()
            },
        );
        let discord_channel = config
            .channels
            .get_mut(&ChannelName::new("discord"))
            .expect("discord channel");
        discord_channel.discord_bots = Some({
            let mut bots = HashMap::new();
            bots.insert(
                BotId::new("main"),
                DiscordBotConfig {
                    token: Some(env_resolved_value("MY_DISCORD_BOT_TOKEN", "tok")),
                    file_token: Some(env_yaml_value("MY_DISCORD_BOT_TOKEN")),
                },
            );
            bots
        });

        save_config_with_secrets(&config, &path).expect("save");
        let yaml = fs::read_to_string(&path).expect("yaml");

        assert!(
            yaml.contains("discord_bot: main"),
            "discord_bot field should be serialized: {yaml}"
        );
    }

    #[test]
    #[serial]
    fn persist_round_trip_preserves_multi_agent_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("egopulse.config.yaml");
        let env_path = dir.path().join(".env");
        fs::write(&env_path, "MY_DISCORD_BOT_TOKEN=tok\n").expect("write dotenv");

        let mut config = sample_config();
        config.agents.insert(
            crate::config::AgentId::new("reviewer"),
            crate::config::AgentConfig {
                label: "Reviewer".to_string(),
                discord_bot: Some(BotId::new("main")),
                ..Default::default()
            },
        );
        let discord_channel = config
            .channels
            .get_mut(&ChannelName::new("discord"))
            .expect("discord channel");
        discord_channel.discord_bots = Some({
            let mut bots = HashMap::new();
            bots.insert(
                BotId::new("main"),
                DiscordBotConfig {
                    token: Some(env_resolved_value("MY_DISCORD_BOT_TOKEN", "tok")),
                    file_token: Some(env_yaml_value("MY_DISCORD_BOT_TOKEN")),
                },
            );
            bots
        });
        discord_channel.discord_channels = Some(
            [(
                111u64,
                crate::config::DiscordChannelConfig {
                    require_mention: true,
                    agents: vec![
                        crate::config::AgentId::new("default"),
                        crate::config::AgentId::new("reviewer"),
                    ],
                    multi_agent: true,
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
        );

        save_config_with_secrets(&config, &path).expect("save");
        let loaded = Config::load_allow_missing_api_key(Some(&path)).expect("load");

        let bots = loaded.discord_bots();
        assert_eq!(bots.len(), 1);
        let channels = loaded.discord_channels();
        let ch = channels.get(&111).expect("channel 111");
        assert_eq!(
            ch.agents,
            vec![
                crate::config::AgentId::new("default"),
                crate::config::AgentId::new("reviewer"),
            ]
        );
        assert!(ch.multi_agent);
        assert!(ch.require_mention);

        let agent = loaded
            .agents
            .get(&crate::config::AgentId::new("reviewer"))
            .expect("reviewer agent");
        assert_eq!(agent.discord_bot.as_ref(), Some(&BotId::new("main")));
    }

    fn saved_section(yaml: &str, section: &str) -> yaml_serde::Value {
        let document: yaml_serde::Value = yaml_serde::from_str(yaml).expect("parse yaml");
        document.get(section).expect("section").clone()
    }

    #[test]
    #[serial]
    fn disabled_web_fetch_content_validation_round_trips_without_default_fields() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = crate::test_support::EnvVarGuard::set("HOME", dir.path());
        let path = dir.path().join("egopulse.config.yaml");
        let mut config = sample_config();
        config.state_root = dir.path().to_str().expect("state root").to_string();
        config.web_fetch.content_validation.enabled = false;

        // Act
        save_config_with_secrets(&config, &path).expect("save config");
        let loaded = Config::load_allow_missing_api_key(Some(&path)).expect("reload");

        // Assert
        assert_eq!(loaded.web_fetch, config.web_fetch);
        let yaml = fs::read_to_string(&path).expect("yaml");
        let expected: yaml_serde::Value =
            yaml_serde::from_str("content_validation: {enabled: false}").expect("expected yaml");
        assert_eq!(saved_section(&yaml, "web_fetch"), expected);
    }

    #[test]
    #[serial]
    fn sleep_batch_reasoning_effort_alone_round_trips_without_default_retry() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = crate::test_support::EnvVarGuard::set("HOME", dir.path());
        let path = dir.path().join("egopulse.config.yaml");
        let mut config = sample_config();
        config.state_root = dir.path().to_str().expect("state root").to_string();
        config.sleep_batch.reasoning_effort = Some("high".to_string());

        // Act
        save_config_with_secrets(&config, &path).expect("save config");
        let loaded = Config::load_allow_missing_api_key(Some(&path)).expect("reload");

        // Assert
        assert_eq!(loaded.sleep_batch, config.sleep_batch);
        let yaml = fs::read_to_string(&path).expect("yaml");
        let expected: yaml_serde::Value =
            yaml_serde::from_str("reasoning_effort: high").expect("expected yaml");
        assert_eq!(saved_section(&yaml, "sleep_batch"), expected);
    }

    #[test]
    #[serial]
    fn webhook_receivers_persist_with_secret_refs_on_config_save() {
        use crate::config::{
            ChannelName, WebhookReceiverConfig, WebhookReceiverId, WebhookTargetConfig,
            WebhooksConfig,
        };
        use crate::test_support::EnvVarGuard;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("egopulse.config.yaml");

        let mut config = sample_config();
        config.webhooks = WebhooksConfig {
            receivers: HashMap::from([(
                WebhookReceiverId::new("egograph"),
                WebhookReceiverConfig {
                    token: Some(env_resolved_value(
                        "EGOPULSE_WEBHOOK_EGOGRAPH_TOKEN",
                        "egograph-secret",
                    )),
                    file_token: Some(env_yaml_value("EGOPULSE_WEBHOOK_EGOGRAPH_TOKEN")),
                    target: WebhookTargetConfig {
                        channel: ChannelName::new("discord"),
                        thread: "1234567890123456789".to_string(),
                        agent: Some(crate::config::AgentId::new("default")),
                    },
                },
            )]),
        };

        save_config_with_secrets(&config, &path).expect("save config");

        let yaml = fs::read_to_string(&path).expect("yaml");
        assert!(yaml.contains("webhooks:"));
        assert!(yaml.contains("egograph:"));
        assert!(yaml.contains("source: env"));
        assert!(yaml.contains("id: EGOPULSE_WEBHOOK_EGOGRAPH_TOKEN"));
        assert!(!yaml.contains("egograph-secret"));

        let dotenv = fs::read_to_string(dir.path().join(".env")).expect(".env");
        assert!(dotenv.contains("EGOPULSE_WEBHOOK_EGOGRAPH_TOKEN=egograph-secret"));

        let _guard = EnvVarGuard::set("HOME", dir.path());
        let loaded = Config::load_allow_missing_api_key(Some(&path)).expect("reload");
        let receivers = loaded.webhook_receivers();
        assert_eq!(receivers.len(), 1);
        let egograph = receivers
            .get(&WebhookReceiverId::new("egograph"))
            .expect("egograph receiver");
        assert_eq!(
            egograph.token.as_ref().expect("token").value(),
            "egograph-secret"
        );
        assert_eq!(egograph.target.channel.as_str(), "discord");
        assert_eq!(egograph.target.thread, "1234567890123456789");
        assert_eq!(
            egograph.target.agent.as_ref().expect("agent"),
            &crate::config::AgentId::new("default")
        );
    }
}
