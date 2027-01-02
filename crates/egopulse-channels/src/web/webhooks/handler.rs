use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::web::WebState;
use crate::web::auth::constant_time_eq;
use egopulse_core::config::{Config, WebhookReceiverId};
use egopulse_core::conversation::{ConversationScope, SurfaceContext};
use egopulse_core::turn_contract::{RejectReason, SubmitOutcome};

pub(super) fn webhook_error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        axum::Json(json!({
            "ok": false,
            "error": code,
            "message": message,
        })),
    )
        .into_response()
}

pub(crate) const MAX_WEBHOOK_PAYLOAD_BYTES: usize = 64 * 1024;

pub(crate) async fn receive_webhook(
    State(state): State<WebState>,
    Path(raw_receiver_id): Path<String>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let receiver_id = WebhookReceiverId::new(&raw_receiver_id);
    let snapshot = state.turn.config_manager.current_blocking();
    let config = &snapshot.config;

    let Some(receiver) = config.webhook_receivers().get(&receiver_id) else {
        return webhook_error(
            StatusCode::NOT_FOUND,
            "webhook_receiver_not_found",
            "receiver is not configured",
        );
    };

    let Some(expected_token) = receiver.token.as_ref().map(|rv| rv.value()) else {
        return webhook_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "webhook_not_configured",
            "receiver token is not configured",
        );
    };

    let Some(token) = extract_bearer_token(&headers) else {
        return webhook_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing or malformed authorization header",
        );
    };

    if !constant_time_eq(token, expected_token) {
        return webhook_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "invalid receiver token",
        );
    }

    let target_channel = receiver.target.channel.as_str();
    if target_channel == "voice" || state.turn.channels.get(target_channel).is_none() {
        return webhook_error(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "target channel is not active or is voice",
        );
    }

    let agent_id = receiver
        .target
        .agent
        .as_ref()
        .unwrap_or(&config.default_agent);
    if !config.is_known_agent(agent_id) {
        return webhook_error(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "target agent is not configured",
        );
    }

    if target_channel != "web" && receiver.target.thread.trim().is_empty() {
        return webhook_error(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "target thread is required for non-web channels",
        );
    }

    let body = match body {
        Ok(body) => body,
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return webhook_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                &format!("payload exceeds {MAX_WEBHOOK_PAYLOAD_BYTES} bytes"),
            );
        }
        Err(rejection) => {
            return webhook_error(
                StatusCode::BAD_REQUEST,
                "invalid_params",
                &rejection.body_text(),
            );
        }
    };
    let payload: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return webhook_error(
                StatusCode::BAD_REQUEST,
                "invalid_params",
                "invalid JSON payload",
            );
        }
    };

    let input = super::formatter::format_webhook_payload(&receiver_id.to_string(), &payload);

    let context = match build_webhook_context(config, &receiver_id, receiver) {
        Ok(mut context) => {
            context.request_key = webhook_request_key(&receiver_id, &payload);
            context
        }
        Err(code) => {
            return webhook_error(StatusCode::BAD_REQUEST, "invalid_target_scope", code);
        }
    };

    let outcome = egopulse_runtime::turn::submit_agent_turn(&state.turn, context, input).await;
    if let SubmitOutcome::Rejected(reason) = outcome {
        return webhook_error(rejection_status(reason), reason.as_str(), reason.message());
    }

    (
        StatusCode::ACCEPTED,
        axum::Json(json!({
            "ok": true,
            "receiver": receiver_id.to_string(),
            "status": "accepted",
        })),
    )
        .into_response()
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| raw.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

fn resolve_target_scope(
    config: &Config,
    channel: &str,
    thread: &str,
) -> Result<ConversationScope, &'static str> {
    match channel {
        "discord" => config
            .configured_channel_scope(channel, thread)
            .ok_or("discord target thread is not configured"),
        "telegram" => config
            .configured_channel_scope(channel, thread)
            .ok_or("telegram target thread is not configured"),
        "web" => Ok(config.channel_scope(channel, thread)),
        _ => Err("invalid target scope"),
    }
}

