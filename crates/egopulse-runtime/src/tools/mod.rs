//! LLM エージェント向けの built-in ツール群。
//!
//! ワークスペース内で動作するファイル操作・シェル実行・検索（read / write / edit /
//! bash / grep / find / ls）、スキル読み込み（activate_skill）、メッセージ送信
//! （send_attachment / agent_send）、Pulse 管理（pulse）、記憶想起（memory_recall）、
//! Web 取得（web_fetch）を提供する。各ツールは出力を行数・バイト数で切り詰め、
//! LLM のコンテキストウィンドウに収まるよう制御する。

mod activate_skill;
mod agent_send;
mod bash_sandbox;
mod checked_path;
mod command_guard;
mod contextual_redaction;
mod dotenv_secrets;
mod files;
pub mod mcp;
mod memory_recall;
pub(crate) mod path_guard;
mod pulse;
mod sanitizer;
mod search;
mod send_attachment;
mod shell;
mod speak;
mod text;
pub mod web_fetch;

pub(crate) use files::*;
pub use memory_recall::MemoryRecallTool;
pub use path_guard::RuntimePathPolicy;
pub use pulse::PulseTool;
pub(crate) use sanitizer::*;
pub(crate) use search::*;
pub use send_attachment::SendAttachmentTool;
pub(crate) use shell::*;
pub use speak::SpeakTool;
pub(crate) use text::*;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;

use egopulse_core::attachment::AttachmentInfo;
use egopulse_core::config::Config;
use egopulse_core::config::secret_ref::DotenvFile;
use egopulse_core::config::secrets::collect_config_secrets;
use egopulse_core::conversation::ConversationScope;
use egopulse_core::messages::ToolDefinition;
use egopulse_core::ports::channel::{ChannelAdapter, ChannelDirectory};
use egopulse_core::skills::SkillManager;
use egopulse_storage::storage::{ChatInfo, Database, call_blocking};
use mcp::McpScope;

const DEFAULT_MAX_LINES: usize = 2000;
const DEFAULT_MAX_BYTES: usize = 100 * 1024;
const DEFAULT_FIND_LIMIT: usize = 1000;
const DEFAULT_GREP_LIMIT: usize = 100;
const DEFAULT_LS_LIMIT: usize = 500;
const GREP_MAX_LINE_LENGTH: usize = 500;
const DEFAULT_BASH_TIMEOUT_SECS: u64 = 30;
const DEFAULT_GREP_TIMEOUT_SECS: u64 = 30;

/// ガード遮断メッセージに付ける方針の明示。
///
/// 遮断は最終判断であることを伝え、別構文・スクリプト等での回避を試みず
/// ユーザーに確認させるための文言。Core Instructions の Security rules と対になる。
pub(crate) const GUARD_POLICY_NOTE: &str =
    " This is a policy decision; do not work around it. Ask the user if access is required.";

/// Contextual metadata passed to every tool execution (chat identity, channel, thread).
#[derive(Debug, Clone)]
pub struct ToolExecutionContext {
    pub chat_id: i64,
    pub channel: String,
    pub surface_thread: String,
    pub chat_type: String,
    /// Agent ID of the currently executing agent.
    pub agent_id: String,
    /// Channel Log chat ID for multi-agent rooms (`None` for single-agent channels).
    pub channel_log_chat_id: Option<i64>,
    /// Current `agent_send` chain depth. Starts at 0 for user-initiated turns;
    /// incremented on each `agent_send` hop.
    pub chain_depth: usize,
    /// Origin ID: UUID tracking all turns caused by a single human input.
    pub origin_id: String,
    /// Turn ID: UUID identifying the current Turn. Anchors Tool execution
    /// ledger rows (`tool_calls.turn_id`) so a crash recovery can attribute a
    /// Tool call to the Turn that claimed it.
    pub turn_id: String,
    /// Tool Call ID assigned by the LLM for the single Tool call currently
    /// being executed. Empty until the per-call executor sets it. Used as part
    /// of idempotency keys (e.g. `agent_send`) so that one parent Turn sending
    /// the same message to the same target via two distinct Tool calls maps to
    /// two distinct child Turns.
    pub tool_call_id: String,
    /// Turn-scoped skill environment variables.
    ///
    /// Dual-purpose map written by two paths:
    ///
    /// 1. **`activate_skill`** — replaces the map with the activated skill's
    ///    resolved env to report key availability (✓/✗). These values are
    ///    transient and will be overwritten by the next bash execution.
    /// 2. **`BashTool` auto-hydration** — on each execution, resolves the
    ///    current allowlist of all installed skills' `required_env` keys
    ///    fresh from process env → dotenv. The result is written back to
    ///    this map (replacing any prior content) so that post-execution
    ///    redaction covers exactly the injected values. No stale values
    ///    from prior `activate_skill` calls are retained.
    ///
    /// Created fresh in `process_turn()`, so different turns / agents /
    /// sessions never share this state. Secret values are never persisted
    /// beyond the turn boundary.
    pub skill_env: std::sync::Arc<std::sync::Mutex<HashMap<String, String>>>,
    /// Storage scope for this turn's DB routing.
    pub scope: ConversationScope,
    /// Immutable configuration generation used by this tool execution.
    ///
    /// Normal turns and Pulse activations populate this at start time. Standalone
    /// tool calls may leave it unset and use the registry's current manager view.
    pub config_snapshot: Option<Arc<egopulse_core::config::manager::ConfigSnapshot>>,
}

/// Uniform result type returned by all tool implementations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResult {
    pub content: String,
    pub is_error: bool,
    pub details: Option<serde_json::Value>,
    /// Attachments delivered to a channel that renders them later (Web).
    ///
    /// Kept separate from [`Self::details`] so channel metadata never exposes
    /// unrelated tool details (for example an edit diff) to the Web timeline.
    pub attachments: Vec<AttachmentInfo>,
    pub llm_content: egopulse_core::messages::MessageContent,
    /// Failure classification recorded in the `tool_calls.error_kind` ledger
    /// column. `None` falls back to the generic `tool_error` kind.
    pub error_kind: Option<ToolErrorKind>,
}

/// Classification of tool failures, persisted as `tool_calls.error_kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolErrorKind {
    /// Denied by the command / path guards or by a workspace boundary.
    GuardDenied,
    /// Missing required parameters or schema mismatches.
    InvalidInput,
    /// bash / web_fetch / grep timeouts.
    Timeout,
    /// bash exited with a non-zero status.
    ExitNonZero,
    /// Missing file, path, skill, or agent.
    NotFound,
    /// HTTP errors, MCP transport errors, and channel API errors.
    Upstream,
}

impl ToolErrorKind {
    /// Ledger identifier stored in `tool_calls.error_kind`.
    pub(crate) fn as_ledger_str(self) -> &'static str {
        match self {
            Self::GuardDenied => "guard_denied",
            Self::InvalidInput => "invalid_input",
            Self::Timeout => "timeout",
            Self::ExitNonZero => "exit_nonzero",
            Self::NotFound => "not_found",
            Self::Upstream => "upstream",
        }
    }
}

impl ToolResult {
    /// Create a successful result with plain text content.
    pub(crate) fn success(content: String) -> Self {
        Self {
            llm_content: egopulse_core::messages::MessageContent::text(content.clone()),
            content,
            is_error: false,
            details: None,
            attachments: Vec::new(),
            error_kind: None,
        }
    }

    /// Create a successful result with structured details (e.g. truncation metadata).
    pub(crate) fn success_with_details(content: String, details: serde_json::Value) -> Self {
        Self {
            llm_content: egopulse_core::messages::MessageContent::text(content.clone()),
            content,
            is_error: false,
            details: Some(details),
            attachments: Vec::new(),
            error_kind: None,
        }
    }

    /// Create a successful result with separate LLM-facing multimodal content (e.g. images).
    pub(crate) fn success_with_llm_content(
        content: String,
        llm_content: egopulse_core::messages::MessageContent,
    ) -> Self {
        Self {
            content,
            is_error: false,
            details: None,
            attachments: Vec::new(),
            llm_content,
            error_kind: None,
        }
    }

