use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::{
    AgentId, BotId, ChannelName, Config, DiscordChannelConfig, LlmOrigin, LlmSettingSource,
    ProviderConfig, ProviderId, PulseConfig, ResolvedAgentSpeech, ResolvedLlmConfig,
    WebhookReceiverConfig, WebhookReceiverId,
};
use crate::conversation::ConversationScope;
use crate::error::{ConfigError, SpeechError};
use crate::ports::speech::ResolvedVoice;

impl Config {
    /// Invariant: `build_config` validates that `default_provider` exists in `providers`.
    /// This accessor relies on that validated config construction path.
    pub fn global_provider(&self) -> &ProviderConfig {
        self.providers
            .get(&self.default_provider)
            .expect("default_provider must reference an existing provider")
    }

    /// Resolves the global default provider/model pair used by CLI/TUI.
    pub fn resolve_global_llm(&self) -> ResolvedLlmConfig {
        let provider = self.global_provider();
        ResolvedLlmConfig::from_provider(
            self.default_provider.to_string(),
            provider,
            self.default_model
                .clone()
                .unwrap_or_else(|| provider.default_model.clone()),
            None,
        )
    }

    /// Resolves the provider/model pair for a specific agent and channel.
    ///
    /// Resolution chain (highest priority first):
    /// 1. `agent.profiles[channel].provider` / `agent.profiles[channel].model`
    /// 2. `agent.provider` / `agent.model`
    /// 3. `config.default_provider` / `config.default_model`
    /// 4. `provider.default_model`
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::AgentNotFound`] if `agent_id` is not in `self.agents`.
    /// Returns [`ConfigError::InvalidProviderReference`] if the resolved provider name
    /// does not reference an existing provider.
    pub fn resolve_llm_for_agent_channel(
        &self,
        agent_id: &AgentId,
        channel: &str,
    ) -> Result<ResolvedLlmConfig, ConfigError> {
        self.resolve_llm_origin_for_agent(agent_id, Some(channel))
            .map(|(resolved, _)| resolved)
    }

    /// Resolves like [`Config::resolve_llm_for_agent_channel`] and also reports
    /// which level of the resolution chain supplied the provider and the model.
    ///
    /// `channel: None` resolves for channels that have no profile.
    ///
    /// # Errors
    ///
    /// Same as [`Config::resolve_llm_for_agent_channel`].
    pub fn resolve_llm_origin_for_agent(
        &self,
        agent_id: &AgentId,
        channel: Option<&str>,
    ) -> Result<(ResolvedLlmConfig, LlmOrigin), ConfigError> {
        let agent = self
            .agents
            .get(agent_id)
            .ok_or_else(|| ConfigError::AgentNotFound {
                agent_id: agent_id.to_string(),
            })?;

        let profile = channel.and_then(|channel| agent.profiles.get(channel));

        let (provider_name, provider_source) = profile
            .and_then(|p| p.provider.as_deref())
            .map(|p| (p, LlmSettingSource::Profile))
            .or_else(|| {
                agent
                    .provider
                    .as_deref()
                    .map(|p| (p, LlmSettingSource::Agent))
            })
            .map(|(p, source)| (p.trim().to_ascii_lowercase(), source))
            .unwrap_or_else(|| {
                (
                    self.default_provider.to_string(),
                    LlmSettingSource::GlobalDefault,
                )
            });

        let provider_id = ProviderId::new(&provider_name);
        let provider = self.providers.get(&provider_id).ok_or_else(|| {
            ConfigError::InvalidProviderReference {
                provider: provider_name.clone(),
            }
        })?;

        let (model, model_source) = profile
            .and_then(|p| p.model.clone())
            .map(|m| (m, LlmSettingSource::Profile))
            .or_else(|| agent.model.clone().map(|m| (m, LlmSettingSource::Agent)))
            .or_else(|| {
                self.default_model
                    .clone()
                    .map(|m| (m, LlmSettingSource::GlobalDefault))
            })
            .unwrap_or_else(|| {
                (
                    provider.default_model.clone(),
                    LlmSettingSource::ProviderDefault,
                )
            });

        let resolved = ResolvedLlmConfig::from_provider(
            provider_name,
            provider,
            model,
            agent.reasoning_effort.clone(),
        );
        let origin = LlmOrigin {
            provider: provider_source,
            model: model_source,
        };
        Ok((resolved, origin))
    }

    /// Resolves the provider/model pair for sleep batch LLM processing.
    ///
    /// Resolution chain:
    /// 1. `sleep_batch.provider` → that provider, else `default_provider`
    /// 2. `sleep_batch.model` → that model, else `default_model`,
    ///    else the resolved provider's `default_model`
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidProviderReference`] if `sleep_batch.provider`
    /// does not reference an existing provider.
    pub fn resolve_sleep_batch_llm(&self) -> Result<ResolvedLlmConfig, ConfigError> {
        let provider_id = self
            .sleep_batch
            .provider
            .as_ref()
            .unwrap_or(&self.default_provider);

        let provider = self.providers.get(provider_id).ok_or_else(|| {
            ConfigError::InvalidProviderReference {
                provider: provider_id.to_string(),
            }
        })?;

        let model = self
            .sleep_batch
            .model
            .as_deref()
            .map(String::from)
            .or_else(|| self.default_model.clone())
            .unwrap_or_else(|| provider.default_model.clone());

        Ok(ResolvedLlmConfig::from_provider(
            provider_id.to_string(),
            provider,
            model,
            self.sleep_batch.reasoning_effort.clone(),
        ))
    }

    /// Returns `true` if the web channel is enabled.
    pub fn web_enabled(&self) -> bool {
        self.channels
            .get("web")
            .and_then(|c| c.enabled)
            .unwrap_or(false)
    }

    pub fn pulse(&self) -> &PulseConfig {
        &self.pulse
    }

    /// Returns the web channel host, defaulting to `127.0.0.1`.
    pub fn web_host(&self) -> &str {
        self.channels
            .get("web")
            .and_then(|c| c.host.as_deref())
            .unwrap_or(default_web_host())
    }

    /// Returns the web channel port, defaulting to `10961`.
    pub fn web_port(&self) -> u16 {
        self.channels
            .get("web")
            .and_then(|c| c.port)
            .unwrap_or_else(default_web_port)
    }

    /// Returns the web auth token if configured and non-empty.
    pub fn web_auth_token(&self) -> Option<&str> {
        self.channels
            .get("web")
            .and_then(|c| c.auth_token.as_ref().map(|rv| rv.value()))
            .map(str::trim)
            .filter(|token| !token.is_empty())
    }

    /// Returns whether the `voice` channel is enabled.
    pub fn voice_enabled(&self) -> bool {
        self.channel_enabled("voice")
    }

    /// Returns the configured, trimmed Voice API token when non-empty.
    pub fn voice_auth_token(&self) -> Option<&str> {
        self.channels
            .get("voice")
            .and_then(|c| c.auth_token.as_ref().map(|rv| rv.value()))
            .map(str::trim)
            .filter(|token| !token.is_empty())
    }

    /// Returns the configured default voice surface, or `voice`.
    pub fn voice_default_surface(&self) -> &str {
        self.channels
            .get("voice")
            .and_then(|c| c.default_surface.as_deref())
            .unwrap_or("voice")
    }

    /// Returns the configured default voice session, or `main`.
    pub fn voice_default_session(&self) -> &str {
        self.channels
            .get("voice")
            .and_then(|c| c.default_session.as_deref())
            .unwrap_or("main")
    }

    /// Returns the allowed voice surfaces, or an empty unrestricted slice.
    pub fn voice_allowed_surfaces(&self) -> &[String] {
        self.channels
            .get("voice")
            .and_then(|c| c.allowed_surfaces.as_deref())
            .unwrap_or(&[])
    }

    /// Returns the list of allowed WebSocket origins for the web channel.
    pub fn web_allowed_origins(&self) -> Vec<String> {
        self.channels
            .get("web")
            .and_then(|c| c.allowed_origins.clone())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|origin| super::loader::normalize_string(Some(origin)))
            .collect()
    }

    /// Returns `true` if the named channel is enabled.
    pub fn channel_enabled(&self, channel: &str) -> bool {
        let needle = ChannelName::new(channel);
        self.channels
            .get(&needle)
            .and_then(|c| c.enabled)
            .unwrap_or(false)
    }

    /// Returns `true` when `agent_id` is configured.
    ///
    /// The loader ensures `default_agent` is present in `agents`, so this also
    /// covers the default agent.
    pub fn is_known_agent(&self, agent_id: &AgentId) -> bool {
        self.agents.contains_key(agent_id)
    }

    /// Returns the configured scope for a channel thread, or `None` when the
    /// channel is unknown or the thread is not configured.
    ///
    /// Discord and Telegram threads are parsed as channel identifiers and looked
    /// up in their configured channel maps. `web` always resolves to
    /// [`ConversationScope::Normal`].
    pub fn configured_channel_scope(
        &self,
        channel: &str,
        thread: &str,
    ) -> Option<ConversationScope> {
        let scope = |secret: bool| {
            if secret {
                ConversationScope::Secret
            } else {
                ConversationScope::Normal
            }
        };
        match channel {
            "discord" => thread
                .parse::<u64>()
                .ok()
                .and_then(|id| {
                    self.channels
                        .get("discord")
                        .and_then(|ch| ch.discord_channels.as_ref())
                        .and_then(|channels| channels.get(&id))
                        .map(|c| c.secret)
                })
                .map(scope),
            "telegram" => thread
                .parse::<i64>()
                .ok()
                .and_then(|id| {
                    self.channels
                        .get("telegram")
                        .and_then(|ch| ch.telegram_channels.as_ref())
                        .and_then(|channels| channels.get(&id))
                        .map(|c| c.secret)
                })
                .map(scope),
            "web" => Some(ConversationScope::Normal),
            _ => None,
        }
    }

    /// Returns the configured scope for a channel thread, defaulting to
    /// [`ConversationScope::Normal`] when unconfigured.
    pub fn channel_scope(&self, channel: &str, thread: &str) -> ConversationScope {
        self.configured_channel_scope(channel, thread)
            .unwrap_or(ConversationScope::Normal)
    }

    /// Returns `true` when the channel thread is configured as secret scope.
    pub fn is_secret_channel(&self, channel: &str, thread: &str) -> bool {
        self.configured_channel_scope(channel, thread) == Some(ConversationScope::Secret)
    }

    /// Locate the default config file, or fail when absent.
    pub fn resolve_config_path() -> Result<Option<PathBuf>, ConfigError> {
        let candidate = default_config_path()?;
        if candidate.exists() {
            return Ok(Some(candidate));
        }

        Err(ConfigError::AutoConfigNotFound {
            searched_paths: vec![candidate],
        })
    }

    /// 組み込みスキルディレクトリ: `state_root/skills`。
    pub fn skills_dir(&self) -> Result<PathBuf, ConfigError> {
        Ok(Path::new(&self.state_root).join("skills"))
    }

    /// ユーザースキルディレクトリ: `state_root/workspace/skills`。
    pub fn user_skills_dir(&self) -> Result<PathBuf, ConfigError> {
        Ok(self.workspace_dir()?.join("skills"))
    }

    /// エージェント作業ディレクトリ: `state_root/workspace`。
    pub fn workspace_dir(&self) -> Result<PathBuf, ConfigError> {
        Ok(Path::new(&self.state_root).join("workspace"))
    }

    /// ランタイムデータディレクトリ: `state_root/runtime`。
    pub fn runtime_dir(&self) -> PathBuf {
        Path::new(&self.state_root).join("runtime")
    }

    /// エージェント別ディレクトリ: `state_root/agents`。
    pub fn agents_dir(&self) -> PathBuf {
        PathBuf::from(&self.state_root).join("agents")
    }

    /// データベースファイルパス: `state_root/runtime/egopulse.db`。
    pub fn db_path(&self) -> PathBuf {
        self.runtime_dir().join("egopulse.db")
    }

    /// Secret DB ファイルパス: `state_root/runtime/secret.db`。
    pub fn secret_db_path(&self) -> PathBuf {
        self.runtime_dir().join("secret.db")
    }

    /// バックアップ保存ディレクトリ: `state_root/runtime/backups`。
    pub fn backup_dir(&self) -> PathBuf {
        self.runtime_dir().join("backups")
    }

    /// アセットディレクトリ: `state_root/runtime/assets`。
    pub fn assets_dir(&self) -> PathBuf {
        self.runtime_dir().join("assets")
    }

    /// Web 配信用の添付ファイル保存ディレクトリ: `state_root/runtime/attachments`。
    ///
    /// workspace の外に置くことで、エージェントが配信済みコピーを書き換えたり
    /// 削除したりできないようにする。
    pub fn attachments_dir(&self) -> PathBuf {
        self.runtime_dir().join("attachments")
    }

    /// アーカイブディレクトリ: `state_root/runtime/groups`。
    pub fn groups_dir(&self) -> PathBuf {
        self.runtime_dir().join("groups")
    }

    /// デフォルト SOUL.md パス: `state_root/SOUL.md`。
    pub fn soul_path(&self) -> PathBuf {
        Path::new(&self.state_root).join("SOUL.md")
    }

    /// デフォルト AGENTS.md パス: `state_root/AGENTS.md`。
    pub fn agents_path(&self) -> PathBuf {
        Path::new(&self.state_root).join("AGENTS.md")
    }

    /// Resolves the limits of a provider/model pair.
    ///
    /// An explicit `providers.<provider>.models.<model>` setting wins, then
    /// the bundled catalog, then the custom-model defaults.
    pub fn resolve_model_metadata(
        &self,
        provider_id: &ProviderId,
        model: &str,
    ) -> super::ModelMetadata {
        match self.providers.get(provider_id) {
            Some(provider) => {
                super::model_metadata::resolve_for_provider(provider_id.as_str(), provider, model)
            }
            None => super::ModelMetadata::resolve(provider_id, model),
        }
    }

    /// Resolves the model-specific instructions content for a provider+model pair.
    ///
    /// Returns the trimmed inline `model_instructions` content when set.
    /// When only `model_instructions_file` is set, the referenced file is read
    /// (relative paths resolve against `base_dir`) and its trimmed contents are
    /// returned. Surrounding whitespace is trimmed; empty/whitespace-only content
    /// yields `None`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::ModelInstructionsFileUnreadable`] when the
    /// referenced file cannot be read or exceeds
    /// `MAX_MODEL_INSTRUCTIONS_FILE_BYTES`.
    pub fn resolve_model_instructions(
        &self,
        provider_id: &ProviderId,
        model: &str,
        base_dir: &std::path::Path,
    ) -> Result<Option<String>, ConfigError> {
        let Some(provider) = self.providers.get(provider_id) else {
            return Ok(None);
        };
        let Some(model_config) = provider.models.get(model) else {
            return Ok(None);
        };
        if let Some(inline) = &model_config.model_instructions {
            let trimmed = inline.trim();
            return Ok(if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            });
        }
        let Some(relative) = &model_config.model_instructions_file else {
            return Ok(None);
        };
        let path = if std::path::Path::new(relative).is_absolute() {
            std::path::PathBuf::from(relative)
        } else {
            base_dir.join(relative)
        };
        read_model_instructions_file(provider_id, model, &path)
    }

    /// Saves config with SecretRef-aware YAML and .env file.
    pub fn save_config_with_secrets(
        &self,
        yaml_path: &Path,
    ) -> Result<(), crate::error::EgoPulseError> {
        super::persist::save_config_with_secrets(self, yaml_path)
    }

    /// Returns runtime info for every bot under `channels.discord.bots` that has
    /// a resolved token.
    ///
    /// Sorted by `bot_id` for deterministic startup. Empty when Discord is disabled.
    pub fn discord_bots(&self) -> Vec<DiscordBotRuntime<'_>> {
        if !self.channel_enabled("discord") {
            return vec![];
        }

        let Some(discord) = self.channels.get("discord") else {
            return vec![];
        };
        let Some(bots) = &discord.discord_bots else {
            return vec![];
        };

        let mut runtime_bots: Vec<_> = bots
            .iter()
            .filter_map(|(bot_id, bot)| {
                let token = bot.token.as_ref()?;
                Some(DiscordBotRuntime {
                    bot_id,
                    token: token.value(),
                })
            })
            .collect();
        runtime_bots.sort_by_key(|b| b.bot_id.as_str());
        runtime_bots
    }
    /// Returns the shared Discord channel config, or an empty map when none is configured.
    /// Channel membership for each bot is determined by agent bindings
    /// (`config.agents[].discord_bot == bot_id`), not by explicit per-bot listing.
    pub fn discord_channels(&self) -> HashMap<u64, DiscordChannelConfig> {
        self.channels
            .get("discord")
            .and_then(|ch| ch.discord_channels.as_ref())
            .cloned()
            .unwrap_or_default()
    }

    /// Returns runtime info for every bot under `channels.telegram.telegram_bots` that has
    /// a resolved token.
    ///
    /// Sorted by `bot_id` for deterministic startup. Empty when Telegram is disabled.
    pub fn telegram_bots(&self) -> Vec<TelegramBotRuntime<'_>> {
        if !self.channel_enabled("telegram") {
            return vec![];
        }

        let Some(telegram) = self.channels.get("telegram") else {
            return vec![];
        };
        let Some(bots) = &telegram.telegram_bots else {
            return vec![];
        };

        let mut runtime_bots: Vec<_> = bots
            .iter()
            .filter_map(|(bot_id, bot)| {
                let token = bot.token.as_ref()?;
                Some(TelegramBotRuntime {
                    bot_id,
                    token: token.value(),
                })
            })
            .collect();
        runtime_bots.sort_by_key(|b| b.bot_id.as_str());
        runtime_bots
    }

    /// Returns the Telegram channel (group/supergroup) configs, or an empty map
    /// when none is configured.
    pub fn telegram_channels(&self) -> HashMap<i64, super::TelegramChatConfig> {
        self.channels
            .get("telegram")
            .and_then(|ch| ch.telegram_channels.as_ref())
            .cloned()
            .unwrap_or_default()
    }

    /// Returns `true` when any Discord channel or Telegram chat has `secret: true`.
    pub fn needs_secret_db(&self) -> bool {
        self.discord_channels().values().any(|c| c.secret)
            || self.telegram_channels().values().any(|c| c.secret)
    }

    /// Directory holding one agent's voice model files:
    /// `state_root/agents/<agent_id>/voice`.
    pub fn agent_voice_dir(&self, agent_id: &AgentId) -> PathBuf {
        self.agents_dir().join(agent_id.as_str()).join("voice")
    }

    /// Resolves the TTS provider and voice configured for one agent.
    ///
    /// The agent's `voice.provider` wins over `speech.tts.default_provider`.
    ///
    /// # Errors
    ///
    /// Returns [`SpeechError::VoiceNotConfigured`] when the agent has no voice
    /// or no file/preset, and [`SpeechError::NotConfigured`] when no usable
    /// TTS provider can be resolved.
    pub fn resolve_speech_tts_for_agent(
        &self,
        agent_id: &AgentId,
    ) -> Result<ResolvedAgentSpeech, SpeechError> {
        let voice_not_configured = || SpeechError::VoiceNotConfigured {
            agent_id: agent_id.to_string(),
        };
        let voice = self
            .agents
            .get(agent_id)
            .and_then(|agent| agent.voice.as_ref())
            .ok_or_else(voice_not_configured)?;
        let tts = self.speech.tts.as_ref().ok_or(SpeechError::NotConfigured)?;
        let provider_id = voice
            .provider
            .clone()
            .or_else(|| tts.default_provider.clone())
            .ok_or(SpeechError::NotConfigured)?;
        let provider = tts
            .providers
            .get(&provider_id)
            .cloned()
            .ok_or(SpeechError::NotConfigured)?;
        let resolved_voice = if let Some(file) = &voice.file {
            ResolvedVoice::File(self.agent_voice_dir(agent_id).join(file))
        } else if let Some(preset) = &voice.preset {
            ResolvedVoice::Preset(preset.clone())
        } else {
            return Err(voice_not_configured());
        };
        Ok(ResolvedAgentSpeech {
            provider_id,
            provider,
            voice: resolved_voice,
        })
    }

    pub fn webhook_receivers(&self) -> &HashMap<WebhookReceiverId, WebhookReceiverConfig> {
        &self.webhooks.receivers
    }
}