fn build_webhook_context(
    config: &Config,
    receiver_id: &WebhookReceiverId,
    receiver: &egopulse_core::config::WebhookReceiverConfig,
) -> Result<SurfaceContext, &'static str> {
    let target_channel = receiver.target.channel.as_str();
    let agent_id = receiver
        .target
        .agent
        .as_ref()
        .unwrap_or(&config.default_agent);

    let surface_thread = if target_channel == "web" {
        crate::web::web_session_key(&receiver.target.thread)
    } else {
        receiver.target.thread.trim().to_string()
    };

    let mut context = SurfaceContext::new(
        target_channel.to_string(),
        format!("webhook:{receiver_id}"),
        surface_thread,
        target_channel.to_string(),
        agent_id.to_string(),
    );
    context.origin_id = uuid::Uuid::new_v4().to_string();
    context.scope = resolve_target_scope(config, target_channel, &receiver.target.thread)?;
    Ok(context)
}

/// Maps a turn rejection to its HTTP status. Capacity and lifecycle rejections
/// are `429` so the sender retries later.
fn rejection_status(reason: RejectReason) -> StatusCode {
    match reason {
        RejectReason::RequestConflict => StatusCode::CONFLICT,
        RejectReason::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        RejectReason::SessionQueueFull
        | RejectReason::GlobalQueueFull
        | RejectReason::OriginTrackerFull
        | RejectReason::ChainTerminated
        | RejectReason::Shutdown => StatusCode::TOO_MANY_REQUESTS,
    }
}

