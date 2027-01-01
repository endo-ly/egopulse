//! Web 層の認証・Origin 検証を扱うモジュール。
//!
//! HTTP Bearer 認証と WebSocket 接続時の安全性チェックを提供する。

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use url::Url;

use egopulse_core::config::Config;

use super::WebState;

/// Enforces bearer-token authentication for protected HTTP routes.
pub(super) async fn require_http_auth(
    State(state): State<WebState>,
    headers: HeaderMap,
    request: Request<Body>,
    next: Next,
) -> Response {
    let snapshot = state.turn.config_manager.current_blocking();
    let Some(expected_token) = snapshot.config.web_auth_token() else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({
                "ok": false,
                "error": "web_auth_not_configured",
                "message": "channels.web.auth_token is required"
            })),
        )
            .into_response();
    };
    if !is_authorized_bearer(&headers, expected_token) {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({
                "ok": false,
                "error": "unauthorized",
                "message": "invalid web auth token"
            })),
        )
            .into_response();
    }

    next.run(request).await
}

/// Validates whether the WebSocket origin is allowed by configuration.
pub(super) fn is_ws_origin_allowed(headers: &HeaderMap, config: &Config) -> bool {
    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some(validated_origin) = ValidatedOrigin::parse(origin) else {
        return false;
    };

    let allowed_origins = config.web_allowed_origins();
    if !allowed_origins.is_empty() {
        return allowed_origins
            .iter()
            .filter_map(|allowed| ValidatedOrigin::parse(allowed))
            .any(|allowed| allowed == validated_origin);
    }

    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };

    HostHeader::parse(host).is_some_and(|expected| validated_origin.matches_host(&expected))
}

/// Validates a WebSocket auth token with constant-time comparison.
pub(super) fn is_valid_ws_token(config: &Config, token: Option<&str>) -> bool {
    let Some(expected_token) = config.web_auth_token() else {
        return false;
    };
    token.is_some_and(|candidate| constant_time_eq(candidate.trim(), expected_token))
}

fn is_authorized_bearer(headers: &HeaderMap, expected_token: &str) -> bool {
    let Some(raw_auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some(token) = raw_auth.strip_prefix("Bearer ") else {
        return false;
    };
    constant_time_eq(token.trim(), expected_token)
}

/// Compares two UTF-8 strings without early exit to reduce timing leakage.
///
/// Returns `true` only when both `&str` values contain identical bytes. Length
/// differences are folded into the result while the loop still processes the
/// longer input, making this suitable for authentication token comparison.
pub(crate) fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    let mut diff = left.len() ^ right.len();
    for index in 0..left.len().max(right.len()) {
        let lhs = left.get(index).copied().unwrap_or(0);
        let rhs = right.get(index).copied().unwrap_or(0);
        diff |= usize::from(lhs ^ rhs);
    }
    diff == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OriginScheme {
    Http,
    Https,
}

impl OriginScheme {
    fn parse(scheme: &str) -> Option<Self> {
        if scheme.eq_ignore_ascii_case("http") {
            Some(Self::Http)
        } else if scheme.eq_ignore_ascii_case("https") {
            Some(Self::Https)
        } else {
            None
        }
    }

    fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
        }
    }
}

/// A validated `Origin` header with normalized scheme, bare host, and resolved port.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ValidatedOrigin {
    scheme: OriginScheme,
    host: String,
    port: u16,
}

impl ValidatedOrigin {
    fn parse(origin: &str) -> Option<Self> {
        let parsed = Url::parse(origin).ok()?;
        let scheme = OriginScheme::parse(parsed.scheme())?;
        let host = parsed.host_str()?;
        let host = host
            .strip_prefix('[')
            .and_then(|inner| inner.strip_suffix(']'))
            .unwrap_or(host);
        let port = parsed.port().unwrap_or_else(|| scheme.default_port());
        Some(Self {
            scheme,
            host: host.to_ascii_lowercase(),
            port,
        })
    }

    fn matches_host(&self, expected: &HostHeader) -> bool {
        let expected_port = expected.port.unwrap_or_else(|| self.scheme.default_port());
        expected.host == self.host && expected_port == self.port
    }
}

/// A validated `Host` header with IPv6 brackets stripped and strict numeric port parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HostHeader {
    host: String,
    port: Option<u16>,
}

