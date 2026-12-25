//! Web Push encryption, VAPID signing, and HTTP delivery.

use std::time::Duration;

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue, Uri, header};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use web_push_native::jwt_simple::algorithms::{ECDSAP256KeyPairLike, ES256KeyPair};
use web_push_native::p256::PublicKey;
use web_push_native::vapid::VapidSignature;
use web_push_native::{Auth, WebPushBuilder};

use egopulse_storage::storage::{PushSubscription, VapidKeys};
use thiserror::Error;

use super::payload::PushPayload;

const VAPID_SUBJECT: &str = "https://github.com/endo-ly/egopulse";
const TTL: Duration = Duration::from_secs(24 * 60 * 60);
const VAPID_JWT_VALIDITY: Duration = Duration::from_secs(12 * 60 * 60);
pub(super) const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// Structured reason why a push delivery attempt failed.
#[derive(Debug, Error)]
pub(super) enum PushSendError {
    #[error("invalid VAPID private key")]
    InvalidVapidPrivateKey(#[source] base64::DecodeError),
    #[error("invalid VAPID signing key")]
    InvalidVapidKey(#[source] web_push_native::jwt_simple::Error),
    #[error("invalid subscription public key")]
    InvalidSubscriptionPublicKey(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("invalid subscription auth secret")]
    InvalidSubscriptionAuth(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("invalid endpoint URL")]
    InvalidEndpoint(#[source] axum::http::uri::InvalidUri),
    #[error("failed to serialize push payload")]
    SerializePayload(#[source] serde_json::Error),
    #[error("failed to encrypt push payload")]
    Encrypt(#[source] web_push_native::Error),
    #[error("failed to sign VAPID token")]
    SignVapid(#[source] web_push_native::jwt_simple::Error),
    #[error("invalid push request header")]
    InvalidHeader(#[source] axum::http::header::InvalidHeaderValue),
    #[error("http request failed: {}", error_chain(.0))]
    Http(#[source] reqwest::Error),
    #[error("push service returned HTTP {0}")]
    HttpStatus(u16),
    #[error("push delivery timed out")]
    Timeout,
    #[error("push transport is unavailable")]
    Unavailable,
}

/// Joins an error with its sources, because reqwest keeps the cause of a
/// connection failure (DNS, TCP, TLS) only in the source chain.
fn error_chain(error: &dyn std::error::Error) -> String {
    std::iter::successors(Some(error), |error| error.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

/// Classification of one delivery attempt for a subscription.
#[derive(Debug)]
pub(super) enum PushSendOutcome {
    Sent,
    Gone,
    AuthMismatch { status: u16 },
    Failed { reason: PushSendError },
}

#[async_trait]
pub(super) trait PushSender: Send + Sync {
    async fn send(
        &self,
        keys: &VapidKeys,
        subscription: &PushSubscription,
        payload: &PushPayload,
    ) -> PushSendOutcome;
}

/// Generates a VAPID key pair in the text form stored in the database.
pub(super) fn generate_vapid_keys() -> VapidKeys {
    let key_pair = ES256KeyPair::generate();
    let private_key = URL_SAFE_NO_PAD.encode(key_pair.to_bytes());
    let public_key =
        URL_SAFE_NO_PAD.encode(key_pair.key_pair().public_key().to_bytes_uncompressed());
    VapidKeys {
        public_key,
        private_key,
    }
}

/// Sends Web Push requests with reqwest without following redirects.
pub(super) struct HttpPushSender {
    client: reqwest::Client,
}

impl HttpPushSender {
    /// Builds the shared HTTP client used for push delivery.
    ///
    /// # Errors
    ///
    /// Returns the client construction error when TLS configuration fails.
    pub(super) fn new() -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self { client })
    }

    async fn send_inner(
        &self,
        keys: &VapidKeys,
        subscription: &PushSubscription,
        payload: &PushPayload,
    ) -> Result<PushSendOutcome, PushSendError> {
        let private_bytes = URL_SAFE_NO_PAD
            .decode(&keys.private_key)
            .map_err(PushSendError::InvalidVapidPrivateKey)?;
        let key_pair =
            ES256KeyPair::from_bytes(&private_bytes).map_err(PushSendError::InvalidVapidKey)?;

        let p256dh_bytes = URL_SAFE_NO_PAD
            .decode(&subscription.p256dh)
            .map_err(|error| PushSendError::InvalidSubscriptionPublicKey(Box::new(error)))?;
        let user_public = PublicKey::from_sec1_bytes(&p256dh_bytes)
            .map_err(|error| PushSendError::InvalidSubscriptionPublicKey(Box::new(error)))?;
        let auth_bytes = URL_SAFE_NO_PAD
            .decode(&subscription.auth)
            .map_err(|error| PushSendError::InvalidSubscriptionAuth(Box::new(error)))?;
        let auth = Auth::try_from(auth_bytes.as_slice())
            .map_err(|error| PushSendError::InvalidSubscriptionAuth(Box::new(error)))?;

        let endpoint: Uri = subscription
            .endpoint
            .parse()
            .map_err(PushSendError::InvalidEndpoint)?;
        let body = serde_json::to_vec(payload).map_err(PushSendError::SerializePayload)?;
        let mut request = WebPushBuilder::new(endpoint, user_public, auth)
            .with_valid_duration(TTL)
            .build(body)
            .map_err(PushSendError::Encrypt)?;

        let signature =
            VapidSignature::sign(request.uri(), VAPID_JWT_VALIDITY, VAPID_SUBJECT, &key_pair)
                .map_err(PushSendError::SignVapid)?;
        request.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&signature.to_string()).map_err(PushSendError::InvalidHeader)?,
        );
        request.headers_mut().insert(
            HeaderName::from_static("urgency"),
            HeaderValue::from_static("normal"),
        );
        if payload.chat_id.is_some() {
            request.headers_mut().insert(
                HeaderName::from_static("topic"),
                HeaderValue::from_str(&payload.tag).map_err(PushSendError::InvalidHeader)?,
            );
        }

        let mut builder = self.client.post(request.uri().to_string());
        for (name, value) in request.headers() {
            builder = builder.header(name.clone(), value.clone());
        }
        let response = builder
            .body(request.into_body())
            .send()
            .await
            .map_err(|error| PushSendError::Http(error.without_url()))?;
        let status = response.status().as_u16();
        Ok(match status {
            200..=299 => PushSendOutcome::Sent,
            404 | 410 => PushSendOutcome::Gone,
            401 | 403 => PushSendOutcome::AuthMismatch { status },
            _ => PushSendOutcome::Failed {
                reason: PushSendError::HttpStatus(status),
            },
        })
    }
}

#[async_trait]
impl PushSender for HttpPushSender {
    async fn send(
        &self,
        keys: &VapidKeys,
        subscription: &PushSubscription,
        payload: &PushPayload,
    ) -> PushSendOutcome {
        match self.send_inner(keys, subscription, payload).await {
            Ok(outcome) => outcome,
            Err(reason) => PushSendOutcome::Failed { reason },
        }
    }
}

/// Copyable delivery result that fake senders turn into a [`PushSendOutcome`].
#[cfg(test)]
#[derive(Clone, Copy)]
pub(super) enum TestOutcome {
    Sent,
    Gone,
    AuthMismatch,
    Failed,
}

#[cfg(test)]
impl TestOutcome {
    pub(super) fn build(self) -> PushSendOutcome {
        match self {
            Self::Sent => PushSendOutcome::Sent,
            Self::Gone => PushSendOutcome::Gone,
            Self::AuthMismatch => PushSendOutcome::AuthMismatch { status: 401 },
            Self::Failed => PushSendOutcome::Failed {
                reason: PushSendError::HttpStatus(500),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::http::HeaderMap;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use web_push_native::p256::SecretKey;
    use web_push_native::p256::elliptic_curve::sec1::ToSec1Point;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use egopulse_storage::storage::PushSubscriptionSettings;

    fn receiver_keys() -> (PushSubscription, SecretKey) {
        let receiver_secret = SecretKey::from_bytes(&[7u8; 32].into()).expect("receiver secret");
        let p256dh =
            URL_SAFE_NO_PAD.encode(receiver_secret.public_key().to_sec1_point(false).as_bytes());
        let auth = URL_SAFE_NO_PAD.encode([9u8; 16]);
        let subscription = PushSubscription {
            endpoint: "https://push.example/endpoint".to_string(),
            p256dh,
            auth,
            settings: PushSubscriptionSettings {
                id: "sub-1".to_string(),
                notify_turn_completed: true,
                notify_turn_failed: true,
                notify_pulse: true,
                show_preview: false,
            },
        };
        (subscription, receiver_secret)
    }

    fn subscription_for(endpoint: &str) -> PushSubscription {
        let (mut subscription, _) = receiver_keys();
        subscription.endpoint = endpoint.to_string();
        subscription
    }

    fn payload() -> PushPayload {
        PushPayload::notification(
            egopulse_core::conversation::NotificationKind::TurnCompleted,
            "lyre",
            "Lyre",
            "hello\nworld",
            true,
            42,
        )
    }

    fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
        headers
            .get(name)
            .unwrap_or_else(|| panic!("missing header {name}"))
            .to_str()
            .expect("utf8")
    }

    #[tokio::test]
    async fn real_sender_encrypts_payload_with_expected_headers() {
        // Arrange
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/push"))
            .respond_with(ResponseTemplate::new(201))
            .expect(1)
            .mount(&server)
            .await;
        let keys = generate_vapid_keys();
        let (mut subscription, receiver_secret) = receiver_keys();
        subscription.endpoint = format!("{}/push", server.uri());
        let auth: Auth = URL_SAFE_NO_PAD
            .decode(&subscription.auth)
            .expect("auth")
            .try_into()
            .expect("auth length");
        let sender = HttpPushSender::new().expect("sender");
        let expected_payload = payload();

        // Act
        let outcome = sender.send(&keys, &subscription, &expected_payload).await;

        // Assert
        assert!(matches!(outcome, PushSendOutcome::Sent));
        let requests = server.received_requests().await.expect("requests");
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        let headers = &request.headers;
        assert_eq!(header(headers, "ttl"), "86400");
        assert_eq!(header(headers, "topic"), "chat-42");
        assert_eq!(header(headers, "urgency"), "normal");
        assert_eq!(header(headers, "content-encoding"), "aes128gcm");
        assert_eq!(header(headers, "content-type"), "application/octet-stream");

        let authorization = header(headers, "authorization");
        let token_part = authorization
            .strip_prefix("vapid t=")
            .expect("vapid prefix");
        let (token, public_part) = token_part.split_once(", k=").expect("vapid parts");
        assert_eq!(
            public_part,
            keys.public_key.as_str(),
            "VAPID public key must match stored public key"
        );
        let payload_part = token.split('.').nth(1).expect("jwt payload");
        let claims: serde_json::Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(payload_part)
                .expect("jwt payload base64"),
        )
        .expect("jwt claims");
        assert_eq!(claims["aud"], format!("http://{}", server.address().ip()));
        assert_eq!(claims["sub"], VAPID_SUBJECT);
        assert_eq!(
            claims["exp"].as_i64().expect("exp") - claims["iat"].as_i64().expect("iat"),
            12 * 60 * 60
        );

        let decrypted = web_push_native::decrypt(request.body.clone(), &receiver_secret, &auth)
            .expect("decrypt payload");
        let decrypted_json: serde_json::Value =
            serde_json::from_slice(&decrypted).expect("payload json");
        assert_eq!(
            decrypted_json,
            serde_json::to_value(&expected_payload).expect("json")
        );
    }

    #[tokio::test]
    async fn real_sender_omits_topic_for_test_notification() {
        // Arrange
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let keys = generate_vapid_keys();
        let subscription = subscription_for(&format!("{}/push", server.uri()));
        let sender = HttpPushSender::new().expect("sender");

        // Act
        let outcome = sender
            .send(&keys, &subscription, &PushPayload::test_notification())
            .await;

        // Assert
        assert!(matches!(outcome, PushSendOutcome::Sent));
        let requests = server.received_requests().await.expect("requests");
        assert!(!requests[0].headers.contains_key("topic"));
        assert_eq!(header(&requests[0].headers, "urgency"), "normal");
    }

    #[tokio::test]
    async fn real_sender_does_not_follow_redirects() {
        // Arrange
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/redirect"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/target"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/target"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let keys = generate_vapid_keys();
        let subscription = subscription_for(&format!("{}/redirect", server.uri()));
        let sender = HttpPushSender::new().expect("sender");

        // Act
        let outcome = sender
            .send(&keys, &subscription, &PushPayload::test_notification())
            .await;

        // Assert
        assert!(matches!(
            outcome,
            PushSendOutcome::Failed {
                reason: PushSendError::HttpStatus(302)
            }
        ));
        let requests = server.received_requests().await.expect("requests");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url.path(), "/redirect");
    }

    #[tokio::test]
    async fn real_sender_classifies_http_statuses() {
        // Arrange / Act / Assert
        for status in [200u16, 201, 404, 410, 401, 403, 400, 500, 503] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;
            let keys = generate_vapid_keys();
            let subscription = subscription_for(&format!("{}/push", server.uri()));
            let sender = HttpPushSender::new().expect("sender");
            let outcome = sender
                .send(&keys, &subscription, &PushPayload::test_notification())
                .await;
            match status {
                200..=299 => assert!(matches!(outcome, PushSendOutcome::Sent), "status {status}"),
                404 | 410 => assert!(matches!(outcome, PushSendOutcome::Gone), "status {status}"),
                401 | 403 => assert!(
                    matches!(outcome, PushSendOutcome::AuthMismatch { status: actual } if actual == status),
                    "status {status}"
                ),
                _ => assert!(
                    matches!(
                        outcome,
                        PushSendOutcome::Failed {
                            reason: PushSendError::HttpStatus(actual)
                        } if actual == status
                    ),
                    "status {status}"
                ),
            }
        }
    }

    #[tokio::test]
    async fn request_failure_reason_omits_endpoint() {
        // Arrange
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);
        let endpoint = format!("http://{addr}/secret-endpoint-token");
        let keys = generate_vapid_keys();
        let subscription = subscription_for(&endpoint);
        let sender = HttpPushSender::new().expect("sender");

        // Act
        let outcome = sender
            .send(&keys, &subscription, &PushPayload::test_notification())
            .await;

        // Assert
        let PushSendOutcome::Failed { reason } = outcome else {
            panic!("expected failure, got {outcome:?}");
        };
        assert!(matches!(reason, PushSendError::Http(_)));
        let message = reason.to_string();
        assert!(message.to_lowercase().contains("refused"), "{message}");
        assert!(!message.contains(&endpoint), "{message}");
        assert!(!message.contains("secret-endpoint-token"), "{message}");
    }
}
