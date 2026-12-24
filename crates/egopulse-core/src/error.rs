//! アプリケーション全体で使用するエラー型。
//!
//! thiserror を用いて各ドメイン (Config / LLM / Storage / Channel / TUI / Logging) ごとに
//! エラーエニュームを定義し、`EgoPulseError` で統一的に扱う。

use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// Stable machine-readable classification for an error variant.
///
/// Unlike [`std::fmt::Display`], this code is not user-facing prose and must
/// remain stable when diagnostic wording changes. It is suitable for logs,
/// metrics labels, protocol error payloads, and tests.
pub trait ClassifiedError {
    /// Returns the stable snake_case code for this error variant.
    fn error_code(&self) -> &'static str;
}

/// Conversation text for a Turn that may already have produced output or Tool
/// side effects.
///
/// Retrying such a Turn can duplicate an operation the user already paid for,
/// so the text asks about the result instead of inviting a retry.
pub const TURN_UNCERTAIN_PUBLIC_MESSAGE: &str = "Turn ended without a final response after it may have changed something outside EgoPulse. Check the result before sending your message again.";

/// Conversation text for a Turn a restart stopped before it produced output.
pub const TURN_INTERRUPTED_PUBLIC_MESSAGE: &str =
    "Turn ended without a response because the runtime restarted. Please send your message again.";

/// Top-level error type aggregating all domain-specific errors.
#[derive(Debug, Error)]
pub enum EgoPulseError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Llm(#[from] LlmError),
    #[error(transparent)]
    Logging(#[from] LoggingError),
    #[error(transparent)]
    Tui(#[from] TuiError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Channel(#[from] ChannelError),
    #[error(transparent)]
    Mcp(#[from] McpError),
    #[error(transparent)]
    Pulse(#[from] PulseParseError),
    #[error(transparent)]
    SetupWizard(#[from] SetupWizardError),
    #[error(transparent)]
    TurnContract(#[from] TurnContractError),
    #[error(transparent)]
    StartupRecovery(#[from] StartupRecoveryError),
    #[error(transparent)]
    Speech(#[from] SpeechError),
    #[error("shutdown_requested")]
    ShutdownRequested,
    /// Another EgoPulse process already holds the exclusive runtime instance
    /// lock for this state root. The `String` payload is the lock file path,
    /// surfaced to the operator so they can locate the conflicting process.
    /// Startup is refused before the database is opened.
    #[error(
        "another EgoPulse process already holds the runtime instance lock for this state root: {0}"
    )]
    RuntimeAlreadyRunning(String),
    #[error(
        "EgoPulse runtime is not running\n\nStart it with:\n  egopulse gateway start\nor:\n  egopulse run"
    )]
    RuntimeUnavailable,
    #[error("runtime_protocol_mismatch: expected={expected} actual={actual}")]
    RuntimeProtocolMismatch { expected: u32, actual: u32 },
    #[error(transparent)]
    LocalApi(#[from] LocalApiError),
    #[error("internal_error: {0}")]
    Internal(String),
    /// A Pulse activation did not finish within its time limit.
    #[error("activation_timeout: no result within {secs}s")]
    ActivationTimeout { secs: u64 },
    /// A Pulse activation panicked. The payload is the panic message.
    #[error("activation_panicked: {0}")]
    ActivationPanicked(String),
    /// A turn was already being executed by another executor when this one
    /// tried to begin. This is a benign, expected race (e.g. a recovered turn
    /// re-dispatched by the turn dispatcher, or a duplicate delivery) and must
    /// NOT be surfaced as a turn failure or mark the turn terminal.
    #[error("turn already claimed by another executor")]
    TurnConcurrencyConflict,
    /// A bounded model or tool loop reached its iteration limit.
    #[error("iteration_limit_exceeded: exceeded max iterations ({limit})")]
    IterationLimitExceeded { limit: usize },
}

impl EgoPulseError {
    /// 構造化ログの `error_kind` フィールドやユーザー向けメッセージの振り分けに使用する分類タグ。
    pub fn error_kind(&self) -> &'static str {
        match self {
            Self::Config(_) => "config",
            Self::Llm(_) => "llm",
            Self::Logging(_) => "logging",
            Self::Tui(_) => "tui",
            Self::Storage(_) => "storage",
            Self::Channel(_) => "channel",
            Self::Mcp(_) => "mcp",
            Self::Pulse(_) => "pulse",
            Self::SetupWizard(_) => "setup",
            Self::TurnContract(_) => "turn_contract",
            Self::StartupRecovery(_) => "startup_recovery",
            Self::Speech(_) => "speech",
            Self::ShutdownRequested => "shutdown",
            Self::RuntimeAlreadyRunning(_) => "instance_lock",
            Self::RuntimeUnavailable => "runtime_unavailable",
            Self::RuntimeProtocolMismatch { .. } => "runtime_protocol",
            Self::LocalApi(_) => "runtime_local_api",
            Self::TurnConcurrencyConflict => "concurrency",
            Self::Internal(_) => "internal",
            Self::ActivationTimeout { .. } => "activation_timeout",
            Self::ActivationPanicked(_) => "activation_panicked",
            Self::IterationLimitExceeded { .. } => "iteration_limit",
        }
    }

    /// Returns the stable machine-readable code for this error.
    ///
    /// This is the detailed variant code delegated to the wrapped domain error,
    /// unlike [`Self::error_kind`], which is the broad subsystem grouping.
    pub fn error_code(&self) -> &'static str {
        ClassifiedError::error_code(self)
    }

    /// エラー全文をそのままユーザーに返す。
    pub fn user_message(&self) -> String {
        format!("Error: {self}")
    }

    /// Returns a short, user-facing error summary suitable for chat channels.
    pub fn user_facing_summary(&self) -> String {
        match self {
            Self::Llm(LlmError::ApiError {
                status,
                retry_after_secs: Some(secs),
                ..
            }) if status.as_u16() == 429 => {
                format!("LLM API rate limited. Available in {secs}s.")
            }
            Self::Llm(LlmError::ApiError { status, .. }) => {
                if status.is_server_error() {
                    "LLM API server error. Please try again later.".to_string()
                } else if status.as_u16() == 429 {
                    "LLM API rate limited. Please try again later.".to_string()
                } else if status.is_client_error() {
                    "LLM API request error. Please check your configuration.".to_string()
                } else {
                    format!("LLM API error (HTTP {status})")
                }
            }
            Self::Llm(LlmError::RequestFailed(_)) => {
                "LLM API connection failed. Please try again later.".to_string()
            }
            Self::Llm(LlmError::IncompleteStream(_)) => {
                "LLM API stream ended before completion. Please try again later.".to_string()
            }
            Self::Llm(LlmError::IncompleteResponse(_)) => {
                "LLM response was incomplete (output limit or content filter).".to_string()
            }
            Self::Llm(LlmError::OutputCapacityExceeded { .. }) => {
                "The conversation left no room for a model answer. Please try again.".to_string()
            }
            Self::Llm(LlmError::OutputLimitBelowApiMinimum {
                configured,
                minimum,
            }) => {
                format!(
                    "The configured output limit ({configured}) is below the API minimum ({minimum}). Increase max_output_tokens."
                )
            }
            Self::Llm(LlmError::SummaryInputCapacityExceeded { .. }) => {
                "The conversation is too large to summarize within the model context window."
                    .to_string()
            }
            Self::Llm(LlmError::InvalidResponse(_)) => {
                "LLM returned an invalid response.".to_string()
            }
            Self::Llm(LlmError::DeadlineExceeded) => {
                "LLM API request timed out. Please try again later.".to_string()
            }
            Self::Storage(_) => "Internal storage error.".to_string(),
            Self::ActivationTimeout { secs } if secs % 60 == 0 => {
                format!(
                    "The activation did not finish within {} minutes.",
                    secs / 60
                )
            }
            Self::ActivationTimeout { secs } => {
                format!("The activation did not finish within {secs} seconds.")
            }
            Self::ActivationPanicked(_) => "The activation stopped unexpectedly.".to_string(),
            _ => "An unexpected error occurred.".to_string(),
        }
    }

    /// Classifies the error that ended a Turn or Pulse activation for
    /// recovery.
    pub fn failure_class(&self) -> FailureClass {
        match self {
            Self::Llm(LlmError::InvalidResponse(_)) => FailureClass::Malformed,
            Self::Llm(error)
                if error.is_retryable() || matches!(error, LlmError::DeadlineExceeded) =>
            {
                FailureClass::Transient
            }
            Self::ShutdownRequested
            | Self::ActivationTimeout { .. }
            | Self::ActivationPanicked(_) => FailureClass::Interrupted,
            _ => FailureClass::Permanent,
        }
    }

    /// Returns `true` when the provider rejected the request because the
    /// prompt exceeded the model's context window.
    pub fn is_context_overflow(&self) -> bool {
        matches!(self, Self::Llm(error) if error.is_context_overflow())
    }

    /// Returns `true` when the request left no room for the API's minimum
    /// output, so it must be compacted instead of sent.
    pub fn is_output_capacity_exceeded(&self) -> bool {
        matches!(self, Self::Llm(error) if error.is_output_capacity_exceeded())
    }

    pub fn is_codex_auth_error(&self) -> bool {
        matches!(
            self,
            Self::Llm(LlmError::ApiError { status, .. })
                if status.as_u16() == 401
        )
    }
}

/// Why a Turn or Pulse activation failed, as far as recovery is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    /// The provider or network failed temporarily (429, 5xx, connection loss,
    /// deadline). The same request is expected to succeed later.
    Transient,
    /// The provider answered with a response that could not be used.
    Malformed,
    /// The run was stopped from outside: timeout, panic, shutdown or restart.
    Interrupted,
    /// Retrying cannot change the outcome (configuration, authentication,
    /// context size, validation).
    Permanent,
}

impl std::fmt::Display for FailureClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Transient => "transient",
            Self::Malformed => "malformed",
            Self::Interrupted => "interrupted",
            Self::Permanent => "permanent",
        })
    }
}