    /// Create an error result with plain text content.
    pub(crate) fn error(content: String) -> Self {
        Self {
            llm_content: egopulse_core::messages::MessageContent::text(content.clone()),
            content,
            is_error: true,
            details: None,
            attachments: Vec::new(),
            error_kind: None,
        }
    }

    /// Create an error result classified with a failure kind for the ledger.
    pub(crate) fn error_with_kind(kind: ToolErrorKind, content: String) -> Self {
        Self {
            llm_content: egopulse_core::messages::MessageContent::text(content.clone()),
            content,
            is_error: true,
            details: None,
            attachments: Vec::new(),
            error_kind: Some(kind),
        }
    }

    /// Attach a failure kind to this result for the execution ledger.
    pub(crate) fn with_error_kind(mut self, kind: ToolErrorKind) -> Self {
        self.error_kind = Some(kind);
        self
    }

    /// Attach channel-delivered files to this result.
    pub(crate) fn with_attachments(mut self, attachments: Vec<AttachmentInfo>) -> Self {
        self.attachments = attachments;
        self
    }

    /// Create an error result with structured details.
    pub(crate) fn error_with_details(content: String, details: serde_json::Value) -> Self {
        Self {
            llm_content: egopulse_core::messages::MessageContent::text(content.clone()),
            content,
            is_error: true,
            details: Some(details),
            attachments: Vec::new(),
            error_kind: None,
        }
    }
}

/// Trait implemented by every tool available to the LLM agent.
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn definition(&self) -> ToolDefinition;
    async fn execute(&self, input: serde_json::Value, context: &ToolExecutionContext)
    -> ToolResult;

    /// Executes after pre-claim context preparation, when a Tool needs to reuse
    /// values resolved before its input was persisted.
    async fn execute_prepared(
        &self,
        input: serde_json::Value,
        context: &ToolExecutionContext,
    ) -> ToolResult {
        self.execute(input, context).await
    }

    /// Prepares per-call context needed before durable Tool input is sanitized.
    fn prepare_execution_context(&self, _context: &ToolExecutionContext) {}

    /// Whether this tool may be offered to `agent_id`.
    ///
    /// Tools gated on per-agent configuration override this so their
    /// definitions are hidden from agents that cannot use them. Hidden
    /// tools must still validate themselves in `execute`, since a model
    /// can invoke a tool name directly.
    fn is_available_for_agent(&self, _agent_id: &str) -> bool {
        true
    }

    /// Whether this tool only reads data without side effects.
    ///
    /// Read-only tools can be executed in parallel when multiple tool calls
    /// appear in a single LLM response. Default is `false`.
    fn is_read_only(&self) -> bool {
        false
    }

    /// Re-execution safety classification for the Tool execution ledger.
    ///
    /// Read-only tools never mutate external state and are safe to retry after
    /// a crash. Non-idempotent tools (the default) may duplicate side effects
    /// and are never auto-retried. Idempotent tools deduplicate on a stable
    /// `idempotency_key` returned alongside the classification.
    ///
    /// The default derives from [`Tool::is_read_only`] so the explicit
    /// read-only declaration is the single source of truth; tools that need
    /// the `Idempotent` classification override this method directly.
    fn idempotency_class(&self) -> egopulse_storage::storage::IdempotencyClass {
        if self.is_read_only() {
            egopulse_storage::storage::IdempotencyClass::ReadOnly
        } else {
            egopulse_storage::storage::IdempotencyClass::NonIdempotent
        }
    }

    /// Stable deduplication key for idempotent tools. `None` for read-only and
    /// non-idempotent tools, and by default for idempotent tools that do not
    /// derive a key from their input.
    fn idempotency_key(&self, _input: &serde_json::Value) -> Option<String> {
        None
    }
}

/// Owns all tool instances and dispatches execution by tool name.
pub struct ToolRegistry {
    tools: Vec<Box<dyn Tool>>,
    tool_index: std::collections::HashMap<String, usize>,
    config_secrets: Vec<(String, String)>,
    dotenv_secrets: DotenvSecrets,
    bash_sandbox_status: BashSandboxStatus,
    config_manager: Option<Arc<egopulse_core::config::ConfigManager>>,
    mcp_manager: Option<Arc<tokio::sync::RwLock<crate::tools::mcp::McpManager>>>,
    mcp_secrets: Option<crate::tools::mcp::McpSecrets>,
}

impl ToolRegistry {
    /// Instantiate all built-in tools scoped to the configured workspace.
    ///
    /// `dotenv` is the secrets file that skill `required_env` values and
    /// output redaction read from; `bash_sandbox` decides how bash and search
    /// children run.
    pub fn new(
        config: &Config,
        skill_manager: Arc<SkillManager>,
        dotenv: DotenvFile,
        bash_sandbox: BashSandbox,
    ) -> Self {
        let bash_sandbox_status = bash_sandbox.status();
        let sandbox = Arc::new(bash_sandbox);
        let workspace_dir = match config.workspace_dir() {
            Ok(dir) => dir,
            Err(error) => {
                tracing::warn!("failed to resolve workspace dir: {error}");
                let tools: Vec<Box<dyn Tool>> = vec![Box::new(ActivateSkillTool::new(
                    skill_manager,
                    dotenv.clone(),
                ))];
                return Self {
                    tool_index: build_tool_index(&tools),
                    tools,
                    config_secrets: collect_config_secrets(config),
                    dotenv_secrets: DotenvSecrets::new(dotenv),
                    bash_sandbox_status,
                    config_manager: None,
                    mcp_manager: None,
                    mcp_secrets: None,
                };
            }
        };
        if let Err(error) = std::fs::create_dir_all(&workspace_dir) {
            tracing::warn!(
                workspace_dir = %workspace_dir.display(),
                "failed to create workspace dir: {error}"
            );
        }

        let policy = path_guard::RuntimePathPolicy::new(
            config.runtime_dir(),
            config.agents_dir(),
            workspace_dir.clone(),
        );
        let tools: Vec<Box<dyn Tool>> = vec![
            Box::new(ReadTool::new(workspace_dir.clone(), policy.clone())),
            Box::new(BashTool::new(
                workspace_dir.clone(),
                Arc::clone(&skill_manager),
                dotenv.clone(),
                Arc::clone(&sandbox),
            )),
            Box::new(EditTool::new(workspace_dir.clone(), policy.clone())),
            Box::new(WriteTool::new(workspace_dir.clone(), policy.clone())),
            Box::new(GrepTool::new(
                workspace_dir.clone(),
                policy.clone(),
                Arc::clone(&sandbox),
            )),
            Box::new(FindTool::new(
                workspace_dir.clone(),
                policy.clone(),
                sandbox,
            )),
            Box::new(LsTool::new(workspace_dir, policy)),
            Box::new(ActivateSkillTool::new(skill_manager, dotenv.clone())),
            Box::new(WebFetchTool::new(Arc::new(config.clone()))),
        ];
        Self {
            tool_index: build_tool_index(&tools),
            tools,
            config_secrets: collect_config_secrets(config),
            dotenv_secrets: DotenvSecrets::new(dotenv),
            bash_sandbox_status,
            config_manager: None,
            mcp_manager: None,
            mcp_secrets: None,
        }
    }

    /// How bash children run, for status reporting.
    pub fn bash_sandbox_status(&self) -> &BashSandboxStatus {
        &self.bash_sandbox_status
    }

    /// Binds the registry to the shared configuration manager.
    ///
    /// Standalone calls use the current snapshot for redaction. In-flight turns
    /// additionally supply their immutable start snapshot through
    /// [`ToolExecutionContext::config_snapshot`].
    pub fn set_config_manager(
        &mut self,
        config_manager: Arc<egopulse_core::config::ConfigManager>,
    ) {
        self.config_manager = Some(config_manager);
    }

    pub fn register_tool(&mut self, tool: Box<dyn Tool>) {
        let name = tool.name().to_string();
        let idx = self.tools.len();
        self.tools.push(tool);
        self.tool_index.insert(name, idx);
    }

