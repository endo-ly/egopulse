//! MCP (Model Context Protocol) クライアント。
//!
//! 外部 MCP server に接続し、tool を動的に LLM に公開する。
//! `mcp.json` / `mcp.d/*.json` から global + workspace の設定をマージし、
//! stdio / streamable_http 両対応で接続する。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use reqwest::header::{HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::time::{Duration, timeout};
use tracing::{info, warn};

use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ContentBlock,
    Implementation, ResourceContents, Tool,
};
use rmcp::service::{DynService, Peer, RoleClient, RunningService, ServiceExt};
use rmcp::transport::{
    IntoTransport, StreamableHttpClientTransport, TokioChildProcess,
    streamable_http_client::StreamableHttpClientTransportConfig,
};

use crate::tools::is_plausible_secret_value;
use egopulse_core::config::secret_ref::{
    DotenvFile, ResolvedValue, StringOrRef, resolve_string_or_ref,
};
use egopulse_core::config::{AgentId, Config, default_state_root};
use egopulse_core::error::{ConfigError, EgoPulseError, McpError};
use egopulse_core::messages::ToolDefinition;

const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 60;
const DEFAULT_CONNECTION_TIMEOUT_SECS: u64 = 30;
const TOOL_NAME_MAX_LEN: usize = 64;

type DynClient = RunningService<RoleClient, Box<dyn DynService<RoleClient>>>;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportType {
    Stdio,
    StreamableHttp,
}

impl fmt::Display for TransportType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdio => write!(f, "stdio"),
            Self::StreamableHttp => write!(f, "streamable_http"),
        }
    }
}

/// Snapshot of MCP server connection state exposed by the runtime health API.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct McpStatus {
    #[serde(default)]
    pub connected: Vec<ConnectedMcpServer>,
    #[serde(default)]
    pub failed: Vec<FailedMcpServer>,
}

/// Connected MCP server information included in [`McpStatus`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ConnectedMcpServer {
    pub name: String,
    pub transport: TransportType,
    pub tools: Vec<String>,
}

/// Failed MCP server information included in [`McpStatus`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FailedMcpServer {
    pub name: String,
    pub error: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct McpServerConfig {
    #[serde(alias = "type")]
    pub transport: TransportType,
    #[serde(default = "default_request_timeout_secs")]
    pub request_timeout_secs: u64,
    /// Limit on connecting and listing the tools, taken together.
    #[serde(default = "default_connection_timeout_secs")]
    connection_timeout_secs: u64,
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, StringOrRef>,
    pub endpoint: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, StringOrRef>,
}

/// `env` / `headers` の値を解決した結果。
///
/// 参照（`{"source": "env"|"exec", ...}`）の解決値は接続のたびに作り直すため、
/// 設定の `McpServerConfig` とは別に保持する。
#[derive(Clone, Debug, Default)]
pub(crate) struct ResolvedMcpSecrets {
    env: HashMap<String, ResolvedValue>,
    headers: HashMap<String, ResolvedValue>,
}

impl ResolvedMcpSecrets {
    fn resolve(
        config: &McpServerConfig,
        dotenv: &HashMap<String, String>,
    ) -> Result<Self, ConfigError> {
        Ok(Self {
            env: resolve_values(&config.env, dotenv)?,
            headers: resolve_values(&config.headers, dotenv)?,
        })
    }

    /// 設定ファイルに書かれたリテラル値だけを取り出す。参照は解決しない
    /// （`exec` を実行しない）。リダクション対象の収集専用。
    fn literals(config: &McpServerConfig) -> Self {
        let literals = |values: &HashMap<String, StringOrRef>| {
            values
                .iter()
                .filter_map(|(key, value)| match value {
                    StringOrRef::Literal(literal) => {
                        Some((key.clone(), ResolvedValue::Literal(literal.clone())))
                    }
                    StringOrRef::Ref(_) => None,
                })
                .collect()
        };
        Self {
            env: literals(&config.env),
            headers: literals(&config.headers),
        }
    }

    /// リダクション対象にする値を `mcp.<server>.<kind>.<key>` 名で返す。
    ///
    /// 参照で宣言された値は秘密として扱い、リテラルは長さとエントロピーが
    /// 十分な場合だけ対象にする。`Authorization: Bearer <token>` は
    /// 値全体に加えて `<token>` 単体も対象にする。
    fn redaction_entries(&self, server: &str) -> Vec<(String, String)> {
        let mut entries = Vec::new();
        for (kind, values) in [("env", &self.env), ("headers", &self.headers)] {
            for (key, resolved) in values {
                let label = format!("mcp.{server}.{kind}.{key}");
                let include = |value: &str| match resolved {
                    ResolvedValue::Literal(_) => is_plausible_secret_value(value),
                    ResolvedValue::EnvRef { .. } | ResolvedValue::ExecRef { .. } => {
                        !value.is_empty()
                    }
                };
                let value = resolved.value();
                if include(value) {
                    entries.push((label.clone(), value.to_string()));
                }
                if let Some(credential) = auth_scheme_credential(value)
                    && include(credential)
                {
                    entries.push((format!("{label}.credential"), credential.to_string()));
                }
            }
        }
        entries
    }
}

fn resolve_values(
    values: &HashMap<String, StringOrRef>,
    dotenv: &HashMap<String, String>,
) -> Result<HashMap<String, ResolvedValue>, ConfigError> {
    let mut resolved = HashMap::with_capacity(values.len());
    for (key, value) in values {
        if let Some(value) = resolve_string_or_ref(Some(value.clone()), dotenv)? {
            resolved.insert(key.clone(), value);
        }
    }
    Ok(resolved)
}

/// `Bearer <token>` のような認証スキーム付きの値から `<token>` を取り出す。
fn auth_scheme_credential(value: &str) -> Option<&str> {
    let (scheme, credential) = value.split_once(char::is_whitespace)?;
    let credential = credential.trim();
    (["bearer", "basic", "token"]
        .iter()
        .any(|known| scheme.eq_ignore_ascii_case(known))
        && !credential.is_empty())
    .then_some(credential)
}

/// 解決済みの MCP `env` / `headers` 値を、ツール出力のリダクションと共有する。
#[derive(Clone, Default)]
pub struct McpSecrets(Arc<std::sync::RwLock<Vec<(String, String)>>>);

impl McpSecrets {
    pub(crate) fn snapshot(&self) -> Vec<(String, String)> {
        self.0.read().expect("mcp secrets lock").clone()
    }

    pub(super) fn replace(&self, entries: Vec<(String, String)>) {
        *self.0.write().expect("mcp secrets lock") = entries;
    }
}

fn default_request_timeout_secs() -> u64 {
    DEFAULT_REQUEST_TIMEOUT_SECS
}

