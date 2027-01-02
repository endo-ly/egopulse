//! Bounded cache of constructed LLM providers.
//!
//! Providers are keyed by their effective request identity: the resolved
//! configuration revision plus the rendered headers. Conversations therefore
//! get their own provider, which makes the cache grow with the number of
//! active conversations. The HTTP connection pool is shared between providers,
//! so the cap bounds bookkeeping rather than sockets.

use std::sync::Arc;

use super::LlmProvider;
use crate::lru::LruCache;

/// Providers kept alive at once.
const PROVIDER_CACHE_CAP: usize = 128;

/// Bounded cache that evicts its least recently used provider when full.
pub struct ProviderCache {
    entries: LruCache<u64, Arc<dyn LlmProvider>>,
}

impl Default for ProviderCache {
    fn default() -> Self {
        Self::new(PROVIDER_CACHE_CAP)
    }
}

impl ProviderCache {
    fn new(cap: usize) -> Self {
        Self {
            entries: LruCache::new(cap),
        }
    }

    pub(crate) fn get(&mut self, key: u64) -> Option<Arc<dyn LlmProvider>> {
        self.entries.get(&key).cloned()
    }

    pub(crate) fn insert(&mut self, key: u64, provider: Arc<dyn LlmProvider>) {
        if self.entries.insert(key, provider).is_some() {
            tracing::debug!(providers = self.len(), "evicted cached llm provider");
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::ProviderCache;

    struct NullProvider {
        name: &'static str,
    }

    #[async_trait::async_trait]
    impl crate::llm::LlmProvider for NullProvider {
        fn provider_name(&self) -> &str {
            self.name
        }

        fn model_name(&self) -> &str {
            self.name
        }

        async fn send_message(
            &self,
            _system: &str,
            _messages: Arc<Vec<egopulse_core::messages::Message>>,
            _tools: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
        ) -> Result<crate::llm::MessagesResponse, egopulse_core::error::LlmError> {
            Err(egopulse_core::error::LlmError::InvalidResponse(
                "null".to_string(),
            ))
        }

        async fn send_message_streaming(
            &self,
            _system: &str,
            _messages: Arc<Vec<egopulse_core::messages::Message>>,
            _tools: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
            _on_delta: &(dyn Fn(String) + Send + Sync),
        ) -> Result<crate::llm::MessagesResponse, egopulse_core::error::LlmError> {
            Err(egopulse_core::error::LlmError::InvalidResponse(
                "null".to_string(),
            ))
        }
    }

    fn provider(name: &'static str) -> Arc<dyn crate::llm::LlmProvider> {
        Arc::new(NullProvider { name })
    }

    #[test]
    fn returns_the_provider_inserted_for_a_key() {
        // Arrange
        let mut cache = ProviderCache::new(2);

        // Act
        cache.insert(7, provider("seven"));

        // Assert
        assert_eq!(cache.get(7).expect("cached").provider_name(), "seven");
        assert!(cache.get(8).is_none());
    }

    #[test]
    fn drops_the_least_recently_used_provider_when_full() {
        // Arrange
        let mut cache = ProviderCache::new(2);
        cache.insert(1, provider("one"));
        cache.insert(2, provider("two"));
        assert!(cache.get(1).is_some());

        // Act
        cache.insert(3, provider("three"));

        // Assert: the accessed provider survives while the untouched one is evicted.
        assert_eq!(cache.len(), 2);
        assert!(cache.get(1).is_some());
        assert!(cache.get(2).is_none());
        assert!(cache.get(3).is_some());
    }

    #[test]
    fn default_cache_retains_providers() {
        // Arrange
        let mut cache = ProviderCache::default();

        // Act
        cache.insert(1, provider("one"));

        // Assert
        assert_eq!(cache.len(), 1);
        assert!(cache.get(1).is_some());
    }

    #[test]
    fn replacing_an_existing_key_keeps_it_once() {
        // Arrange
        let mut cache = ProviderCache::new(2);
        cache.insert(1, provider("old"));

        // Act
        cache.insert(1, provider("new"));

        // Assert
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(1).expect("cached").provider_name(), "new");
    }
}
