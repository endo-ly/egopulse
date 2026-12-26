//! Delivery of one payload to one subscription, shared by the dispatcher and
//! the test-notification endpoint.

use std::sync::Arc;
use std::time::Duration;

use egopulse_storage::storage::{Database, PushSubscription, VapidKeys, call_blocking};
use tokio::sync::Semaphore;

use super::payload::PushPayload;
use super::sender::{HttpPushSender, PushDelivery, PushSendError, PushSender};

const MAX_CONCURRENT_SENDS: usize = 8;
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// Shared push transport so the dispatcher and test endpoint obey one global
/// concurrency limit and use the same sender implementation.
#[derive(Clone)]
pub(in crate::web) struct PushTransport {
    sender: Arc<dyn PushSender>,
    semaphore: Arc<Semaphore>,
}

impl PushTransport {
    pub(super) fn new(sender: Arc<dyn PushSender>) -> Self {
        Self {
            sender,
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_SENDS)),
        }
    }

    pub(in crate::web) fn http() -> Result<Self, reqwest::Error> {
        Ok(Self::new(Arc::new(HttpPushSender::new()?)))
    }

    /// Sends one payload to one subscription under the global concurrency limit
    /// and applies the subscription retention policy for the delivery result.
    pub(super) async fn deliver(
        &self,
        db: &Arc<Database>,
        keys: &VapidKeys,
        subscription: PushSubscription,
        payload: &PushPayload,
    ) -> Result<PushDelivery, PushSendError> {
        let subscription_id = subscription.settings.id.clone();
        let permit = self
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("push semaphore is never closed");
        let result = match tokio::time::timeout(
            SEND_TIMEOUT,
            self.sender.send(keys, &subscription, payload),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(PushSendError::Timeout),
        };
        drop(permit);

        match &result {
            Ok(PushDelivery::Sent) => {}
            Ok(PushDelivery::Gone) => {
                let endpoint = subscription.endpoint.clone();
                match call_blocking(Arc::clone(db), {
                    let id = subscription_id.clone();
                    move |db| db.delete_push_subscription_for_endpoint(&id, &endpoint)
                })
                .await
                {
                    Ok(true) => tracing::info!(
                        subscription_id = %subscription_id,
                        "removed push subscription after gone response"
                    ),
                    Ok(false) => tracing::debug!(
                        subscription_id = %subscription_id,
                        "kept push subscription changed while delivery was in flight"
                    ),
                    Err(error) => tracing::warn!(
                        subscription_id = %subscription_id,
                        %error,
                        "failed to delete gone push subscription"
                    ),
                }
            }
            Err(reason) => {
                tracing::warn!(
                    subscription_id = %subscription_id,
                    %reason,
                    "push notification delivery failed"
                );
            }
        }
        result
    }
}

#[cfg(test)]
pub(in crate::web) fn test_transport() -> PushTransport {
    PushTransport::http().expect("test HTTP push client")
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use egopulse_storage::test_support::open_database;

    use super::*;

    struct PendingSender;

    #[async_trait]
    impl PushSender for PendingSender {
        async fn send(
            &self,
            _keys: &VapidKeys,
            _subscription: &PushSubscription,
            _payload: &PushPayload,
        ) -> Result<PushDelivery, PushSendError> {
            std::future::pending().await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn send_timeout_is_classified_as_failure_after_ten_seconds() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(open_database(&dir.path().join("egopulse.db")).expect("db"));
        let id = db
            .register_push_subscription("https://push.example/timeout", "key", "auth", "agent")
            .expect("register")
            .id;
        let subscription = db
            .get_push_subscription(&id)
            .expect("get")
            .expect("subscription");
        let keys = VapidKeys {
            public_key: "public".to_string(),
            private_key: "private".to_string(),
        };
        let transport = PushTransport::new(Arc::new(PendingSender));
        let start = tokio::time::Instant::now();

        // Act
        let result = transport
            .deliver(&db, &keys, subscription, &PushPayload::test_notification())
            .await;

        // Assert
        assert!(matches!(result, Err(PushSendError::Timeout)));
        assert_eq!(start.elapsed(), Duration::from_secs(10));
    }
}