/// Derives a stable request key for a webhook delivery.
///
/// Prefers an explicit event id inside the payload, so a sender retrying the
/// same event deduplicates. Falls back to the SHA-256 of the normalized JSON
/// payload, so equivalent bodies without an id deduplicate as well.
fn webhook_request_key(receiver_id: &WebhookReceiverId, payload: &serde_json::Value) -> String {
    use sha2::{Digest, Sha256};

    let event_id = payload
        .get("event_id")
        .or_else(|| payload.get("id"))
        .or_else(|| payload.get("message_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty());
    match event_id {
        Some(id) => format!("webhook:{receiver_id}:{id}"),
        None => {
            let digest = Sha256::digest(payload.to_string().as_bytes());
            let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
            format!("webhook:{receiver_id}:{hex}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egopulse_core::config::{
        AgentId, ChannelConfig, ChannelName, Config, DiscordChannelConfig, ProviderConfig,
        ProviderId, WebhookReceiverConfig, WebhookReceiverId, WebhookTargetConfig,
    };
    use egopulse_core::conversation::ConversationScope;

    fn test_config_with_discord_secret(thread: &str, secret: bool) -> Config {
        let channel_id: u64 = thread.parse().unwrap_or(0);
        Config {
            default_provider: ProviderId::new("openai"),
            default_model: None,
            providers: std::collections::HashMap::from([(
                ProviderId::new("openai"),
                ProviderConfig::new(
                    "OpenAI".to_string(),
                    "https://api.openai.com/v1".to_string(),
                    None,
                    "gpt-4o-mini".to_string(),
                    std::collections::HashMap::new(),
                ),
            )]),
            state_root: "/tmp/test".to_string(),
            log_level: "info".to_string(),
            compaction: egopulse_core::config::CompactionConfig::default(),
            max_history_messages: 50,
            channels: std::collections::HashMap::from([(
                ChannelName::new("discord"),
                ChannelConfig {
                    enabled: Some(true),
                    discord_channels: Some(std::collections::HashMap::from([(
                        channel_id,
                        DiscordChannelConfig {
                            secret,
                            ..Default::default()
                        },
                    )])),
                    ..Default::default()
                },
            )]),
            default_agent: AgentId::new("default"),
            agents: std::collections::HashMap::from([(
                AgentId::new("default"),
                egopulse_core::config::AgentConfig {
                    label: "Default".to_string(),
                    ..Default::default()
                },
            )]),
            timezone: "UTC".to_string(),
            sleep_batch: egopulse_core::config::SleepBatchConfig::default(),
            pulse: egopulse_core::config::PulseConfig::default(),
            db: egopulse_core::config::DatabaseConfig::default(),
            web_fetch: egopulse_core::config::web_fetch::WebFetchConfig::default(),
            webhooks: egopulse_core::config::WebhooksConfig::default(),
            speech: egopulse_core::config::SpeechConfig::default(),
        }
    }

    fn test_config_with_telegram_secret(chat_id: i64, secret: bool) -> Config {
        Config {
            default_provider: ProviderId::new("openai"),
            default_model: None,
            providers: std::collections::HashMap::from([(
                ProviderId::new("openai"),
                ProviderConfig::new(
                    "OpenAI".to_string(),
                    "https://api.openai.com/v1".to_string(),
                    None,
                    "gpt-4o-mini".to_string(),
                    std::collections::HashMap::new(),
                ),
            )]),
            state_root: "/tmp/test".to_string(),
            log_level: "info".to_string(),
            compaction: egopulse_core::config::CompactionConfig::default(),
            max_history_messages: 50,
            channels: std::collections::HashMap::from([(
                ChannelName::new("telegram"),
                ChannelConfig {
                    enabled: Some(true),
                    telegram_channels: Some(std::collections::HashMap::from([(
                        chat_id,
                        egopulse_core::config::TelegramChatConfig {
                            secret,
                            ..Default::default()
                        },
                    )])),
                    ..Default::default()
                },
            )]),
            default_agent: AgentId::new("default"),
            agents: std::collections::HashMap::from([(
                AgentId::new("default"),
                egopulse_core::config::AgentConfig {
                    label: "Default".to_string(),
                    ..Default::default()
                },
            )]),
            timezone: "UTC".to_string(),
            sleep_batch: egopulse_core::config::SleepBatchConfig::default(),
            pulse: egopulse_core::config::PulseConfig::default(),
            db: egopulse_core::config::DatabaseConfig::default(),
            web_fetch: egopulse_core::config::web_fetch::WebFetchConfig::default(),
            webhooks: egopulse_core::config::WebhooksConfig::default(),
            speech: egopulse_core::config::SpeechConfig::default(),
        }
    }

    #[test]
    fn webhook_context_uses_target_channel_and_receiver_surface_user() {
        let config = test_config_with_discord_secret("123", false);
        let receiver = WebhookReceiverConfig {
            token: None,
            file_token: None,
            target: WebhookTargetConfig {
                channel: ChannelName::new("discord"),
                thread: "123".to_string(),
                agent: Some(AgentId::new("default")),
            },
        };
        let receiver_id = WebhookReceiverId::new("egograph");

        let context = build_webhook_context(&config, &receiver_id, &receiver).expect("context");

        assert_eq!(context.channel, "discord");
        assert_eq!(context.surface_user, "webhook:egograph");
        assert_eq!(context.surface_thread, "123");
        assert_eq!(context.chat_type, "discord");
        assert_eq!(context.agent_id, "default");
        assert!(!context.origin_id.is_empty());
    }

    #[test]
    fn webhook_context_uses_secret_scope_for_secret_discord_or_telegram_target() {
        let secret_config = test_config_with_discord_secret("123", true);
        let receiver = WebhookReceiverConfig {
            token: None,
            file_token: None,
            target: WebhookTargetConfig {
                channel: ChannelName::new("discord"),
                thread: "123".to_string(),
                agent: Some(AgentId::new("default")),
            },
        };
        let receiver_id = WebhookReceiverId::new("egograph");

        let secret_context =
            build_webhook_context(&secret_config, &receiver_id, &receiver).expect("secret context");
        assert_eq!(secret_context.scope, ConversationScope::Secret);

        let normal_config = test_config_with_discord_secret("123", false);
        let normal_context =
            build_webhook_context(&normal_config, &receiver_id, &receiver).expect("normal context");
        assert_eq!(normal_context.scope, ConversationScope::Normal);
    }

    #[test]
    fn webhook_request_key_uses_full_payload_digest_without_event_id() {
        // Arrange
        let receiver_id = WebhookReceiverId::new("egograph");

        // Act
        let key = webhook_request_key(&receiver_id, &serde_json::json!({}));

        // Assert: SHA-256 of `{}`.
        assert_eq!(
            key,
            "webhook:egograph:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
        );
    }

    #[test]
    fn durable_accept_failure_is_a_server_error() {
        // Arrange / Act / Assert
        assert_eq!(
            rejection_status(RejectReason::Internal),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn webhook_web_target_normalizes_thread_like_web_session_key() {
        let config = test_config_with_discord_secret("123", false);
        let receiver_id = WebhookReceiverId::new("egograph");

        for (input, expected) in [
            ("web:main", "main"),
            ("web:   ", "main"),
            ("", "main"),
            ("custom", "custom"),
            ("  web:foo  ", "foo"),
        ] {
            let receiver = WebhookReceiverConfig {
                token: None,
                file_token: None,
                target: WebhookTargetConfig {
                    channel: ChannelName::new("web"),
                    thread: input.to_string(),
                    agent: Some(AgentId::new("default")),
                },
            };
            let context = build_webhook_context(&config, &receiver_id, &receiver).expect("context");
            assert_eq!(
                context.surface_thread, expected,
                "web target thread '{input}' should normalize to '{expected}'"
            );
        }
    }

    #[test]
    fn webhook_context_resolves_telegram_target_scope_from_channel_secret() {
        let receiver = WebhookReceiverConfig {
            token: None,
            file_token: None,
            target: WebhookTargetConfig {
                channel: ChannelName::new("telegram"),
                thread: "-100".to_string(),
                agent: Some(AgentId::new("default")),
            },
        };
        let receiver_id = WebhookReceiverId::new("egograph");

        let secret_context = build_webhook_context(
            &test_config_with_telegram_secret(-100, true),
            &receiver_id,
            &receiver,
        )
        .expect("secret context");
        assert_eq!(secret_context.scope, ConversationScope::Secret);

        let normal_context = build_webhook_context(
            &test_config_with_telegram_secret(-100, false),
            &receiver_id,
            &receiver,
        )
        .expect("normal context");
        assert_eq!(normal_context.scope, ConversationScope::Normal);
    }

    #[test]
    fn webhook_context_rejects_unresolvable_target_scope_instead_of_falling_back_to_normal() {
        let discord_config = test_config_with_discord_secret("123", false);
        let telegram_only_config = test_config_with_telegram_secret(-100, false);
        let receiver_id = WebhookReceiverId::new("egograph");

        let unparseable = WebhookReceiverConfig {
            token: None,
            file_token: None,
            target: WebhookTargetConfig {
                channel: ChannelName::new("discord"),
                thread: "not-a-number".to_string(),
                agent: Some(AgentId::new("default")),
            },
        };
        let err = build_webhook_context(&discord_config, &receiver_id, &unparseable)
            .expect_err("unparseable thread must be rejected");
        assert_eq!(err, "discord target thread is not configured");

        let unregistered = WebhookReceiverConfig {
            token: None,
            file_token: None,
            target: WebhookTargetConfig {
                channel: ChannelName::new("discord"),
                thread: "999".to_string(),
                agent: Some(AgentId::new("default")),
            },
        };
        let err = build_webhook_context(&discord_config, &receiver_id, &unregistered)
            .expect_err("unregistered thread must be rejected");
        assert_eq!(err, "discord target thread is not configured");

        // Discord target with no Discord channel map configured at all.
        let missing_map = WebhookReceiverConfig {
            token: None,
            file_token: None,
            target: WebhookTargetConfig {
                channel: ChannelName::new("discord"),
                thread: "123".to_string(),
                agent: Some(AgentId::new("default")),
            },
        };
        let err = build_webhook_context(&telegram_only_config, &receiver_id, &missing_map)
            .expect_err("missing channel map must be rejected");
        assert_eq!(err, "discord target thread is not configured");

        let unregistered_telegram = WebhookReceiverConfig {
            token: None,
            file_token: None,
            target: WebhookTargetConfig {
                channel: ChannelName::new("telegram"),
                thread: "-999".to_string(),
                agent: Some(AgentId::new("default")),
            },
        };
        let err =
            build_webhook_context(&telegram_only_config, &receiver_id, &unregistered_telegram)
                .expect_err("unregistered telegram thread must be rejected");
        assert_eq!(err, "telegram target thread is not configured");
    }

    #[test]
    fn webhook_context_rejects_unknown_channel_instead_of_falling_back_to_normal() {
        let config = test_config_with_discord_secret("123", false);
        let receiver_id = WebhookReceiverId::new("egograph");
        let receiver = WebhookReceiverConfig {
            token: None,
            file_token: None,
            target: WebhookTargetConfig {
                channel: ChannelName::new("unknown-channel"),
                thread: "123".to_string(),
                agent: Some(AgentId::new("default")),
            },
        };
        let err = build_webhook_context(&config, &receiver_id, &receiver)
            .expect_err("unknown channel must be rejected");
        assert_eq!(err, "invalid target scope");
    }
}