impl std::str::FromStr for FailureClass {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "transient" => Ok(Self::Transient),
            "malformed" => Ok(Self::Malformed),
            "interrupted" => Ok(Self::Interrupted),
            "permanent" => Ok(Self::Permanent),
            other => Err(format!("invalid FailureClass: {other}")),
        }
    }
}

fn format_yaml_rollback(error: &Option<Box<ConfigError>>) -> String {
    error
        .as_deref()
        .map(|error| format!("; YAML rollback failed ({error})"))
        .unwrap_or_default()
}

fn format_dotenv_rollback(error: &Option<Box<ConfigError>>) -> String {
    error
        .as_deref()
        .map(|error| format!("; .env rollback failed ({error})"))
        .unwrap_or_default()
}

/// Durable scheduled-turn serialization and parsing errors.
#[derive(Debug, Error)]
pub enum TurnContractError {
    #[error("serialize scheduled turn: {source}")]
    SerializeFailed {
        #[source]
        source: serde_json::Error,
    },
    #[error("deserialize scheduled turn: {source}")]
    DeserializeFailed {
        #[source]
        source: serde_json::Error,
    },
    #[error("scheduled turn payload missing version field")]
    MissingVersion,
    #[error("unsupported scheduled turn version {found} (supported {supported})")]
    UnsupportedVersion { found: u32, supported: u32 },
}

impl ClassifiedError for TurnContractError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::SerializeFailed { .. } => "scheduled_turn_serialize_failed",
            Self::DeserializeFailed { .. } => "scheduled_turn_deserialize_failed",
            Self::MissingVersion => "scheduled_turn_missing_version",
            Self::UnsupportedVersion { .. } => "scheduled_turn_unsupported_version",
        }
    }
}

/// Unix-socket local runtime API transport and protocol failures.
#[derive(Debug, Error)]
pub enum LocalApiError {
    #[error("local_api_socket_path_has_no_parent: {path}")]
    SocketPathNoParent { path: PathBuf },
    #[error("local_api_socket_directory_failed: {path}: {source}")]
    SocketDirectoryFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("local_api_stale_socket_remove_failed: {path}: {source}")]
    StaleSocketRemoveFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("local_api_socket_path_occupied: {path}")]
    SocketPathOccupied { path: PathBuf },
    #[error("local_api_socket_bind_failed: {path}: {source}")]
    SocketBindFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("local_api_socket_permissions_failed: {path}: {source}")]
    SocketPermissionsFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("local_api_socket_accept_failed: {source}")]
    SocketAcceptFailed {
        #[source]
        source: std::io::Error,
    },
    #[error("local_api_connect_failed: {path}: {source}")]
    ConnectFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("local_api_request_timed_out: {operation}")]
    RequestTimedOut { operation: &'static str },
    #[error("local_api_serialize_failed: {source}")]
    SerializeFailed {
        #[source]
        source: serde_json::Error,
    },
    #[error("local_api_connection_write_failed: {source}")]
    ConnectionWriteFailed {
        #[source]
        source: std::io::Error,
    },
    #[error("local_api_connection_read_failed: {source}")]
    ConnectionReadFailed {
        #[source]
        source: std::io::Error,
    },
    #[error("local_api_connection_closed")]
    ConnectionClosed,
    #[error("local_api_invalid_response: {source}")]
    InvalidResponse {
        #[source]
        source: serde_json::Error,
    },
    #[error("local_api_server_error: {message}")]
    ServerError { message: String },
    #[error("local_api_unexpected_response: operation={operation} response={detail}")]
    UnexpectedResponse {
        operation: &'static str,
        detail: String,
    },
    #[error("local_api_turn_rejected: {reason}")]
    TurnRejected { reason: &'static str },
}

impl ClassifiedError for LocalApiError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::SocketPathNoParent { .. } => "local_api_socket_path_has_no_parent",
            Self::SocketDirectoryFailed { .. } => "local_api_socket_directory_failed",
            Self::StaleSocketRemoveFailed { .. } => "local_api_stale_socket_remove_failed",
            Self::SocketPathOccupied { .. } => "local_api_socket_path_occupied",
            Self::SocketBindFailed { .. } => "local_api_socket_bind_failed",
            Self::SocketPermissionsFailed { .. } => "local_api_socket_permissions_failed",
            Self::SocketAcceptFailed { .. } => "local_api_socket_accept_failed",
            Self::ConnectFailed { .. } => "local_api_connect_failed",
            Self::RequestTimedOut { .. } => "local_api_request_timed_out",
            Self::SerializeFailed { .. } => "local_api_serialize_failed",
            Self::ConnectionWriteFailed { .. } => "local_api_connection_write_failed",
            Self::ConnectionReadFailed { .. } => "local_api_connection_read_failed",
            Self::ConnectionClosed => "local_api_connection_closed",
            Self::InvalidResponse { .. } => "local_api_invalid_response",
            Self::ServerError { .. } => "local_api_server_error",
            Self::UnexpectedResponse { .. } => "local_api_unexpected_response",
            Self::TurnRejected { .. } => "local_api_turn_rejected",
        }
    }
}

