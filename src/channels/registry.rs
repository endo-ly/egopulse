//! チャネルアダプターの登録。

use std::collections::HashMap;
use std::sync::Arc;

use crate::ports::channel::ChannelAdapter;

/// Registry of active channel adapters keyed by name.
#[derive(Default)]
pub(crate) struct ChannelRegistry {
    adapters: HashMap<String, Arc<dyn ChannelAdapter>>,
}

impl ChannelRegistry {
    /// Create an empty registry.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Register a channel adapter by name.
    pub(crate) fn register(&mut self, adapter: Arc<dyn ChannelAdapter>) {
        self.adapters.insert(adapter.name().to_string(), adapter);
    }

    /// Look up an adapter by its channel name.
    pub(crate) fn get(&self, name: &str) -> Option<&Arc<dyn ChannelAdapter>> {
        self.adapters.get(name)
    }

    /// Returns registered channel names.
    pub(crate) fn names(&self) -> Vec<&str> {
        self.adapters.keys().map(String::as_str).collect()
    }
}