    /// Binds the registry to the MCP manager and the resolved MCP header/env
    /// values the manager publishes for output redaction.
    pub fn set_mcp_manager(
        &mut self,
        mcp_manager: Arc<tokio::sync::RwLock<crate::tools::mcp::McpManager>>,
        mcp_secrets: crate::tools::mcp::McpSecrets,
    ) {
        self.mcp_manager = Some(mcp_manager);
        self.mcp_secrets = Some(mcp_secrets);
    }

    /// Collects every tool definition, wrapped in `Arc` for cheap sharing.
    pub async fn definitions_async(&self, scope: &McpScope) -> Arc<Vec<ToolDefinition>> {
        self.definitions_for_agent(None, scope).await
    }

    /// Collects tool definitions for one agent, wrapped in `Arc`.
    ///
    /// Built-in tools are filtered through
    /// [`Tool::is_available_for_agent`] when `agent_id` is given and all
    /// published when it is `None`; MCP tools follow `scope` so an agent
    /// sees only the servers it may use. Definitions are rebuilt per call,
    /// so per-agent filtering never leaks between agents.
    pub async fn definitions_for_agent(
        &self,
        agent_id: Option<&str>,
        scope: &McpScope,
    ) -> Arc<Vec<ToolDefinition>> {
        let mut definitions: Vec<ToolDefinition> = self
            .tools
            .iter()
            .filter(|tool| agent_id.is_none_or(|id| tool.is_available_for_agent(id)))
            .map(|tool| tool.definition())
            .collect();

        if let Some(mcp_manager) = &self.mcp_manager {
            let guard = mcp_manager.read().await;
            definitions.extend(guard.all_tool_definitions(scope));
        }

        Arc::new(definitions)
    }

    /// Resolves which MCP servers the executing agent may use.
    ///
    /// A Turn carries its start snapshot, so execution agrees with the
    /// definitions published for that Turn. Direct executions without a
    /// snapshot fall back to the current configuration.
    fn mcp_scope(&self, context: &ToolExecutionContext) -> McpScope {
        if let Some(snapshot) = &context.config_snapshot {
            return McpScope::for_agent(&snapshot.config, &context.agent_id);
        }
        match &self.config_manager {
            Some(config_manager) => {
                McpScope::for_agent(&config_manager.current_blocking().config, &context.agent_id)
            }
            None => McpScope::all(),
        }
    }

    /// Dispatches a Tool call. Returns an error result for unknown tools.
    ///
    /// Redaction secrets are assembled **after** tool execution so that env vars
    /// resolved by `activate_skill` during the same call are already present in
    /// `context.skill_env` and get masked in the tool result.
    pub(crate) async fn execute(
        &self,
        name: &str,
        input: serde_json::Value,
        context: &ToolExecutionContext,
    ) -> ToolResult {
        self.execute_inner(name, input, context, false).await
    }

    /// Dispatches a Tool whose execution context was prepared before its ledger claim.
    pub(crate) async fn execute_prepared(
        &self,
        name: &str,
        input: serde_json::Value,
        context: &ToolExecutionContext,
    ) -> ToolResult {
        self.execute_inner(name, input, context, true).await
    }

    async fn execute_inner(
        &self,
        name: &str,
        input: serde_json::Value,
        context: &ToolExecutionContext,
        prepared: bool,
    ) -> ToolResult {
        if let Some(&idx) = self.tool_index.get(name) {
            let result = if prepared {
                self.tools[idx].execute_prepared(input, context).await
            } else {
                self.tools[idx].execute(input, context).await
            };
            return sanitize_tool_result(result, &self.redaction_secrets(context));
        }
        if let Some(mcp_manager) = &self.mcp_manager
            && name.starts_with("mcp_")
        {
            let scope = self.mcp_scope(context);
            let prepared = {
                let guard = mcp_manager.read().await;
                guard.resolve_tool_execution(name, &scope)
            };
            if let Some(prepared) = prepared {
                let result = prepared.call_tool(input).await;
                return sanitize_tool_result(
                    match result {
                        Ok(output) => ToolResult::success(output),
                        Err(error) => {
                            ToolResult::error_with_kind(ToolErrorKind::Upstream, error.to_string())
                        }
                    },
                    &self.redaction_secrets(context),
                );
            }
        }
        sanitize_tool_result(
            ToolResult::error_with_kind(ToolErrorKind::NotFound, format!("Unknown tool: {name}")),
            &self.redaction_secrets(context),
        )
    }

    /// Build the full redaction secret list for the current config generation
    /// and any turn-scoped skill env values.
    fn redaction_secrets(&self, context: &ToolExecutionContext) -> Vec<(String, String)> {
        let mut secrets = match (&self.config_manager, &context.config_snapshot) {
            (Some(config_manager), Some(snapshot)) => {
                let mut secrets = collect_config_secrets(&snapshot.config);
                append_unique_secrets(
                    &mut secrets,
                    collect_config_secrets(&config_manager.current_blocking().config),
                );
                secrets
            }
            (Some(config_manager), None) => {
                collect_config_secrets(&config_manager.current_blocking().config)
            }
            (None, Some(snapshot)) => collect_config_secrets(&snapshot.config),
            (None, None) => self.config_secrets.clone(),
        };
        {
            let env = context.skill_env.lock().expect("skill env lock");
            for (k, v) in env.iter() {
                append_unique_secrets(&mut secrets, vec![(format!("skill_env.{k}"), v.clone())]);
            }
        }
        // Appended last: a value that is also named above keeps its more
        // specific label.
        if let Some(mcp_secrets) = &self.mcp_secrets {
            append_unique_secrets(&mut secrets, mcp_secrets.snapshot());
        }
        append_unique_secrets(&mut secrets, self.dotenv_secrets.secrets());
        secrets
    }

    /// Sanitizes string values in Tool arguments before they are persisted.
    pub(crate) fn sanitize_tool_input(
        &self,
        input: &serde_json::Value,
        context: &ToolExecutionContext,
    ) -> serde_json::Value {
        sanitize_json_value(input.clone(), &self.redaction_secrets(context))
    }

    /// Prepares per-tool context required for input redaction and execution.
    pub(crate) fn prepare_execution_context(&self, name: &str, context: &ToolExecutionContext) {
        if let Some(&idx) = self.tool_index.get(name) {
            self.tools[idx].prepare_execution_context(context);
        }
    }

    pub async fn is_read_only(&self, name: &str) -> bool {
        if let Some(&idx) = self.tool_index.get(name) {
            return self.tools[idx].is_read_only();
        }
        if name.starts_with("mcp_")
            && let Some(mcp_manager) = &self.mcp_manager
        {
            let guard = mcp_manager.read().await;
            return guard.is_tool_read_only(name);
        }
        false
    }

    /// Resolves the idempotency classification for a named tool. Built-in tools
    /// derive it from their `is_read_only` declaration; MCP tools derive it from
    /// the manager's read-only flag; unknown tools default to `NonIdempotent`.
    pub(crate) async fn idempotency_class(
        &self,
        name: &str,
    ) -> egopulse_storage::storage::IdempotencyClass {
        if let Some(&idx) = self.tool_index.get(name) {
            return self.tools[idx].idempotency_class();
        }
        if name.starts_with("mcp_")
            && let Some(mcp_manager) = &self.mcp_manager
        {
            let guard = mcp_manager.read().await;
            return if guard.is_tool_read_only(name) {
                egopulse_storage::storage::IdempotencyClass::ReadOnly
            } else {
                egopulse_storage::storage::IdempotencyClass::NonIdempotent
            };
        }
        egopulse_storage::storage::IdempotencyClass::NonIdempotent
    }

    /// Resolves the idempotency key for a named tool and its input.
    pub(crate) async fn idempotency_key(
        &self,
        name: &str,
        input: &serde_json::Value,
    ) -> Option<String> {
        if let Some(&idx) = self.tool_index.get(name) {
            return self.tools[idx].idempotency_key(input);
        }
        None
    }
}

fn append_unique_secrets(secrets: &mut Vec<(String, String)>, additional: Vec<(String, String)>) {
    for secret in additional {
        if !secrets.iter().any(|(_, value)| value == &secret.1) {
            secrets.push(secret);
        }
    }
}

