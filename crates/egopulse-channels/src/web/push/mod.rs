//! Web Push subscription API and notification dispatcher.

mod api;
mod dispatcher;
mod payload;
mod sender;

use std::sync::Arc;

use egopulse_core::config::ConfigManager;
use egopulse_core::conversation::NotificationEvent;
use egopulse_storage::storage::Database;
use tokio::sync::Semaphore;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use self::sender::{HttpPushSender, PushSender};

pub(super) fn router() -> axum::Router<crate::web::WebState> {
    api::router()
}

pub(super) fn spawn_dispatcher(
    db: Arc<Database>,
    config_manager: Arc<ConfigManager>,
    transport: PushTransport,
    receiver: broadcast::Receiver<NotificationEvent>,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    dispatcher::PushDispatcher::new(db, config_manager, transport, receiver).spawn(shutdown)
}

const MAX_CONCURRENT_SENDS: usize = 8;

/// Shared push transport so the dispatcher and test endpoint obey one global
/// concurrency limit and use the same sender implementation.
#[derive(Clone)]
pub(super) struct PushTransport {
    sender: Arc<dyn PushSender>,
    semaphore: Arc<Semaphore>,
}

impl PushTransport {
    fn new(sender: Arc<dyn PushSender>) -> Self {
        Self {
            sender,
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_SENDS)),
        }
    }

    pub(super) fn http() -> Result<Self, reqwest::Error> {
        Ok(Self::new(Arc::new(HttpPushSender::new()?)))
    }
}

#[cfg(test)]
pub(super) fn test_transport() -> PushTransport {
    PushTransport::new(Arc::new(
        HttpPushSender::new().expect("test HTTP push client"),
    ))
}