fn default_connection_timeout_secs() -> u64 {
    DEFAULT_CONNECTION_TIMEOUT_SECS
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct McpConfigFile {
    pub mcp_servers: HashMap<String, McpServerConfig>,
}

struct FailedServer {
    name: String,
    config: McpServerConfig,
    error: String,
}

/// MCP servers whose tools are visible to one agent.
///
/// The connection itself is shared by every agent; this scope only decides
/// which definitions are published and which calls the runtime accepts.
#[derive(Debug)]
pub struct McpScope {
    /// `None` keeps every configured server; `Some` is an allowlist.
    allowed: Option<HashSet<String>>,
}

impl McpScope {
    /// Every configured server is visible.
    pub fn all() -> Self {
        Self { allowed: None }
    }

    /// No MCP server is visible.
    pub(crate) fn none() -> Self {
        Self {
            allowed: Some(HashSet::new()),
        }
    }

    /// Builds a scope from an agent's `mcp_servers` setting.
    ///
    /// `None` inherits every server, matching the field's default. An empty
    /// list hides all MCP tools from the agent.
    pub(crate) fn from_servers(servers: Option<&[String]>) -> Self {
        match servers {
            None => Self::all(),
            Some(servers) => Self {
                allowed: Some(servers.iter().cloned().collect()),
            },
        }
    }

    /// Resolves the scope of `agent_id` in `config`.
    ///
    /// An agent missing from the configuration has no MCP access; turns for
    /// such an agent cannot be created because LLM resolution fails first.
    pub fn for_agent(config: &Config, agent_id: &str) -> Self {
        config
            .agents
            .get(&AgentId::new(agent_id))
            .map(|agent| Self::from_servers(agent.mcp_servers.as_deref()))
            .unwrap_or_else(Self::none)
    }

    /// Whether tools from `server` are visible in this scope.
    pub(crate) fn allows(&self, server: &str) -> bool {
        match &self.allowed {
            None => true,
            Some(allowed) => allowed.contains(server),
        }
    }
}

pub struct McpManager {
    dotenv: DotenvFile,
    secrets: McpSecrets,
    /// Redaction entries for the literal values of every server definition in
    /// the config files, connected or not: the files stay readable even while
    /// a server is down.
    configured_secrets: Vec<(String, String)>,
    /// Synchronously locked in-memory server/tool registry. Holding this guard
    /// across `.await` is denied at compile time via `await_holding_lock`.
    state: std::sync::RwLock<McpManagerState>,
}

#[derive(Default)]
struct McpManagerState {
    servers: Vec<ConnectedServer>,
    failed_servers: Vec<FailedServer>,
    /// Assigned LLM-visible name per `(server index, original tool name)`.
    tool_names: HashMap<(usize, String), String>,
    /// Pre-computed index: assigned tool name → (server index, original tool name).
    tool_name_index: HashMap<String, (usize, String)>,
}

struct ConnectedServer {
    name: String,
    config: McpServerConfig,
    resolved: ResolvedMcpSecrets,
    client: DynClient,
    cached_tools: Vec<Tool>,
}

pub fn mcp_config_paths(workspace_dir: &Path) -> Result<Vec<PathBuf>, ConfigError> {
    let state_root = default_state_root()?;
    Ok(vec![
        state_root.join("mcp.json"),
        state_root.join("mcp.d"),
        workspace_dir.join("mcp.json"),
        workspace_dir.join("mcp.d"),
    ])
}

/// Every server definition found in the config files in precedence order,
/// including definitions a later file overrides. Collecting into a map lets
/// later definitions (workspace over global) win.
fn load_all_server_configs(
    workspace_dir: &Path,
) -> Result<Vec<(String, McpServerConfig)>, ConfigError> {
    let paths = mcp_config_paths(workspace_dir)?;
    let mut all = Vec::new();

    for path in &paths {
        if path.is_dir() {
            if let Ok(entries) = std::fs::read_dir(path) {
                let mut json_files: Vec<PathBuf> = entries
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.path())
                    .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
                    .collect();
                json_files.sort();
                for file_path in json_files {
                    let file_config = match read_mcp_config_file(&file_path) {
                        Ok(config) => config,
                        Err(error) => {
                            warn!(path = %file_path.display(), "skipping MCP config: {error}");
                            continue;
                        }
                    };
                    all.extend(file_config.mcp_servers);
                }
            }
        } else if path.extension().is_some_and(|ext| ext == "json") && path.exists() {
            let file_config = match read_mcp_config_file(path) {
                Ok(config) => config,
                Err(error) => {
                    warn!(path = %path.display(), "skipping MCP config: {error}");
                    continue;
                }
            };
            all.extend(file_config.mcp_servers);
        }
    }

    Ok(all)
}

/// The effective server definitions (a later file overrides an earlier one
/// of the same name), sorted by name.
pub fn configured_server_definitions(
    workspace_dir: &Path,
) -> Result<Vec<(String, McpServerConfig)>, ConfigError> {
    let mut servers: HashMap<String, McpServerConfig> = HashMap::new();
    for (name, config) in load_all_server_configs(workspace_dir)? {
        servers.insert(name, config);
    }
    let mut servers: Vec<_> = servers.into_iter().collect();
    servers.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(servers)
}

fn read_mcp_config_file(path: &Path) -> Result<McpConfigFile, McpError> {
    let contents = egopulse_core::util::fs::read_to_string_bounded(
        path,
        egopulse_core::config::MAX_CONFIG_FILE_BYTES,
    )
    .map_err(|source| McpError::ConfigReadFailed {
        path: path.to_path_buf(),
        source,
    })?;
    serde_json::from_str(&contents).map_err(|detail| McpError::ConfigParseFailed {
        path: path.to_path_buf(),
        detail: detail.to_string(),
    })
}

pub(crate) fn sanitize_tool_name(server: &str, tool: &str) -> String {
    let sanitize = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    let server_part = sanitize(server);
    let tool_part = sanitize(tool);
    let full = format!("mcp_{server_part}_{tool_part}");
    if full.len() > TOOL_NAME_MAX_LEN {
        let hash = sha2_short(&full);
        format!("mcp_{hash}")
    } else {
        full
    }
}

fn sha2_short(input: &str) -> String {
    sha2_hex(input, 4)
}

fn sha2_hex(input: &str, bytes: usize) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let result = hasher.finalize();
    result[..bytes].iter().map(|b| format!("{b:02x}")).collect()
}

impl McpManager {
    /// `dotenv` は MCP 設定の秘密参照（`{"source": "env", ...}`）の解決元。
    pub async fn new(workspace_dir: &Path, dotenv: DotenvFile) -> Result<Self, ConfigError> {
        let file_configs = load_all_server_configs(workspace_dir)?;
        let configured_secrets = collect_configured_secrets(&file_configs);
        // Sorted by name so that the server order never depends on which
        // connection completes first.
        let configs: BTreeMap<String, McpServerConfig> = file_configs.into_iter().collect();
        let total = configs.len();
        let connections = configs.into_iter().map(|(name, config)| async {
            let result = connect_server(&name, &config, workspace_dir, &dotenv).await;
            (name, config, result)
        });
        let mut servers = Vec::new();
        let mut failed_servers = Vec::new();

        for (name, config, result) in futures_util::future::join_all(connections).await {
            match result {
                Ok((client, tools, resolved)) => {
                    let tool_display_names: Vec<String> =
                        tools.iter().map(|tool| tool.name.to_string()).collect();

                    tracing::info!(
                        server = name,
                        tools = ?tool_display_names,
                        "MCP server connected"
                    );
                    servers.push(ConnectedServer {
                        name,
                        config,
                        resolved,
                        client,
                        cached_tools: tools,
                    });
                }
                Err(error) => {
                    warn!(server = name, "MCP server connection failed: {error}");
                    failed_servers.push(FailedServer {
                        name,
                        config,
                        error: error.to_string(),
                    });
                }
            }
        }

        tracing::info!(
            connected = servers.len(),
            total,
            "MCP initialization complete"
        );
        let mut state = McpManagerState {
            servers,
            failed_servers,
            tool_names: HashMap::new(),
            tool_name_index: HashMap::new(),
        };
        state.rebuild_tool_names();
        let manager = Self {
            dotenv,
            secrets: McpSecrets::default(),
            configured_secrets,
            state: std::sync::RwLock::new(state),
        };
        manager.publish_secrets();
        Ok(manager)
    }