use dotenv_secrets::DotenvSecrets;

pub use bash_sandbox::{BashSandbox, BashSandboxStatus, ProtectedPaths};

pub(crate) use activate_skill::ActivateSkillTool;
pub use agent_send::AgentSendTool;
pub use web_fetch::WebFetchTool;

fn truncation_json(truncation: &TruncationResult) -> serde_json::Value {
    json!({
        "truncated": truncation.truncated,
        "truncatedBy": truncation.truncated_by,
        "totalLines": truncation.total_lines,
        "totalBytes": truncation.total_bytes,
        "outputLines": truncation.output_lines,
        "outputBytes": truncation.output_bytes,
        "lastLinePartial": truncation.last_line_partial,
        "firstLineExceedsLimit": truncation.first_line_exceeds_limit,
        "maxLines": truncation.max_lines,
        "maxBytes": truncation.max_bytes
    })
}

/// Parse tool input into a typed parameter struct.
pub(crate) fn parse_params<T: serde::de::DeserializeOwned>(
    input: serde_json::Value,
) -> Result<T, ToolResult> {
    serde_json::from_value(input)
        .map_err(|e| ToolResult::error_with_kind(ToolErrorKind::InvalidInput, e.to_string()))
}

/// Resolves the database handle for `scope` on behalf of the
/// conversation-delivering tools (`send_attachment`, `agent_send`,
/// `speak`).
///
/// # Panics
///
/// Panics when `scope` is `Secret` but no secret database was provided,
/// matching the tool constructors' contract.
pub(crate) fn db_for_scope(
    db: &Arc<Database>,
    secret_db: Option<&Arc<Database>>,
    scope: ConversationScope,
) -> Arc<Database> {
    match scope {
        ConversationScope::Normal => Arc::clone(db),
        ConversationScope::Secret => {
            Arc::clone(secret_db.expect("secret db required for secret mode tools"))
        }
    }
}

/// Resolves the chat row for `chat_id` and the channel adapter serving it.
///
/// Shared by the tools that deliver attachments into the current
/// conversation so resolution failures surface identically.
pub(crate) async fn resolve_channel_adapter(
    channels: &Arc<dyn ChannelDirectory>,
    db: Arc<Database>,
    chat_id: i64,
) -> Result<(ChatInfo, Arc<dyn ChannelAdapter>), ToolResult> {
    let chat_info = match call_blocking(db, move |db| db.get_chat_by_id(chat_id)).await {
        Ok(Some(info)) => info,
        Ok(None) => {
            return Err(ToolResult::error_with_kind(
                ToolErrorKind::NotFound,
                format!("no chat found for chat_id {chat_id}"),
            ));
        }
        Err(e) => {
            return Err(ToolResult::error_with_kind(
                ToolErrorKind::Upstream,
                format!("failed to resolve chat info: {e}"),
            ));
        }
    };
    let adapter = match channels.get(&chat_info.channel) {
        Some(a) => a,
        None => {
            return Err(ToolResult::error_with_kind(
                ToolErrorKind::Upstream,
                format!("no adapter for channel '{}'", chat_info.channel),
            ));
        }
    };
    Ok((chat_info, adapter))
}

pub(crate) fn schema_object(properties: serde_json::Value, required: &[&str]) -> serde_json::Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
    })
}

fn build_tool_index(tools: &[Box<dyn Tool>]) -> std::collections::HashMap<String, usize> {
    tools
        .iter()
        .enumerate()
        .map(|(i, t)| (t.name().to_string(), i))
        .collect()
}

/// Send SIGKILL to the process group of `child`.
///
/// Uses the negative PID convention to target the whole group; falls back to
/// `start_kill` when the PID is unavailable or the group signal fails.
pub(crate) fn kill_process_group(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        let ret = unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
        if ret != 0 {
            let _ = child.start_kill();
        }
    } else {
        let _ = child.start_kill();
    }
}

#[cfg(test)]
mod tests {
    use super::{Tool, ToolErrorKind, ToolExecutionContext, ToolRegistry, ToolResult};

    use egopulse_core::config::{ChannelConfig, ChannelName, Config};
    use egopulse_core::messages::{MessageContent, MessageContentPart, ToolDefinition};
    use egopulse_core::skills::SkillManager;
    use egopulse_core::test_support::EnvVarGuard;

    use serde_json::json;
    use serial_test::serial;
    use std::sync::Arc;

    struct StaticTool {
        name: &'static str,
        result: ToolResult,
    }

