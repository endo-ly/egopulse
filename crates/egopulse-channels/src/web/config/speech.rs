//! Speech settings of the config API: the `speech.tts` section, agent voices,
//! and their updates.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;

use axum::Json;
use axum::extract::State;
use serde::Deserialize;
use serde_json::{Value, json};

use egopulse_core::config::{
    AgentId, AgentVoiceConfig, Config, DEFAULT_TTS_IDLE_TIMEOUT_SECS, DEFAULT_TTS_RESPONSE_FORMAT,
    DEFAULT_TTS_TIMEOUT_SECS, TTS_CACHE_MIN_BYTES, TTS_MAX_CHUNK_CHARS_RANGE,
    TTS_MAX_CONCURRENCY_RANGE, TtsConfig, TtsProviderConfig, TtsProviderId,
};
use egopulse_core::speech::media::AUDIO_MEDIA_TYPES;

use super::super::{ApiError, ApiResult, WebState, bad_request};
use super::{ApiKeyChange, apply, changed_api_key, clean, dotenv_key, present, secret_payload};

/// The `speech.tts` section. A missing section reports the defaults it would be
/// created with.
pub(super) fn tts_payload(config: &Config) -> Value {
    let enabled = config.speech.tts.is_some();
    let tts = config.speech.tts.clone().unwrap_or_default();
    let mut ids: Vec<&TtsProviderId> = tts.providers.keys().collect();
    ids.sort();
    let providers: Vec<Value> = ids
        .into_iter()
        .map(|id| provider_payload(config, id, &tts.providers[id]))
        .collect();
    json!({
        "enabled": enabled,
        "default_provider": tts.default_provider.as_ref().map(TtsProviderId::as_str),
        "max_concurrency": tts.max_concurrency,
        "max_chunk_chars": tts.max_chunk_chars,
        "cache_max_bytes": tts.cache_max_bytes,
        "providers": providers,
        "defaults": {
            "timeout_secs": DEFAULT_TTS_TIMEOUT_SECS,
            "idle_timeout_secs": DEFAULT_TTS_IDLE_TIMEOUT_SECS,
            "response_format": DEFAULT_TTS_RESPONSE_FORMAT,
        },
        "audio_formats": audio_formats(),
        "limits": limits_payload(),
    })
}

/// The accepted bounds for the numeric TTS settings.
fn limits_payload() -> Value {
    json!({
        "max_concurrency": {
            "min": *TTS_MAX_CONCURRENCY_RANGE.start(),
            "max": *TTS_MAX_CONCURRENCY_RANGE.end(),
        },
        "max_chunk_chars": {
            "min": *TTS_MAX_CHUNK_CHARS_RANGE.start(),
            "max": *TTS_MAX_CHUNK_CHARS_RANGE.end(),
        },
        "cache_max_bytes": {
            "min": TTS_CACHE_MIN_BYTES,
        },
    })
}

/// Selectable response formats, starting with the default one.
fn audio_formats() -> Vec<&'static str> {
    std::iter::once(DEFAULT_TTS_RESPONSE_FORMAT)
        .chain(
            AUDIO_MEDIA_TYPES
                .iter()
                .map(|(extension, _)| *extension)
                .filter(|extension| *extension != DEFAULT_TTS_RESPONSE_FORMAT),
        )
        .collect()
}

fn provider_payload(config: &Config, id: &TtsProviderId, provider: &TtsProviderConfig) -> Value {
    let mut used_by: Vec<&str> = config
        .agents
        .iter()
        .filter(|(_, agent)| {
            agent
                .voice
                .as_ref()
                .is_some_and(|voice| voice.provider.as_ref() == Some(id))
        })
        .map(|(agent_id, _)| agent_id.as_str())
        .collect();
    used_by.sort_unstable();
    let mut payload = match provider {
        TtsProviderConfig::Command {
            command,
            timeout_secs,
            options,
        } => json!({
            "kind": "command",
            "command": command,
            "timeout_secs": timeout_secs,
            "options": options,
        }),
        TtsProviderConfig::Worker {
            command,
            idle_timeout_secs,
            timeout_secs,
            options,
        } => json!({
            "kind": "worker",
            "command": command,
            "idle_timeout_secs": idle_timeout_secs,
            "timeout_secs": timeout_secs,
            "options": options,
        }),
        TtsProviderConfig::OpenaiSpeech {
            base_url,
            model,
            api_key,
            response_format,
            timeout_secs,
            options,
        } => json!({
            "kind": "openai_speech",
            "base_url": base_url,
            "model": model,
            "response_format": response_format,
            "timeout_secs": timeout_secs,
            "options": options,
            "api_key": secret_payload(api_key.as_ref()),
        }),
    };
    payload["id"] = json!(id.as_str());
    payload["used_by"] = json!(used_by);
    payload
}

