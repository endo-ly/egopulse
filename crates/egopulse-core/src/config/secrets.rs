//! Secret value collection from resolved configuration.

use std::collections::HashSet;

use super::Config;
use super::codex_auth::resolve_codex_auth;
use super::types::{TtsProviderConfig, is_codex_provider};

/// Config から抽出したシークレット値のリストを構築する。
pub fn collect_config_secrets(config: &Config) -> Vec<(String, String)> {
    let mut secrets = Vec::new();
    for (name, provider) in &config.providers {
        if let Some(rv) = &provider.api_key {
            secrets.push((format!("provider.{name}.api_key"), rv.value().to_string()));
        }
    }
    for (name, channel) in &config.channels {
        if let Some(rv) = &channel.auth_token {
            secrets.push((format!("channel.{name}.auth_token"), rv.value().to_string()));
        }
        if let Some(bots) = &channel.discord_bots {
            for (bot_id, bot) in bots {
                if let Some(rv) = &bot.token {
                    secrets.push((
                        format!("channels.{name}.bots.{bot_id}.token"),
                        rv.value().to_string(),
                    ));
                }
            }
        }
        if let Some(bots) = &channel.telegram_bots {
            for (bot_id, bot) in bots {
                if let Some(rv) = &bot.token {
                    secrets.push((
                        format!("channels.{name}.telegram_bots.{bot_id}.token"),
                        rv.value().to_string(),
                    ));
                }
            }
        }
    }
    if let Some(tts) = &config.speech.tts {
        for (name, provider) in &tts.providers {
            if let TtsProviderConfig::OpenaiSpeech { api_key, .. } = provider
                && let Some(rv) = api_key
            {
                secrets.push((
                    format!("speech.tts.providers.{name}.api_key"),
                    rv.value().to_string(),
                ));
            }
        }
    }
    for (receiver_id, receiver) in &config.webhooks.receivers {
        if let Some(token) = &receiver.token {
            secrets.push((
                format!("webhooks.receivers.{receiver_id}.token"),
                token.value().to_string(),
            ));
        }
    }
    let has_codex = config
        .providers
        .keys()
        .any(|name| is_codex_provider(name.as_str()));
    if has_codex && let Ok(auth) = resolve_codex_auth() {
        secrets.push(("codex.bearer_token".to_string(), auth.bearer_token));
    }
    secrets.retain(|(_, value)| !value.is_empty());
    secrets.sort_by(|left, right| left.0.cmp(&right.0));
    let mut seen_values = HashSet::new();
    secrets.retain(|(_, value)| seen_values.insert(value.clone()));
    secrets
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::secret_ref::ResolvedValue;
    use crate::config::{ChannelConfig, ChannelName, ProviderConfig, ProviderId};
    use crate::test_support::EnvVarGuard;

    fn base_config(state_root: &str) -> Config {
        Config {
            default_provider: ProviderId::new("local"),
            default_model: None,
            providers: std::collections::HashMap::new(),
            state_root: state_root.to_string(),
            log_level: "info".to_string(),
            compaction: crate::config::CompactionConfig::default(),
            max_history_messages: 50,
            channels: std::collections::HashMap::new(),
            default_agent: crate::config::AgentId::new("default"),
            agents: std::collections::HashMap::new(),
            timezone: "UTC".to_string(),
            sleep_batch: crate::config::SleepBatchConfig::default(),
            pulse: crate::config::PulseConfig::default(),
            db: crate::config::DatabaseConfig::default(),
            web_fetch: crate::config::web_fetch::WebFetchConfig::default(),
            webhooks: crate::config::WebhooksConfig::default(),
            speech: crate::config::SpeechConfig::default(),
        }
    }

    /// collect_config_secrets: 全ての設定由来の秘密値を抽出し、空値と重複値を除外する。
    #[test]
    fn test_collect_config_secrets_covers_all_config_sources() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _guard = EnvVarGuard::set("HOME", dir.path())
            .also_set("OPENAI_CODEX_ACCESS_TOKEN", "")
            .also_set("CODEX_HOME", "");
        crate::config::codex_auth::clear_auth_cache();
        let codex_dir = dir.path().join(".codex");
        std::fs::create_dir_all(&codex_dir).expect("create .codex dir");
        std::fs::write(
            codex_dir.join("auth.json"),
            r#"{"tokens":{"access_token":"test-codex-bearer-abc123","refresh_token":"test-refresh"}}"#,
        )
        .expect("write auth.json");

        let mut config = base_config(dir.path().to_str().expect("path"));
        config.providers.insert(
            ProviderId::new("openai"),
            ProviderConfig::new(
                "OpenAI".to_string(),
                "https://api.openai.com/v1".to_string(),
                Some(ResolvedValue::Literal("openai-api-key".to_string())),
                "gpt-4o".to_string(),
                std::collections::HashMap::new(),
            ),
        );
        config.providers.insert(
            ProviderId::new("openai-codex"),
            ProviderConfig::new(
                "Codex".to_string(),
                "https://chatgpt.com/backend-api/codex".to_string(),
                None,
                "codex-mini".to_string(),
                std::collections::HashMap::new(),
            ),
        );
        config.providers.insert(
            ProviderId::new("empty"),
            ProviderConfig::new(
                "Empty".to_string(),
                "https://example.com".to_string(),
                Some(ResolvedValue::Literal(String::new())),
                "model".to_string(),
                std::collections::HashMap::new(),
            ),
        );

        let mut discord_bots = std::collections::HashMap::new();
        discord_bots.insert(
            crate::config::BotId::new("alias"),
            crate::config::DiscordBotConfig {
                token: Some(ResolvedValue::Literal("discord-bot-token".to_string())),
                file_token: None,
            },
        );
        discord_bots.insert(
            crate::config::BotId::new("main"),
            crate::config::DiscordBotConfig {
                token: Some(ResolvedValue::Literal("discord-bot-token".to_string())),
                file_token: None,
            },
        );
        config.channels.insert(
            ChannelName::new("discord"),
            ChannelConfig {
                auth_token: Some(ResolvedValue::Literal("channel-auth".to_string())),
                discord_bots: Some(discord_bots),
                ..Default::default()
            },
        );

        let mut telegram_bots = std::collections::HashMap::new();
        telegram_bots.insert(
            crate::config::BotId::new("main"),
            crate::config::TelegramBotConfig {
                token: Some(ResolvedValue::Literal("telegram-bot-token".to_string())),
                file_token: None,
            },
        );
        config.channels.insert(
            ChannelName::new("telegram"),
            ChannelConfig {
                telegram_bots: Some(telegram_bots),
                ..Default::default()
            },
        );
        config.webhooks.receivers.insert(
            crate::config::WebhookReceiverId::new("egograph"),
            crate::config::WebhookReceiverConfig {
                token: Some(ResolvedValue::Literal("webhook-token".to_string())),
                file_token: None,
                target: crate::config::WebhookTargetConfig {
                    channel: ChannelName::new("web"),
                    thread: "main".to_string(),
                    agent: None,
                },
            },
        );

        let secrets = collect_config_secrets(&config);
        assert_eq!(
            secrets,
            vec![
                (
                    "channel.discord.auth_token".to_string(),
                    "channel-auth".to_string(),
                ),
                (
                    "channels.discord.bots.alias.token".to_string(),
                    "discord-bot-token".to_string(),
                ),
                (
                    "channels.telegram.telegram_bots.main.token".to_string(),
                    "telegram-bot-token".to_string(),
                ),
                (
                    "codex.bearer_token".to_string(),
                    "test-codex-bearer-abc123".to_string(),
                ),
                (
                    "provider.openai.api_key".to_string(),
                    "openai-api-key".to_string(),
                ),
                (
                    "webhooks.receivers.egograph.token".to_string(),
                    "webhook-token".to_string(),
                ),
            ]
        );

        config.speech.tts = Some(crate::config::TtsConfig {
            providers: std::collections::HashMap::from([(
                crate::config::TtsProviderId::new("compat"),
                crate::config::TtsProviderConfig::OpenaiSpeech {
                    base_url: "http://127.0.0.1:8080/v1".to_string(),
                    model: "tts-1".to_string(),
                    api_key: Some(ResolvedValue::Literal("tts-api-key".to_string())),
                    response_format: "wav".to_string(),
                    timeout_secs: 60,
                    options: std::collections::BTreeMap::new(),
                },
            )]),
            ..Default::default()
        });
        assert!(collect_config_secrets(&config).contains(&(
            "speech.tts.providers.compat.api_key".to_string(),
            "tts-api-key".to_string()
        )));

        let mut without_codex = config.clone();
        without_codex
            .providers
            .remove(&ProviderId::new("openai-codex"));
        assert!(
            collect_config_secrets(&without_codex)
                .iter()
                .all(|(key, _)| !key.starts_with("codex."))
        );
    }
}
