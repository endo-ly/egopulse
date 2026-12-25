//! Notification-event dispatcher for Web Push subscriptions.

use std::sync::Arc;

use futures_util::future::join_all;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use egopulse_core::config::ConfigManager;
use egopulse_core::conversation::{ConversationScope, NotificationEvent};
use egopulse_core::error::StorageError;
use egopulse_storage::storage::{
    ChatInfo, Database, PushSubscription, StoredMessage, VapidKeys, call_blocking,
};

use super::PushTransport;
use super::payload::PushPayload;
use super::sender::{PushDelivery, PushSendError, SEND_TIMEOUT};

/// Receives notification events until cancellation and delivers them without
/// waiting for each delivery to finish.
pub(in crate::web) fn spawn_dispatcher(
    db: Arc<Database>,
    config_manager: Arc<ConfigManager>,
    transport: PushTransport,
    mut receiver: broadcast::Receiver<NotificationEvent>,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                received = receiver.recv() => match received {
                    Ok(event) => {
                        let db = Arc::clone(&db);
                        let config_manager = Arc::clone(&config_manager);
                        let transport = transport.clone();
                        let event_shutdown = shutdown.child_token();
                        tokio::spawn(async move {
                            tokio::select! {
                                _ = event_shutdown.cancelled() => {}
                                _ = process_event(event, &db, &config_manager, &transport) => {}
                            }
                        });
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "push dispatcher lagged; dropped notification events");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    })
}

struct DeliveryPlan {
    chat: ChatInfo,
    message: StoredMessage,
    subscriptions: Vec<PushSubscription>,
    keys: VapidKeys,
}

async fn load_delivery_plan(
    db: &Arc<Database>,
    event: &NotificationEvent,
) -> Result<Option<DeliveryPlan>, StorageError> {
    if event.scope != ConversationScope::Normal {
        return Ok(None);
    }
    let chat_id = event.chat_id;
    let Some(chat) = call_blocking(Arc::clone(db), move |db| db.get_chat_by_id(chat_id)).await?
    else {
        tracing::debug!(chat_id, "push notification target chat was not found");
        return Ok(None);
    };
    if chat.channel != "web" {
        return Ok(None);
    }

    let message_id = event.message_id.clone();
    let Some(message) = call_blocking(Arc::clone(db), move |db| {
        db.get_message_by_id(chat_id, &message_id)
    })
    .await?
    else {
        tracing::warn!(chat_id, "push notification message was not found");
        return Ok(None);
    };

    let kind = event.kind;
    let subscriptions = call_blocking(Arc::clone(db), move |db| {
        db.list_push_subscriptions_for_kind(kind)
    })
    .await?;
    if subscriptions.is_empty() {
        return Ok(None);
    }

    let Some(keys) = call_blocking(Arc::clone(db), |db| db.get_vapid_keys()).await? else {
        tracing::warn!("push notification skipped because VAPID keys are not generated");
        return Ok(None);
    };

    Ok(Some(DeliveryPlan {
        chat,
        message,
        subscriptions,
        keys,
    }))
}

async fn process_event(
    event: NotificationEvent,
    db: &Arc<Database>,
    config_manager: &Arc<ConfigManager>,
    transport: &PushTransport,
) {
    let plan = match load_delivery_plan(db, &event).await {
        Ok(Some(plan)) => plan,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%error, chat_id = event.chat_id, "failed to load push notification target");
            return;
        }
    };

    let snapshot = config_manager.current_blocking();
    let agent_name = snapshot.config.agent_display_name(&plan.chat.agent_id);
    let preview_payload = PushPayload::notification(
        event.kind,
        &plan.chat.agent_id,
        &agent_name,
        &plan.message.content,
        true,
        event.chat_id,
    );
    let plain_payload = PushPayload::notification(
        event.kind,
        &plan.chat.agent_id,
        &agent_name,
        &plan.message.content,
        false,
        event.chat_id,
    );

    let deliveries = plan.subscriptions.into_iter().map(|subscription| {
        let payload = if subscription.settings.show_preview {
            &preview_payload
        } else {
            &plain_payload
        };
        deliver_to_subscription(db, transport, &plan.keys, subscription, payload)
    });
    join_all(deliveries).await;
}