    fn read_state(&self) -> std::sync::RwLockReadGuard<'_, McpManagerState> {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write_state(&self) -> std::sync::RwLockWriteGuard<'_, McpManagerState> {
        self.state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Handle to the resolved header/env values of connected servers, kept
    /// current across reconnects, for output redaction.
    pub fn secrets(&self) -> McpSecrets {
        self.secrets.clone()
    }

    fn publish_secrets(&self) {
        let mut entries = self.configured_secrets.clone();
        {
            let state = self.read_state();
            entries.extend(
                state
                    .servers
                    .iter()
                    .flat_map(|server| server.resolved.redaction_entries(&server.name)),
            );
        }
        self.secrets.replace(entries);
    }

    /// Closes every connected server concurrently.
    ///
    /// Stdio servers get their stdin closed and a grace period to exit. Whatever
    /// is left of their process group is then terminated and finally killed,
    /// which takes about 6 seconds at most. Tool lookups return
    /// "unknown tool" afterwards, so call this only once the runtime has
    /// drained its turns.
    pub async fn shutdown(&self) {
        let servers = {
            let mut state = self.write_state();
            state.tool_names.clear();
            state.tool_name_index.clear();
            std::mem::take(&mut state.servers)
        };
        self.secrets.replace(Vec::new());
        let closes = servers.into_iter().map(|server| async move {
            if let Err(error) = server.client.cancel().await {
                warn!(server = %server.name, %error, "failed to close MCP server");
            }
        });
        futures_util::future::join_all(closes).await;
    }

    fn failed_server_configs(&self) -> Vec<(String, McpServerConfig)> {
        self.read_state()
            .failed_servers
            .iter()
            .map(|server| (server.name.clone(), server.config.clone()))
            .collect()
    }

    /// Connects `targets` concurrently, publishing each server as soon as it is
    /// ready. Returns whether any of them was connected.
    async fn reconnect(
        &self,
        targets: Vec<(String, McpServerConfig)>,
        workspace_dir: &Path,
    ) -> bool {
        let attempts = targets.into_iter().map(|(name, config)| async move {
            match connect_server(&name, &config, workspace_dir, &self.dotenv).await {
                Ok((client, tools, resolved)) => {
                    self.apply_reconnected_server(name, config, resolved, client, tools)
                }
                Err(error) => {
                    warn!(server = %name, "MCP server reconnect failed: {error}");
                    self.update_failed_server_error(&name, error.to_string());
                    false
                }
            }
        });
        futures_util::future::join_all(attempts)
            .await
            .contains(&true)
    }

    fn apply_reconnected_server(
        &self,
        name: String,
        config: McpServerConfig,
        resolved: ResolvedMcpSecrets,
        client: DynClient,
        tools: Vec<Tool>,
    ) -> bool {
        let applied = {
            let mut state = self.write_state();
            if state.servers.iter().any(|connected| connected.name == name) {
                return false;
            }
            let Some(failed_index) = state
                .failed_servers
                .iter()
                .position(|failed| failed.name == name)
            else {
                return false;
            };

            let tool_display_names: Vec<String> =
                tools.iter().map(|tool| tool.name.to_string()).collect();

            info!(
                server = %name,
                tools = ?tool_display_names,
                "MCP server reconnected"
            );
            state.failed_servers.remove(failed_index);
            state.servers.push(ConnectedServer {
                name,
                config,
                resolved,
                client,
                cached_tools: tools,
            });
            state.rebuild_tool_names();
            true
        };
        if applied {
            self.publish_secrets();
        }
        applied
    }

    fn update_failed_server_error(&self, name: &str, error: String) {
        let mut state = self.write_state();
        if let Some(server) = state
            .failed_servers
            .iter_mut()
            .find(|server| server.name == name)
        {
            server.error = error;
        }
    }

    /// 現在の接続状態をスナップショットとして返す。
    pub fn status_snapshot(&self) -> McpStatus {
        let state = self.read_state();
        let mut connected: Vec<ConnectedMcpServer> = state
            .servers
            .iter()
            .map(|server| {
                let tools: Vec<String> = server
                    .cached_tools
                    .iter()
                    .map(|t| t.name.as_ref().to_string())
                    .collect();
                ConnectedMcpServer {
                    name: server.name.clone(),
                    transport: server.config.transport,
                    tools,
                }
            })
            .collect();

        let mut failed: Vec<FailedMcpServer> = state
            .failed_servers
            .iter()
            .map(|server| FailedMcpServer {
                name: server.name.clone(),
                error: server.error.clone(),
            })
            .collect();

        connected.sort_by(|a, b| a.name.cmp(&b.name));
        failed.sort_by(|a, b| a.name.cmp(&b.name));

        McpStatus { connected, failed }
    }

    pub(crate) fn all_tool_definitions(&self, scope: &McpScope) -> Vec<ToolDefinition> {
        let state = self.read_state();
        let mut definitions: Vec<ToolDefinition> = state
            .tool_names
            .iter()
            .filter_map(|((server_idx, tool_name), assigned_name)| {
                let server = state.servers.get(*server_idx)?;
                if !scope.allows(&server.name) {
                    return None;
                }
                let tool = server
                    .cached_tools
                    .iter()
                    .find(|tool| tool.name.as_ref() == tool_name)?;
                Some(tool_definition(assigned_name, tool))
            })
            .collect();
        definitions.sort_by(|a, b| a.name.cmp(&b.name));
        definitions
    }

    /// Returns `true` if the MCP tool's annotations indicate it is read-only.
    ///
    /// Returns `false` if the tool is not found, has no annotations, or
    /// `read_only_hint` is not explicitly `true`.
    pub(crate) fn is_tool_read_only(&self, sanitized_name: &str) -> bool {
        let state = self.read_state();
        let Some((server_idx, original_name)) = state.tool_name_index.get(sanitized_name) else {
            return false;
        };
        let Some(server) = state.servers.get(*server_idx) else {
            return false;
        };
        server
            .cached_tools
            .iter()
            .find(|t| t.name.as_ref() == original_name)
            .and_then(|t| t.annotations.as_ref())
            .and_then(|a| a.read_only_hint)
            .unwrap_or(false)
    }

    /// Resolves the connection details needed to execute an MCP tool without
    /// keeping the manager lock held across the remote call.
    pub(super) fn resolve_tool_execution(
        &self,
        sanitized_name: &str,
        scope: &McpScope,
    ) -> Option<PreparedMcpCall> {
        let state = self.read_state();
        let (server_idx, original_name) = state.tool_name_index.get(sanitized_name)?;
        let server = state.servers.get(*server_idx)?;
        if !scope.allows(&server.name) {
            return None;
        }
        Some(PreparedMcpCall {
            server_name: server.name.clone(),
            original_tool_name: original_name.clone(),
            request_timeout_secs: server.config.request_timeout_secs,
            peer: server.client.peer().clone(),
        })
    }
}

impl McpManagerState {
    /// Recomputes assigned tool names and the execution lookup after a
    /// connection change.
    ///
    /// Names are derived from the complete set of connected tools so that a
    /// collision introduced by a reconnect cannot make a published tool
    /// unresolvable.
    fn rebuild_tool_names(&mut self) {
        self.tool_names = resolve_tool_names(
            self.servers
                .iter()
                .map(|server| (server.name.as_str(), server.cached_tools.as_slice())),
        );
        self.tool_name_index = self
            .tool_names
            .iter()
            .map(|((server_idx, tool_name), assigned)| {
                (assigned.clone(), (*server_idx, tool_name.clone()))
            })
            .collect();
        for ((server_idx, tool_name), assigned) in &self.tool_names {
            let Some(server) = self.servers.get(*server_idx) else {
                continue;
            };
            if assigned.as_str() != sanitize_tool_name(&server.name, tool_name) {
                info!(
                    server = %server.name,
                    tool = %tool_name,
                    assigned = %assigned,
                    "MCP tool name collision; using a disambiguated name"
                );
            }
        }
    }
}

/// A resolved MCP tool call ready to run outside the manager lock.
pub(super) struct PreparedMcpCall {
    server_name: String,
    original_tool_name: String,
    request_timeout_secs: u64,
    peer: Peer<RoleClient>,
}

impl PreparedMcpCall {
    pub(super) async fn call_tool(self, input: serde_json::Value) -> Result<String, McpError> {
        let PreparedMcpCall {
            server_name,
            original_tool_name,
            request_timeout_secs,
            peer,
        } = self;
        let request_timeout = Duration::from_secs(request_timeout_secs);
        let arguments = match input {
            serde_json::Value::Object(map) => map,
            other => {
                return Err(McpError::ToolCallFailed {
                    server: server_name,
                    tool: original_tool_name,
                    detail: format!("expected JSON object for arguments, got {}", other),
                });
            }
        };
        let params =
            CallToolRequestParams::new(original_tool_name.clone()).with_arguments(arguments);

        let result = match timeout(request_timeout, peer.call_tool(params)).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => {
                return Err(McpError::ToolCallFailed {
                    server: server_name,
                    tool: original_tool_name,
                    detail: error.to_string(),
                });
            }
            Err(_) => {
                return Err(McpError::ToolCallFailed {
                    server: server_name,
                    tool: original_tool_name,
                    detail: format!("timed out after {}s", request_timeout_secs),
                });
            }
        };

        let output = format_mcp_tool_result(result);
        Ok(truncate_to_max_bytes(output))
    }
}

/// Gives a server that was still starting up time to become ready, instead of
/// adding more connection attempts to the startup load.
const INITIAL_RECONNECT_DELAY: Duration = Duration::from_secs(5);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(300);

/// Retries the MCP servers that failed during startup until all are connected.
///
/// Servers are only ever marked as failed during startup, so nothing is left to
/// retry once the failed set is empty.
pub async fn run_reconnect_loop(
    mcp_manager: Arc<McpManager>,
    workspace_dir: PathBuf,
    shutdown: tokio_util::sync::CancellationToken,
) -> Result<(), EgoPulseError> {
    let mut delay = INITIAL_RECONNECT_DELAY;
    loop {
        let targets = mcp_manager.failed_server_configs();
        if targets.is_empty() {
            return Ok(());
        }

        tokio::select! {
            _ = shutdown.cancelled() => return Ok(()),
            _ = tokio::time::sleep(delay) => {}
        }

        let reconnected = tokio::select! {
            _ = shutdown.cancelled() => return Ok(()),
            reconnected = mcp_manager.reconnect(targets, &workspace_dir) => reconnected,
        };
        delay = if reconnected {
            INITIAL_RECONNECT_DELAY
        } else {
            (delay * 2).min(MAX_RECONNECT_DELAY)
        };
    }
}

fn truncate_to_max_bytes(output: String) -> String {
    let max = super::DEFAULT_MAX_BYTES;
    if output.len() <= max {
        return output;
    }
    let mut cut = max;
    while cut > 0 && !output.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}\n... (output truncated to {max} bytes)", &output[..cut])
}

fn format_mcp_tool_result(result: CallToolResult) -> String {
    let mut parts: Vec<String> = result.content.into_iter().map(format_mcp_content).collect();

    if let Some(structured) = result.structured_content {
        parts.push(format!(
            "[structured_content: {}]",
            serde_json::to_string(&structured).unwrap_or_default()
        ));
    }

    let output = parts.join("\n");
    if output.is_empty() {
        if result.is_error == Some(true) {
            "[error]".to_string()
        } else {
            "(no output)".to_string()
        }
    } else {
        output
    }
}

