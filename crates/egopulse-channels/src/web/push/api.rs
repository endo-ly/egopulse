//! HTTP API for VAPID keys, push subscriptions, and test notifications.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::{get, post, put};
use serde::Deserialize;
use serde_json::json;

use egopulse_core::error::StorageError;
use egopulse_storage::storage::{
    PushSubscriptionSettings, PushSubscriptionSettingsPatch, call_blocking,
};

use super::dispatcher::deliver_to_subscription;
use super::payload::PushPayload;
use super::sender::{PushDelivery, generate_vapid_keys};
use crate::web::{
    ApiError, ApiResult, WebState, api_error, bad_request, internal_error, not_found,
};

#[derive(Deserialize)]
struct SubscriptionKeys {
    p256dh: String,
    auth: String,
}

#[derive(Deserialize)]
struct SubscriptionPayload {
    endpoint: String,
    keys: SubscriptionKeys,
}

fn validate_subscription(payload: &SubscriptionPayload) -> Result<(), ApiError> {
    let url =
        url::Url::parse(&payload.endpoint).map_err(|_| bad_request("invalid_subscription"))?;
    if url.scheme() != "https" || url.host_str().is_none() {
        return Err(bad_request("invalid_subscription"));
    }
    if payload.keys.p256dh.trim().is_empty() || payload.keys.auth.trim().is_empty() {
        return Err(bad_request("invalid_subscription"));
    }
    Ok(())
}

fn parse_subscription(
    payload: Result<Json<SubscriptionPayload>, JsonRejection>,
) -> Result<SubscriptionPayload, ApiError> {
    let payload = parse_json_body(payload, "invalid_subscription")?;
    validate_subscription(&payload)?;
    Ok(payload)
}

fn parse_json_body<T>(
    payload: Result<Json<T>, JsonRejection>,
    error_code: &str,
) -> Result<T, ApiError> {
    payload
        .map(|Json(value)| value)
        .map_err(|_| bad_request(error_code))
}

fn storage_error(error: StorageError, operation: &'static str) -> ApiError {
    match error {
        StorageError::NotFound(_) => not_found("not_found"),
        error => {
            tracing::warn!(%error, operation, "push storage operation failed");
            internal_error()
        }
    }
}

pub(in crate::web) fn router() -> Router<WebState> {
    Router::new()
        .route("/api/push/vapid-public-key", get(get_vapid_public_key))
        .route(
            "/api/push/subscriptions",
            post(register_subscription).delete(delete_all_subscriptions),
        )
        .route(
            "/api/push/subscriptions/{id}",
            put(sync_subscription)
                .patch(update_subscription)
                .delete(delete_subscription),
        )
        .route(
            "/api/push/subscriptions/{id}/test",
            post(send_test_notification),
        )
}

/// Returns the VAPID public key, generating the key pair when absent.
async fn get_vapid_public_key(State(state): State<WebState>) -> ApiResult {
    let keys = call_blocking(Arc::clone(&state.turn.db), |db| {
        db.ensure_vapid_keys(generate_vapid_keys)
    })
    .await
    .map_err(|error| storage_error(error, "ensure_vapid_keys"))?;
    Ok(Json(json!({"public_key": keys.public_key})))
}

/// Registers a subscription or refreshes an existing endpoint's key material.
async fn register_subscription(
    State(state): State<WebState>,
    headers: HeaderMap,
    payload: Result<Json<SubscriptionPayload>, JsonRejection>,
) -> Result<Json<PushSubscriptionSettings>, ApiError> {
    let SubscriptionPayload { endpoint, keys } = parse_subscription(payload)?;
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let settings = call_blocking(Arc::clone(&state.turn.db), move |db| {
        db.register_push_subscription(&endpoint, &keys.p256dh, &keys.auth, &user_agent)
    })
    .await
    .map_err(|error| storage_error(error, "register_push_subscription"))?;
    Ok(Json(settings))
}