/// Runtime data needed to start and operate one Discord bot.
#[derive(Clone, Debug)]
pub struct DiscordBotRuntime<'a> {
    pub bot_id: &'a BotId,
    pub token: &'a str,
}

/// Runtime data needed to start and operate one Telegram bot.
#[derive(Clone, Debug)]
pub struct TelegramBotRuntime<'a> {
    pub bot_id: &'a BotId,
    pub token: &'a str,
}

/// Default config file path: `~/.egopulse/egopulse.config.yaml`.
pub fn default_config_path() -> Result<PathBuf, ConfigError> {
    default_state_root().map(|root| root.join("egopulse.config.yaml"))
}

/// Default state root directory: `~/.egopulse`.
pub fn default_state_root() -> Result<PathBuf, ConfigError> {
    dirs::home_dir()
        .map(|home| home.join(".egopulse"))
        .ok_or(ConfigError::HomeDirectoryUnresolved)
}

pub(super) fn default_web_host() -> &'static str {
    "127.0.0.1"
}

pub(super) fn default_web_port() -> u16 {
    10961
}

/// Default for `max_history_messages`: how many recent messages are loaded as
/// the fallback when a session is restored.
pub const DEFAULT_MAX_HISTORY_MESSAGES: usize = 50;

pub fn default_compaction_config() -> super::CompactionConfig {
    super::CompactionConfig::default()
}

