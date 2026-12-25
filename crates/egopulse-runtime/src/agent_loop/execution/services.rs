//! Service boundary for Turn execution: narrows [`TurnContext`] to the fields a [`TurnExecutor`]
//! actually needs.
//!
//! All Turn execution paths (Agent loop, Prompt builder, Compaction, Tool
//! phase, Session persistence) receive `&TurnServices` instead of `&TurnContext`,
//! keeping scheduler, channel dispatch, and runtime observability outside the
//! execution boundary.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::llm::LlmProvider;
use crate::tools::ToolRegistry;
use egopulse_core::config::{Config, ConfigManager, ResolvedLlmConfig};
use egopulse_core::conversation::{ConversationEventBus, ConversationScope, NotificationEventBus};
use egopulse_core::error::EgoPulseError;
use egopulse_core::skills::SkillManager;
use egopulse_storage::memory::MemoryLoader;
use egopulse_storage::storage::Database;
use egopulse_storage::storage::ScopedStorage;

/// Narrow service bundle for Turn execution.
///
/// Constructed once per Turn by the caller from its dependency context.
/// Holds only the services that participate in model/tool loop execution.
/// Scheduler queues and chain tracking (`TurnScheduler`, `TurnTracker`),
/// channel dispatch, active-turn bookkeeping, and runtime observability stay
/// on the caller side.
pub struct TurnServices {
    pub db: Arc<Database>,
    pub secret_db: Option<Arc<Database>>,
    pub config_manager: Arc<ConfigManager>,
    pub config_path: Option<PathBuf>,
    pub llm_override: Option<Arc<dyn LlmProvider>>,
    pub llm_cache: Arc<Mutex<crate::llm::ProviderCache>>,
    pub tools: Arc<ToolRegistry>,
    pub skills: Arc<SkillManager>,
    pub soul_agents: Arc<crate::agent_loop::prompt::SoulAgentsLoader>,
    pub memory_loader: Arc<MemoryLoader>,
    pub assets: Arc<egopulse_core::assets::AssetStore>,
    pub usage_calibrator: Arc<crate::llm::calibration::UsageCalibrator>,
    pub conversation_events: Arc<ConversationEventBus>,
    pub notification_events: Arc<NotificationEventBus>,
}

impl TurnServices {
    /// Returns an owned handle to the appropriate database for `scope`.
    ///
    /// # Panics
    ///
    /// Panics if `scope` is `Secret` but `secret_db` was not initialized.
    pub(crate) fn db_for(&self, scope: ConversationScope) -> Arc<Database> {
        match scope {
            ConversationScope::Normal => Arc::clone(&self.db),
            ConversationScope::Secret => Arc::clone(
                self.secret_db
                    .as_ref()
                    .expect("secret db required but not initialized"),
            ),
        }
    }

    /// Returns the current validated [`Config`] snapshot.
    pub(crate) fn current_config(&self) -> Arc<Config> {
        Arc::new(self.config_manager.current_blocking().config.clone())
    }

    /// Resolves storage endpoints (database + archive root) for a scope.
    ///
    /// # Panics
    ///
    /// Panics if `scope` is `Secret` but `secret_db` was not initialized.
    pub(crate) fn storage_for(&self, scope: ConversationScope) -> ScopedStorage {
        let snapshot = self.config_manager.current_blocking();
        let config = &snapshot.config;
        let db = self.db_for(scope);
        match scope {
            ConversationScope::Normal => ScopedStorage {
                db,
                archive_root: config.groups_dir(),
            },
            ConversationScope::Secret => ScopedStorage {
                db,
                archive_root: config.runtime_dir().join("secret_groups"),
            },
        }
    }

    /// Returns the LLM provider using the provided immutable Config snapshot.
    ///
    /// Callers inside a Turn should use this so the entire Turn runs against a
    /// single fixed Config generation.
    ///
    /// # Errors
    ///
    /// Returns [`EgoPulseError`] when resolving the agent/channel provider for
    /// `context` fails, or when constructing the cached provider for the
    /// resolved configuration fails.
    pub(crate) fn llm_for_context_with_snapshot(
        &self,
        context: &egopulse_core::conversation::SurfaceContext,
        snapshot: &egopulse_core::config::manager::ConfigSnapshot,
    ) -> Result<Arc<dyn LlmProvider>, EgoPulseError> {
        if let Some(provider) = self.llm_override.clone() {
            return Ok(provider);
        }

        let agent_id = egopulse_core::config::AgentId::new(&context.agent_id);
        let resolved = snapshot
            .config
            .resolve_llm_for_agent_channel(&agent_id, &context.channel)?;
        let headers = self.header_context_for_surface(&resolved, context)?;
        self.cached_provider(&resolved, snapshot.revision, headers.as_ref())
    }