/// Failures while recovering a durable Sleep run during startup.
#[derive(Debug, Error)]
pub enum StartupRecoveryError {
    #[error("memory_recovery_validation_failed: agent={agent_id} run={run_id} file={file}")]
    MemoryValidationFailed {
        agent_id: String,
        run_id: String,
        file: String,
    },
    #[error("memory_recovery_failed: run={run_id}: {detail}")]
    MemoryFailed { run_id: String, detail: String },
    #[error("recovery_finalization_failed: run={run_id}: {detail}")]
    FinalizationFailed { run_id: String, detail: String },
}

impl ClassifiedError for StartupRecoveryError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::MemoryValidationFailed { .. } => "memory_recovery_validation_failed",
            Self::MemoryFailed { .. } => "memory_recovery_failed",
            Self::FinalizationFailed { .. } => "recovery_finalization_failed",
        }
    }
}

/// Configuration loading and validation errors.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("config_not_found: {path}")]
    ConfigNotFound { path: PathBuf },
    #[error(
        "config_auto_discovery_failed: no egopulse.config.yaml found. searched={searched_paths:?}. run 'egopulse setup'"
    )]
    AutoConfigNotFound { searched_paths: Vec<PathBuf> },
    #[error("config_read_failed: {path}: {source}")]
    ConfigReadFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("config_parse_failed: {path}: {detail}")]
    ConfigParseFailed { path: PathBuf, detail: String },
    #[error("config_serialize_failed: {path}: {detail}")]
    ConfigSerializeFailed { path: PathBuf, detail: String },
    #[error("config_path_has_no_parent: {path}")]
    ConfigPathHasNoParent { path: PathBuf },
    #[error("config_lock_poisoned: {lock}")]
    ConfigLockPoisoned { lock: &'static str },
    #[error("config_lock_failed: {path}: {source}")]
    ConfigLockFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("config_write_failed: {path}: {source}")]
    ConfigWriteFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("config_rollback_remove_failed: {path}: {source}")]
    ConfigRollbackRemoveFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("config_persist_rollback_failed: failed to persist .env ({cause}){yaml_suffix}{env_suffix}", yaml_suffix = format_yaml_rollback(.yaml_error), env_suffix = format_dotenv_rollback(.env_error))]
    ConfigPersistRollbackFailed {
        cause: Box<ConfigError>,
        yaml_error: Option<Box<ConfigError>>,
        env_error: Option<Box<ConfigError>>,
    },
    /// The persisted configuration changed after the caller read it. Refresh
    /// the current snapshot and retry the update with its fingerprint.
    #[error("config_conflict: expected_fingerprint={expected} current_fingerprint={current}")]
    ConfigConflict { expected: String, current: String },
    /// The source changed while it was being loaded for hot reload. Wait for
    /// the file to become stable and let the watcher retry.
    #[error("config_source_changed_during_reload")]
    ConfigSourceChangedDuringReload,
    /// YAML and `.env` were written from different persistence generations.
    #[error("config_source_generation_mismatch: yaml={yaml:?} dotenv={dotenv:?}")]
    ConfigSourceGenerationMismatch {
        yaml: Option<String>,
        dotenv: Option<String>,
    },
    /// Two `env` SecretRefs resolved to different values for the same
    /// environment variable. Saving either value would make the persisted
    /// result depend on traversal order.
    #[error("config_secret_conflict: env={env}")]
    ConfigSecretConflict { env: String },
    /// The candidate changes a field that requires a process restart. Restore
    /// the field and restart the process when that change is required.
    #[error("config_reload_forbidden: field={field}; restart required")]
    ConfigReloadForbidden { field: String },
    /// No persisted configuration path is available for a file-backed update.
    /// Use a file-backed runtime or configure the requested path first.
    #[error("config_path_unavailable")]
    ConfigPathUnavailable,
    /// The configuration revision counter cannot represent another revision.
    /// Restart the process with a fresh runtime state.
    #[error("config_revision_exhausted")]
    ConfigRevisionExhausted,
    #[error("missing_default_provider")]
    MissingDefaultProvider,
    #[error("missing_providers")]
    MissingProviders,
    #[error("missing_provider")]
    MissingProvider,
    #[error("missing_provider_base_url: {provider}")]
    MissingProviderBaseUrl { provider: String },
    #[error("missing_provider_default_model: {provider}")]
    MissingProviderDefaultModel { provider: String },
    #[error("invalid_provider_header: provider={provider} header={header}: {reason}")]
    InvalidProviderHeader {
        provider: String,
        header: String,
        reason: String,
    },
    #[error("invalid_provider_reference: {provider}")]
    InvalidProviderReference { provider: String },
    #[error("invalid_base_url")]
    InvalidBaseUrl,
    #[error("web_channel_disabled")]
    WebChannelDisabled,
    #[error("missing_web_auth_token")]
    MissingWebAuthToken,
    #[error("missing_voice_auth_token")]
    MissingVoiceAuthToken,
    #[error("voice_channel_requires_web_channel")]
    VoiceRequiresWebChannel,
    #[error("missing_provider_api_key: {provider}")]
    MissingProviderApiKey { provider: String },
    #[error("invalid_compaction_config: {0}")]
    InvalidCompactionConfig(String),
    #[error("missing_profile_scope_value")]
    MissingProfileScopeValue,
    #[error("invalid_profile_scope: {scope}")]
    InvalidProfileScope { scope: String },
    #[error("invalid_agent_id: {id}")]
    InvalidAgentId { id: String },
    #[error("default_agent_not_found: {agent_id}")]
    DefaultAgentNotFound { agent_id: String },
    #[error("agent_not_found: {agent_id}")]
    AgentNotFound { agent_id: String },
    #[error("invalid_bot_id: {id}")]
    InvalidBotId { id: String },
    #[error(
        "discord_bot_channel_agent_not_found: bot={bot_id} channel={channel_id} agent={agent_id}"
    )]
    DiscordBotChannelAgentNotFound {
        bot_id: String,
        channel_id: u64,
        agent_id: String,
    },
    #[error("duplicate_bot_id: bot_id={bot_id} (normalized from '{original_key}')")]
    DuplicateBotId {
        bot_id: String,
        original_key: String,
    },
    #[error("invalid_channels_key: key='{key}' is not a valid u64")]
    InvalidChannelsKey { key: String },
    #[error("invalid_chats_key: key='{key}' is not a valid i64")]
    InvalidChatsKey { key: String },
    /// OS のホームディレクトリが解決できなかった。
    #[error("home_directory_unresolved: OS home directory could not be resolved")]
    HomeDirectoryUnresolved,
    #[error("state_root_must_be_absolute: {path}")]
    StateRootMustBeAbsolute { path: String },
    /// SecretRef の解決に失敗した（環境変数が見つからない等）。
    #[error("secret_ref_unresolved: {reference}")]
    SecretRefUnresolved { reference: String },
    /// SecretRef の exec コマンド実行に失敗した。
    #[error("secret_ref_exec_failed: {command}: {detail}")]
    SecretRefExecFailed { command: String, detail: String },
    #[error("sleep_batch_enabled_requires_schedule")]
    SleepBatchEnabledRequiresSchedule,
    #[error("sleep_batch_unknown_agent: {agent_id}")]
    SleepBatchUnknownAgent { agent_id: String },
    #[error("sleep_batch_invalid_schedule: {schedule}")]
    SleepBatchInvalidSchedule { schedule: String },
    #[error("sleep_batch_invalid_retry: {detail}")]
    SleepBatchInvalidRetry { detail: String },
    #[error("discord_bot_channel_multi_agent_mismatch: bot={bot_id} channel={channel_id} {reason}")]
    DiscordBotChannelMultiAgentMismatch {
        bot_id: String,
        channel_id: u64,
        reason: String,
    },
    #[error("agent_discord_bot_not_found: agent={agent_id} bot={bot_id}")]
    AgentDiscordBotNotFound { agent_id: String, bot_id: String },
    #[error("telegram_bot_channel_agent_not_found: channel={channel_id} agent={agent_id}")]
    TelegramBotChannelAgentNotFound { channel_id: i64, agent_id: String },
    #[error("telegram_bot_channel_multi_agent_mismatch: channel={channel_id} {reason}")]
    TelegramBotChannelMultiAgentMismatch { channel_id: i64, reason: String },
    #[error("agent_telegram_bot_not_found: agent={agent_id} bot={bot_id}")]
    AgentTelegramBotNotFound { agent_id: String, bot_id: String },
    #[error("pulse_invalid_timezone: {timezone}")]
    PulseInvalidTimezone { timezone: String },
    #[error("pulse_invalid_tick_interval: {reason}")]
    PulseInvalidTickInterval { reason: String },
    #[error("invalid_timezone: {timezone}")]
    InvalidTimezone { timezone: String },
    #[error(
        "model_instructions_conflict: provider={provider} model={model}: specify either 'model_instructions' or 'model_instructions_file', not both"
    )]
    ModelInstructionsConflict { provider: String, model: String },
    #[error(
        "model_instructions_file_unreadable: provider={provider} model={model} path={path}: {detail}"
    )]
    ModelInstructionsFileUnreadable {
        provider: String,
        model: String,
        path: String,
        detail: String,
    },
    #[error("invalid_backup_config: {0}")]
    InvalidBackupConfig(String),
    #[error("invalid_webhook_receiver_id: {id}")]
    InvalidWebhookReceiverId { id: String },
    #[error("webhook_receiver_token_missing: {receiver_id}")]
    WebhookReceiverTokenMissing { receiver_id: String },
    #[error("webhook_target_channel_missing: {receiver_id}")]
    WebhookTargetChannelMissing { receiver_id: String },
    #[error("webhook_target_thread_required: {receiver_id} channel={channel}")]
    WebhookTargetThreadRequired {
        receiver_id: String,
        channel: String,
    },
    #[error("invalid_speech_config: {0}")]
    InvalidSpeechConfig(String),
}