// 64KB ceiling: `model_instructions_file` is re-read on every turn and every
// Pulse activation, so an unbounded file would degrade latency and memory.
// Roughly 16k tokens, ample for any system-prompt-level directive.
const MAX_MODEL_INSTRUCTIONS_FILE_BYTES: u64 = 64 * 1024;

fn read_model_instructions_file(
    provider_id: &ProviderId,
    model: &str,
    path: &std::path::Path,
) -> Result<Option<String>, ConfigError> {
    let file_size = std::fs::metadata(path)
        .map_err(|e| model_instructions_io_err(provider_id, model, path, e.to_string()))?
        .len();
    if file_size > MAX_MODEL_INSTRUCTIONS_FILE_BYTES {
        return Err(model_instructions_io_err(
            provider_id,
            model,
            path,
            format!("file too large: {file_size} bytes (max {MAX_MODEL_INSTRUCTIONS_FILE_BYTES})"),
        ));
    }
    let content = std::fs::read_to_string(path)
        .map_err(|e| model_instructions_io_err(provider_id, model, path, e.to_string()))?;
    let trimmed = content.trim();
    Ok((!trimmed.is_empty()).then(|| trimmed.to_string()))
}

fn model_instructions_io_err(
    provider_id: &ProviderId,
    model: &str,
    path: &std::path::Path,
    detail: String,
) -> ConfigError {
    ConfigError::ModelInstructionsFileUnreadable {
        provider: provider_id.to_string(),
        model: model.to_string(),
        path: path.to_string_lossy().into_owned(),
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ChannelConfig, DiscordChannelConfig, TelegramChatConfig};

    fn config_with_channel_scopes() -> Config {
        let mut config = crate::test_support::test_config("/tmp/egopulse-config-resolve-test");
        config.channels.insert(
            ChannelName::new("discord"),
            ChannelConfig {
                discord_channels: Some(HashMap::from([
                    (
                        123u64,
                        DiscordChannelConfig {
                            secret: true,
                            ..Default::default()
                        },
                    ),
                    (
                        456u64,
                        DiscordChannelConfig {
                            secret: false,
                            ..Default::default()
                        },
                    ),
                ])),
                ..Default::default()
            },
        );
        config.channels.insert(
            ChannelName::new("telegram"),
            ChannelConfig {
                telegram_channels: Some(HashMap::from([
                    (
                        -100i64,
                        TelegramChatConfig {
                            secret: true,
                            ..Default::default()
                        },
                    ),
                    (
                        -200i64,
                        TelegramChatConfig {
                            secret: false,
                            ..Default::default()
                        },
                    ),
                ])),
                ..Default::default()
            },
        );
        config
    }

    #[test]
    fn is_known_agent_recognizes_configured_and_case_insensitive_ids() {
        // Arrange
        let mut config = crate::test_support::test_config("/tmp/egopulse-config-resolve-test");
        config
            .agents
            .insert(AgentId::new("lyre"), crate::config::AgentConfig::default());

        // Act / Assert
        assert!(config.is_known_agent(&AgentId::new("default")));
        assert!(config.is_known_agent(&AgentId::new("lyre")));
        assert!(config.is_known_agent(&AgentId::new("LYRE")));
        assert!(!config.is_known_agent(&AgentId::new("missing")));
    }

    #[test]
    fn configured_channel_scope_resolves_secret_and_normal_channels() {
        // Arrange
        let config = config_with_channel_scopes();

        // Act / Assert
        assert_eq!(
            config.configured_channel_scope("discord", "123"),
            Some(ConversationScope::Secret)
        );
        assert_eq!(
            config.configured_channel_scope("discord", "456"),
            Some(ConversationScope::Normal)
        );
        assert_eq!(
            config.configured_channel_scope("telegram", "-100"),
            Some(ConversationScope::Secret)
        );
        assert_eq!(
            config.configured_channel_scope("telegram", "-200"),
            Some(ConversationScope::Normal)
        );
        assert_eq!(
            config.configured_channel_scope("web", "any"),
            Some(ConversationScope::Normal)
        );
    }

    #[test]
    fn configured_channel_scope_returns_none_for_invalid_or_unconfigured_targets() {
        // Arrange
        let config = config_with_channel_scopes();

        // Act / Assert
        assert_eq!(
            config.configured_channel_scope("discord", "not-a-number"),
            None
        );
        assert_eq!(config.configured_channel_scope("discord", "999"), None);
        assert_eq!(
            config.configured_channel_scope("telegram", "not-a-number"),
            None
        );
        assert_eq!(config.configured_channel_scope("telegram", "-999"), None);
        assert_eq!(config.configured_channel_scope("unknown", "123"), None);
    }

    #[test]
    fn channel_scope_defaults_to_normal_and_secret_check_matches_only_secret() {
        // Arrange
        let config = config_with_channel_scopes();

        // Act / Assert
        assert_eq!(
            config.channel_scope("discord", "123"),
            ConversationScope::Secret
        );
        assert_eq!(
            config.channel_scope("discord", "456"),
            ConversationScope::Normal
        );
        assert_eq!(
            config.channel_scope("discord", "999"),
            ConversationScope::Normal
        );
        assert_eq!(
            config.channel_scope("unknown", "123"),
            ConversationScope::Normal
        );

        assert!(config.is_secret_channel("discord", "123"));
        assert!(!config.is_secret_channel("discord", "456"));
        assert!(!config.is_secret_channel("discord", "999"));
        assert!(config.is_secret_channel("telegram", "-100"));
        assert!(!config.is_secret_channel("telegram", "-200"));
        assert!(!config.is_secret_channel("web", "any"));
        assert!(!config.is_secret_channel("unknown", "123"));
    }
}