/// Updates an existing subscription's endpoint and keys without changing settings.
async fn sync_subscription(
    State(state): State<WebState>,
    Path(id): Path<String>,
    payload: Result<Json<SubscriptionPayload>, JsonRejection>,
) -> Result<Json<PushSubscriptionSettings>, ApiError> {
    let SubscriptionPayload { endpoint, keys } = parse_subscription(payload)?;
    let settings = call_blocking(Arc::clone(&state.turn.db), move |db| {
        db.sync_push_subscription(&id, &endpoint, &keys.p256dh, &keys.auth)
    })
    .await
    .map_err(|error| storage_error(error, "sync_push_subscription"))?;
    Ok(Json(settings))
}

/// Partially updates notification and preview flags of a subscription.
async fn update_subscription(
    State(state): State<WebState>,
    Path(id): Path<String>,
    payload: Result<Json<PushSubscriptionSettingsPatch>, JsonRejection>,
) -> Result<Json<PushSubscriptionSettings>, ApiError> {
    let patch = parse_json_body(payload, "invalid_patch")?;
    let settings = call_blocking(Arc::clone(&state.turn.db), move |db| {
        db.update_push_subscription_settings(&id, patch)
    })
    .await
    .map_err(|error| storage_error(error, "update_push_subscription_settings"))?;
    Ok(Json(settings))
}

/// Deletes one subscription; deleting a missing id succeeds.
async fn delete_subscription(State(state): State<WebState>, Path(id): Path<String>) -> ApiResult {
    call_blocking(Arc::clone(&state.turn.db), move |db| {
        db.delete_push_subscription(&id)
    })
    .await
    .map_err(|error| storage_error(error, "delete_push_subscription"))?;
    Ok(Json(json!({"ok": true})))
}

/// Deletes every registered subscription.
async fn delete_all_subscriptions(State(state): State<WebState>) -> ApiResult {
    call_blocking(Arc::clone(&state.turn.db), |db| {
        db.delete_all_push_subscriptions()
    })
    .await
    .map_err(|error| storage_error(error, "delete_all_push_subscriptions"))?;
    Ok(Json(json!({"ok": true})))
}