/// TUI (Terminal User Interface) rendering and event errors.
#[derive(Debug, Error)]
pub enum TuiError {
    #[error("tui_init_failed: {0}")]
    InitFailed(String),
    #[error("tui_render_failed: {0}")]
    RenderFailed(String),
    #[error("tui_event_failed: {0}")]
    EventFailed(String),
}

/// LLM provider request and response errors.
#[derive(Debug, Error)]
pub enum LlmError {
    #[error("llm_init_failed: {0}")]
    InitFailed(String),
    #[error("llm_request_failed: {0}")]
    RequestFailed(#[from] reqwest::Error),
    #[error("llm_incomplete_stream: {0}")]
    IncompleteStream(String),
    #[error("llm_incomplete_response: {0}")]
    IncompleteResponse(String),
    #[error("llm_api_error: status={status} body_preview={body_preview}")]
    ApiError {
        status: reqwest::StatusCode,
        body_preview: String,
        retry_after_secs: Option<u64>,
    },
    #[error("llm_context_overflow: status={status} body_preview={body_preview}")]
    ContextOverflow {
        status: reqwest::StatusCode,
        body_preview: String,
    },
    #[error(
        "llm_output_capacity_exceeded: context_window={context_window} prompt_tokens={prompt_tokens} minimum_output_tokens={minimum_output_tokens}"
    )]
    OutputCapacityExceeded {
        context_window: usize,
        prompt_tokens: usize,
        minimum_output_tokens: usize,
    },
    #[error("llm_output_limit_below_api_minimum: configured={configured} minimum={minimum}")]
    OutputLimitBelowApiMinimum { configured: usize, minimum: usize },
    #[error(
        "llm_summary_input_capacity_exceeded: budget_tokens={budget_tokens} required_tokens={required_tokens}"
    )]
    SummaryInputCapacityExceeded {
        budget_tokens: usize,
        required_tokens: usize,
    },
    #[error("llm_invalid_response: {0}")]
    InvalidResponse(String),
    #[error("llm_deadline_exceeded: no response within the model iteration deadline")]
    DeadlineExceeded,
    #[error("llm_request_construction_failed: {0}")]
    RequestConstructionFailed(String),
}

impl LlmError {
    /// Returns `true` when the provider returned no displayable content or
    /// executable tool call.
    pub fn is_empty_response(&self) -> bool {
        matches!(
            self,
            Self::InvalidResponse(message)
                if message == "assistant content was empty"
                    || message.starts_with("assistant content was empty (")
        )
    }

    /// Returns `true` when the provider rejected the request because the
    /// prompt exceeded the model's context window.
    ///
    /// The classification happens at the provider boundary, which is the only
    /// place that knows the provider's error vocabulary; callers only react to
    /// the variant.
    pub fn is_context_overflow(&self) -> bool {
        matches!(self, Self::ContextOverflow { .. })
    }

    /// Returns `true` when the request cannot be sent because the prompt leaves
    /// less than the API's minimum output room.
    ///
    /// The LLM client refuses to build such a request: a one-token generation
    /// limit cannot produce an answer, and the caller must compact the context
    /// instead of retrying the same request.
    pub fn is_output_capacity_exceeded(&self) -> bool {
        matches!(self, Self::OutputCapacityExceeded { .. })
    }