    /// Builds the request scope of a conversation on this installation.
    ///
    /// Returns `None` when `resolved` has no generated header, so a
    /// configuration that does not use this feature never reads the
    /// installation identity.
    ///
    /// # Errors
    ///
    /// Returns [`EgoPulseError`] when the installation identity cannot be read.
    pub(crate) fn header_context_for_surface(
        &self,
        resolved: &ResolvedLlmConfig,
        context: &egopulse_core::conversation::SurfaceContext,
    ) -> Result<Option<crate::llm::HeaderContext>, EgoPulseError> {
        if !resolved.has_generated_headers() {
            return Ok(None);
        }
        let installation_id = self.db.installation_id()?;
        let session_key = context.session_key();
        let override_value = match context.scope {
            ConversationScope::Normal => self
                .db
                .upstream_session_id(&context.channel, &session_key)?,
            ConversationScope::Secret => match self.secret_db.as_ref() {
                Some(db) => db.upstream_session_id(&context.channel, &session_key)?,
                None => None,
            },
        };
        Ok(Some(crate::llm::HeaderContext::for_surface_with_override(
            installation_id,
            context,
            override_value.as_deref(),
        )))
    }

    /// Moves one conversation to a fresh upstream session identity.
    ///
    /// The provider session header is only a routing and prompt-cache hint, so
    /// the conversation keeps its history, session key, and tool state. The
    /// override applies only to generated headers.
    ///
    /// # Errors
    /// Returns [`EgoPulseError`] when the provider configuration cannot be
    /// resolved or the override cannot be persisted.
    pub(crate) async fn rotate_upstream_session(
        &self,
        context: &egopulse_core::conversation::SurfaceContext,
        chat_id: i64,
        snapshot: &egopulse_core::config::manager::ConfigSnapshot,
    ) -> Result<(), EgoPulseError> {
        let agent_id = egopulse_core::config::AgentId::new(&context.agent_id);
        let resolved = snapshot
            .config
            .resolve_llm_for_agent_channel(&agent_id, &context.channel)?;
        if !resolved.has_generated_headers() {
            return Ok(());
        }

        let new_session_id = uuid::Uuid::new_v4().to_string();
        let db = self.db_for(context.scope);
        let stored_session_id = new_session_id.clone();
        egopulse_storage::storage::call_blocking(db, move |db| {
            db.set_upstream_session_id(chat_id, &stored_session_id)
        })
        .await?;

        tracing::warn!(
            agent_id = %context.agent_id,
            channel = %context.channel,
            chat_id,
            session = %context.surface_thread,
            new_session_id = %new_session_id,
            "rotated upstream session after malformed tool calls"
        );
        Ok(())
    }

    /// Builds the request scope of an agent for work without a conversation.
    ///
    /// Returns `None` when `resolved` has no generated header.
    ///
    /// # Errors
    ///
    /// Returns [`EgoPulseError`] when the installation identity cannot be read.
    pub(crate) fn header_context_for_agent(
        &self,
        resolved: &ResolvedLlmConfig,
        agent_id: &str,
    ) -> Result<Option<crate::llm::HeaderContext>, EgoPulseError> {
        if !resolved.has_generated_headers() {
            return Ok(None);
        }
        let installation_id = self.db.installation_id()?;
        Ok(Some(crate::llm::HeaderContext::for_agent(
            installation_id,
            agent_id,
        )))
    }

    pub(crate) fn cached_provider(
        &self,
        resolved: &ResolvedLlmConfig,
        config_revision: u64,
        headers: Option<&crate::llm::HeaderContext>,
    ) -> Result<Arc<dyn LlmProvider>, EgoPulseError> {
        let rendered;
        let provider_config = match headers {
            Some(headers) => {
                rendered = crate::llm::rendered_config(resolved, headers);
                &rendered
            }
            None => resolved,
        };
        let key = provider_config.cache_key_with_revision(config_revision);
        let mut cache = self.llm_cache.lock().expect("llm_cache lock");
        if let Some(provider) = cache.get(key) {
            return Ok(provider);
        }
        let provider: Arc<dyn LlmProvider> =
            Arc::from(crate::llm::create_provider_rendered(provider_config)?);
        cache.insert(key, Arc::clone(&provider));
        Ok(provider)
    }
}

#[cfg(test)]
mod tests {
    use egopulse_core::config::ProviderHeaderValue;
    use egopulse_core::test_support::{cli_context, llm_config, test_config};
    use rusqlite::OptionalExtension;

    use super::*;
    use crate::llm::{HeaderContext, rendered_config};
    use crate::test_support::{build_state_with_config, build_state_with_provider};

    const BASE_URL: &str = "https://api.openai.com/v1";

    fn services(state_root: &tempfile::TempDir) -> TurnServices {
        let config = test_config(state_root.path().to_str().expect("utf8 path"));
        build_state_with_config(config, None, None, None, None).turn_services()
    }

    fn plain_config() -> ResolvedLlmConfig {
        llm_config("openai", "gpt-4o", BASE_URL, Some("sk-test"))
    }