impl HostHeader {
    fn parse(host: &str) -> Option<Self> {
        let trimmed = host.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
            return None;
        }

        if let Some(stripped) = trimmed.strip_prefix('[') {
            if let Some((host_part, port_part)) = stripped.split_once("]:") {
                if host_part.is_empty() || host_part.contains(['[', ']']) {
                    return None;
                }
                return Some(Self {
                    host: host_part.to_ascii_lowercase(),
                    port: Some(Self::parse_port(port_part)?),
                });
            }
            let host_part = stripped.strip_suffix(']')?;
            if host_part.is_empty() || host_part.contains(['[', ']']) {
                return None;
            }
            return Some(Self {
                host: host_part.to_ascii_lowercase(),
                port: None,
            });
        }

        if trimmed.contains(['[', ']']) {
            return None;
        }

        if let Some((host_part, port_part)) = trimmed.split_once(':') {
            if host_part.is_empty() {
                return None;
            }
            let port = Self::parse_port(port_part)?;
            return Some(Self {
                host: host_part.to_ascii_lowercase(),
                port: Some(port),
            });
        }

        Some(Self {
            host: trimmed.to_ascii_lowercase(),
            port: None,
        })
    }

    fn parse_port(port_part: &str) -> Option<u16> {
        if port_part.is_empty() || !port_part.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        port_part.parse::<u16>().ok()
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue, header};

    use egopulse_core::config::{ChannelConfig, ChannelName, Config, ProviderConfig, ProviderId};

    use super::{
        HostHeader, constant_time_eq, is_authorized_bearer, is_valid_ws_token, is_ws_origin_allowed,
    };

    fn config_with_web(auth_token: Option<&str>, allowed_origins: Option<Vec<String>>) -> Config {
        Config {
            default_provider: ProviderId::new("local"),
            default_model: Some("gpt-4o-mini".to_string()),
            providers: std::collections::HashMap::from([(
                ProviderId::new("local"),
                ProviderConfig::new(
                    "Local".to_string(),
                    "http://127.0.0.1:1234/v1".to_string(),
                    None,
                    "gpt-4o-mini".to_string(),
                    std::collections::HashMap::from([(
                        "gpt-4o-mini".to_string(),
                        egopulse_core::config::ModelConfig::default(),
                    )]),
                ),
            )]),
            state_root: ".egopulse".to_string(),
            log_level: "info".to_string(),
            compaction: egopulse_core::config::CompactionConfig::default(),
            max_history_messages: 50,
            channels: std::collections::HashMap::from([(
                ChannelName::new("web"),
                ChannelConfig {
                    enabled: Some(true),
                    host: Some("127.0.0.1".to_string()),
                    port: Some(10961),
                    auth_token: auth_token.map(|t| {
                        egopulse_core::config::secret_ref::ResolvedValue::Literal(t.to_string())
                    }),
                    allowed_origins,
                    ..Default::default()
                },
            )]),
            default_agent: egopulse_core::config::AgentId::new("default"),
            agents: std::collections::HashMap::new(),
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
    fn compares_token_in_constant_time() {
        assert!(constant_time_eq("secret", "secret"));
        assert!(!constant_time_eq("secret", "secrex"));
        assert!(!constant_time_eq("secret", "secret-longer"));
    }

    #[test]
    fn validates_ws_token_and_rejects_missing_server_config() {
        let open_config = config_with_web(None, None);
        assert!(!is_valid_ws_token(&open_config, None));

        let protected_config = config_with_web(Some("web-secret"), None);
        assert!(is_valid_ws_token(&protected_config, Some("web-secret")));
        assert!(is_valid_ws_token(&protected_config, Some(" web-secret ")));
        assert!(!is_valid_ws_token(&protected_config, None));
        assert!(!is_valid_ws_token(&protected_config, Some("wrong")));
    }

    #[test]
    fn validates_bearer_authorization_header() {
        let mut headers = HeaderMap::new();
        assert!(!is_authorized_bearer(&headers, "web-secret"));

        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer web-secret"),
        );
        assert!(is_authorized_bearer(&headers, "web-secret"));

        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Basic web-secret"),
        );
        assert!(!is_authorized_bearer(&headers, "web-secret"));
    }

    #[test]
    fn allows_ws_origin_from_allowlist() {
        let config = config_with_web(
            None,
            Some(vec!["https://egopulse.tailnet.ts.net".to_string()]),
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://egopulse.tailnet.ts.net"),
        );
        headers.insert(header::HOST, HeaderValue::from_static("localhost:10961"));

        assert!(is_ws_origin_allowed(&headers, &config));

        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example.com"),
        );
        assert!(!is_ws_origin_allowed(&headers, &config));
    }

    #[test]
    fn falls_back_to_same_host_origin_check() {
        let config = config_with_web(None, None);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:10961"),
        );
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:10961"));
        assert!(is_ws_origin_allowed(&headers, &config));

        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:3000"),
        );
        assert!(!is_ws_origin_allowed(&headers, &config));
    }

    #[test]
    fn rejects_missing_or_malformed_origin() {
        let config = config_with_web(None, None);
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:10961"));
        assert!(!is_ws_origin_allowed(&headers, &config));

        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("chrome-extension://abc"),
        );
        assert!(!is_ws_origin_allowed(&headers, &config));
    }

    #[test]
    fn parses_host_header() {
        assert_eq!(
            HostHeader::parse("127.0.0.1:10961"),
            Some(HostHeader {
                host: "127.0.0.1".to_string(),
                port: Some(10961),
            })
        );
        assert_eq!(
            HostHeader::parse("example.com"),
            Some(HostHeader {
                host: "example.com".to_string(),
                port: None,
            })
        );
        assert_eq!(
            HostHeader::parse("[::1]"),
            Some(HostHeader {
                host: "::1".to_string(),
                port: None,
            })
        );
        assert_eq!(
            HostHeader::parse("[::1]:10961"),
            Some(HostHeader {
                host: "::1".to_string(),
                port: Some(10961),
            })
        );
        assert_eq!(HostHeader::parse(""), None);
        for invalid in [
            "example.com:99999",
            "example.com:abc",
            "example.com:+10961",
            "example.com:",
            ":8080",
            "[]",
            "[::1]:",
            "[::1]:abc",
            "[::1]:+10961",
            "[::1]:99999",
            "::1",
            "example.com foo",
        ] {
            assert_eq!(
                HostHeader::parse(invalid),
                None,
                "invalid host must be rejected: {invalid}"
            );
        }
    }

    #[test]
    fn origin_allowlist_requires_scheme_host_and_port_match() {
        let config = config_with_web(None, Some(vec!["http://example.com:8443".to_string()]));
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("example.com:8443"));

        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://example.com:8443"),
        );
        assert!(is_ws_origin_allowed(&headers, &config));

        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://EXAMPLE.com:8443"),
        );
        assert!(is_ws_origin_allowed(&headers, &config));

        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://example.com:8443"),
        );
        assert!(!is_ws_origin_allowed(&headers, &config));

        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://example.com:9443"),
        );
        assert!(!is_ws_origin_allowed(&headers, &config));
    }

    #[test]
    fn origin_allowlist_normalizes_default_ports() {
        let config = config_with_web(None, Some(vec!["https://example.com".to_string()]));
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("example.com"));
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://example.com:443"),
        );
        assert!(is_ws_origin_allowed(&headers, &config));
    }

    #[test]
    fn host_fallback_compares_host_and_port() {
        let config = config_with_web(None, None);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://example.com"),
        );
        headers.insert(header::HOST, HeaderValue::from_static("example.com"));
        assert!(is_ws_origin_allowed(&headers, &config));

        headers.insert(header::HOST, HeaderValue::from_static("example.com:443"));
        assert!(is_ws_origin_allowed(&headers, &config));

        headers.insert(header::HOST, HeaderValue::from_static("evil.example.com"));
        assert!(!is_ws_origin_allowed(&headers, &config));

        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://[::1]:10961"),
        );
        headers.insert(header::HOST, HeaderValue::from_static("[::1]:10961"));
        assert!(is_ws_origin_allowed(&headers, &config));

        headers.insert(header::HOST, HeaderValue::from_static("[::1]"));
        assert!(!is_ws_origin_allowed(&headers, &config));
    }

    #[test]
    fn host_fallback_handles_explicit_default_ports() {
        // Arrange
        let config = config_with_web(None, None);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://example.com"),
        );
        headers.insert(header::HOST, HeaderValue::from_static("example.com:80"));

        // Act / Assert
        assert!(!is_ws_origin_allowed(&headers, &config));

        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://example.com"),
        );
        assert!(is_ws_origin_allowed(&headers, &config));
    }
}