/// One agent's voice, or `null`. Reads the filesystem.
pub(super) fn voice_payload(config: &Config, agent_id: &AgentId) -> Value {
    let Some(voice) = config
        .agents
        .get(agent_id)
        .and_then(|agent| agent.voice.as_ref())
    else {
        return Value::Null;
    };
    let effective_provider = voice.provider.as_ref().or_else(|| {
        config
            .speech
            .tts
            .as_ref()
            .and_then(|tts| tts.default_provider.as_ref())
    });
    let file_exists = voice.file.as_ref().map(|file| {
        match std::fs::metadata(config.agent_voice_dir(agent_id).join(file)) {
            Ok(metadata) => metadata.is_file(),
            Err(error) => {
                if error.kind() != ErrorKind::NotFound {
                    tracing::warn!(%error, %agent_id, "failed to inspect voice file");
                }
                false
            }
        }
    });
    json!({
        "file": voice.file,
        "preset": voice.preset,
        "provider": voice.provider.as_ref().map(TtsProviderId::as_str),
        "effective_provider": effective_provider.map(TtsProviderId::as_str),
        "file_exists": file_exists,
    })
}

/// Names of the files in the agent's voice directory that a voice can name:
/// regular files (following symlinks, as synthesis does) that are not hidden.
pub(super) fn available_voice_files(config: &Config, agent_id: &AgentId) -> Vec<String> {
    let warn = |error: std::io::Error| {
        if error.kind() != ErrorKind::NotFound {
            tracing::warn!(%error, %agent_id, "failed to list voice files");
        }
    };
    let entries = match std::fs::read_dir(config.agent_voice_dir(agent_id)) {
        Ok(entries) => entries,
        Err(error) => {
            warn(error);
            return Vec::new();
        }
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.map_err(warn).ok())
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if name.starts_with('.') {
                return None;
            }
            // A dangling symlink is `NotFound` and simply not offered.
            let metadata = std::fs::metadata(entry.path()).map_err(warn).ok()?;
            metadata.is_file().then_some(name)
        })
        .collect();
    names.sort();
    names
}

/// A whole agent voice; blank fields are unset.
#[derive(Deserialize)]
pub(super) struct AgentVoicePatch {
    file: Option<String>,
    preset: Option<String>,
    provider: Option<String>,
}

impl From<AgentVoicePatch> for AgentVoiceConfig {
    fn from(patch: AgentVoicePatch) -> Self {
        Self {
            file: clean(patch.file),
            preset: clean(patch.preset),
            provider: clean(patch.provider).map(|id| TtsProviderId::new(&id)),
        }
    }
}

/// A whole provider definition, replacing any previous one. Omitted numbers,
/// format, and options take their defaults; an omitted API key is kept.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ProviderDefinition {
    Command {
        #[serde(default)]
        command: Vec<String>,
        timeout_secs: Option<u64>,
        #[serde(default)]
        options: BTreeMap<String, Value>,
    },
    Worker {
        #[serde(default)]
        command: Vec<String>,
        idle_timeout_secs: Option<u64>,
        timeout_secs: Option<u64>,
        #[serde(default)]
        options: BTreeMap<String, Value>,
    },
    OpenaiSpeech {
        #[serde(default)]
        base_url: String,
        #[serde(default)]
        model: String,
        response_format: Option<String>,
        timeout_secs: Option<u64>,
        #[serde(default)]
        options: BTreeMap<String, Value>,
        api_key: Option<ApiKeyChange>,
    },
}