    /// Returns `true` when the error represents a transient failure that is
    /// safe to retry when nothing was published yet: a network/timeout failure
    /// (before or during the response body), a 429 / 5xx response, or a stream
    /// that ended before its completion event.
    ///
    /// Non-retryable variants (`InvalidResponse`, `IncompleteResponse`,
    /// `ContextOverflow`, `OutputCapacityExceeded`, `OutputLimitBelowApiMinimum`,
    /// `SummaryInputCapacityExceeded`, `InitFailed`, `RequestConstructionFailed`,
    /// `DeadlineExceeded`, and 4xx other than 429) either indicate a
    /// deterministic problem, mean the provider completed the generation but
    /// cut it off (output limit or content filter), require a smaller request
    /// instead of an identical retry, imply the provider already produced a
    /// response that must not be silently discarded, or mean the iteration's
    /// time window is gone.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::RequestFailed(_) | Self::IncompleteStream(_) => true,
            Self::ApiError { status, .. } => status.as_u16() == 429 || status.is_server_error(),
            Self::ContextOverflow { .. }
            | Self::OutputCapacityExceeded { .. }
            | Self::OutputLimitBelowApiMinimum { .. }
            | Self::SummaryInputCapacityExceeded { .. }
            | Self::InitFailed(_)
            | Self::IncompleteResponse(_)
            | Self::InvalidResponse(_)
            | Self::DeadlineExceeded
            | Self::RequestConstructionFailed(_) => false,
        }
    }

    /// Returns the `Retry-After` delay reported by the provider, if any.
    pub fn retry_after_secs(&self) -> Option<u64> {
        match self {
            Self::ApiError {
                retry_after_secs, ..
            } => *retry_after_secs,
            Self::ContextOverflow { .. }
            | Self::OutputCapacityExceeded { .. }
            | Self::OutputLimitBelowApiMinimum { .. }
            | Self::SummaryInputCapacityExceeded { .. }
            | Self::InitFailed(_)
            | Self::RequestFailed(_)
            | Self::IncompleteStream(_)
            | Self::IncompleteResponse(_)
            | Self::InvalidResponse(_)
            | Self::DeadlineExceeded
            | Self::RequestConstructionFailed(_) => None,
        }
    }
}

impl From<OutputCapacityError> for LlmError {
    fn from(error: OutputCapacityError) -> Self {
        match error {
            OutputCapacityError::InsufficientRoom {
                context_window,
                prompt_tokens,
                minimum_output_tokens,
            } => Self::OutputCapacityExceeded {
                context_window,
                prompt_tokens,
                minimum_output_tokens,
            },
            OutputCapacityError::BelowApiMinimum {
                intended,
                minimum_output_tokens,
            } => Self::OutputLimitBelowApiMinimum {
                configured: intended,
                minimum: minimum_output_tokens,
            },
        }
    }
}

/// Why a request cannot be sized for the model.
///
/// The provider boundary turns this into a request error instead of sending a
/// generation limit that the API would reject, that guarantees an empty
/// answer, or that exceeds the configured output limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputCapacityError {
    /// The prompt leaves less room than the API's minimum output.
    InsufficientRoom {
        /// Context window of the model, in tokens.
        context_window: usize,
        /// Estimated prompt size of the request, in tokens.
        prompt_tokens: usize,
        /// Minimum output limit required by the API surface.
        minimum_output_tokens: usize,
    },
    /// The configured output limit is below the API's minimum.
    ///
    /// Compacting the conversation cannot fix this: the limit itself is
    /// unusable for the selected API surface.
    BelowApiMinimum {
        /// Output limit configured for the model.
        intended: usize,
        /// Minimum output limit required by the API surface.
        minimum_output_tokens: usize,
    },
}

/// Pulse YAML definition errors.
#[derive(Debug, thiserror::Error)]
pub enum PulseParseError {
    #[error("pulse_parse_error: {agent_id}: {detail}")]
    ParseFailed { agent_id: String, detail: String },
    #[error("pulse_unsafe_agent_id: {agent_id}")]
    UnsafeAgentId { agent_id: String },
    #[error("pulse_duplicate_intention_id: {agent_id}: {id}")]
    DuplicateIntentionId { agent_id: String, id: String },
    #[error("pulse_invalid_schedule: {agent_id}: intention={intention_id} {detail}")]
    InvalidSchedule {
        agent_id: String,
        intention_id: String,
        detail: String,
    },
    #[error("pulse_invalid_delivery: {agent_id}: {detail}")]
    InvalidDelivery { agent_id: String, detail: String },
    #[error("pulse_save_error: {agent_id}: {detail}")]
    SaveFailed { agent_id: String, detail: String },
}

/// セットアップウィザードの実行中に発生しうる構造化エラー。
#[derive(Debug, thiserror::Error)]
pub enum SetupWizardError {
    #[error("setup aborted by user")]
    Aborted,
    #[error("prompt error: {0}")]
    Prompt(String),
    #[error("failed to save config: {0}")]
    Save(String),
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("config path resolution failed: {0}")]
    ConfigResolve(String),
}

/// Logging subsystem initialization errors.
#[derive(Debug, Error)]
pub enum LoggingError {
    #[error("logging_init_failed: {0}")]
    InitFailed(String),
}

/// SQLite storage and session persistence errors.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("storage_invalid_asset: {0}")]
    InvalidAsset(String),
    #[error("storage_io_failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("storage_pool_unavailable: {detail}")]
    PoolUnavailable { detail: String },
    #[error(
        "storage_legacy_db_pending_migration: found {legacy_path}, but {current_path} does not exist; move the database to the current path"
    )]
    LegacyDatabasePendingMigration {
        legacy_path: PathBuf,
        current_path: PathBuf,
    },
    #[error(
        "storage_wal_mode_unavailable: failed to enable WAL mode for {path}: journal_mode={journal_mode}"
    )]
    WalModeUnavailable { path: PathBuf, journal_mode: String },
    #[error("storage_path_io_failed: failed to {operation} ({path}): {source}")]
    PathIo {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("storage_sqlite_failed: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("storage_task_join_failed: {0}")]
    TaskJoin(String),
    #[error("storage_session_serialize_failed: {0}")]
    SessionSerialize(#[from] serde_json::Error),
    #[error("session_snapshot_invalid: {0}")]
    InvalidSnapshot(String),
    #[error("storage_session_snapshot_conflict")]
    SessionSnapshotConflict,
    #[error("storage_not_found: {0}")]
    NotFound(String),
    #[error("storage_invalid_input: {0}")]
    InvalidInput(String),
    #[error("storage_corrupt_data: {0}")]
    CorruptData(String),
    #[error("storage_invariant_violation: {0}")]
    InvariantViolation(String),
    #[error("storage_conflict: {0}")]
    Conflict(String),
    /// The per-session durable-pending queue (`turn_runs` in
    /// `accepted`/`input_committed`) reached its capacity. Decided inside the
    /// same transaction as the accept INSERT, so a 429 response never leaves a
    /// runnable row behind.
    #[error("storage_turn_session_queue_full")]
    TurnSessionQueueFull,
    /// The runtime-wide durable-pending queue reached its capacity. Same
    /// in-transaction guarantee as [`Self::TurnSessionQueueFull`].
    #[error("storage_turn_global_queue_full")]
    TurnGlobalQueueFull,
    /// The durable staged follow-up queue for one conversation reached its capacity.
    #[error("storage_tool_followup_session_capacity_full")]
    ToolFollowupSessionCapacityFull,
    /// The durable staged follow-up queue for this database reached its capacity.
    #[error("storage_tool_followup_scope_capacity_full")]
    ToolFollowupScopeCapacityFull,
    /// 同一 `turn_id + tool_call_id` で異なる input hash で claim された。
    /// 実行前に拒否し、結果を推測しない。
    #[error(
        "storage_tool_input_conflict: tool_call_id={tool_call_id} stored_hash={stored_hash} requested_hash={requested_hash}"
    )]
    ToolInputConflict {
        tool_call_id: String,
        stored_hash: String,
        requested_hash: String,
    },
    #[error(
        "storage_unsupported_schema_version: database={database} found={found} supported={supported}"
    )]
    UnsupportedSchemaVersion {
        database: &'static str,
        found: i64,
        supported: i64,
    },
    /// migration 前の DB backup に失敗した。schema 変更は開始しない。
    #[error("storage_migration_backup_failed: {detail}")]
    MigrationBackupFailed { detail: String },
}