/// Sends one payload to one subscription under the global concurrency limit
/// and applies the subscription retention policy for the delivery result.
pub(super) async fn deliver_to_subscription(
    db: &Arc<Database>,
    transport: &PushTransport,
    keys: &VapidKeys,
    subscription: PushSubscription,
    payload: &PushPayload,
) -> Result<PushDelivery, PushSendError> {
    let subscription_id = subscription.settings.id.clone();
    let permit = transport
        .semaphore
        .clone()
        .acquire_owned()
        .await
        .expect("push semaphore is never closed");
    let result = match tokio::time::timeout(
        SEND_TIMEOUT,
        transport.sender.send(keys, &subscription, payload),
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use egopulse_core::config::ConfigManager;
    use egopulse_core::conversation::{
        BroadcastEventBus, NotificationEvent, NotificationEventBus, NotificationKind,
    };
    use egopulse_core::test_support::test_config;
    use egopulse_storage::storage::{
        Database, MessageKind, PushSubscriptionSettingsPatch, StoredMessage,
    };
    use egopulse_storage::test_support::open_database;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::web::push::PushTransport;
    use crate::web::push::sender::{PushSender, generate_vapid_keys};

    struct Fixture {
        _dir: tempfile::TempDir,
        db: Arc<Database>,
        config_manager: Arc<ConfigManager>,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let config = test_config(dir.path().to_str().expect("utf8"));
            let db = Arc::new(open_database(&dir.path().join("egopulse.db")).expect("db"));
            let config_manager = Arc::new(ConfigManager::new(config, None));
            Self {
                _dir: dir,
                db,
                config_manager,
            }
        }

        fn seed_vapid(&self) {
            self.db
                .ensure_vapid_keys(generate_vapid_keys)
                .expect("keys");
        }

        fn seed_chat(&self, channel: &str, content: &str) -> (i64, String) {
            let chat_id = self
                .db
                .resolve_or_create_chat_id(
                    channel,
                    &format!("{channel}:test-session"),
                    "web",
                    "default",
                )
                .expect("chat");
            let message =
                StoredMessage::assistant(chat_id, "default".to_string(), content.to_string());
            let message_id = message.id.clone();
            self.db.store_message_only(&message).expect("message");
            (chat_id, message_id)
        }

        fn seed_subscription(&self, name: &str) -> String {
            self.db
                .register_push_subscription(
                    &format!("https://push.example/{name}"),
                    "p256dh",
                    "auth",
                    "agent",
                )
                .expect("subscription")
                .id
        }

        async fn process(&self, event: NotificationEvent, transport: &PushTransport) {
            process_event(event, &self.db, &self.config_manager, transport).await;
        }
    }

    fn event(
        kind: NotificationKind,
        scope: ConversationScope,
        chat_id: i64,
        message_id: &str,
    ) -> NotificationEvent {
        NotificationEvent {
            kind,
            scope,
            chat_id,
            message_id: message_id.to_string(),
        }
    }

    type Outcome = fn() -> Result<PushDelivery, PushSendError>;

    struct RecordingSender {
        outcomes: HashMap<String, Outcome>,
        attempts: Mutex<Vec<(String, PushPayload)>>,
        started: Option<mpsc::UnboundedSender<String>>,
    }

    impl RecordingSender {
        fn new(outcomes: Vec<(&str, Outcome)>) -> Arc<Self> {
            Self::build(outcomes, None)
        }

        fn with_started(
            outcomes: Vec<(&str, Outcome)>,
        ) -> (Arc<Self>, mpsc::UnboundedReceiver<String>) {
            let (started, receiver) = mpsc::unbounded_channel();
            (Self::build(outcomes, Some(started)), receiver)
        }

        fn build(
            outcomes: Vec<(&str, Outcome)>,
            started: Option<mpsc::UnboundedSender<String>>,
        ) -> Arc<Self> {
            Arc::new(Self {
                outcomes: outcomes
                    .into_iter()
                    .map(|(id, outcome)| (id.to_string(), outcome))
                    .collect(),
                attempts: Mutex::new(Vec::new()),
                started,
            })
        }

        fn attempts(&self) -> Vec<(String, PushPayload)> {
            self.attempts.lock().expect("attempts").clone()
        }
    }

    #[async_trait]
    impl PushSender for RecordingSender {
        async fn send(
            &self,
            _keys: &VapidKeys,
            subscription: &PushSubscription,
            payload: &PushPayload,
        ) -> Result<PushDelivery, PushSendError> {
            let id = subscription.settings.id.clone();
            self.attempts
                .lock()
                .expect("attempts")
                .push((id.clone(), payload.clone()));
            if let Some(started) = &self.started {
                let _ = started.send(id.clone());
            }
            self.outcomes
                .get(&id)
                .map_or(Ok(PushDelivery::Sent), |outcome| outcome())
        }
    }

    async fn recv_with_timeout<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> T {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("message before timeout")
            .expect("channel open")
    }

    #[tokio::test]
    async fn secret_scope_event_is_dropped_without_delivery() {
        // Arrange
        let fx = Fixture::new();
        fx.seed_vapid();
        fx.seed_subscription("secret");
        let (chat_id, message_id) = fx.seed_chat("web", "hello");
        let sender = RecordingSender::new(vec![]);
        let transport = PushTransport::new(sender.clone());

        // Act
        fx.process(
            event(
                NotificationKind::TurnCompleted,
                ConversationScope::Secret,
                chat_id,
                &message_id,
            ),
            &transport,
        )
        .await;

        // Assert
        assert!(sender.attempts().is_empty());
    }

    #[tokio::test]
    async fn non_web_channel_event_is_dropped() {
        // Arrange
        let fx = Fixture::new();
        fx.seed_vapid();
        fx.seed_subscription("discord");
        let (chat_id, message_id) = fx.seed_chat("discord", "hello");
        let sender = RecordingSender::new(vec![]);
        let transport = PushTransport::new(sender.clone());

        // Act
        fx.process(
            event(
                NotificationKind::TurnCompleted,
                ConversationScope::Normal,
                chat_id,
                &message_id,
            ),
            &transport,
        )
        .await;

        // Assert
        assert!(sender.attempts().is_empty());
    }

    #[tokio::test]
    async fn disabled_kind_is_not_delivered_while_enabled_kind_is() {
        // Arrange
        let fx = Fixture::new();
        fx.seed_vapid();
        let id = fx.seed_subscription("filter");
        fx.db
            .update_push_subscription_settings(
                &id,
                PushSubscriptionSettingsPatch {
                    notify_turn_failed: Some(false),
                    ..Default::default()
                },
            )
            .expect("settings");
        let (chat_id, message_id) = fx.seed_chat("web", "hello");
        let sender = RecordingSender::new(vec![]);
        let transport = PushTransport::new(sender.clone());

        // Act
        fx.process(
            event(
                NotificationKind::TurnFailed,
                ConversationScope::Normal,
                chat_id,
                &message_id,
            ),
            &transport,
        )
        .await;
        let after_failed = sender.attempts().len();
        fx.process(
            event(
                NotificationKind::TurnCompleted,
                ConversationScope::Normal,
                chat_id,
                &message_id,
            ),
            &transport,
        )
        .await;

        // Assert
        assert_eq!(after_failed, 0);
        assert_eq!(sender.attempts().len(), 1);
    }

    #[tokio::test]
    async fn preview_setting_controls_body() {
        // Arrange
        let fx = Fixture::new();
        fx.seed_vapid();
        let plain_id = fx.seed_subscription("plain");
        let preview_id = fx.seed_subscription("preview");
        fx.db
            .update_push_subscription_settings(
                &preview_id,
                PushSubscriptionSettingsPatch {
                    show_preview: Some(true),
                    ..Default::default()
                },
            )
            .expect("settings");
        let (chat_id, message_id) = fx.seed_chat("web", "first line\n second  line");
        let sender = RecordingSender::new(vec![]);
        let transport = PushTransport::new(sender.clone());

        // Act
        fx.process(
            event(
                NotificationKind::TurnCompleted,
                ConversationScope::Normal,
                chat_id,
                &message_id,
            ),
            &transport,
        )
        .await;

        // Assert
        let attempts = sender.attempts();
        assert_eq!(attempts.len(), 2);
        let plain = attempts
            .iter()
            .find(|(id, _)| id == &plain_id)
            .expect("plain")
            .1
            .clone();
        let preview = attempts
            .iter()
            .find(|(id, _)| id == &preview_id)
            .expect("preview")
            .1
            .clone();
        assert_eq!(plain.title, "Default Agent");
        assert_eq!(plain.body, "新しい応答があります");
        assert_eq!(plain.tag, format!("chat-{chat_id}"));
        assert_eq!(plain.path, format!("/agents/default/chat/s/chat:{chat_id}"));
        assert_eq!(plain.chat_id, Some(chat_id));
        assert_eq!(preview.body, "first line second line");
    }

    #[tokio::test]
    async fn failure_preview_uses_public_failure_message_content() {
        // Arrange
        let fx = Fixture::new();
        fx.seed_vapid();
        let preview_id = fx.seed_subscription("failure-preview");
        fx.db
            .update_push_subscription_settings(
                &preview_id,
                PushSubscriptionSettingsPatch {
                    show_preview: Some(true),
                    ..Default::default()
                },
            )
            .expect("settings");
        let failure_chat = fx
            .db
            .resolve_or_create_chat_id("web", "web:failure-session", "web", "default")
            .expect("chat");
        let mut failure_message = StoredMessage::assistant(
            failure_chat,
            "default".to_string(),
            "公開エラーです".to_string(),
        );
        failure_message.message_kind = MessageKind::TurnFailure;
        let failure_message_id = failure_message.id.clone();
        fx.db
            .store_message_only(&failure_message)
            .expect("failure message");
        let sender = RecordingSender::new(vec![]);
        let transport = PushTransport::new(sender.clone());

        // Act
        fx.process(
            event(
                NotificationKind::TurnFailed,
                ConversationScope::Normal,
                failure_chat,
                &failure_message_id,
            ),
            &transport,
        )
        .await;

        // Assert
        let attempt = sender.attempts().into_iter().next().expect("attempt").1;
        assert_eq!(attempt.title, "Default Agent — 失敗");
        assert_eq!(attempt.body, "公開エラーです");
    }

    #[tokio::test]
    async fn gone_response_keeps_subscription_updated_during_send() {
        // Arrange
        struct UpdatingGoneSender {
            db: Arc<Database>,
        }
        #[async_trait]
        impl PushSender for UpdatingGoneSender {
            async fn send(
                &self,
                _keys: &VapidKeys,
                subscription: &PushSubscription,
                _payload: &PushPayload,
            ) -> Result<PushDelivery, PushSendError> {
                self.db
                    .sync_push_subscription(
                        &subscription.settings.id,
                        "https://push.example/new",
                        "new-key",
                        "new-auth",
                    )
                    .expect("sync endpoint");
                Ok(PushDelivery::Gone)
            }
        }
        let fx = Fixture::new();
        fx.seed_vapid();
        let id = fx.seed_subscription("old");
        let (chat_id, message_id) = fx.seed_chat("web", "hello");
        let transport = PushTransport::new(Arc::new(UpdatingGoneSender {
            db: Arc::clone(&fx.db),
        }));

        // Act
        fx.process(
            event(
                NotificationKind::TurnCompleted,
                ConversationScope::Normal,
                chat_id,
                &message_id,
            ),
            &transport,
        )
        .await;

        // Assert
        let stored = fx
            .db
            .get_push_subscription(&id)
            .expect("get")
            .expect("subscription kept");
        assert_eq!(stored.endpoint, "https://push.example/new");
    }

    #[tokio::test]
    async fn gone_result_deletes_only_the_gone_subscription_and_other_results_preserve() {
        // Arrange
        let fx = Fixture::new();
        fx.seed_vapid();
        let gone_id = fx.seed_subscription("gone");
        let auth_id = fx.seed_subscription("auth");
        let failed_id = fx.seed_subscription("failed");
        let sent_id = fx.seed_subscription("sent");
        let (chat_id, message_id) = fx.seed_chat("web", "hello");
        let sender = RecordingSender::new(vec![
            (gone_id.as_str(), || Ok(PushDelivery::Gone)),
            (auth_id.as_str(), || Err(PushSendError::AuthRejected(401))),
            (failed_id.as_str(), || Err(PushSendError::HttpStatus(500))),
        ]);
        let transport = PushTransport::new(sender.clone());

        // Act
        fx.process(
            event(
                NotificationKind::TurnCompleted,
                ConversationScope::Normal,
                chat_id,
                &message_id,
            ),
            &transport,
        )
        .await;

        // Assert
        assert_eq!(sender.attempts().len(), 4);
        assert!(
            fx.db
                .get_push_subscription(&gone_id)
                .expect("get gone")
                .is_none()
        );
        for kept_id in [&auth_id, &failed_id, &sent_id] {
            assert!(
                fx.db
                    .get_push_subscription(kept_id)
                    .expect("get kept")
                    .is_some(),
                "{kept_id} must be preserved"
            );
        }
    }

    #[tokio::test]
    async fn event_without_vapid_keys_is_not_sent() {
        // Arrange
        let fx = Fixture::new();
        fx.seed_subscription("no-keys");
        let (chat_id, message_id) = fx.seed_chat("web", "hello");
        let sender = RecordingSender::new(vec![]);
        let transport = PushTransport::new(sender.clone());

        // Act
        fx.process(
            event(
                NotificationKind::TurnCompleted,
                ConversationScope::Normal,
                chat_id,
                &message_id,
            ),
            &transport,
        )
        .await;

        // Assert
        assert!(sender.attempts().is_empty());
    }

    struct GatedSender {
        active: AtomicUsize,
        max_active: AtomicUsize,
        started: mpsc::UnboundedSender<()>,
        gate: Arc<tokio::sync::Semaphore>,
    }

    #[async_trait]
    impl PushSender for GatedSender {
        async fn send(
            &self,
            _keys: &VapidKeys,
            _subscription: &PushSubscription,
            _payload: &PushPayload,
        ) -> Result<PushDelivery, PushSendError> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            let _ = self.started.send(());
            let permit = self.gate.clone().acquire_owned().await.expect("gate");
            drop(permit);
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(PushDelivery::Sent)
        }
    }

    #[tokio::test]
    async fn concurrent_sends_are_capped_at_eight() {
        // Arrange
        let fx = Fixture::new();
        fx.seed_vapid();
        for index in 0..12 {
            fx.seed_subscription(&format!("sub-{index}"));
        }
        let (chat_id, message_id) = fx.seed_chat("web", "hello");
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let gated = Arc::new(GatedSender {
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            started: started_tx,
            gate: Arc::new(tokio::sync::Semaphore::new(0)),
        });
        let transport = PushTransport::new(gated.clone());
        let task = tokio::spawn(async move {
            fx.process(
                event(
                    NotificationKind::TurnCompleted,
                    ConversationScope::Normal,
                    chat_id,
                    &message_id,
                ),
                &transport,
            )
            .await;
        });

        // Act: the first wave must fill exactly eight slots.
        for _ in 0..8 {
            recv_with_timeout(&mut started_rx).await;
        }
        for _ in 0..4 {
            gated.gate.add_permits(1);
            recv_with_timeout(&mut started_rx).await;
        }
        gated.gate.add_permits(8);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("task finished")
            .expect("task joined");

        // Assert
        assert_eq!(gated.max_active.load(Ordering::SeqCst), 8);
        assert!(started_rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn send_timeout_is_classified_as_failure_after_ten_seconds() {
        // Arrange
        let fx = Fixture::new();
        struct PendingSender;
        #[async_trait]
        impl PushSender for PendingSender {
            async fn send(
                &self,
                _keys: &VapidKeys,
                _subscription: &PushSubscription,
                _payload: &PushPayload,
            ) -> Result<PushDelivery, PushSendError> {
                std::future::pending::<()>().await;
                unreachable!()
            }
        }
        let transport = PushTransport::new(Arc::new(PendingSender));
        let subscription = PushSubscription {
            endpoint: "https://push.example/timeout".to_string(),
            p256dh: "key".to_string(),
            auth: "auth".to_string(),
            settings: egopulse_storage::storage::PushSubscriptionSettings {
                id: "timeout".to_string(),
                notify_turn_completed: true,
                notify_turn_failed: true,
                notify_pulse: true,
                show_preview: false,
            },
        };
        let keys = VapidKeys {
            public_key: "public".to_string(),
            private_key: "private".to_string(),
        };
        let payload = PushPayload::test_notification();
        let start = tokio::time::Instant::now();

        // Act
        let result =
            deliver_to_subscription(&fx.db, &transport, &keys, subscription, &payload).await;

        // Assert
        assert!(matches!(result, Err(PushSendError::Timeout)));
        assert_eq!(start.elapsed(), SEND_TIMEOUT);
    }

    #[tokio::test]
    async fn lagged_bus_events_are_skipped_and_later_events_continue() {
        // Arrange
        let fx = Fixture::new();
        fx.seed_vapid();
        let id = fx.seed_subscription("lag");
        let (chat_id, message_id) = fx.seed_chat("web", "hello");
        let bus: NotificationEventBus = BroadcastEventBus::new(2);
        let receiver = bus.subscribe();
        for _ in 0..3 {
            bus.publish(event(
                NotificationKind::TurnCompleted,
                ConversationScope::Secret,
                999,
                "ignored",
            ));
        }
        let (sender, mut started) = RecordingSender::with_started(vec![]);
        let token = CancellationToken::new();
        let dispatcher = spawn_dispatcher(
            Arc::clone(&fx.db),
            Arc::clone(&fx.config_manager),
            PushTransport::new(sender.clone()),
            receiver,
            token.clone(),
        );

        // Act
        bus.publish(event(
            NotificationKind::TurnCompleted,
            ConversationScope::Normal,
            chat_id,
            &message_id,
        ));
        let started_id = recv_with_timeout(&mut started).await;
        token.cancel();
        tokio::time::timeout(Duration::from_secs(5), dispatcher)
            .await
            .expect("dispatcher stopped")
            .expect("dispatcher joined");

        // Assert
        assert_eq!(started_id, id);
        assert_eq!(sender.attempts().len(), 1);
    }

    #[tokio::test]
    async fn cancellation_drops_inflight_delivery() {
        // Arrange
        struct DropSignal(mpsc::UnboundedSender<()>);
        impl Drop for DropSignal {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        struct PendingWithDrop {
            started: mpsc::UnboundedSender<()>,
            dropped: mpsc::UnboundedSender<()>,
        }
        #[async_trait]
        impl PushSender for PendingWithDrop {
            async fn send(
                &self,
                _keys: &VapidKeys,
                _subscription: &PushSubscription,
                _payload: &PushPayload,
            ) -> Result<PushDelivery, PushSendError> {
                let _ = self.started.send(());
                let _guard = DropSignal(self.dropped.clone());
                std::future::pending::<()>().await;
                unreachable!()
            }
        }
        let fx = Fixture::new();
        fx.seed_vapid();
        fx.seed_subscription("cancel");
        let (chat_id, message_id) = fx.seed_chat("web", "hello");
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let (dropped_tx, mut dropped_rx) = mpsc::unbounded_channel();
        let sender = Arc::new(PendingWithDrop {
            started: started_tx,
            dropped: dropped_tx,
        });
        let bus: NotificationEventBus = BroadcastEventBus::new(8);
        let receiver = bus.subscribe();
        let token = CancellationToken::new();
        let dispatcher = spawn_dispatcher(
            Arc::clone(&fx.db),
            Arc::clone(&fx.config_manager),
            PushTransport::new(sender),
            receiver,
            token.clone(),
        );

        // Act
        bus.publish(event(
            NotificationKind::TurnCompleted,
            ConversationScope::Normal,
            chat_id,
            &message_id,
        ));
        recv_with_timeout(&mut started_rx).await;
        token.cancel();

        // Assert
        tokio::time::timeout(Duration::from_secs(5), dropped_rx.recv())
            .await
            .expect("drop signal before timeout")
            .expect("drop channel open");
        tokio::time::timeout(Duration::from_secs(5), dispatcher)
            .await
            .expect("dispatcher stopped")
            .expect("dispatcher joined");
    }
}