impl ProviderDefinition {
    fn into_config(
        self,
        config: &Config,
        id: &TtsProviderId,
    ) -> Result<TtsProviderConfig, ApiError> {
        Ok(match self {
            Self::Command {
                command,
                timeout_secs,
                options,
            } => TtsProviderConfig::Command {
                command,
                timeout_secs: timeout_secs.unwrap_or(DEFAULT_TTS_TIMEOUT_SECS),
                options,
            },
            Self::Worker {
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
            Self::OpenaiSpeech {
                base_url,
                model,
                response_format,
                timeout_secs,
                options,
                api_key,
            } => {
                let current = config
                    .speech
                    .tts
                    .as_ref()
                    .and_then(|tts| tts.providers.get(id))
                    .and_then(|provider| match provider {
                        TtsProviderConfig::OpenaiSpeech { api_key, .. } => api_key.as_ref(),
                        TtsProviderConfig::Command { .. } | TtsProviderConfig::Worker { .. } => {
                            None
                        }
                    });
                // The prefix keeps speech keys apart from LLM provider keys.
                let api_key =
                    changed_api_key(config, &format!("tts_{id}"), current, api_key.as_ref())?;
                TtsProviderConfig::OpenaiSpeech {
                    base_url: base_url.trim().to_string(),
                    model: model.trim().to_string(),
                    api_key,
                    response_format: clean(response_format)
                        .unwrap_or_else(|| DEFAULT_TTS_RESPONSE_FORMAT.to_string()),
                    timeout_secs: timeout_secs.unwrap_or(DEFAULT_TTS_TIMEOUT_SECS),
                    options,
                }
            }
        })
    }
}

#[derive(Deserialize)]
pub(in crate::web) struct SpeechTtsPatch {
    expected_fingerprint: String,
    enabled: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    default_provider: Option<Option<String>>,
    max_concurrency: Option<usize>,
    max_chunk_chars: Option<usize>,
    cache_max_bytes: Option<u64>,
    providers: Option<BTreeMap<String, Option<ProviderDefinition>>>,
}

impl SpeechTtsPatch {
    /// Applies the patch and returns the `.env` keys it may have left unused.
    fn apply_to(self, config: &mut Config) -> Result<Vec<String>, ApiError> {
        let previous_keys = speech_dotenv_keys(config);
        let has_settings = self.default_provider.is_some()
            || self.max_concurrency.is_some()
            || self.max_chunk_chars.is_some()
            || self.cache_max_bytes.is_some()
            || self.providers.is_some();
        if self.enabled.unwrap_or(config.speech.tts.is_some()) {
            let tts = config.speech.tts.get_or_insert_with(TtsConfig::default);
            if let Some(default_provider) = self.default_provider {
                tts.default_provider = clean(default_provider).map(|id| TtsProviderId::new(&id));
            }
            if let Some(value) = self.max_concurrency {
                tts.max_concurrency = value;
            }
            if let Some(value) = self.max_chunk_chars {
                tts.max_chunk_chars = value;
            }
            if let Some(value) = self.cache_max_bytes {
                tts.cache_max_bytes = value;
            }
            apply_providers(config, self.providers.unwrap_or_default())?;
        } else if has_settings {
            return Err(bad_request("speech_tts_disabled"));
        } else {
            config.speech.tts = None;
        }
        ensure_named_providers_exist(config)?;
        Ok(previous_keys)
    }
}

/// Adds, replaces, or (for `null`) removes providers one at a time, so each new
/// key name accounts for the ones chosen before it.
fn apply_providers(
    config: &mut Config,
    providers: BTreeMap<String, Option<ProviderDefinition>>,
) -> Result<(), ApiError> {
    let mut seen = BTreeSet::new();
    for (raw_id, definition) in providers {
        let id = TtsProviderId::new(&raw_id);
        if id.as_str().is_empty() || !seen.insert(id.clone()) {
            return Err(bad_request("invalid_provider_id"));
        }
        let provider = definition
            .map(|definition| definition.into_config(config, &id))
            .transpose()?;
        if let Some(tts) = &mut config.speech.tts {
            match provider {
                Some(provider) => tts.providers.insert(id, provider),
                None => tts.providers.remove(&id),
            };
        }
    }
    Ok(())
}

/// Refuses to drop a provider that an agent's voice names.
fn ensure_named_providers_exist(config: &Config) -> Result<(), ApiError> {
    let missing = config
        .agents
        .values()
        .filter_map(|agent| agent.voice.as_ref()?.provider.as_ref())
        .any(|id| {
            !config
                .speech
                .tts
                .as_ref()
                .is_some_and(|tts| tts.providers.contains_key(id))
        });
    if missing {
        return Err(bad_request("provider_in_use"));
    }
    Ok(())
}

fn speech_dotenv_keys(config: &Config) -> Vec<String> {
    config
        .speech
        .tts
        .iter()
        .flat_map(|tts| tts.providers.values())
        .filter_map(|provider| match provider {
            TtsProviderConfig::OpenaiSpeech { api_key, .. } => dotenv_key(api_key.as_ref()),
            TtsProviderConfig::Command { .. } | TtsProviderConfig::Worker { .. } => None,
        })
        .collect()
}

/// Updates the speech settings and providers. A replaced API key is written to
/// `.env`; keys no setting refers to anymore are removed from it.
///
/// # Errors
///
/// `409` on a fingerprint mismatch and `400` when the result is invalid, a
/// provider named by an agent would disappear, settings are sent while speech
/// stays disabled, or a process-managed key is changed.
pub(in crate::web) async fn api_patch_speech_tts(
    State(state): State<WebState>,
    Json(patch): Json<SpeechTtsPatch>,
) -> ApiResult {
    let expected_fingerprint = patch.expected_fingerprint.clone();
    apply(&state, &expected_fingerprint, |config| {
        patch.apply_to(config)
    })
    .await
}