/// Sends one test notification to a subscription.
async fn send_test_notification(
    State(state): State<WebState>,
    Path(id): Path<String>,
) -> ApiResult {
    let subscription = call_blocking(Arc::clone(&state.turn.db), move |db| {
        db.get_push_subscription(&id)
    })
    .await
    .map_err(|error| storage_error(error, "get_push_subscription"))?
    .ok_or_else(|| not_found("not_found"))?;

    let keys = call_blocking(Arc::clone(&state.turn.db), |db| db.get_vapid_keys())
        .await
        .map_err(|error| storage_error(error, "get_vapid_keys"))?
        .ok_or_else(|| {
            tracing::warn!("test push notification requested before VAPID key generation");
            api_error(StatusCode::BAD_GATEWAY, "push_delivery_failed")
        })?;

    let payload = PushPayload::test_notification();
    let status =
        match deliver_to_subscription(&state.turn.db, &state.push, &keys, subscription, &payload)
            .await
        {
            Ok(PushDelivery::Sent) => "sent",
            Ok(PushDelivery::Gone) => "gone",
            Err(_) => return Err(api_error(StatusCode::BAD_GATEWAY, "push_delivery_failed")),
        };
    Ok(Json(json!({"status": status})))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::http::{Method, Request, StatusCode, header};
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use egopulse_core::config::secret_ref::ResolvedValue;
    use egopulse_core::test_support::test_config;
    use egopulse_runtime::test_support::build_state_with_config;
    use egopulse_runtime::turn::TurnContext;
    use egopulse_storage::storage::{PushSubscription, VapidKeys};

    use super::super::PushTransport;
    use super::super::payload::PushPayload;
    use super::super::sender::{PushDelivery, PushSendError, PushSender};
    use crate::web::{RunHub, WebState, build_router};

    type Outcome = fn() -> Result<PushDelivery, PushSendError>;

    struct FixedSender {
        outcome: Outcome,
        attempts: Mutex<Vec<(String, PushPayload)>>,
    }

    #[async_trait]
    impl PushSender for FixedSender {
        async fn send(
            &self,
            _keys: &VapidKeys,
            subscription: &PushSubscription,
            payload: &PushPayload,
        ) -> Result<PushDelivery, PushSendError> {
            self.attempts
                .lock()
                .expect("attempts")
                .push((subscription.settings.id.clone(), payload.clone()));
            (self.outcome)()
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        router: Router,
        state: Arc<TurnContext>,
        sender: Arc<FixedSender>,
    }

    fn fixture(outcome: Outcome) -> Fixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = test_config(dir.path().to_str().expect("utf8"));
        config
            .channels
            .get_mut("web")
            .expect("web config")
            .auth_token = Some(ResolvedValue::Literal("web-secret".to_string()));
        let state = Arc::new(build_state_with_config(config, None, None, None, None));
        let sender = Arc::new(FixedSender {
            outcome,
            attempts: Mutex::new(Vec::new()),
        });
        let router = build_router(WebState {
            config_path: None,
            turn: Arc::clone(&state),
            mcp_manager: None,
            instance_lock_held: false,
            run_hub: RunHub::default(),
            active_ws_connections: Arc::new(AtomicUsize::new(0)),
            push: PushTransport::new(sender.clone()),
        });
        Fixture {
            _dir: dir,
            router,
            state,
            sender,
        }
    }

    fn subscription_body(endpoint: &str, p256dh: &str, auth: &str) -> Value {
        json!({
            "endpoint": endpoint,
            "keys": {"p256dh": p256dh, "auth": auth},
        })
    }

    async fn call(
        router: &Router,
        method: Method,
        path: &str,
        body: Option<Value>,
        authorized: bool,
        user_agent: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(path);
        if authorized {
            builder = builder.header(header::AUTHORIZATION, "Bearer web-secret");
        }
        if let Some(user_agent) = user_agent {
            builder = builder.header(header::USER_AGENT, user_agent);
        }
        let body = match body {
            Some(body) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let response = router
            .clone()
            .oneshot(builder.body(body).expect("request"))
            .await
            .expect("response");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let json = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("json body")
        };
        (status, json)
    }

    async fn fetch_public_key(router: &Router) -> Value {
        let (status, body) = call(
            router,
            Method::GET,
            "/api/push/vapid-public-key",
            None,
            true,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        body
    }

    async fn register_subscription(
        router: &Router,
        endpoint: &str,
        p256dh: &str,
        auth: &str,
    ) -> Value {
        let (status, body) = call(
            router,
            Method::POST,
            "/api/push/subscriptions",
            Some(subscription_body(endpoint, p256dh, auth)),
            true,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        body
    }

    async fn send_test_notification(router: &Router, id: &str) -> (StatusCode, Value) {
        call(
            router,
            Method::POST,
            &format!("/api/push/subscriptions/{id}/test"),
            None,
            true,
            None,
        )
        .await
    }

    fn count_subscriptions(state: &TurnContext) -> i64 {
        let conn = egopulse_storage::test_support::connection(&state.db).expect("connection");
        conn.query_row("SELECT COUNT(*) FROM push_subscriptions", [], |row| {
            row.get(0)
        })
        .expect("count")
    }

    #[tokio::test]
    async fn push_routes_require_bearer_authentication() {
        // Arrange
        let fx = fixture(|| Ok(PushDelivery::Sent));
        let cases = [
            (Method::GET, "/api/push/vapid-public-key".to_string(), None),
            (
                Method::POST,
                "/api/push/subscriptions".to_string(),
                Some(subscription_body("https://push.example/a", "key", "auth")),
            ),
            (
                Method::PUT,
                "/api/push/subscriptions/id-1".to_string(),
                Some(subscription_body("https://push.example/a", "key", "auth")),
            ),
            (
                Method::PATCH,
                "/api/push/subscriptions/id-1".to_string(),
                Some(json!({"notify_pulse": false})),
            ),
            (
                Method::DELETE,
                "/api/push/subscriptions/id-1".to_string(),
                None,
            ),
            (Method::DELETE, "/api/push/subscriptions".to_string(), None),
            (
                Method::POST,
                "/api/push/subscriptions/id-1/test".to_string(),
                None,
            ),
        ];

        // Act / Assert
        for (method, path, body) in cases {
            let (status, _) = call(&fx.router, method, &path, body, false, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        }
    }

    #[tokio::test]
    async fn vapid_public_key_is_generated_once_as_uncompressed_point() {
        // Arrange
        let fx = fixture(|| Ok(PushDelivery::Sent));

        // Act
        let first = fetch_public_key(&fx.router).await;
        let second = fetch_public_key(&fx.router).await;

        // Assert
        let object = first.as_object().expect("object");
        assert_eq!(object.len(), 1);
        let public_key = first["public_key"].as_str().expect("public key");
        assert_eq!(second["public_key"], public_key);
        let bytes = URL_SAFE_NO_PAD.decode(public_key).expect("base64url");
        assert_eq!(bytes.len(), 65);
        assert_eq!(bytes[0], 0x04);
        let keys = fx
            .state
            .db
            .get_vapid_keys()
            .expect("db keys")
            .expect("keys");
        assert_eq!(keys.public_key, public_key);
    }

    #[tokio::test]
    async fn subscription_registration_rejects_invalid_input() {
        // Arrange
        let fx = fixture(|| Ok(PushDelivery::Sent));
        let endpoint = "https://push.example/secret-endpoint";
        let p256dh = "secret-p256dh";
        let auth = "secret-auth";
        let invalid_bodies = [
            subscription_body("http://push.example/a", p256dh, auth),
            subscription_body("not-a-url", p256dh, auth),
            subscription_body(endpoint, "", auth),
            subscription_body(endpoint, p256dh, "   "),
        ];

        // Act / Assert
        for body in invalid_bodies {
            let (status, response) = call(
                &fx.router,
                Method::POST,
                "/api/push/subscriptions",
                Some(body),
                true,
                Some("TestAgent/1.0"),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(response["ok"], false);
            assert_eq!(response["error"], "invalid_subscription");
        }
        assert_eq!(count_subscriptions(&fx.state), 0);
    }

    #[tokio::test]
    async fn subscription_registration_hides_secrets_and_stores_user_agent() {
        // Arrange
        let fx = fixture(|| Ok(PushDelivery::Sent));
        let endpoint = "https://push.example/secret-endpoint";
        let p256dh = "secret-p256dh";
        let auth = "secret-auth";

        // Act
        let (status, response) = call(
            &fx.router,
            Method::POST,
            "/api/push/subscriptions",
            Some(subscription_body(endpoint, p256dh, auth)),
            true,
            Some("TestAgent/1.0"),
        )
        .await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        let object = response.as_object().expect("object");
        assert_eq!(object.len(), 5);
        let id = response["id"].as_str().expect("id");
        assert!(!id.is_empty());
        assert_eq!(response["notify_turn_completed"], true);
        assert_eq!(response["notify_turn_failed"], true);
        assert_eq!(response["notify_pulse"], true);
        assert_eq!(response["show_preview"], false);
        let serialized = response.to_string();
        assert!(!serialized.contains(endpoint));
        assert!(!serialized.contains(p256dh));
        assert!(!serialized.contains(auth));
        let stored = fx
            .state
            .db
            .get_push_subscription(id)
            .expect("get subscription")
            .expect("stored");
        assert_eq!(stored.endpoint, endpoint);
        assert_eq!(stored.p256dh, p256dh);
        assert_eq!(stored.auth, auth);
        let conn = egopulse_storage::test_support::connection(&fx.state.db).expect("conn");
        let user_agent: String = conn
            .query_row(
                "SELECT user_agent FROM push_subscriptions WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .expect("user agent");
        assert_eq!(user_agent, "TestAgent/1.0");
    }

    #[tokio::test]
    async fn post_upsert_and_put_sync_preserve_settings_without_creating_records() {
        // Arrange
        let fx = fixture(|| Ok(PushDelivery::Sent));
        let created =
            register_subscription(&fx.router, "https://push.example/first", "key-1", "auth-1")
                .await;
        let id = created["id"].as_str().expect("id").to_string();
        let (patch_status, patched) = call(
            &fx.router,
            Method::PATCH,
            &format!("/api/push/subscriptions/{id}"),
            Some(json!({"notify_turn_completed": false, "show_preview": true})),
            true,
            None,
        )
        .await;
        assert_eq!(patch_status, StatusCode::OK);
        assert_eq!(patched["notify_turn_completed"], false);
        assert_eq!(patched["show_preview"], true);

        // Act: POST with the same endpoint refreshes keys and keeps settings.
        let registered = register_subscription(
            &fx.router,
            "https://push.example/first",
            "key-1-new",
            "auth-1-new",
        )
        .await;
        // Act: PUT changes endpoint and keys while keeping settings.
        let (put_status, synced) = call(
            &fx.router,
            Method::PUT,
            &format!("/api/push/subscriptions/{id}"),
            Some(subscription_body(
                "https://push.example/second",
                "key-2",
                "auth-2",
            )),
            true,
            None,
        )
        .await;
        // Act: PUT for an unknown id must not create a record.
        let (missing_status, missing_body) = call(
            &fx.router,
            Method::PUT,
            "/api/push/subscriptions/missing-id",
            Some(subscription_body(
                "https://push.example/third",
                "key-3",
                "auth-3",
            )),
            true,
            None,
        )
        .await;

        // Assert
        assert_eq!(registered["id"], id);
        assert_eq!(registered["notify_turn_completed"], false);
        assert_eq!(registered["show_preview"], true);
        assert_eq!(put_status, StatusCode::OK);
        assert_eq!(synced["id"], id);
        assert_eq!(synced["notify_turn_completed"], false);
        assert_eq!(synced["show_preview"], true);
        assert_eq!(synced["notify_pulse"], true);
        let stored = fx
            .state
            .db
            .get_push_subscription(&id)
            .expect("get")
            .expect("stored");
        assert_eq!(stored.endpoint, "https://push.example/second");
        assert_eq!(stored.p256dh, "key-2");
        assert_eq!(stored.auth, "auth-2");
        assert_eq!(missing_status, StatusCode::NOT_FOUND);
        assert_eq!(missing_body["ok"], false);
        assert_eq!(count_subscriptions(&fx.state), 1);
    }

    #[tokio::test]
    async fn patch_updates_only_given_fields_and_reports_missing_subscription() {
        // Arrange
        let fx = fixture(|| Ok(PushDelivery::Sent));
        let created =
            register_subscription(&fx.router, "https://push.example/patch", "key", "auth").await;
        let id = created["id"].as_str().expect("id");

        // Act
        let (status, updated) = call(
            &fx.router,
            Method::PATCH,
            &format!("/api/push/subscriptions/{id}"),
            Some(json!({"notify_pulse": false})),
            true,
            None,
        )
        .await;
        let (empty_status, empty_updated) = call(
            &fx.router,
            Method::PATCH,
            &format!("/api/push/subscriptions/{id}"),
            Some(json!({})),
            true,
            None,
        )
        .await;
        let (missing_status, _) = call(
            &fx.router,
            Method::PATCH,
            "/api/push/subscriptions/missing",
            Some(json!({"notify_pulse": false})),
            true,
            None,
        )
        .await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(updated["notify_pulse"], false);
        assert_eq!(updated["notify_turn_completed"], true);
        assert_eq!(updated["notify_turn_failed"], true);
        assert_eq!(updated["show_preview"], false);
        assert_eq!(empty_status, StatusCode::OK);
        assert_eq!(empty_updated, updated);
        assert_eq!(missing_status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn deletes_are_idempotent_and_delete_all_removes_every_subscription() {
        // Arrange
        let fx = fixture(|| Ok(PushDelivery::Sent));
        let first =
            register_subscription(&fx.router, "https://push.example/one", "key", "auth").await;
        let second =
            register_subscription(&fx.router, "https://push.example/two", "key", "auth").await;
        let first_id = first["id"].as_str().expect("first id").to_string();
        let second_id = second["id"].as_str().expect("second id").to_string();

        // Act / Assert: single delete is idempotent.
        let (first_status, first_body) = call(
            &fx.router,
            Method::DELETE,
            &format!("/api/push/subscriptions/{first_id}"),
            None,
            true,
            None,
        )
        .await;
        assert_eq!(first_status, StatusCode::OK);
        assert_eq!(first_body, json!({"ok": true}));
        assert!(
            fx.state
                .db
                .get_push_subscription(&first_id)
                .expect("get")
                .is_none()
        );
        let (repeat_status, repeat_body) = call(
            &fx.router,
            Method::DELETE,
            &format!("/api/push/subscriptions/{first_id}"),
            None,
            true,
            None,
        )
        .await;
        assert_eq!(repeat_status, StatusCode::OK);
        assert_eq!(repeat_body, json!({"ok": true}));

        // Act / Assert: delete all removes remaining subscriptions.
        let (all_status, all_body) = call(
            &fx.router,
            Method::DELETE,
            "/api/push/subscriptions",
            None,
            true,
            None,
        )
        .await;
        assert_eq!(all_status, StatusCode::OK);
        assert_eq!(all_body, json!({"ok": true}));
        assert_eq!(count_subscriptions(&fx.state), 0);
        assert!(
            fx.state
                .db
                .get_push_subscription(&second_id)
                .expect("get")
                .is_none()
        );
    }

    #[tokio::test]
    async fn test_notification_sends_fixed_payload_and_reports_sent() {
        // Arrange
        let fx = fixture(|| Ok(PushDelivery::Sent));
        fetch_public_key(&fx.router).await;
        let created =
            register_subscription(&fx.router, "https://push.example/test", "key", "auth").await;
        let id = created["id"].as_str().expect("id").to_string();

        // Act
        let (status, response) = send_test_notification(&fx.router, &id).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response, json!({"status": "sent"}));
        let attempts = fx.sender.attempts.lock().expect("attempts");
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].0, id);
        assert_eq!(attempts[0].1, PushPayload::test_notification());
        drop(attempts);
        assert!(
            fx.state
                .db
                .get_push_subscription(&id)
                .expect("get")
                .is_some()
        );
    }

    #[tokio::test]
    async fn test_notification_gone_removes_subscription() {
        // Arrange
        let fx = fixture(|| Ok(PushDelivery::Gone));
        fetch_public_key(&fx.router).await;
        let created =
            register_subscription(&fx.router, "https://push.example/gone", "key", "auth").await;
        let id = created["id"].as_str().expect("id").to_string();

        // Act
        let (status, response) = send_test_notification(&fx.router, &id).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response, json!({"status": "gone"}));
        assert!(
            fx.state
                .db
                .get_push_subscription(&id)
                .expect("get")
                .is_none()
        );
    }

    #[tokio::test]
    async fn test_notification_failures_return_bad_gateway_and_keep_subscription() {
        // Arrange / Act / Assert
        let failures: [Outcome; 2] = [
            || Err(PushSendError::AuthRejected(401)),
            || Err(PushSendError::HttpStatus(500)),
        ];
        for outcome in failures {
            let fx = fixture(outcome);
            fetch_public_key(&fx.router).await;
            let created =
                register_subscription(&fx.router, "https://push.example/fail", "key", "auth").await;
            let id = created["id"].as_str().expect("id").to_string();

            let (status, response) = send_test_notification(&fx.router, &id).await;

            assert_eq!(status, StatusCode::BAD_GATEWAY);
            assert_eq!(response["ok"], false);
            assert_eq!(response["error"], "push_delivery_failed");
            assert!(
                fx.state
                    .db
                    .get_push_subscription(&id)
                    .expect("get")
                    .is_some()
            );
        }
    }

    #[tokio::test]
    async fn test_notification_rejects_missing_subscription() {
        // Arrange
        let fx = fixture(|| Ok(PushDelivery::Sent));

        // Act
        let (status, response) = send_test_notification(&fx.router, "missing").await;

        // Assert
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(response["error"], "not_found");
        assert!(fx.sender.attempts.lock().expect("attempts").is_empty());
    }

    #[tokio::test]
    async fn test_notification_without_vapid_keys_fails_without_sending() {
        // Arrange
        let fx = fixture(|| Ok(PushDelivery::Sent));
        let stored = fx
            .state
            .db
            .register_push_subscription("https://push.example/no-keys", "key", "auth", "agent")
            .expect("register");

        // Act
        let (status, response) = send_test_notification(&fx.router, &stored.id).await;

        // Assert
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(response["error"], "push_delivery_failed");
        assert!(fx.sender.attempts.lock().expect("attempts").is_empty());
    }
}