    fn config_with_generated_header() -> ResolvedLlmConfig {
        let mut config = plain_config();
        config
            .headers
            .insert("x-session".to_string(), ProviderHeaderValue::Generated);
        config
    }

    fn cached_providers(services: &TurnServices) -> usize {
        services.llm_cache.lock().expect("llm_cache lock").len()
    }

    #[tokio::test]
    async fn conversation_reuses_its_cached_provider() {
        // Arrange
        let root = tempfile::tempdir().expect("tempdir");
        let services = services(&root);
        let context = cli_context("cache-test");
        let snapshot = services.config_manager.current_blocking();

        // Act
        let first = services.llm_for_context_with_snapshot(&context, &snapshot);
        let second = services.llm_for_context_with_snapshot(&context, &snapshot);

        // Assert
        assert!(Arc::ptr_eq(
            &first.expect("provider"),
            &second.expect("provider")
        ));
    }

    #[tokio::test]
    async fn provider_cache_is_keyed_by_revision_and_header_scope() {
        // Arrange
        let root = tempfile::tempdir().expect("tempdir");
        let services = services(&root);
        let config = config_with_generated_header();
        let musa = HeaderContext::for_agent("installation", "musa");
        let lyre = HeaderContext::for_agent("installation", "lyre");
        let provider = |revision, headers| {
            services
                .cached_provider(&config, revision, Some(headers))
                .expect("provider")
        };

        // Act
        let base = provider(1, &musa);

        // Assert
        assert!(Arc::ptr_eq(&base, &provider(1, &musa)));
        assert!(!Arc::ptr_eq(&base, &provider(1, &lyre)));
        assert!(!Arc::ptr_eq(&base, &provider(2, &musa)));
        assert_eq!(cached_providers(&services), 3);
    }

    #[tokio::test]
    async fn provider_override_bypasses_the_cache() {
        // Arrange
        let root = tempfile::tempdir().expect("tempdir");
        let config = llm_config("override", "model-x", BASE_URL, Some("sk-test"));
        let provider = crate::llm::create_provider(&config, &HeaderContext::process_global())
            .expect("provider");
        let services =
            build_state_with_provider(root.path().to_str().expect("utf8 path"), provider)
                .turn_services();
        let snapshot = services.config_manager.current_blocking();

        // Act
        let resolved = services
            .llm_for_context_with_snapshot(&cli_context("override-test"), &snapshot)
            .expect("provider");

        // Assert
        assert_eq!(resolved.provider_name(), "override");
        assert_eq!(resolved.model_name(), "model-x");
        assert_eq!(cached_providers(&services), 0);
    }

    #[tokio::test]
    async fn generated_header_uses_the_stored_session_override() {
        // Arrange
        let root = tempfile::tempdir().expect("tempdir");
        let services = services(&root);
        let context = cli_context("override-test");
        let chat_id = services
            .db
            .resolve_or_create_chat_id(
                &context.channel,
                &context.session_key(),
                &context.chat_type,
                &context.agent_id,
            )
            .expect("create chat");
        let session_id = "11111111-2222-4333-8444-555555555555";
        services
            .db
            .set_upstream_session_id(chat_id, session_id)
            .expect("store override");
        let config = config_with_generated_header();

        // Act
        let headers = services
            .header_context_for_surface(&config, &context)
            .expect("header context")
            .expect("generated header");

        // Assert
        assert_eq!(
            rendered_config(&config, &headers).headers.get("x-session"),
            Some(&ProviderHeaderValue::Literal(session_id.to_string()))
        );
    }

    #[tokio::test]
    async fn header_context_separates_storage_scopes() {
        // Arrange
        let root = tempfile::tempdir().expect("tempdir");
        let services = services(&root);
        let config = config_with_generated_header();
        let normal = cli_context("scope-test");
        let mut secret = normal.clone();
        secret.scope = ConversationScope::Secret;

        // Act
        let normal = services.header_context_for_surface(&config, &normal);
        let secret = services.header_context_for_surface(&config, &secret);

        // Assert
        let normal = normal.expect("normal context");
        assert!(normal.is_some());
        assert_ne!(normal, secret.expect("secret context"));
    }

    #[tokio::test]
    async fn installation_identity_is_not_created_without_generated_headers() {
        // Arrange
        let root = tempfile::tempdir().expect("tempdir");
        let services = services(&root);

        // Act
        let headers = services
            .header_context_for_surface(&plain_config(), &cli_context("no-generated"))
            .expect("header context");

        // Assert
        assert!(headers.is_none());
        let conn = egopulse_storage::test_support::connection(&services.db).expect("connection");
        let stored: Option<String> = conn
            .query_row(
                "SELECT value FROM db_meta WHERE key = 'installation_id'",
                [],
                |row| row.get(0),
            )
            .optional()
            .expect("query");
        assert_eq!(stored, None);
    }
}