/// Speech synthesis configuration, planning, and provider errors.
///
/// The `Storage` and `Io` payloads are `Arc`-wrapped so the error stays
/// `Clone` and one synthesis failure can be shared by every waiter.
#[derive(Debug, Clone, Error)]
pub enum SpeechError {
    #[error("speech_not_configured")]
    NotConfigured,
    #[error("speech_voice_not_configured: agent={agent_id}")]
    VoiceNotConfigured { agent_id: String },
    #[error("speech_voice_file_not_found: path={path}")]
    VoiceFileNotFound { path: PathBuf },
    #[error("speech_no_speakable_text")]
    NoSpeakableText,
    #[error("speech_plan_not_found: plan={plan_id}")]
    PlanNotFound { plan_id: String },
    #[error("speech_chunk_out_of_range: index={index}")]
    ChunkOutOfRange { index: usize },
    #[error("speech_cancelled")]
    Cancelled,
    #[error("speech_timeout: timeout_secs={timeout_secs}")]
    Timeout { timeout_secs: u64 },
    #[error("speech_payload_too_large: max_bytes={max_bytes}")]
    PayloadTooLarge { max_bytes: usize },
    #[error("speech_invalid_worker_response: {0}")]
    InvalidWorkerResponse(String),
    #[error("speech_provider_failed: {0}")]
    ProviderFailed(String),
    #[error("speech_concatenation_unsupported_format: extension={extension}")]
    ConcatenationUnsupportedFormat { extension: String },
    #[error("speech_incompatible_audio_format: {0}")]
    IncompatibleAudioFormat(String),
    #[error("speech_invalid_wav: {0}")]
    InvalidWav(String),
    #[error(transparent)]
    Storage(std::sync::Arc<StorageError>),
    #[error("speech_io_failed: {0}")]
    Io(#[source] std::sync::Arc<std::io::Error>),
}

impl From<StorageError> for SpeechError {
    fn from(error: StorageError) -> Self {
        Self::Storage(std::sync::Arc::new(error))
    }
}

impl From<std::io::Error> for SpeechError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(std::sync::Arc::new(error))
    }
}

impl ClassifiedError for SpeechError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::NotConfigured => "speech_not_configured",
            Self::VoiceNotConfigured { .. } => "speech_voice_not_configured",
            Self::VoiceFileNotFound { .. } => "speech_voice_file_not_found",
            Self::NoSpeakableText => "speech_no_speakable_text",
            Self::PlanNotFound { .. } => "speech_plan_not_found",
            Self::ChunkOutOfRange { .. } => "speech_chunk_out_of_range",
            Self::Cancelled => "speech_cancelled",
            Self::Timeout { .. } => "speech_timeout",
            Self::PayloadTooLarge { .. } => "speech_payload_too_large",
            Self::InvalidWorkerResponse(_) => "speech_invalid_worker_response",
            Self::ProviderFailed(_) => "speech_provider_failed",
            Self::ConcatenationUnsupportedFormat { .. } => {
                "speech_concatenation_unsupported_format"
            }
            Self::IncompatibleAudioFormat(_) => "speech_incompatible_audio_format",
            Self::InvalidWav(_) => "speech_invalid_wav",
            Self::Storage(_) => "speech_storage_failed",
            Self::Io(_) => "speech_io_failed",
        }
    }
}

/// Channel (Web / Discord / Telegram) operational errors.
#[derive(Debug, Error)]
pub enum ChannelError {
    #[error("channel_not_found: {0}")]
    NotFound(String),
    #[error("channel_send_failed: {0}")]
    SendFailed(String),
    #[error("channel_cross_chat_not_allowed")]
    CrossChatNotAllowed,
}

/// MCP (Model Context Protocol) client errors.
#[derive(Debug, Error)]
pub enum McpError {
    #[error("mcp_config_read_failed: {path}: {source}")]
    ConfigReadFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("mcp_config_parse_failed: {path}: {detail}")]
    ConfigParseFailed { path: PathBuf, detail: String },
    #[error("mcp_connection_failed: server={server} {detail}")]
    ConnectionFailed { server: String, detail: String },
    #[error("mcp_tool_call_failed: server={server} tool={tool} {detail}")]
    ToolCallFailed {
        server: String,
        tool: String,
        detail: String,
    },
    #[error("mcp_tool_list_failed: server={server} {detail}")]
    ToolListFailed { server: String, detail: String },
}

impl ClassifiedError for EgoPulseError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::Config(error) => error.error_code(),
            Self::Llm(error) => error.error_code(),
            Self::Logging(error) => error.error_code(),
            Self::Tui(error) => error.error_code(),
            Self::Storage(error) => error.error_code(),
            Self::Channel(error) => error.error_code(),
            Self::Mcp(error) => error.error_code(),
            Self::Pulse(error) => error.error_code(),
            Self::SetupWizard(error) => error.error_code(),
            Self::TurnContract(error) => error.error_code(),
            Self::StartupRecovery(error) => error.error_code(),
            Self::Speech(error) => error.error_code(),
            Self::ShutdownRequested => "shutdown_requested",
            Self::RuntimeAlreadyRunning(_) => "runtime_already_running",
            Self::RuntimeUnavailable => "runtime_unavailable",
            Self::RuntimeProtocolMismatch { .. } => "runtime_protocol_mismatch",
            Self::LocalApi(error) => error.error_code(),
            Self::Internal(_) => "internal_error",
            Self::ActivationTimeout { .. } => "activation_timeout",
            Self::ActivationPanicked(_) => "activation_panicked",
            Self::TurnConcurrencyConflict => "turn_concurrency_conflict",
            Self::IterationLimitExceeded { .. } => "iteration_limit_exceeded",
        }
    }
}

