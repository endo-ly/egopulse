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
use egopulse_core::conversation::{ConversationEventBus, ConversationScope};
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
    pub fn llm_for_context_with_snapshot(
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
    pub fn header_context_for_surface(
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

    pub fn cached_provider(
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