fn format_mcp_content(content: ContentBlock) -> String {
    match content {
        ContentBlock::Text(text) => text.text,
        ContentBlock::Image(image) => {
            format!("[image: {} ({} bytes)]", image.mime_type, image.data.len())
        }
        ContentBlock::Resource(resource) => {
            let description = match resource.resource {
                ResourceContents::TextResourceContents { uri, mime_type, .. } => {
                    format!(
                        "resource: {uri} ({})",
                        mime_type.as_deref().unwrap_or("unknown")
                    )
                }
                ResourceContents::BlobResourceContents { uri, mime_type, .. } => {
                    format!(
                        "blob: {uri} ({})",
                        mime_type.as_deref().unwrap_or("unknown")
                    )
                }
                _ => "resource (unsupported contents)".to_string(),
            };
            format!("[{description}]")
        }
        ContentBlock::Audio(audio) => {
            format!("[audio: {} ({} bytes)]", audio.mime_type, audio.data.len())
        }
        ContentBlock::ResourceLink(link) => {
            format!("[resource_link: {} ({})]", link.uri, link.name)
        }
        _ => "[unsupported content]".to_string(),
    }
}

/// Assigns the LLM-visible name of every connected tool.
///
/// The base name is `mcp_{server}_{tool}`. Two pairs can sanitize to the same
/// base name (for example server `a` with tool `b_c` and server `a_b` with
/// tool `c`), so every member of a collision group gets a suffix derived from
/// its exact server and tool names. The mapping therefore depends only on the
/// set of names, never on connection order, and both definition publication
/// and execution use it.
fn resolve_tool_names<'a>(
    servers: impl IntoIterator<Item = (&'a str, &'a [Tool])>,
) -> HashMap<(usize, String), String> {
    let mut entries: Vec<(usize, &str, String, String)> = Vec::new();
    for (server_idx, (server, tools)) in servers.into_iter().enumerate() {
        for tool in tools {
            let tool_name = tool.name.to_string();
            let base = sanitize_tool_name(server, &tool_name);
            entries.push((server_idx, server, tool_name, base));
        }
    }

    let mut base_counts: HashMap<String, usize> = HashMap::new();
    for (_, _, _, base) in &entries {
        *base_counts.entry(base.clone()).or_default() += 1;
    }

    entries
        .into_iter()
        .map(|(server_idx, server, tool_name, base)| {
            let name = if base_counts[&base] == 1 {
                base
            } else {
                disambiguate_tool_name(&base, server, &tool_name)
            };
            ((server_idx, tool_name), name)
        })
        .collect()
}

/// Appends a hash of the exact server and tool names so that colliding
/// sanitized names stay distinct regardless of connection order.
fn disambiguate_tool_name(base: &str, server: &str, tool: &str) -> String {
    let suffix = sha2_hex(&format!("{server}\u{0}{tool}"), 8);
    let max_base_len = TOOL_NAME_MAX_LEN.saturating_sub(suffix.len() + 1);
    // Base names are ASCII because `sanitize_tool_name` replaces every other
    // character with `_`.
    let base = &base[..base.len().min(max_base_len)];
    format!("{base}_{suffix}")
}

fn tool_definition(name: &str, tool: &Tool) -> ToolDefinition {
    ToolDefinition {
        name: name.to_string(),
        description: tool.description.clone().unwrap_or_default().to_string(),
        parameters: serde_json::to_value(&tool.input_schema)
            .unwrap_or(serde_json::json!({"type": "object", "properties": {}})),
    }
}

/// 秘密参照を解決してから接続する。参照が解決できないサーバーは接続せず、
/// 平文へのフォールバックもしない。
async fn connect_server(
    name: &str,
    config: &McpServerConfig,
    workspace_dir: &Path,
    dotenv: &DotenvFile,
) -> Result<(DynClient, Vec<Tool>, ResolvedMcpSecrets), McpError> {
    validate_timeouts(name, config)?;
    let resolved = resolve_server_secrets(name, config, dotenv).await?;
    let (client, tools) = match config.transport {
        TransportType::Stdio => connect_stdio(name, config, &resolved, workspace_dir).await?,
        TransportType::StreamableHttp => connect_http(name, config, &resolved).await?,
    };
    Ok((client, tools, resolved))
}

/// Checked per server rather than while parsing, where one bad value would
/// discard every server defined in the same file.
fn validate_timeouts(name: &str, config: &McpServerConfig) -> Result<(), McpError> {
    for (key, secs) in [
        ("request_timeout_secs", config.request_timeout_secs),
        ("connection_timeout_secs", config.connection_timeout_secs),
    ] {
        if secs == 0 {
            return Err(McpError::ConnectionFailed {
                server: name.to_string(),
                detail: format!("invalid configuration: {key} must be at least 1"),
            });
        }
    }
    Ok(())
}

/// 設定ファイルにある全 server 定義（上書きされたものを含む）のリテラル値を集める。
///
/// server が停止中でも設定ファイルは読めるため、そこに書かれた値を伏せる。
/// 参照の値はファイルに無い（`env` は `.env` にあり別途伏せる。`exec` は接続時に
/// 解決した値を伏せる）ため解決せず、使われない定義の `exec` も実行しない。
fn collect_configured_secrets(file_configs: &[(String, McpServerConfig)]) -> Vec<(String, String)> {
    file_configs
        .iter()
        .flat_map(|(name, config)| ResolvedMcpSecrets::literals(config).redaction_entries(name))
        .collect()
}

/// `exec` 参照はコマンドを同期実行するため、ランタイムを塞がないよう別スレッドで解決する。
async fn resolve_server_secrets(
    name: &str,
    config: &McpServerConfig,
    dotenv: &DotenvFile,
) -> Result<ResolvedMcpSecrets, McpError> {
    let config = config.clone();
    let dotenv = dotenv.clone();
    let to_error = |detail: String| McpError::ConnectionFailed {
        server: name.to_string(),
        detail,
    };
    tokio::task::spawn_blocking(move || ResolvedMcpSecrets::resolve(&config, &dotenv.read()))
        .await
        .map_err(|error| to_error(format!("secret resolution task failed: {error}")))?
        .map_err(|error| to_error(format!("secret resolution failed: {error}")))
}

async fn connect_stdio(
    name: &str,
    config: &McpServerConfig,
    resolved: &ResolvedMcpSecrets,
    workspace_dir: &Path,
) -> Result<(DynClient, Vec<Tool>), McpError> {
    let command_str = config
        .command
        .as_deref()
        .ok_or_else(|| McpError::ConnectionFailed {
            server: name.to_string(),
            detail: "stdio transport requires 'command' field".to_string(),
        })?;

    let mut cmd = Command::new(command_str);
    cmd.args(&config.args);
    cmd.current_dir(workspace_dir);
    cmd.envs(resolved.env.iter().map(|(key, value)| (key, value.value())));

    // rmcp kills the process group from a spawned task when the transport is
    // dropped. That task never runs once the runtime itself is shutting down.
    cmd.kill_on_drop(true);

    let transport = TokioChildProcess::new(cmd).map_err(|error| McpError::ConnectionFailed {
        server: name.to_string(),
        detail: error.to_string(),
    })?;
    initialize_client(name, config, transport).await
}

async fn connect_http(
    name: &str,
    config: &McpServerConfig,
    resolved: &ResolvedMcpSecrets,
) -> Result<(DynClient, Vec<Tool>), McpError> {
    let endpoint = config
        .endpoint
        .as_deref()
        .ok_or_else(|| McpError::ConnectionFailed {
            server: name.to_string(),
            detail: "streamable_http transport requires 'endpoint' field".to_string(),
        })?;

    let mut transport_config =
        StreamableHttpClientTransportConfig::with_uri(endpoint).reinit_on_expired_session(true);

    for (key, value) in &resolved.headers {
        let value = value.value();
        if key.eq_ignore_ascii_case("authorization") {
            transport_config = transport_config.auth_header(value);
        } else if let (Ok(header_name), Ok(header_value)) =
            (HeaderName::from_str(key), HeaderValue::from_str(value))
        {
            let mut map: HashMap<HeaderName, HeaderValue> =
                std::mem::take(&mut transport_config.custom_headers);
            map.insert(header_name, header_value);
            transport_config.custom_headers = map;
        } else {
            warn!(
                server = name,
                header = %key,
                "skipping invalid HTTP header in MCP config"
            );
        }
    }

    let transport = StreamableHttpClientTransport::from_config(transport_config);
    initialize_client(name, config, transport).await
}