impl ClassifiedError for ConfigError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::ConfigNotFound { .. } => "config_not_found",
            Self::AutoConfigNotFound { .. } => "config_auto_discovery_failed",
            Self::ConfigReadFailed { .. } => "config_read_failed",
            Self::ConfigParseFailed { .. } => "config_parse_failed",
            Self::ConfigSerializeFailed { .. } => "config_serialize_failed",
            Self::ConfigPathHasNoParent { .. } => "config_path_has_no_parent",
            Self::ConfigLockPoisoned { .. } => "config_lock_poisoned",
            Self::ConfigLockFailed { .. } => "config_lock_failed",
            Self::ConfigWriteFailed { .. } => "config_write_failed",
            Self::ConfigRollbackRemoveFailed { .. } => "config_rollback_remove_failed",
            Self::ConfigPersistRollbackFailed { .. } => "config_persist_rollback_failed",
            Self::ConfigConflict { .. } => "config_conflict",
            Self::ConfigSourceChangedDuringReload => "config_source_changed_during_reload",
            Self::ConfigSourceGenerationMismatch { .. } => "config_source_generation_mismatch",
            Self::ConfigSecretConflict { .. } => "config_secret_conflict",
            Self::ConfigReloadForbidden { .. } => "config_reload_forbidden",
            Self::ConfigPathUnavailable => "config_path_unavailable",
            Self::ConfigRevisionExhausted => "config_revision_exhausted",
            Self::MissingDefaultProvider => "missing_default_provider",
            Self::MissingProviders => "missing_providers",
            Self::MissingProvider => "missing_provider",
            Self::MissingProviderBaseUrl { .. } => "missing_provider_base_url",
            Self::MissingProviderDefaultModel { .. } => "missing_provider_default_model",
            Self::InvalidProviderHeader { .. } => "invalid_provider_header",
            Self::InvalidProviderReference { .. } => "invalid_provider_reference",
            Self::InvalidBaseUrl => "invalid_base_url",
            Self::WebChannelDisabled => "web_channel_disabled",
            Self::MissingWebAuthToken => "missing_web_auth_token",
            Self::MissingVoiceAuthToken => "missing_voice_auth_token",
            Self::VoiceRequiresWebChannel => "voice_channel_requires_web_channel",
            Self::MissingProviderApiKey { .. } => "missing_provider_api_key",
            Self::InvalidCompactionConfig(_) => "invalid_compaction_config",
            Self::MissingProfileScopeValue => "missing_profile_scope_value",
            Self::InvalidProfileScope { .. } => "invalid_profile_scope",
            Self::InvalidAgentId { .. } => "invalid_agent_id",
            Self::DefaultAgentNotFound { .. } => "default_agent_not_found",
            Self::AgentNotFound { .. } => "agent_not_found",
            Self::InvalidBotId { .. } => "invalid_bot_id",
            Self::DiscordBotChannelAgentNotFound { .. } => "discord_bot_channel_agent_not_found",
            Self::DuplicateBotId { .. } => "duplicate_bot_id",
            Self::InvalidChannelsKey { .. } => "invalid_channels_key",
            Self::InvalidChatsKey { .. } => "invalid_chats_key",
            Self::HomeDirectoryUnresolved => "home_directory_unresolved",
            Self::StateRootMustBeAbsolute { .. } => "state_root_must_be_absolute",
            Self::SecretRefUnresolved { .. } => "secret_ref_unresolved",
            Self::SecretRefExecFailed { .. } => "secret_ref_exec_failed",
            Self::SleepBatchEnabledRequiresSchedule => "sleep_batch_enabled_requires_schedule",
            Self::SleepBatchUnknownAgent { .. } => "sleep_batch_unknown_agent",
            Self::SleepBatchInvalidSchedule { .. } => "sleep_batch_invalid_schedule",
            Self::SleepBatchInvalidRetry { .. } => "sleep_batch_invalid_retry",
            Self::DiscordBotChannelMultiAgentMismatch { .. } => {
                "discord_bot_channel_multi_agent_mismatch"
            }
            Self::AgentDiscordBotNotFound { .. } => "agent_discord_bot_not_found",
            Self::TelegramBotChannelAgentNotFound { .. } => "telegram_bot_channel_agent_not_found",
            Self::TelegramBotChannelMultiAgentMismatch { .. } => {
                "telegram_bot_channel_multi_agent_mismatch"
            }
            Self::AgentTelegramBotNotFound { .. } => "agent_telegram_bot_not_found",
            Self::PulseInvalidTimezone { .. } => "pulse_invalid_timezone",
            Self::PulseInvalidTickInterval { .. } => "pulse_invalid_tick_interval",
            Self::InvalidTimezone { .. } => "invalid_timezone",
            Self::ModelInstructionsConflict { .. } => "model_instructions_conflict",
            Self::ModelInstructionsFileUnreadable { .. } => "model_instructions_file_unreadable",
            Self::InvalidBackupConfig(_) => "invalid_backup_config",
            Self::InvalidWebhookReceiverId { .. } => "invalid_webhook_receiver_id",
            Self::WebhookReceiverTokenMissing { .. } => "webhook_receiver_token_missing",
            Self::WebhookTargetChannelMissing { .. } => "webhook_target_channel_missing",
            Self::WebhookTargetThreadRequired { .. } => "webhook_target_thread_required",
            Self::InvalidSpeechConfig(_) => "invalid_speech_config",
        }
    }
}

impl ClassifiedError for TuiError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::InitFailed(_) => "tui_init_failed",
            Self::RenderFailed(_) => "tui_render_failed",
            Self::EventFailed(_) => "tui_event_failed",
        }
    }
}

impl ClassifiedError for LlmError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::InitFailed(_) => "llm_init_failed",
            Self::RequestFailed(_) => "llm_request_failed",
            Self::IncompleteStream(_) => "llm_incomplete_stream",
            Self::IncompleteResponse(_) => "llm_incomplete_response",
            Self::ApiError { .. } => "llm_api_error",
            Self::ContextOverflow { .. } => "llm_context_overflow",
            Self::OutputCapacityExceeded { .. } => "llm_output_capacity_exceeded",
            Self::OutputLimitBelowApiMinimum { .. } => "llm_output_limit_below_api_minimum",
            Self::SummaryInputCapacityExceeded { .. } => "llm_summary_input_capacity_exceeded",
            Self::InvalidResponse(_) => "llm_invalid_response",
            Self::DeadlineExceeded => "llm_deadline_exceeded",
            Self::RequestConstructionFailed(_) => "llm_request_construction_failed",
        }
    }
}

impl ClassifiedError for PulseParseError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::ParseFailed { .. } => "pulse_parse_error",
            Self::UnsafeAgentId { .. } => "pulse_unsafe_agent_id",
            Self::DuplicateIntentionId { .. } => "pulse_duplicate_intention_id",
            Self::InvalidSchedule { .. } => "pulse_invalid_schedule",
            Self::InvalidDelivery { .. } => "pulse_invalid_delivery",
            Self::SaveFailed { .. } => "pulse_save_error",
        }
    }
}

impl ClassifiedError for SetupWizardError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::Aborted => "setup_aborted",
            Self::Prompt(_) => "setup_prompt_failed",
            Self::Save(_) => "setup_save_failed",
            Self::Io(_) => "setup_io_failed",
            Self::ConfigResolve(_) => "setup_config_resolve_failed",
        }
    }
}

impl ClassifiedError for LoggingError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::InitFailed(_) => "logging_init_failed",
        }
    }
}

