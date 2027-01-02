//! チャネル実装群。
//!
//! ローカル TUI と、feature 有効時の Discord / Telegram アダプターを提供し、
//! 各入力面を共通の agent runtime に接続する。

use std::collections::HashMap;
use std::sync::Arc;

use egopulse_core::ports::channel::{ChannelAdapter, ChannelDirectory};

#[cfg(any(feature = "channel-discord", feature = "channel-telegram"))]
pub mod bot_chain;
#[cfg(feature = "channel-discord")]
pub mod discord;
#[cfg(any(feature = "channel-discord", feature = "channel-telegram"))]
mod http_retry;
pub mod media;
#[cfg(feature = "channel-telegram")]
pub mod telegram;
pub mod tui;
pub mod voice;
pub mod web;

/// Runs the local TUI as a client of the shared runtime.
pub async fn run_tui(
    socket_path: std::path::PathBuf,
    session: Option<&str>,
) -> Result<(), egopulse_core::error::EgoPulseError> {
    tui::run(socket_path, session).await
}

/// Registry of active channel adapters keyed by name.
#[derive(Default)]
pub struct ChannelRegistry {
    adapters: HashMap<String, Arc<dyn ChannelAdapter>>,
}

impl ChannelRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a channel adapter by name.
    pub fn register(&mut self, adapter: Arc<dyn ChannelAdapter>) {
        self.adapters.insert(adapter.name().to_string(), adapter);
    }

    /// Look up an adapter by its channel name.
    pub fn get(&self, name: &str) -> Option<&Arc<dyn ChannelAdapter>> {
        self.adapters.get(name)
    }

    /// Returns registered channel names.
    pub fn names(&self) -> Vec<&str> {
        self.adapters.keys().map(String::as_str).collect()
    }
}

impl ChannelDirectory for ChannelRegistry {
    fn get(&self, name: &str) -> Option<Arc<dyn ChannelAdapter>> {
        ChannelRegistry::get(self, name).cloned()
    }

    fn names(&self) -> Vec<String> {
        ChannelRegistry::names(self)
            .into_iter()
            .map(str::to_owned)
            .collect()
    }
}