/// Completes the handshake and lists the tools, both within the server's
/// `connection_timeout_secs`.
async fn initialize_client<T, E, A>(
    name: &str,
    config: &McpServerConfig,
    transport: T,
) -> Result<(DynClient, Vec<Tool>), McpError>
where
    T: IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let client_info = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("egopulse", env!("CARGO_PKG_VERSION")),
    );
    let initialize = async {
        let client = client_info
            .into_dyn()
            .serve(transport)
            .await
            .map_err(|error| McpError::ConnectionFailed {
                server: name.to_string(),
                detail: error.to_string(),
            })?;
        let tools = client
            .list_all_tools()
            .await
            .map_err(|error| McpError::ToolListFailed {
                server: name.to_string(),
                detail: error.to_string(),
            })?;
        Ok((client, tools))
    };
    timeout(
        Duration::from_secs(config.connection_timeout_secs),
        initialize,
    )
    .await
    .unwrap_or_else(|_| {
        Err(McpError::ConnectionFailed {
            server: name.to_string(),
            detail: format!(
                "connection and tool listing timed out after {}s",
                config.connection_timeout_secs
            ),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::test_support::process_running;
    use egopulse_core::config::secret_ref::SecretSource;
    use egopulse_core::test_support::EnvVarGuard;
    use serial_test::serial;

    fn tool(name: &str) -> Tool {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "inputSchema": {"type": "object", "properties": {}},
        }))
        .expect("tool")
    }

    #[cfg(target_os = "linux")]
    struct TestProcessGroup(u32);

    #[cfg(target_os = "linux")]
    impl Drop for TestProcessGroup {
        fn drop(&mut self) {
            // SAFETY: this PID names a dedicated group created by this test.
            unsafe {
                libc::kill(-(self.0 as i32), libc::SIGKILL);
            }
        }
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn stdio_transport_shutdown_kills_child_after_launcher_exits() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("child.pid");
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("sleep 60 & echo $! > \"$1\"; exit 0")
            .arg("sh")
            .arg(&pid_file);
        let mut transport = TokioChildProcess::new(command).expect("transport");
        let parent = transport.id().expect("parent pid");
        let _cleanup = TestProcessGroup(parent);
        let child = timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&pid_file)
                    && let Ok(pid) = text.trim().parse::<u32>()
                    && !process_running(parent)
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("launcher must exit first");
        assert!(process_running(child));

        // Act
        timeout(Duration::from_secs(5), transport.graceful_shutdown())
            .await
            .expect("shutdown must not hang")
            .expect("shutdown");

        // Assert
        timeout(Duration::from_secs(2), async {
            while process_running(child) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("child must not outlive transport");
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn manager_cancels_multiple_stdio_servers_concurrently_and_preserves_graceful_exit() {
        // Arrange: real MCP handshakes, including a launcher which leaves a
        // live server behind, an unresponsive tree and an EOF-aware server.
        let dir = tempfile::tempdir().unwrap();
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/mcp_stdio_server.py");
        let manager = McpManager {
            dotenv: DotenvFile::default(),
            secrets: McpSecrets::default(),
            configured_secrets: Vec::new(),
            state: std::sync::RwLock::new(McpManagerState::default()),
        };
        let mut cleanups = Vec::new();
        let mut pids = Vec::new();
        for mode in ["early", "waiting", "graceful"] {
            let config: McpServerConfig = serde_json::from_value(serde_json::json!({
                "transport": "stdio", "command": "python3", "args": [fixture, dir.path(), mode]
            }))
            .unwrap();
            // Install failure cleanup before connecting (including handshake failures).
            let resolved = ResolvedMcpSecrets::default();
            let connecting = connect_stdio(mode, &config, &resolved, dir.path());
            let (connected, launcher) = tokio::join!(connecting, async {
                timeout(Duration::from_secs(2), async {
                    loop {
                        if let Ok(text) =
                            std::fs::read_to_string(dir.path().join(format!("{mode}.launcher")))
                        {
                            break TestProcessGroup(text.trim().parse().unwrap());
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap()
            });
            cleanups.push(launcher);
            let (client, tools) = connected.unwrap();
            let pid: u32 = std::fs::read_to_string(dir.path().join(format!("{mode}.pid")))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert!(process_running(pid));
            pids.push(pid);
            manager.write_state().servers.push(ConnectedServer {
                name: mode.to_string(),
                config,
                resolved: ResolvedMcpSecrets::default(),
                client,
                cached_tools: tools,
            });
        }

        // Act: two stubborn groups each require 3s; sequential close exceeds 5s.
        timeout(Duration::from_secs(5), manager.shutdown())
            .await
            .expect("parallel shutdown must be bounded");

        // Assert
        timeout(Duration::from_secs(2), async {
            while pids.iter().any(|pid| process_running(*pid)) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("all servers must stop");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("graceful.closed")).unwrap(),
            "closed"
        );
        assert!(manager.read_state().servers.is_empty());
        assert!(manager.read_state().tool_name_index.is_empty());
        assert!(cleanups.iter().all(|group| !process_running(group.0)));
    }

    #[test]
    fn config_paths_include_global_and_workspace() {
        let workspace = Path::new("/tmp/test-workspace");
        let paths = mcp_config_paths(workspace).unwrap();
        assert_eq!(paths.len(), 4);
        assert!(paths[0].ends_with("mcp.json"));
        assert!(paths[1].ends_with("mcp.d"));
        assert_eq!(paths[2], workspace.join("mcp.json"));
        assert_eq!(paths[3], workspace.join("mcp.d"));
    }

    #[test]
    fn sanitize_normalizes_special_chars() {
        assert_eq!(
            sanitize_tool_name("my-server", "read_file"),
            "mcp_my_server_read_file"
        );
        assert_eq!(sanitize_tool_name("db", "query(1)"), "mcp_db_query_1_");
    }

    #[test]
    fn sanitize_truncates_long_names() {
        let long_server = "a".repeat(30);
        let long_tool = "b".repeat(40);
        let result = sanitize_tool_name(&long_server, &long_tool);
        assert!(result.starts_with("mcp_"));
        assert!(result.len() <= 64);
    }

    #[test]
    fn scope_semantics_follow_the_agent_setting() {
        // Arrange / Act
        let all = McpScope::all();
        let listed = McpScope::from_servers(Some(&["github".to_string()]));
        let empty = McpScope::from_servers(Some(&[]));
        let inherited = McpScope::from_servers(None);

        // Assert
        assert!(all.allows("anything"));
        assert!(listed.allows("github"));
        assert!(!listed.allows("filesystem"));
        assert!(!empty.allows("github"));
        assert!(inherited.allows("filesystem"));
    }

    #[test]
    fn scope_for_agent_reads_the_agent_allowlist() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config =
            egopulse_core::test_support::test_config(dir.path().to_str().expect("utf8"));
        config.agents.insert(
            AgentId::new("reviewer"),
            egopulse_core::config::AgentConfig {
                label: "Reviewer".to_string(),
                mcp_servers: Some(vec!["github".to_string()]),
                ..Default::default()
            },
        );

        // Act
        let reviewer = McpScope::for_agent(&config, "reviewer");
        let default_agent = McpScope::for_agent(&config, "default");
        let unknown = McpScope::for_agent(&config, "ghost");

        // Assert
        assert!(reviewer.allows("github"));
        assert!(!reviewer.allows("filesystem"));
        assert!(default_agent.allows("filesystem"));
        assert!(!unknown.allows("filesystem"));
    }

    #[tokio::test]
    #[serial]
    async fn manager_scopes_definitions_and_calls_to_allowed_servers() {
        // Arrange: two servers expose one tool each.
        let dir = tempfile::tempdir().expect("tempdir");
        let state_root = dir.path().join(".egopulse");
        let workspace = state_root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/mcp_tools_server.py")
            .to_string_lossy()
            .to_string();
        let servers = serde_json::json!({"mcpServers": {
            "alpha": {"transport": "stdio", "command": "python3", "args": [fixture, "ping"]},
            "beta": {"transport": "stdio", "command": "python3", "args": [fixture, "pong"]},
        }});
        std::fs::write(state_root.join("mcp.json"), servers.to_string()).expect("write mcp.json");
        let _home = EnvVarGuard::set("HOME", dir.path());

        let manager = McpManager::new(&workspace, DotenvFile::default())
            .await
            .expect("manager");
        let alpha_only = McpScope::from_servers(Some(&["alpha".to_string()]));
        let definition_names = |scope: &McpScope| -> Vec<String> {
            let mut names: Vec<String> = manager
                .all_tool_definitions(scope)
                .into_iter()
                .map(|definition| definition.name)
                .collect();
            names.sort();
            names
        };

        // Act / Assert: definitions follow the scope.
        assert_eq!(
            definition_names(&McpScope::all()),
            vec!["mcp_alpha_ping", "mcp_beta_pong"]
        );
        assert_eq!(definition_names(&alpha_only), vec!["mcp_alpha_ping"]);
        assert!(definition_names(&McpScope::none()).is_empty());

        // Act / Assert: calls follow the same scope.
        let allowed = manager
            .resolve_tool_execution("mcp_alpha_ping", &alpha_only)
            .expect("alpha allowed")
            .call_tool(serde_json::json!({}))
            .await;
        assert_eq!(allowed.expect("call"), "ping:ok");
        let denied = manager.resolve_tool_execution("mcp_beta_pong", &alpha_only);
        assert!(denied.is_none(), "beta must not execute outside the scope");

        manager.shutdown().await;
    }

    #[tokio::test]
    #[serial]
    async fn prepared_mcp_call_does_not_hold_manager_lock_while_running() {
        // Arrange: a stdio MCP server that records when tools/call begins and
        // sleeps briefly so the caller can acquire a write lock mid-flight.
        let dir = tempfile::tempdir().expect("tempdir");
        let state_root = dir.path().join(".egopulse");
        let workspace = state_root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        let started_marker = dir.path().join("call_started");
        let slow_server = dir.path().join("slow_mcp.py");
        std::fs::write(
            &slow_server,
            r#"import json, pathlib, sys, time
marker = pathlib.Path(sys.argv[1])
for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg:
        continue
    m = msg["method"]
    if m == "initialize":
        res = {"protocolVersion": msg["params"]["protocolVersion"], "capabilities": {"tools": {}}, "serverInfo": {"name": "slow", "version": "1"}}
    elif m == "tools/list":
        res = {"tools": [{"name": "slow", "description": "slow", "inputSchema": {"type": "object", "properties": {}}}]}
    elif m == "tools/call":
        marker.write_text("started")
        time.sleep(0.3)
        res = {"content": [{"type": "text", "text": "slow:ok"}], "isError": False}
    else:
        raise RuntimeError(m)
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": res}), flush=True)
"#,
        )
        .expect("write slow server");
        let servers = serde_json::json!({"mcpServers": {
            "slow": {"transport": "stdio", "command": "python3", "args": [slow_server, &started_marker]},
        }});
        std::fs::write(state_root.join("mcp.json"), servers.to_string()).expect("write mcp.json");
        let _home = EnvVarGuard::set("HOME", dir.path());

        let manager = std::sync::Arc::new(
            McpManager::new(&workspace, DotenvFile::default())
                .await
                .expect("manager"),
        );

        // Act: resolve the call and run call_tool in a task, wait until the
        // server is mid-call, and verify the internal RwLock is immediately
        // acquirable for writing.
        let prepared = manager
            .resolve_tool_execution("mcp_slow_slow", &McpScope::all())
            .expect("prepared call");
        let call_handle =
            tokio::spawn(async move { prepared.call_tool(serde_json::json!({})).await });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !started_marker.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "slow MCP tool call never started"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !call_handle.is_finished(),
            "call must still be in flight when testing write lock acquisition"
        );
        let write_guard = manager
            .state
            .try_write()
            .expect("write lock must not be held by an in-flight MCP tool call");
        drop(write_guard);

        // Assert
        let output = call_handle.await.expect("join").expect("call_tool");
        assert_eq!(output, "slow:ok");
        manager.shutdown().await;
    }

    /// Writes `servers` to the global `mcp.json` below `home` and returns the
    /// workspace directory.
    fn write_mcp_config(home: &Path, servers: serde_json::Value) -> PathBuf {
        let state_root = home.join(".egopulse");
        let workspace = state_root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        let config = serde_json::json!({ "mcpServers": servers });
        std::fs::write(state_root.join("mcp.json"), config.to_string()).expect("write mcp.json");
        workspace
    }

    fn tools_server_fixture() -> String {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/mcp_tools_server.py")
            .to_string_lossy()
            .to_string()
    }

    #[tokio::test]
    #[serial]
    async fn servers_connect_concurrently_despite_unusable_ones() {
        // Arrange: the two working servers only answer once both have started.
        let dir = tempfile::tempdir().expect("tempdir");
        let fixture = tools_server_fixture();
        let waiting_for_peer = |own: &str, peer: &str| {
            let script =
                "touch \"$1\"; until [ -e \"$2\" ]; do sleep 0.02; done; exec python3 \"$3\" ping";
            serde_json::json!({
                "transport": "stdio",
                "command": "sh",
                "args": ["-c", script, "sh", dir.path().join(own), dir.path().join(peer), fixture],
                "connection_timeout_secs": 10
            })
        };
        let zero = |key: &str| {
            let mut server = serde_json::json!({
                "transport": "stdio", "command": "python3", "args": [fixture, "ping"]
            });
            server[key] = 0.into();
            server
        };
        let workspace = write_mcp_config(
            dir.path(),
            serde_json::json!({
                "silent": {
                    "transport": "stdio", "command": "sleep", "args": ["60"], "connection_timeout_secs": 1
                },
                "missing": {"transport": "stdio", "command": "/nonexistent/mcp"},
                "zero_connection": zero("connection_timeout_secs"),
                "zero_request": zero("request_timeout_secs"),
                "z_ok": waiting_for_peer("z", "k"),
                "k_ok": waiting_for_peer("k", "z"),
            }),
        );
        let _home = EnvVarGuard::set("HOME", dir.path());

        // Act
        let manager = McpManager::new(&workspace, DotenvFile::default())
            .await
            .expect("manager");

        // Assert
        let connected: Vec<String> = manager
            .read_state()
            .servers
            .iter()
            .map(|server| server.name.clone())
            .collect();
        assert_eq!(connected, ["k_ok", "z_ok"]);
        let failed: HashMap<String, String> = manager
            .status_snapshot()
            .failed
            .into_iter()
            .map(|server| (server.name, server.error))
            .collect();
        assert_eq!(failed.len(), 4);
        assert!(failed["silent"].contains("timed out after 1s"));
        assert!(failed["zero_connection"].contains("connection_timeout_secs must be at least 1"));
        assert!(failed["zero_request"].contains("request_timeout_secs must be at least 1"));
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn connecting_and_listing_tools_share_one_deadline() {
        // Arrange: each step alone stays within the limit, both together do not.
        let dir = tempfile::tempdir().expect("tempdir");
        let server = dir.path().join("slow_steps.py");
        std::fs::write(
            &server,
            r#"import json, sys, time
for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg:
        continue
    time.sleep(0.7)
    if msg["method"] == "initialize":
        res = {"protocolVersion": msg["params"]["protocolVersion"], "capabilities": {"tools": {}}, "serverInfo": {"name": "slow", "version": "1"}}
    else:
        res = {"tools": []}
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": res}), flush=True)
"#,
        )
        .expect("write slow server");
        let config = server_config(serde_json::json!({
            "transport": "stdio",
            "command": "python3",
            "args": [server],
            "connection_timeout_secs": 1
        }));

        // Act
        let result = connect_server("slow", &config, dir.path(), &DotenvFile::default()).await;

        // Assert
        let error = result.err().expect("shared deadline").to_string();
        assert!(error.contains("timed out after 1s"), "{error}");
    }

    #[tokio::test]
    #[serial]
    async fn reconnect_loop_connects_a_recovered_server_and_then_ends() {
        // Arrange: the server works only once `ready` exists.
        let dir = tempfile::tempdir().expect("tempdir");
        let ready = dir.path().join("ready");
        let workspace = write_mcp_config(
            dir.path(),
            serde_json::json!({"late": {
                "transport": "stdio",
                "command": "sh",
                "args": [
                    "-c",
                    "[ -e \"$1\" ] && exec python3 \"$2\" ping",
                    "sh",
                    ready,
                    tools_server_fixture()
                ]
            }}),
        );
        let _home = EnvVarGuard::set("HOME", dir.path());
        let manager = Arc::new(
            McpManager::new(&workspace, DotenvFile::default())
                .await
                .expect("manager"),
        );
        assert_eq!(manager.status_snapshot().failed.len(), 1);
        std::fs::write(&ready, "").expect("ready");

        // Act
        let reconnect = run_reconnect_loop(
            Arc::clone(&manager),
            workspace,
            tokio_util::sync::CancellationToken::new(),
        );
        let skip_delay = async {
            tokio::time::pause();
            tokio::time::advance(INITIAL_RECONNECT_DELAY).await;
            tokio::time::resume();
        };
        let (ended, ()) = tokio::join!(timeout(Duration::from_secs(20), reconnect), skip_delay);

        // Assert
        assert!(matches!(ended, Ok(Ok(()))));
        let status = manager.status_snapshot();
        assert_eq!(status.connected.len(), 1);
        assert!(status.failed.is_empty());
        manager.shutdown().await;
    }

    #[test]
    fn colliding_tool_names_are_disambiguated_deterministically() {
        // Arrange: both pairs sanitize to `mcp_a_b_c`.
        let a = [tool("b_c")];
        let a_b = [tool("c")];

        // Act
        let forward = resolve_tool_names([("a", a.as_slice()), ("a_b", a_b.as_slice())]);
        let reverse = resolve_tool_names([("a_b", a_b.as_slice()), ("a", a.as_slice())]);

        // Assert: distinct names that do not depend on connection order.
        let a_name = &forward[&(0, "b_c".to_string())];
        let a_b_name = &forward[&(1, "c".to_string())];
        assert_ne!(a_name, a_b_name);
        assert!(a_name.starts_with("mcp_a_b_c_"));
        assert!(a_b_name.starts_with("mcp_a_b_c_"));
        assert_eq!(reverse[&(1, "b_c".to_string())], *a_name);
        assert_eq!(reverse[&(0, "c".to_string())], *a_b_name);
    }

    #[tokio::test]
    #[serial]
    async fn manager_disambiguates_colliding_tool_names_across_servers() {
        // Arrange: `a`/`b_c` and `a_b`/`c` both sanitize to `mcp_a_b_c`.
        let dir = tempfile::tempdir().expect("tempdir");
        let state_root = dir.path().join(".egopulse");
        let workspace = state_root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/mcp_tools_server.py")
            .to_string_lossy()
            .to_string();
        let servers = serde_json::json!({"mcpServers": {
            "a": {"transport": "stdio", "command": "python3", "args": [fixture, "b_c"]},
            "a_b": {"transport": "stdio", "command": "python3", "args": [fixture, "c"]},
        }});
        std::fs::write(state_root.join("mcp.json"), servers.to_string()).expect("write mcp.json");
        let _home = EnvVarGuard::set("HOME", dir.path());

        let manager = McpManager::new(&workspace, DotenvFile::default())
            .await
            .expect("manager");
        let only_a = McpScope::from_servers(Some(&["a".to_string()]));
        let only_a_b = McpScope::from_servers(Some(&["a_b".to_string()]));

        // Act
        let a_definitions = manager.all_tool_definitions(&only_a);
        let a_b_definitions = manager.all_tool_definitions(&only_a_b);

        // Assert: each allowed server resolves to its own tool.
        assert_eq!(a_definitions.len(), 1);
        assert_eq!(a_b_definitions.len(), 1);
        let a_name = &a_definitions[0].name;
        let a_b_name = &a_b_definitions[0].name;
        assert_ne!(a_name, a_b_name, "colliding tools must get distinct names");
        assert!(
            manager.resolve_tool_execution(a_b_name, &only_a).is_none(),
            "the other server's name must not resolve inside this scope"
        );
        assert_eq!(
            manager
                .resolve_tool_execution(a_name, &only_a)
                .expect("a is visible")
                .call_tool(serde_json::json!({}))
                .await
                .expect("call"),
            "b_c:ok"
        );
        assert_eq!(
            manager
                .resolve_tool_execution(a_b_name, &only_a_b)
                .expect("a_b is visible")
                .call_tool(serde_json::json!({}))
                .await
                .expect("call"),
            "c:ok"
        );

        manager.shutdown().await;
    }

    #[test]
    #[serial]
    fn load_merges_global_and_workspace_configs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_root = dir.path().join(".egopulse");
        let workspace = state_root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        std::fs::create_dir_all(state_root.join("mcp.d")).expect("global mcp.d");

        let global_config = r#"{"mcpServers":{"shared":{"transport":"stdio","command":"npx","args":["-y","shared-server"]}}}"#;
        let ws_config = r#"{"mcpServers":{"local":{"transport":"stdio","command":"node","args":["local.js"]},"shared":{"transport":"stdio","command":"npx","args":["-y","override-server"]}}}"#;

        std::fs::write(
            state_root.join("mcp.d").join("01-global.json"),
            global_config,
        )
        .expect("write global");
        std::fs::write(workspace.join("mcp.json"), ws_config).expect("write workspace");

        let _home = EnvVarGuard::set("HOME", dir.path());

        let configs = load_all_server_configs(&workspace)
            .expect("load_all_server_configs")
            .into_iter()
            .collect::<HashMap<_, _>>();
        assert_eq!(configs.len(), 2);
        assert!(configs.contains_key("shared"));
        assert!(configs.contains_key("local"));
        assert_eq!(
            configs["shared"].args,
            vec!["-y", "override-server"],
            "workspace config should override global"
        );
    }

    #[test]
    #[serial]
    fn load_handles_missing_files_gracefully() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_root = dir.path().join(".egopulse");
        let workspace = state_root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");

        let _home = EnvVarGuard::set("HOME", dir.path());

        let configs = load_all_server_configs(&workspace)
            .expect("load_all_server_configs")
            .into_iter()
            .collect::<HashMap<_, _>>();
        assert!(configs.is_empty());
    }

    #[test]
    #[serial]
    fn load_skips_invalid_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_root = dir.path().join(".egopulse");
        let workspace = state_root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");

        std::fs::write(state_root.join("mcp.json"), "not valid json {{{{").expect("write bad");

        let valid_config = r#"{"mcpServers":{"good":{"transport":"stdio","command":"node"}}}"#;
        std::fs::write(workspace.join("mcp.json"), valid_config).expect("write good");

        let _home = EnvVarGuard::set("HOME", dir.path());

        let configs = load_all_server_configs(&workspace)
            .expect("load_all_server_configs")
            .into_iter()
            .collect::<HashMap<_, _>>();
        assert_eq!(configs.len(), 1);
        assert!(configs.contains_key("good"));
    }

    #[test]
    fn parse_server_config_stdio() {
        let json = r#"{
            "transport": "stdio",
            "command": "npx",
            "args": ["-y", "@modelcontextprotocol/server-filesystem", "."],
            "request_timeout_secs": 120
        }"#;
        let config: McpServerConfig = serde_json::from_str(json).expect("parse");
        assert!(matches!(config.transport, TransportType::Stdio));
        assert_eq!(config.command.as_deref(), Some("npx"));
        assert_eq!(config.args.len(), 3);
        assert_eq!(config.request_timeout_secs, 120);
    }

    #[test]
    fn parse_server_config_streamable_http() {
        let json = r#"{
            "transport": "streamable_http",
            "endpoint": "http://127.0.0.1:8080/mcp",
            "headers": {"Authorization": "Bearer token123"}
        }"#;
        let config: McpServerConfig = serde_json::from_str(json).expect("parse");
        assert!(matches!(config.transport, TransportType::StreamableHttp));
        assert_eq!(
            config.endpoint.as_deref(),
            Some("http://127.0.0.1:8080/mcp")
        );
        assert_eq!(
            config.headers.get("Authorization"),
            Some(&StringOrRef::Literal("Bearer token123".to_string()))
        );
    }

    fn server_config(value: serde_json::Value) -> McpServerConfig {
        serde_json::from_value(value).expect("server config")
    }

    fn dotenv(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn parse_headers_and_env_accept_secret_refs() {
        // Arrange
        let config = server_config(serde_json::json!({
            "transport": "streamable_http",
            "endpoint": "http://127.0.0.1:8080/mcp",
            "headers": {"Authorization": {"source": "env", "id": "EGOGRAPH_AUTH"}},
            "env": {"TOKEN": {"source": "exec", "command": "echo x"}, "MODE": "plain"}
        }));

        // Assert
        assert!(matches!(
            config.headers["Authorization"],
            StringOrRef::Ref(SecretSource::Env { .. })
        ));
        assert!(matches!(
            config.env["TOKEN"],
            StringOrRef::Ref(SecretSource::Exec { .. })
        ));
        assert_eq!(config.env["MODE"], StringOrRef::Literal("plain".into()));
    }

    #[test]
    fn resolve_reads_env_refs_from_dotenv() {
        // Arrange
        let config = server_config(serde_json::json!({
            "transport": "streamable_http",
            "endpoint": "http://127.0.0.1:8080/mcp",
            "headers": {"Authorization": {"source": "env", "id": "MCP_TEST_AUTH_FROM_DOTENV"}}
        }));
        let dotenv = dotenv(&[("MCP_TEST_AUTH_FROM_DOTENV", "Bearer abc123XYZ")]);

        // Act
        let resolved = ResolvedMcpSecrets::resolve(&config, &dotenv).expect("resolve");

        // Assert
        assert_eq!(
            resolved.headers["Authorization"].value(),
            "Bearer abc123XYZ"
        );
    }

    #[test]
    fn resolve_fails_when_env_ref_is_missing() {
        let config = server_config(serde_json::json!({
            "transport": "streamable_http",
            "endpoint": "http://127.0.0.1:8080/mcp",
            "headers": {"Authorization": {"source": "env", "id": "MCP_TEST_UNSET_REFERENCE"}}
        }));

        let error = ResolvedMcpSecrets::resolve(&config, &HashMap::new()).expect_err("unresolved");

        assert!(error.to_string().contains("MCP_TEST_UNSET_REFERENCE"));
    }

    #[tokio::test]
    async fn connect_server_does_not_connect_when_a_secret_ref_is_unresolved() {
        // Arrange: nothing listens on the endpoint; a connection attempt would
        // time out instead of failing on the unresolved reference.
        let dir = tempfile::tempdir().unwrap();
        let config = server_config(serde_json::json!({
            "transport": "streamable_http",
            "endpoint": "http://127.0.0.1:9/mcp",
            "headers": {"Authorization": {"source": "env", "id": "MCP_TEST_UNSET_REFERENCE"}}
        }));

        // Act
        let result = timeout(
            Duration::from_secs(5),
            connect_server("remote", &config, dir.path(), &DotenvFile::default()),
        )
        .await
        .expect("must fail fast");

        // Assert
        let error = result.err().expect("unresolved ref").to_string();
        assert!(error.contains("secret resolution failed"), "{error}");
    }

    #[tokio::test]
    #[serial]
    async fn manager_redacts_literals_of_every_definition_without_resolving_refs() {
        // Arrange: the global definition is overridden by the workspace one and
        // the surviving server cannot start; both config files stay readable.
        // The overridden definition carries an `exec` ref that leaves a marker.
        let dir = tempfile::tempdir().expect("tempdir");
        let state_root = dir.path().join(".egopulse");
        let workspace = state_root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        let marker = dir.path().join("overridden-exec-ran");
        let global = serde_json::json!({"mcpServers": {"remote": {
            "transport": "stdio",
            "command": "/nonexistent/mcp",
            "env": {
                "GLOBAL_KEY": "Zk3pQ9vLm2XrT8wYb4Nc",
                "GLOBAL_EXEC": {"source": "exec", "command": format!("touch '{}'; echo value", marker.display())}
            }
        }}});
        std::fs::write(state_root.join("mcp.json"), global.to_string()).expect("write global");
        std::fs::write(
            workspace.join("mcp.json"),
            r#"{"mcpServers":{"remote":{"transport":"stdio","command":"/nonexistent/mcp","env":{"WS_KEY":{"source":"env","id":"MCP_TEST_WS_KEY"},"WS_LITERAL":"Qw8eRt5yUi2oPa7sDf3g"}}}}"#,
        )
        .expect("write workspace");
        std::fs::write(
            state_root.join(".env"),
            "MCP_TEST_WS_KEY=Hj4kLm9nBv2cXz7qWe5r\n",
        )
        .expect("write dotenv");
        let _home = EnvVarGuard::set("HOME", dir.path());

        // Act
        let dotenv = DotenvFile::for_config(Some(&state_root.join("egopulse.config.yaml")));
        let manager = McpManager::new(&workspace, dotenv).await.expect("manager");

        // Assert
        assert_eq!(manager.status_snapshot().failed.len(), 1);
        let mut secrets = manager.secrets().snapshot();
        secrets.sort();
        assert_eq!(
            secrets,
            vec![
                (
                    "mcp.remote.env.GLOBAL_KEY".to_string(),
                    "Zk3pQ9vLm2XrT8wYb4Nc".to_string()
                ),
                (
                    "mcp.remote.env.WS_LITERAL".to_string(),
                    "Qw8eRt5yUi2oPa7sDf3g".to_string()
                ),
            ]
        );
        assert!(
            !marker.exists(),
            "the exec ref of an overridden definition must not run"
        );
    }

    #[test]
    fn redaction_entries_trust_refs_and_filter_literals() {
        // Arrange
        let config = server_config(serde_json::json!({
            "transport": "streamable_http",
            "endpoint": "http://127.0.0.1:8080/mcp",
            "headers": {
                "Authorization": {"source": "env", "id": "MCP_TEST_AUTH"},
                "X-Short-Ref": {"source": "env", "id": "MCP_TEST_SHORT"},
                "X-Literal-Secret": "Zk3pQ9vLm2XrT8wYb4Nc",
                "X-Client": "web"
            }
        }));
        let dotenv = dotenv(&[
            ("MCP_TEST_AUTH", "Bearer Qw8eRt5yUi2oPa7sDf3g"),
            ("MCP_TEST_SHORT", "abc"),
        ]);
        let resolved = ResolvedMcpSecrets::resolve(&config, &dotenv).expect("resolve");

        // Act
        let mut entries = resolved.redaction_entries("remote");
        entries.sort();

        // Assert
        assert_eq!(
            entries,
            vec![
                (
                    "mcp.remote.headers.Authorization".to_string(),
                    "Bearer Qw8eRt5yUi2oPa7sDf3g".to_string()
                ),
                (
                    "mcp.remote.headers.Authorization.credential".to_string(),
                    "Qw8eRt5yUi2oPa7sDf3g".to_string()
                ),
                (
                    "mcp.remote.headers.X-Literal-Secret".to_string(),
                    "Zk3pQ9vLm2XrT8wYb4Nc".to_string()
                ),
                (
                    "mcp.remote.headers.X-Short-Ref".to_string(),
                    "abc".to_string()
                ),
            ]
        );
    }

    #[test]
    fn parse_full_config_file() {
        let json = r#"{
            "mcpServers": {
                "filesystem": {
                    "transport": "stdio",
                    "command": "npx",
                    "args": ["-y", "@modelcontextprotocol/server-filesystem", "."]
                },
                "remote": {
                    "transport": "streamable_http",
                    "endpoint": "http://127.0.0.1:8080/mcp"
                }
            }
        }"#;
        let config: McpConfigFile = serde_json::from_str(json).expect("parse");
        assert_eq!(config.mcp_servers.len(), 2);
        assert!(config.mcp_servers.contains_key("filesystem"));
        assert!(config.mcp_servers.contains_key("remote"));
    }

    #[test]
    fn parse_accepts_type_alias_for_transport() {
        let json = r#"{
            "mcpServers": {
                "context7": {
                    "type": "stdio",
                    "command": "npx",
                    "args": ["-y", "@upstash/context7-mcp"]
                }
            }
        }"#;
        let config: McpConfigFile = serde_json::from_str(json).expect("parse");
        let server = &config.mcp_servers["context7"];
        assert!(matches!(server.transport, TransportType::Stdio));
        assert_eq!(server.command.as_deref(), Some("npx"));
    }

    #[test]
    fn tool_annotations_read_only_hint_is_checked() {
        use rmcp::model::{Tool, ToolAnnotations};
        use std::sync::Arc;

        let schema: Arc<serde_json::Map<String, serde_json::Value>> = Arc::new(
            serde_json::json!({"type": "object"})
                .as_object()
                .expect("object")
                .clone(),
        );

        let read_only_tool = Tool::new("search", "search docs", schema.clone())
            .annotate(ToolAnnotations::new().read_only(true));
        assert_eq!(
            read_only_tool
                .annotations
                .as_ref()
                .and_then(|a| a.read_only_hint),
            Some(true)
        );

        let write_tool = Tool::new("write", "write data", schema.clone())
            .annotate(ToolAnnotations::new().read_only(false));
        assert_eq!(
            write_tool
                .annotations
                .as_ref()
                .and_then(|a| a.read_only_hint),
            Some(false)
        );

        let no_annotations = Tool::new("bare", "bare tool", schema);
        assert_eq!(
            no_annotations
                .annotations
                .as_ref()
                .and_then(|a| a.read_only_hint),
            None
        );
    }

    #[test]
    fn truncate_to_max_bytes_preserves_output_under_limit() {
        let output = "hello world".to_string();
        assert_eq!(truncate_to_max_bytes(output.clone()), output);
    }

    #[test]
    fn truncate_to_max_bytes_preserves_output_at_exact_boundary() {
        let max = super::super::DEFAULT_MAX_BYTES;
        let exactly_at_limit = "a".repeat(max);
        assert_eq!(
            truncate_to_max_bytes(exactly_at_limit.clone()),
            exactly_at_limit
        );
    }

    #[test]
    fn truncate_to_max_bytes_truncates_output_over_limit() {
        let max = super::super::DEFAULT_MAX_BYTES;
        let large = "a".repeat(max + 1000);
        let result = truncate_to_max_bytes(large);
        let notice = format!("\n... (output truncated to {max} bytes)");
        assert!(result.ends_with(&notice));
        let content = &result[..result.len() - notice.len()];
        assert!(content.len() <= max);
    }

    #[test]
    fn truncate_to_max_bytes_preserves_utf8_boundaries() {
        let large = "あ".repeat(super::super::DEFAULT_MAX_BYTES / "あ".len() + 1);
        let result = truncate_to_max_bytes(large);
        assert!(result.contains("... (output truncated to"));
        let first_line = result.lines().next().expect("content before notice");
        assert!(first_line.chars().all(|c| c == 'あ'));
    }
}