impl ClassifiedError for StorageError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::InvalidAsset(_) => "storage_invalid_asset",
            Self::Io(_) => "storage_io_failed",
            Self::PathIo { .. } => "storage_path_io_failed",
            Self::PoolUnavailable { .. } => "storage_pool_unavailable",
            Self::LegacyDatabasePendingMigration { .. } => "storage_legacy_db_pending_migration",
            Self::WalModeUnavailable { .. } => "storage_wal_mode_unavailable",
            Self::Sqlite(_) => "storage_sqlite_failed",
            Self::TaskJoin(_) => "storage_task_join_failed",
            Self::SessionSerialize(_) => "storage_session_serialize_failed",
            Self::InvalidSnapshot(_) => "session_snapshot_invalid",
            Self::SessionSnapshotConflict => "storage_session_snapshot_conflict",
            Self::NotFound(_) => "storage_not_found",
            Self::InvalidInput(_) => "storage_invalid_input",
            Self::CorruptData(_) => "storage_corrupt_data",
            Self::InvariantViolation(_) => "storage_invariant_violation",
            Self::Conflict(_) => "storage_conflict",
            Self::TurnSessionQueueFull => "storage_turn_session_queue_full",
            Self::TurnGlobalQueueFull => "storage_turn_global_queue_full",
            Self::ToolFollowupSessionCapacityFull => "storage_tool_followup_session_capacity_full",
            Self::ToolFollowupScopeCapacityFull => "storage_tool_followup_scope_capacity_full",
            Self::ToolInputConflict { .. } => "storage_tool_input_conflict",
            Self::UnsupportedSchemaVersion { .. } => "storage_unsupported_schema_version",
            Self::MigrationBackupFailed { .. } => "storage_migration_backup_failed",
        }
    }
}

impl ClassifiedError for ChannelError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "channel_not_found",
            Self::SendFailed(_) => "channel_send_failed",
            Self::CrossChatNotAllowed => "channel_cross_chat_not_allowed",
        }
    }
}

impl ClassifiedError for McpError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::ConfigReadFailed { .. } => "mcp_config_read_failed",
            Self::ConfigParseFailed { .. } => "mcp_config_parse_failed",
            Self::ConnectionFailed { .. } => "mcp_connection_failed",
            Self::ToolCallFailed { .. } => "mcp_tool_call_failed",
            Self::ToolListFailed { .. } => "mcp_tool_list_failed",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api_error(status: reqwest::StatusCode) -> EgoPulseError {
        EgoPulseError::Llm(LlmError::ApiError {
            status,
            body_preview: String::new(),
            retry_after_secs: None,
        })
    }

    #[test]
    fn error_code_is_specific_while_error_kind_stays_the_broad_domain() {
        let config = EgoPulseError::Config(ConfigError::ConfigPathUnavailable);
        assert_eq!(config.error_kind(), "config");
        assert_eq!(config.error_code(), "config_path_unavailable");

        let llm = EgoPulseError::Llm(LlmError::DeadlineExceeded);
        assert_eq!(llm.error_kind(), "llm");
        assert_eq!(llm.error_code(), "llm_deadline_exceeded");

        let storage = EgoPulseError::Storage(StorageError::Conflict("conflict".to_string()));
        assert_eq!(storage.error_kind(), "storage");
        assert_eq!(storage.error_code(), "storage_conflict");

        let channel = EgoPulseError::Channel(ChannelError::SendFailed("failed".to_string()));
        assert_eq!(channel.error_kind(), "channel");
        assert_eq!(channel.error_code(), "channel_send_failed");

        let internal = EgoPulseError::Internal("detail".to_string());
        assert_eq!(internal.error_kind(), "internal");
        assert_eq!(internal.error_code(), "internal_error");
    }

    #[test]
    fn failure_class_separates_recoverable_errors() {
        assert_eq!(
            api_error(reqwest::StatusCode::TOO_MANY_REQUESTS).failure_class(),
            FailureClass::Transient
        );
        assert_eq!(
            EgoPulseError::Llm(LlmError::DeadlineExceeded).failure_class(),
            FailureClass::Transient
        );
        assert_eq!(
            EgoPulseError::Llm(LlmError::InvalidResponse(
                "assistant content was empty".to_string()
            ))
            .failure_class(),
            FailureClass::Malformed
        );
        for interrupted in [
            EgoPulseError::ShutdownRequested,
            EgoPulseError::ActivationTimeout { secs: 2700 },
            EgoPulseError::ActivationPanicked("boom".to_string()),
        ] {
            assert_eq!(interrupted.failure_class(), FailureClass::Interrupted);
        }
        assert_eq!(
            api_error(reqwest::StatusCode::UNAUTHORIZED).failure_class(),
            FailureClass::Permanent
        );
        assert_eq!(
            EgoPulseError::Internal("boom".to_string()).failure_class(),
            FailureClass::Permanent
        );
    }

    #[test]
    fn failure_class_round_trips_through_its_stored_name() {
        for class in [
            FailureClass::Transient,
            FailureClass::Malformed,
            FailureClass::Interrupted,
            FailureClass::Permanent,
        ] {
            assert_eq!(class.to_string().parse::<FailureClass>(), Ok(class));
        }
    }

    #[test]
    fn classified_domains_expose_stable_variant_codes() {
        assert_eq!(
            ConfigError::ConfigSerializeFailed {
                path: std::path::PathBuf::from("/tmp/config.yaml"),
                detail: "serialize".to_string(),
            }
            .error_code(),
            "config_serialize_failed"
        );
        assert_eq!(
            ConfigError::ConfigPersistRollbackFailed {
                cause: Box::new(ConfigError::ConfigWriteFailed {
                    path: std::path::PathBuf::from("/tmp/.env"),
                    source: std::io::Error::other("write"),
                }),
                yaml_error: None,
                env_error: None,
            }
            .error_code(),
            "config_persist_rollback_failed"
        );
        assert_eq!(
            StorageError::InvalidInput("bad scope".to_string()).error_code(),
            "storage_invalid_input"
        );
        assert_eq!(
            StorageError::CorruptData("bad row".to_string()).error_code(),
            "storage_corrupt_data"
        );
        assert_eq!(
            StorageError::InvariantViolation("vanished".to_string()).error_code(),
            "storage_invariant_violation"
        );
        assert_eq!(
            StorageError::PoolUnavailable {
                detail: "pool".to_string(),
            }
            .error_code(),
            "storage_pool_unavailable"
        );
        assert_eq!(
            LocalApiError::ConnectionClosed.error_code(),
            "local_api_connection_closed"
        );
        assert_eq!(
            TurnContractError::MissingVersion.error_code(),
            "scheduled_turn_missing_version"
        );
        assert_eq!(
            StartupRecoveryError::MemoryFailed {
                run_id: "run-1".to_string(),
                detail: "boom".to_string(),
            }
            .error_code(),
            "memory_recovery_failed"
        );

        let local_api = EgoPulseError::LocalApi(LocalApiError::ServerError {
            message: "failed".to_string(),
        });
        assert_eq!(local_api.error_kind(), "runtime_local_api");
        assert_eq!(local_api.error_code(), "local_api_server_error");

        let contract = EgoPulseError::TurnContract(TurnContractError::UnsupportedVersion {
            found: 2,
            supported: 1,
        });
        assert_eq!(contract.error_kind(), "turn_contract");
        assert_eq!(contract.error_code(), "scheduled_turn_unsupported_version");

        let iteration = EgoPulseError::IterationLimitExceeded { limit: 50 };
        assert_eq!(iteration.error_kind(), "iteration_limit");
        assert_eq!(iteration.error_code(), "iteration_limit_exceeded");
    }

    #[test]
    fn activation_timeout_summary_uses_the_largest_whole_unit() {
        assert_eq!(
            EgoPulseError::ActivationTimeout { secs: 2700 }.user_facing_summary(),
            "The activation did not finish within 45 minutes."
        );
        assert_eq!(
            EgoPulseError::ActivationTimeout { secs: 2 }.user_facing_summary(),
            "The activation did not finish within 2 seconds."
        );
    }
}