    #[async_trait::async_trait]
    impl Tool for StaticTool {
        fn name(&self) -> &str {
            self.name
        }

        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.name.to_string(),
                description: "test tool".to_string(),
                parameters: json!({"type": "object"}),
            }
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: &ToolExecutionContext,
        ) -> ToolResult {
            self.result.clone()
        }
    }

    fn test_config(state_root: &str) -> Config {
        egopulse_core::test_support::test_config(state_root)
    }

    fn test_context() -> ToolExecutionContext {
        crate::test_support::test_tool_context()
    }

    fn test_registry(config: &Config) -> ToolRegistry {
        let skills_dir = config.skills_dir().expect("skills_dir");
        ToolRegistry::new(
            config,
            Arc::new(SkillManager::from_dirs(skills_dir.clone(), skills_dir)),
            crate::test_support::state_root_dotenv(config),
            crate::test_support::unisolated_bash(),
        )
    }

    #[test]
    #[serial]
    fn tool_input_redacts_dotenv_and_mcp_values() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        std::fs::write(
            dir.path().join(".env"),
            "OTHER_SERVICE_KEY=Zk3pQ9vLm2XrT8wYb4Nc\nPORT=8080\n",
        )
        .expect("write dotenv");
        let mut registry = test_registry(&config);
        let mcp_secrets = crate::tools::mcp::McpSecrets::default();
        mcp_secrets.replace(vec![(
            "mcp.remote.headers.Authorization".to_string(),
            "Qw8eRt5yUi2oPa7sDf3g".to_string(),
        )]);
        registry.mcp_secrets = Some(mcp_secrets);
        let input = json!({"command": "curl -H 'x: Zk3pQ9vLm2XrT8wYb4Nc' -H 'a: Qw8eRt5yUi2oPa7sDf3g' :8080"});

        // Act
        let sanitized = registry.sanitize_tool_input(&input, &test_context());

        // Assert
        assert_eq!(
            sanitized["command"],
            "curl -H 'x: [REDACTED:dotenv.OTHER_SERVICE_KEY]' -H 'a: [REDACTED:mcp.remote.headers.Authorization]' :8080"
        );
    }

    #[test]
    fn tool_error_kinds_map_to_ledger_identifiers() {
        // Arrange
        let cases = [
            (ToolErrorKind::GuardDenied, "guard_denied"),
            (ToolErrorKind::InvalidInput, "invalid_input"),
            (ToolErrorKind::Timeout, "timeout"),
            (ToolErrorKind::ExitNonZero, "exit_nonzero"),
            (ToolErrorKind::NotFound, "not_found"),
            (ToolErrorKind::Upstream, "upstream"),
        ];

        for (kind, expected) in cases {
            // Act
            let ledger_str = kind.as_ledger_str();

            // Assert
            assert_eq!(ledger_str, expected);
        }
    }

    #[tokio::test]
    #[serial]
    async fn read_respects_workspace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let workspace = config.workspace_dir().expect("workspace_dir");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::write(workspace.join("notes.txt"), "hello\nworld").expect("write file");
        let registry = test_registry(&config);

        let result = registry
            .execute("read", json!({"path": "notes.txt"}), &test_context())
            .await;
        assert!(!result.is_error);
        assert!(result.content.contains("hello"));
    }

    #[tokio::test]
    #[serial]
    async fn read_reports_supported_images() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let workspace = config.workspace_dir().expect("workspace_dir");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::write(
            workspace.join("pixel.png"),
            [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
        )
        .expect("png");
        let registry = test_registry(&config);

        let result = registry
            .execute("read", json!({"path": "pixel.png"}), &test_context())
            .await;
        assert!(!result.is_error);
        assert!(result.content.contains("Read image file [image/png]"));
        match result.llm_content {
            egopulse_core::messages::MessageContent::Parts(parts) => {
                assert_eq!(parts.len(), 2);
                assert!(matches!(
                    &parts[1],
                    egopulse_core::messages::MessageContentPart::Image { .. }
                ));
            }
            other => panic!("expected multimodal llm_content, got {other:?}"),
        }
    }

    #[tokio::test]
    #[serial]
    async fn write_creates_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let registry = test_registry(&config);

        std::fs::create_dir_all(config.workspace_dir().expect("workspace_dir").join("src"))
            .expect("create src dir");

        let result = registry
            .execute(
                "write",
                json!({"path": "src/demo.txt", "content": "hello world"}),
                &test_context(),
            )
            .await;
        assert!(!result.is_error);
        assert!(result.content.contains("Successfully wrote 11 bytes"));
        assert_eq!(
            std::fs::read_to_string(
                config
                    .workspace_dir()
                    .expect("workspace_dir")
                    .join("src/demo.txt")
            )
            .expect("read"),
            "hello world"
        );
    }

    #[tokio::test]
    #[serial]
    async fn edit_replaces_exact_match_and_returns_diff() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let workspace = config.workspace_dir().expect("workspace_dir");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::write(workspace.join("notes.txt"), "alpha\nbeta\ngamma\n").expect("write");
        let registry = test_registry(&config);

        let result = registry
            .execute(
                "edit",
                json!({
                    "path": "notes.txt",
                    "edits": [{"oldText": "beta", "newText": "delta"}]
                }),
                &test_context(),
            )
            .await;
        assert!(!result.is_error, "{}", result.content);
        let content = std::fs::read_to_string(workspace.join("notes.txt")).expect("read");
        assert!(content.contains("delta"));
        assert_eq!(
            result
                .details
                .as_ref()
                .and_then(|details| details.get("firstChangedLine"))
                .and_then(|value| value.as_u64()),
            Some(2)
        );
        assert!(
            result
                .details
                .as_ref()
                .and_then(|details| details.get("diff"))
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .contains("-beta")
        );
    }

    #[tokio::test]
    #[serial]
    async fn ls_lists_directory_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let workspace = config.workspace_dir().expect("workspace_dir");
        std::fs::create_dir_all(workspace.join("nested")).expect("nested");
        std::fs::write(workspace.join("a.txt"), "a").expect("a");
        std::fs::write(workspace.join(".hidden"), "b").expect("hidden");
        let registry = test_registry(&config);

        let result = registry.execute("ls", json!({}), &test_context()).await;
        assert!(!result.is_error);
        assert!(result.content.contains(".hidden"));
        assert!(result.content.contains("nested/"));
    }

    #[tokio::test]
    #[serial]
    async fn find_discovers_matching_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let workspace = config.workspace_dir().expect("workspace_dir");
        std::fs::create_dir_all(workspace.join("src")).expect("src");
        std::fs::write(workspace.join("src/lib.rs"), "pub(crate) fn demo() {}").expect("lib");
        let registry = test_registry(&config);

        let result = registry
            .execute("find", json!({"pattern": "*.rs"}), &test_context())
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("src/lib.rs"));
    }

    #[tokio::test]
    #[serial]
    async fn grep_finds_matching_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let workspace = config.workspace_dir().expect("workspace_dir");
        std::fs::create_dir_all(workspace.join("src")).expect("src");
        std::fs::write(workspace.join("src/lib.rs"), "pub(crate) fn demo() {}\n").expect("lib");
        let registry = test_registry(&config);

        let result = registry
            .execute("grep", json!({"pattern": "demo"}), &test_context())
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result
                .content
                .contains("src/lib.rs:1:pub(crate) fn demo() {}")
        );
    }

    #[tokio::test]
    #[serial]
    async fn bash_runs_in_workspace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let workspace = config.workspace_dir().expect("workspace_dir");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::write(workspace.join("notes.txt"), "hello").expect("notes");
        let registry = test_registry(&config);
        let context = test_context();

        let result = registry
            .execute(
                "bash",
                json!({"command": "printf 'ok\\n'; cat notes.txt"}),
                &context,
            )
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("ok"));
        assert!(result.content.contains("hello"));
        let bash_temp_dir = workspace.join(".tmp").join("bash");
        assert!(bash_temp_dir.is_dir());
        assert_eq!(
            std::fs::read_dir(&bash_temp_dir)
                .expect("bash temp dir entries")
                .count(),
            0
        );
    }

    async fn run_bash_in_temp_workspace(command: &str) -> ToolResult {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let workspace = config.workspace_dir().expect("workspace_dir");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let registry = test_registry(&config);
        let context = test_context();
        registry
            .execute("bash", json!({ "command": command }), &context)
            .await
    }

    #[tokio::test]
    #[serial]
    async fn bash_runs_command_ending_with_heredoc_delimiter() {
        // Arrange
        let command = "cat <<'EOF'\nfrom-heredoc\nEOF";

        // Act
        let result = run_bash_in_temp_workspace(command).await;

        // Assert
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(result.content, "from-heredoc\n");
    }

    #[tokio::test]
    #[serial]
    async fn bash_runs_command_ending_with_comment() {
        // Arrange
        let command = "echo commented # trailing note";

        // Act
        let result = run_bash_in_temp_workspace(command).await;

        // Assert
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(result.content, "commented\n");
    }

    #[tokio::test]
    #[serial]
    async fn bash_reports_shell_syntax_errors() {
        // Arrange
        let command = "echo 'unclosed";

        // Act
        let result = run_bash_in_temp_workspace(command).await;

        // Assert
        assert!(result.is_error);
        assert!(
            result.content.contains("unexpected EOF"),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("Command exited with code 2"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    #[serial]
    async fn activate_skill_loads_skill_instructions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let skills_dir = config.skills_dir().expect("skills_dir");
        std::fs::create_dir_all(skills_dir.join("pdf")).expect("skill dir");
        std::fs::write(
            skills_dir.join("pdf").join("SKILL.md"),
            "---\nname: pdf\ndescription: PDF helper\n---\nUse the PDF flow.\n",
        )
        .expect("write skill");
        let registry = test_registry(&config);

        let result = registry
            .execute(
                "activate_skill",
                json!({"skill_name": "pdf"}),
                &test_context(),
            )
            .await;
        assert!(!result.is_error);
        assert!(result.content.contains("# Skill: pdf"));
        assert!(result.content.contains("Use the PDF flow."));
    }

    #[tokio::test]
    #[serial]
    async fn redacts_error_result_fields_before_returning() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let mut config = test_config(dir.path().to_str().expect("utf8"));
        let mut bots = std::collections::HashMap::new();
        bots.insert(
            egopulse_core::config::BotId::new("main"),
            egopulse_core::config::DiscordBotConfig {
                token: Some(egopulse_core::config::secret_ref::ResolvedValue::Literal(
                    "sk-secret-token-123".to_string(),
                )),
                file_token: None,
            },
        );
        config.channels.insert(
            ChannelName::new("discord"),
            ChannelConfig {
                discord_bots: Some(bots),
                ..Default::default()
            },
        );
        let mut registry = test_registry(&config);
        registry.register_tool(Box::new(StaticTool {
            name: "leaky_error",
            result: ToolResult::error_with_details(
                "error exposes sk-secret-token-123".to_string(),
                json!({"trace":"sk-secret-token-123"}),
            ),
        }));

        let result = registry
            .execute("leaky_error", json!({}), &test_context())
            .await;

        assert!(result.is_error);
        assert!(!result.content.contains("sk-secret-token-123"));
        assert!(result.content.contains("[REDACTED:"));
        assert!(
            result
                .details
                .as_ref()
                .and_then(|d| d.get("trace"))
                .and_then(|v| v.as_str())
                .is_some_and(|text| !text.contains("sk-secret-token-123"))
        );
        match &result.llm_content {
            MessageContent::Text(text) => assert!(!text.contains("sk-secret-token-123")),
            other => panic!("expected text llm content, got {other:?}"),
        }
    }

    #[tokio::test]
    #[serial]
    async fn redacts_short_configured_secret_values() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let mut config = test_config(dir.path().to_str().expect("utf8"));
        config.channels.insert(
            ChannelName::new("discord"),
            ChannelConfig {
                auth_token: Some(egopulse_core::config::secret_ref::ResolvedValue::Literal(
                    "xyz".to_string(),
                )),
                ..Default::default()
            },
        );
        let mut registry = test_registry(&config);
        registry.register_tool(Box::new(StaticTool {
            name: "leaky_short_secret",
            result: ToolResult::success("short secret xyz leaked".to_string()),
        }));

        let result = registry
            .execute("leaky_short_secret", json!({}), &test_context())
            .await;

        assert!(!result.is_error);
        assert!(!result.content.contains(" xyz "));
        assert!(
            result
                .content
                .contains("[REDACTED:channel.discord.auth_token]")
        );
    }

    #[tokio::test]
    #[serial]
    async fn redaction_includes_turn_and_current_config_secrets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let mut initial = test_config(dir.path().to_str().expect("utf8"));
        let mut current = initial.clone();
        initial
            .providers
            .get_mut(&egopulse_core::config::ProviderId::new("openai"))
            .expect("provider")
            .api_key = Some(egopulse_core::config::secret_ref::ResolvedValue::Literal(
            "sk-initial".to_string(),
        ));
        current
            .providers
            .get_mut(&egopulse_core::config::ProviderId::new("openai"))
            .expect("provider")
            .api_key = Some(egopulse_core::config::secret_ref::ResolvedValue::Literal(
            "sk-rotated".to_string(),
        ));
        let manager = Arc::new(egopulse_core::config::ConfigManager::new(current, None));
        let skills_dir = initial.skills_dir().expect("skills_dir");
        let skills = Arc::new(SkillManager::from_dirs(
            initial.user_skills_dir().expect("user skills dir"),
            skills_dir,
        ));
        let mut registry = ToolRegistry::new(
            &initial,
            skills,
            crate::test_support::state_root_dotenv(&initial),
            crate::test_support::unisolated_bash(),
        );
        registry.set_config_manager(manager);
        registry.register_tool(Box::new(StaticTool {
            name: "rotated_secret",
            result: ToolResult::success("old=sk-initial current=sk-rotated".to_string()),
        }));

        let mut context = test_context();
        context.config_snapshot = Some(Arc::new(
            egopulse_core::config::manager::ConfigSnapshot::new(1, initial, None),
        ));

        let result = registry
            .execute("rotated_secret", json!({}), &context)
            .await;

        assert!(!result.content.contains("sk-initial"));
        assert!(!result.content.contains("sk-rotated"));
        assert!(
            result
                .content
                .contains("[REDACTED:provider.openai.api_key]")
        );
    }

    #[tokio::test]
    #[serial]
    async fn ignores_empty_configured_secret_values() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let mut config = test_config(dir.path().to_str().expect("utf8"));
        config.channels.insert(
            ChannelName::new("discord"),
            ChannelConfig {
                auth_token: Some(egopulse_core::config::secret_ref::ResolvedValue::Literal(
                    String::new(),
                )),
                ..Default::default()
            },
        );
        let mut registry = test_registry(&config);
        registry.register_tool(Box::new(StaticTool {
            name: "empty_secret",
            result: ToolResult::success("hello".to_string()),
        }));

        let result = registry
            .execute("empty_secret", json!({}), &test_context())
            .await;
        assert!(!result.is_error);
        assert_eq!(result.content, "hello");
    }

    #[tokio::test]
    #[serial]
    async fn redacts_multimodal_llm_content_before_returning() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let mut config = test_config(dir.path().to_str().expect("utf8"));
        config.channels.insert(
            ChannelName::new("discord"),
            ChannelConfig {
                auth_token: Some(egopulse_core::config::secret_ref::ResolvedValue::Literal(
                    "sk-multimodal-secret".to_string(),
                )),
                ..Default::default()
            },
        );
        let mut registry = test_registry(&config);
        registry.register_tool(Box::new(StaticTool {
            name: "leaky_multimodal",
            result: ToolResult::success_with_llm_content(
                "ok".to_string(),
                MessageContent::parts(vec![
                    MessageContentPart::Text {
                        text: "payload sk-multimodal-secret".to_string(),
                    },
                    MessageContentPart::Image {
                        image_url: "https://example.com/image?token=sk-multimodal-secret"
                            .to_string(),
                        detail: Some("sk-multimodal-secret".to_string()),
                    },
                ]),
            ),
        }));

        let result = registry
            .execute("leaky_multimodal", json!({}), &test_context())
            .await;

        assert!(!result.is_error);
        match &result.llm_content {
            MessageContent::Parts(parts) => {
                assert_eq!(parts.len(), 2);
                match &parts[0] {
                    MessageContentPart::Text { text } => {
                        assert!(!text.contains("sk-multimodal-secret"));
                    }
                    _ => panic!("expected Text"),
                }
                match &parts[1] {
                    MessageContentPart::Image { image_url, detail } => {
                        assert!(!image_url.contains("sk-multimodal-secret"));
                        assert!(
                            detail
                                .as_deref()
                                .is_some_and(|value| !value.contains("sk-multimodal-secret"))
                        );
                    }
                    _ => panic!("expected Image"),
                }
            }
            other => panic!("expected parts llm content, got {other:?}"),
        }
    }

    #[tokio::test]
    #[serial]
    async fn find_and_ls_filter_sensitive_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let workspace = config.workspace_dir().expect("workspace_dir");
        std::fs::create_dir_all(workspace.join("src")).expect("src");
        std::fs::create_dir_all(workspace.join(".ssh")).expect(".ssh");
        std::fs::write(workspace.join("src/lib.rs"), "pub(crate) fn demo() {}").expect("lib");
        std::fs::write(workspace.join(".env"), "SECRET=1").expect(".env");
        std::fs::write(workspace.join(".ssh/id_rsa"), "private").expect("id_rsa");
        let registry = test_registry(&config);

        let ls_result = registry.execute("ls", json!({}), &test_context()).await;
        assert!(!ls_result.is_error, "{}", ls_result.content);
        assert!(ls_result.content.contains("src/"));
        assert!(!ls_result.content.contains(".env"));
        assert!(!ls_result.content.contains(".ssh/"));

        let find_result = registry
            .execute("find", json!({"pattern": "*"}), &test_context())
            .await;
        assert!(!find_result.is_error, "{}", find_result.content);
        assert!(find_result.content.contains("src/lib.rs"));
        assert!(!find_result.content.contains(".env"));
        assert!(!find_result.content.contains(".ssh/id_rsa"));
    }

    #[tokio::test]
    #[serial]
    async fn read_only_tools_report_true() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let registry = test_registry(&config);

        assert!(registry.is_read_only("read").await);
        assert!(registry.is_read_only("grep").await);
        assert!(registry.is_read_only("find").await);
        assert!(registry.is_read_only("ls").await);
    }

    #[tokio::test]
    #[serial]
    async fn write_tools_report_false() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let registry = test_registry(&config);

        assert!(!registry.is_read_only("bash").await);
        assert!(!registry.is_read_only("write").await);
        assert!(!registry.is_read_only("edit").await);
        assert!(!registry.is_read_only("activate_skill").await);
    }

    #[tokio::test]
    #[serial]
    async fn unknown_tool_is_not_read_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let registry = test_registry(&config);

        assert!(!registry.is_read_only("nonexistent_tool").await);
    }

    #[tokio::test]
    #[serial]
    async fn registered_custom_tool_defaults_to_not_read_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let mut registry = test_registry(&config);
        registry.register_tool(Box::new(StaticTool {
            name: "custom",
            result: ToolResult::success("ok".to_string()),
        }));

        assert!(!registry.is_read_only("custom").await);
    }

    #[tokio::test]
    #[serial]
    async fn mcp_tool_without_manager_defaults_to_not_read_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let registry = test_registry(&config);

        assert!(
            !registry.is_read_only("mcp_some_read_tool").await,
            "MCP tools without an active manager should default to not read-only"
        );
    }

    /// After auto-hydration, activate_skill is no longer the primary injection
    /// path — bash resolves required_env keys independently. This test verifies
    /// that calling activate_skill first does not break injection or redaction.
    #[tokio::test]
    #[serial]
    async fn activate_skill_same_turn_still_works() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let skills_dir = config.skills_dir().expect("skills_dir");

        let skill_dir = skills_dir.join("test-skill");
        std::fs::create_dir_all(&skill_dir).expect("dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: test-skill\ndescription: Test\nrequired_env:\n  - EGOPULSE_TEST_BASH_VAR\n---\nDo stuff\n",
        ).expect("write");

        let env_path = dir.path().join(".env");
        std::fs::write(&env_path, "EGOPULSE_TEST_BASH_VAR=secret-value-12345\n").expect("env");

        let registry = test_registry(&config);
        let context = test_context();

        // activate_skill reports key availability (✓/✗)
        let result = registry
            .execute(
                "activate_skill",
                json!({"skill_name": "test-skill"}),
                &context,
            )
            .await;
        assert!(!result.is_error);
        assert!(result.content.contains("EGOPULSE_TEST_BASH_VAR"));
        assert!(result.content.contains("✓"));
        assert!(
            !result.content.contains("secret-value-12345"),
            "values must not appear in result"
        );

        // bash in same context: auto-hydration + activate_skill env both available
        let result = registry
            .execute(
                "bash",
                json!({"command": "echo $EGOPULSE_TEST_BASH_VAR"}),
                &context,
            )
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            !result.content.contains("secret-value-12345"),
            "secret should be redacted"
        );
        assert!(
            result
                .content
                .contains("[REDACTED:skill_env.EGOPULSE_TEST_BASH_VAR]")
        );
    }

    /// Dynamic-discovery regression: a skill added AFTER ToolRegistry::new
    /// must be picked up by bash auto-hydration without recreating the registry.
    #[tokio::test]
    #[serial]
    async fn skill_added_after_registry_creation_is_auto_hydrated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let skills_dir = config.skills_dir().expect("skills_dir");

        // No skills exist yet when registry is created
        let registry = test_registry(&config);

        // Now add a skill and its dotenv key
        let skill_dir = skills_dir.join("late-skill");
        std::fs::create_dir_all(&skill_dir).expect("dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: late-skill\ndescription: Added after registry\nrequired_env:\n  - EGOPULSE_LATE_SKILL_KEY\n---\nBody\n",
        )
        .expect("write");

        let env_path = dir.path().join(".env");
        std::fs::write(&env_path, "EGOPULSE_LATE_SKILL_KEY=late-secret-value\n").expect("env");

        // Bash should pick up the new skill's required_env without registry recreation
        let fresh_context = test_context();
        let result = registry
            .execute(
                "bash",
                json!({"command": "echo $EGOPULSE_LATE_SKILL_KEY"}),
                &fresh_context,
            )
            .await;
        assert!(!result.is_error);
        assert!(
            !result.content.contains("late-secret-value"),
            "dynamically added skill's secret must be redacted"
        );
        assert!(
            result
                .content
                .contains("[REDACTED:skill_env.EGOPULSE_LATE_SKILL_KEY]"),
            "dynamically added skill's key should be auto-hydrated"
        );
    }

    #[tokio::test]
    #[serial]
    async fn auto_hydration_provides_keys_without_activate_skill() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let skills_dir = config.skills_dir().expect("skills_dir");

        let skill_dir = skills_dir.join("auto-env");
        std::fs::create_dir_all(&skill_dir).expect("dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: auto-env\ndescription: Auto-env skill\nrequired_env:\n  - EGOPULSE_AUTO_HYDRATION_KEY\n---\nBody\n",
        )
        .expect("write");

        let env_path = dir.path().join(".env");
        std::fs::write(&env_path, "EGOPULSE_AUTO_HYDRATION_KEY=secret-auto-value\n").expect("env");

        let registry = test_registry(&config);

        // Fresh context — no activate_skill call
        let fresh_context = test_context();
        let result = registry
            .execute(
                "bash",
                json!({"command": "echo $EGOPULSE_AUTO_HYDRATION_KEY"}),
                &fresh_context,
            )
            .await;
        assert!(!result.is_error);
        // Value should be redacted (auto-hydration injected it)
        assert!(
            !result.content.contains("secret-auto-value"),
            "auto-hydrated secret must not appear in clear text"
        );
        assert!(
            result
                .content
                .contains("[REDACTED:skill_env.EGOPULSE_AUTO_HYDRATION_KEY]"),
            "auto-hydrated secret should be redacted"
        );
    }

    #[tokio::test]
    #[serial]
    async fn non_required_dotenv_keys_not_injected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));

        // No skills with required_env, so nothing should be injected
        let env_path = dir.path().join(".env");
        std::fs::write(&env_path, "TOTALLY_RANDOM_SECRET=should-not-appear\n").expect("env");

        let registry = test_registry(&config);
        let fresh_context = test_context();
        let result = registry
            .execute(
                "bash",
                json!({"command": "echo $TOTALLY_RANDOM_SECRET"}),
                &fresh_context,
            )
            .await;
        assert!(!result.is_error);
        assert!(
            !result.content.contains("should-not-appear"),
            "non-required dotenv keys must not be injected"
        );
        assert!(
            !result.content.contains("[REDACTED"),
            "non-required key should not trigger redaction"
        );
    }

    #[tokio::test]
    #[serial]
    async fn auto_hydrated_secrets_redacted_from_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let skills_dir = config.skills_dir().expect("skills_dir");

        let skill_dir = skills_dir.join("redact-test");
        std::fs::create_dir_all(&skill_dir).expect("dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: redact-test\ndescription: Redaction test\nrequired_env:\n  - EGOPULSE_REDACT_TEST_KEY\n---\nBody\n",
        )
        .expect("write");

        let env_path = dir.path().join(".env");
        std::fs::write(&env_path, "EGOPULSE_REDACT_TEST_KEY=super-secret-999\n").expect("env");

        let registry = test_registry(&config);
        let fresh_context = test_context();

        // Command prints the secret — must be redacted
        let result = registry
            .execute(
                "bash",
                json!({"command": "echo $EGOPULSE_REDACT_TEST_KEY"}),
                &fresh_context,
            )
            .await;
        assert!(!result.is_error);
        assert!(
            !result.content.contains("super-secret-999"),
            "secret value must be redacted from bash output"
        );
        assert!(
            result
                .content
                .contains("[REDACTED:skill_env.EGOPULSE_REDACT_TEST_KEY]"),
            "redacted output should reference the key name"
        );
    }

    #[tokio::test]
    #[serial]
    async fn secret_values_do_not_persist_across_turns() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let skills_dir = config.skills_dir().expect("skills_dir");

        let skill_dir = skills_dir.join("persist-test");
        std::fs::create_dir_all(&skill_dir).expect("dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: persist-test\ndescription: Persist test\nrequired_env:\n  - EGOPULSE_PERSIST_TEST_KEY\n---\nBody\n",
        )
        .expect("write");

        let env_path = dir.path().join(".env");
        std::fs::write(
            &env_path,
            "EGOPULSE_PERSIST_TEST_KEY=persist-secret-value\n",
        )
        .expect("env");

        let registry = test_registry(&config);

        // Turn 1: activate_skill populates skill_env
        let context_turn1 = test_context();
        let result = registry
            .execute(
                "activate_skill",
                json!({"skill_name": "persist-test"}),
                &context_turn1,
            )
            .await;
        assert!(!result.is_error);

        // Verify secret is redacted in turn 1 bash
        let result = registry
            .execute(
                "bash",
                json!({"command": "echo $EGOPULSE_PERSIST_TEST_KEY"}),
                &context_turn1,
            )
            .await;
        assert!(!result.is_error);
        assert!(!result.content.contains("persist-secret-value"));

        // Turn 2: fresh context — activate_skill's skill_env should NOT carry over.
        // However, auto-hydration still resolves from dotenv independently.
        // The test verifies that the skill_env map itself is fresh (empty before auto-resolve).
        let context_turn2 = test_context();
        let env_before = context_turn2.skill_env.lock().expect("skill_env").clone();
        assert!(
            env_before.is_empty(),
            "fresh turn must start with empty skill_env (activate_skill values do not persist)"
        );
    }

    /// Bash injection is always a fresh resolution from the current allowlist
    /// and process env/dotenv. Stale activate_skill values are never used as
    /// fallback. Keys removed from the allowlist are never injected, and
    /// skill_env is cleared when the injected map is empty.
    #[tokio::test]
    #[serial]
    async fn fresh_resolution_wins_over_stale_skill_env() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let skills_dir = config.skills_dir().expect("skills_dir");

        let skill_dir = skills_dir.join("stale-test");
        std::fs::create_dir_all(&skill_dir).expect("dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: stale-test\ndescription: Stale test\nrequired_env:\n  - EGOPULSE_STALE_KEY\n---\nBody\n",
        )
        .expect("write");

        let env_path = dir.path().join(".env");
        std::fs::write(&env_path, "EGOPULSE_STALE_KEY=original-value\n").expect("env");

        let registry = test_registry(&config);
        let context = test_context();

        // activate_skill resolves KEY=original-value into skill_env
        let result = registry
            .execute(
                "activate_skill",
                json!({"skill_name": "stale-test"}),
                &context,
            )
            .await;
        assert!(!result.is_error);

        // Rotate dotenv value — bash must use fresh resolution
        std::fs::write(&env_path, "EGOPULSE_STALE_KEY=rotated-value\n").expect("env");

        let result = registry
            .execute(
                "bash",
                json!({"command": "echo $EGOPULSE_STALE_KEY"}),
                &context,
            )
            .await;
        assert!(!result.is_error);
        assert!(
            !result.content.contains("original-value"),
            "stale activate_skill value must not appear"
        );
        assert!(
            !result.content.contains("rotated-value"),
            "fresh secret value must be redacted"
        );
        assert!(
            result
                .content
                .contains("[REDACTED:skill_env.EGOPULSE_STALE_KEY]"),
            "fresh resolution should be reflected in redaction"
        );

        // Remove value from dotenv while required_env still declares the key
        // → bash must not fall back to the stale activate_skill value
        std::fs::write(&env_path, "").expect("env");

        let result = registry
            .execute(
                "bash",
                json!({"command": "echo $EGOPULSE_STALE_KEY"}),
                &context,
            )
            .await;
        assert!(!result.is_error);
        assert!(
            !result.content.contains("original-value"),
            "stale activate_skill value must not be injected after dotenv removal"
        );
        assert!(
            !result.content.contains("[REDACTED"),
            "unresolved key should not trigger redaction"
        );

        // Restore dotenv, then remove required_env from the skill entirely
        std::fs::write(&env_path, "EGOPULSE_STALE_KEY=still-here\n").expect("env");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: stale-test\ndescription: Stale test\n---\nBody\n",
        )
        .expect("write");

        // Pre-populate skill_env simulating a prior activate_skill call
        let fresh_context = test_context();
        fresh_context.skill_env.lock().expect("skill_env").insert(
            "EGOPULSE_STALE_KEY".to_string(),
            "orphaned-value".to_string(),
        );

        let result = registry
            .execute(
                "bash",
                json!({"command": "echo $EGOPULSE_STALE_KEY"}),
                &fresh_context,
            )
            .await;
        assert!(!result.is_error);
        assert!(
            !result.content.contains("orphaned-value"),
            "key removed from allowlist must not be injected"
        );
        assert!(
            !result.content.contains("[REDACTED"),
            "removed key should not trigger redaction"
        );

        // skill_env must be cleared — empty allowlist → empty injected map → cleared redaction buffer
        let env_after = fresh_context.skill_env.lock().expect("skill_env").clone();
        assert!(
            env_after.is_empty(),
            "skill_env must be cleared when injected map is empty"
        );
    }

    #[tokio::test]
    #[serial]
    async fn mcp_tools_follow_the_agent_scope() {
        // Arrange: one MCP server, one agent with all servers and one agent
        // whose empty allowlist hides every MCP tool.
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let mut config = test_config(dir.path().to_str().expect("utf8"));
        config.agents.insert(
            egopulse_core::config::AgentId::new("restricted"),
            egopulse_core::config::AgentConfig {
                label: "Restricted".to_string(),
                mcp_servers: Some(Vec::new()),
                ..Default::default()
            },
        );
        let workspace = config.workspace_dir().expect("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/mcp_tools_server.py");
        std::fs::write(
            workspace.join("mcp.json"),
            json!({"mcpServers": {"alpha": {
                "transport": "stdio",
                "command": "python3",
                "args": [fixture.to_string_lossy(), "ping"],
            }}})
            .to_string(),
        )
        .expect("write mcp.json");
        let manager = crate::tools::mcp::McpManager::new(
            &workspace,
            crate::test_support::state_root_dotenv(&config),
        )
        .await
        .expect("manager");
        let mut registry = test_registry(&config);
        registry.set_mcp_manager(
            Arc::new(tokio::sync::RwLock::new(manager)),
            crate::tools::mcp::McpSecrets::default(),
        );

        // Act
        let all = registry
            .definitions_async(&crate::tools::mcp::McpScope::for_agent(&config, "default"))
            .await;
        let restricted = registry
            .definitions_async(&crate::tools::mcp::McpScope::for_agent(
                &config,
                "restricted",
            ))
            .await;

        // Assert: definitions follow the scope.
        assert!(
            all.iter()
                .any(|definition| definition.name == "mcp_alpha_ping")
        );
        assert!(
            !restricted
                .iter()
                .any(|definition| definition.name.starts_with("mcp_")),
            "restricted agent must not see MCP tools"
        );

        // Act / Assert: execution follows the same scope.
        let snapshot = Arc::new(egopulse_core::config::manager::ConfigSnapshot::new(
            0,
            config.clone(),
            None,
        ));
        let mut context = test_context();
        context.agent_id = "restricted".to_string();
        context.config_snapshot = Some(Arc::clone(&snapshot));
        let denied = registry
            .execute("mcp_alpha_ping", json!({}), &context)
            .await;
        assert!(denied.is_error);
        assert!(denied.content.contains("Unknown tool"));

        context.agent_id = "default".to_string();
        let allowed = registry
            .execute("mcp_alpha_ping", json!({}), &context)
            .await;
        assert!(
            !allowed.is_error,
            "allowed agent should execute the tool: {}",
            allowed.content
        );
    }

    #[tokio::test]
    #[serial]
    async fn definitions_async_returns_arc() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let registry = test_registry(&config);

        let defs = registry
            .definitions_async(&crate::tools::mcp::McpScope::all())
            .await;

        let ptr = Arc::as_ptr(&defs);
        assert!(!defs.is_empty(), "should have at least one tool definition");
        let defs2 = registry
            .definitions_async(&crate::tools::mcp::McpScope::all())
            .await;
        let ptr2 = Arc::as_ptr(&defs2);
        assert_ne!(ptr, ptr2, "each call should produce a distinct Arc");
    }

    #[tokio::test]
    #[serial]
    async fn no_tool_def_clone_per_iteration() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", dir.path());
        let config = test_config(dir.path().to_str().expect("utf8"));
        let registry = test_registry(&config);

        let tool_defs = registry
            .definitions_async(&crate::tools::mcp::McpScope::all())
            .await;

        let iterations = 10;
        let mut arc_clones = Vec::with_capacity(iterations);
        for _ in 0..iterations {
            arc_clones.push(Arc::clone(&tool_defs));
        }

        let base_ptr = Arc::as_ptr(&tool_defs);
        for clone in &arc_clones {
            assert_eq!(
                Arc::as_ptr(clone),
                base_ptr,
                "Arc::clone must share the same allocation (no deep clone)"
            );
        }
        assert_eq!(
            Arc::strong_count(&tool_defs),
            iterations + 1,
            "all Arc::clones must reference-count the same allocation"
        );
    }
}
