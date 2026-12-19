use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use r2d2::ManageConnection;
use rusqlite::Connection;

use crate::error::FailureClass;
use crate::error::StorageError;

/// Version of the persisted `ContextSnapshot` envelope.
///
/// The storage layer writes this version when an empty snapshot is produced
/// for `/new`; the agent loop uses the same value for every saved snapshot.
pub(crate) const SESSION_SNAPSHOT_VERSION: u32 = 1;

/// Maximum durable-pending turns (`turn_runs` in `accepted`/`input_committed`)
/// allowed per session. Enforced atomically with the accept INSERT so a
/// capacity rejection never leaves a runnable row.
pub(crate) const MAX_DURABLE_PENDING_PER_SESSION: i64 = 32;
/// Maximum durable-pending turns per scope (i.e. per database: normal or
/// secret). The check is enforced inside a single `Database` transaction, so it
/// bounds each scope independently rather than pooling both scopes together.
pub(crate) const MAX_DURABLE_PENDING_PER_SCOPE: i64 = 512;
/// Upper bound on how many durable-pending turns the dispatcher re-enqueues per
/// scan, so a large backlog cannot turn each 5s tick into a full-table walk.
pub(crate) const DISPATCHER_BATCH_LIMIT: i64 = 256;
/// Stable failure classification for a durable scheduled-turn payload that
/// cannot be reconstructed by the running binary.
pub(crate) const DURABLE_PAYLOAD_INVALID_ERROR_KIND: &str = "durable_payload_invalid";
/// Sanitized message persisted for an unrecoverable durable scheduled-turn
/// payload. Payload contents and deserializer details must not be stored.
pub(crate) const DURABLE_PAYLOAD_INVALID_ERROR_MESSAGE: &str =
    "scheduled durable turn payload is invalid";

macro_rules! define_enum {
    (
        $(#[$outer:meta])*
        $vis:vis enum $name:ident {
            $(
                $(#[$variant_attr:meta])*
                $variant:ident => $str:expr
            ),+ $(,)?
        }
    ) => {
        $(#[$outer])*
        $vis enum $name {
            $(
                $(#[$variant_attr])*
                $variant,
            )+
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self {
                    $(Self::$variant => write!(f, $str),)+
                }
            }
        }

        impl std::str::FromStr for $name {
            type Err = String;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($str => Ok(Self::$variant),)+
                    other => Err(format!(concat!("invalid ", stringify!($name), ": {}"), other)),
                }
            }
        }

        const _: () = {
            const fn assert_traits<T: fmt::Display + std::str::FromStr>() {}
            assert_traits::<$name>();
        };
    };
}

macro_rules! parse_row_enum {
    ($row:expr, $idx:expr, $ty:ty) => {{
        let s: String = $row.get($idx)?;
        <$ty>::from_str(&s).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                $idx,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
            )
        })
    }};
}

mod avatar;
pub(crate) mod backup;
mod chat;
mod episode;
mod llm_usage;
mod meta;
mod metrics;
mod migration;
mod pulse;
mod recall;
mod recovery;
mod sleep;
mod tool;
mod turn;

pub(crate) use backup::BackupSettings;
pub(crate) use metrics::{
    AgentActivity, FailureRecord, FailureSource, PulseIntentionUsage, SleepRunCount,
    SleepUsageMinute, ToolCallCount, TurnFact, UsageMinute,
};
pub(crate) use recall::{
    EpisodeSearchFilter, MessageSearchFilter, RecalledMessage, RollupSearchFilter, SearchTokens,
};
pub(crate) use recovery::{FailureEntry, Recovery, RecoveryPlan};
pub(crate) use tool::{
    ClaimOutcome, ClaimParams, ReadOnlyToolOutcome, canonical_tool_input, input_hash,
};
pub(crate) use turn::RecoveredOrigin;
pub(crate) use turn::{AcceptOutcome, AcceptTurnParams, TurnRun, turn_failure_message_id};

/// Result of attempting to stage a human follow-up for the active Tool phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StageToolFollowupOutcome {
    /// The message is durably present in `messages`.
    Accepted(Box<StoredMessage>),
    /// There is no unique `tools_pending` Turn for this chat.
    NoToolPhase,
}

/// Result of promoting staged human follow-ups into committed conversation history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommittedStagedMessages {
    pub(crate) revision: i64,
    pub(crate) messages: Vec<StoredMessage>,
}

/// A staged human message whose owning Turn is already terminal and therefore
/// requires promotion into a fresh durable human Turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TerminalStagedMessage {
    pub(crate) message: StoredMessage,
    pub(crate) scheduled_request_json: Option<String>,
}

const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Connection factory that opens a SQLite database file with connection-local
/// SQLite settings. Database-file settings such as WAL mode are initialized
/// once before the pool is built.
#[derive(Debug)]
pub(crate) struct SqliteConnectionManager {
    path: PathBuf,
}

impl SqliteConnectionManager {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl ManageConnection for SqliteConnectionManager {
    type Connection = Connection;
    type Error = rusqlite::Error;

    fn connect(&self) -> Result<Connection, Self::Error> {
        let conn = Connection::open(&self.path)?;
        configure_connection(&conn)?;
        Ok(conn)
    }

    fn is_valid(&self, conn: &mut Connection) -> Result<(), Self::Error> {
        conn.execute_batch("")
    }

    fn has_broken(&self, _conn: &mut Connection) -> bool {
        false
    }
}

type Pool = r2d2::Pool<SqliteConnectionManager>;
type PooledConn = r2d2::PooledConnection<SqliteConnectionManager>;

/// `?, ?, ?` with `count` placeholders, for `IN (...)` lists.
fn placeholders(count: usize) -> String {
    vec!["?"; count].join(", ")
}

/// SQL fragment ` AND status IN (?, …)` with `count` placeholders, for run
/// listings filtered by status.
fn status_filter_sql(count: usize) -> String {
    format!(" AND status IN ({})", placeholders(count))
}

fn configure_connection(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch("PRAGMA foreign_keys=ON;")?;
    conn.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
    Ok(())
}

fn initialize_database_file(db_path: &Path) -> Result<(), StorageError> {
    let conn = Connection::open(db_path)?;
    configure_connection(&conn)?;
    let journal_mode: String = conn.query_row("PRAGMA journal_mode=WAL;", [], |row| row.get(0))?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        return Err(StorageError::InitFailed(format!(
            "failed to enable sqlite wal mode for {}: journal_mode={journal_mode}",
            db_path.display(),
        )));
    }
    Ok(())
}

/// Thread-safe SQLite database wrapper backed by a connection pool.
///
/// The database file is initialized in WAL mode before pooling starts, and
/// each pooled connection receives connection-local settings such as
/// `busy_timeout = 5 s`.
pub struct Database {
    pool: Pool,
    /// Cached `db_meta.installation_id`; loaded on first use.
    installation_id: std::sync::OnceLock<String>,
    /// Test-only transient fault injection. Stays at its default (no faults) in
    /// production; tests force a flaky DB via [`Database::fault_inject_next_get_conn`]
    /// to exercise abnormal recovery paths.
    fault: std::sync::Mutex<FaultConfig>,
}

/// Test-only transient fault configuration for [`Database`].
#[derive(Debug, Default)]
pub(crate) struct FaultConfig {
    /// Number of the next `get_conn` calls that must fail with a transient
    /// `StorageError` before succeeding again. Lets a test simulate a flaky DB.
    pub(crate) fail_next_get_conn: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredMessage {
    pub id: String,
    pub chat_id: i64,
    pub sender_id: String,
    pub content: String,
    pub sender_kind: SenderKind,
    pub timestamp: String,
    pub message_kind: MessageKind,
    pub recipient_agent_id: Option<String>,
    /// Per-chat causal ordering index issued by the conversation commit path
    /// (`commit_message_locked`).
    pub seq: Option<i64>,
    /// Owning Turn identifier, set when persisted through a Turn path.
    pub turn_id: Option<String>,
    /// Parent message referenced by this row (e.g. a Tool Result to its
    /// issuing assistant message).
    pub parent_message_id: Option<String>,
    /// Why the model stopped early, when this row is a truncated answer.
    /// A NULL means the message ended on its own (or predates the column).
    pub finish_reason: Option<String>,
}

impl StoredMessage {
    fn new(
        chat_id: i64,
        sender_id: String,
        content: String,
        sender_kind: SenderKind,
        recipient_agent_id: Option<String>,
    ) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            chat_id,
            sender_id,
            content,
            sender_kind,
            timestamp: chrono::Utc::now().to_rfc3339(),
            message_kind: MessageKind::Message,
            recipient_agent_id,
            seq: None,
            turn_id: None,
            parent_message_id: None,
            finish_reason: None,
        }
    }

    /// Creates an assistant-originated message with auto-generated id and timestamp.
    pub(crate) fn assistant(chat_id: i64, sender_id: String, content: String) -> Self {
        Self::new(chat_id, sender_id, content, SenderKind::Assistant, None)
    }

    /// Creates a user-originated message with auto-generated id and timestamp.
    pub(crate) fn user(chat_id: i64, sender_id: String, content: String) -> Self {
        Self::new(chat_id, sender_id, content, SenderKind::User, None)
    }

    /// Creates an assistant tool-result preview row for text-only channels.
    ///
    /// The row links to the assistant message that issued the tool calls. The
    /// link lets structured UIs hide the text preview without dropping the
    /// narration, and lets transcript restoration pair each result with its
    /// call. Every producer of tool-result previews must use this constructor.
    pub(crate) fn tool_result_preview(
        chat_id: i64,
        sender_id: String,
        content: String,
        parent_message_id: String,
    ) -> Self {
        let mut message = Self::assistant(chat_id, sender_id, content);
        message.parent_message_id = Some(parent_message_id);
        message
    }

    pub(crate) fn system(chat_id: i64, content: String) -> Self {
        Self::new(
            chat_id,
            "system".to_string(),
            content,
            SenderKind::System,
            None,
        )
    }

    pub(crate) fn tool(
        chat_id: i64,
        sender_id: String,
        recipient_id: String,
        content: String,
    ) -> Self {
        Self::new(
            chat_id,
            sender_id,
            content,
            SenderKind::Tool,
            Some(recipient_id),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionSummary {
    pub chat_id: i64,
    pub channel: String,
    pub external_chat_id: String,
    pub surface_thread: String,
    pub chat_title: Option<String>,
    pub last_message_time: String,
    pub last_message_preview: Option<String>,
    pub agent_id: String,
    /// Whether the session is archived (hidden from the active list).
    pub archived: bool,
    /// Whether the session is pinned to the top of the list.
    pub pinned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChatInfo {
    pub chat_id: i64,
    pub channel: String,
    pub external_chat_id: String,
    pub chat_type: String,
    pub agent_id: String,
}

#[derive(Debug, Clone)]
pub(crate) struct SessionSnapshot {
    pub messages_json: Option<String>,
    /// CAS token for the next mutation: `Some(chats.revision)` when a session
    /// row exists, `None` when the chat has no session snapshot yet (so the
    /// next write performs an initial seed rather than an optimistic update).
    pub session_revision: Option<i64>,
    pub recent_messages: Vec<StoredMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct AgentSessionInfo {
    pub chat_id: i64,
    pub channel: String,
    pub external_chat_id: String,
    pub updated_at: String,
    pub message_count: i64,
    pub estimated_tokens: i64,
}

#[derive(Debug, Clone)]
pub(crate) struct ToolCall {
    pub id: String,
    pub message_id: String,
    pub tool_name: String,
    pub tool_input: String,
    pub tool_output: Option<String>,
    pub timestamp: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub state: ToolState,
    pub error_kind: Option<String>,
    pub error_message: Option<String>,
}

define_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum MessageKind {
        Message => "message",
        AgentSend => "agent_send",
        SystemEvent => "system_event",
        ToolCall => "tool_call",
        // A Turn or Pulse activation ended without a result. Persisted into the
        // conversation so the failure survives a reload, and appended to the
        // LLM session snapshot as a system event so the agent knows about it.
        TurnFailure => "turn_failure",
    }
}

define_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum SenderKind {
        User => "user",
        Assistant => "assistant",
        System => "system",
        Tool => "tool",
    }
}

// Tool実行台帳 (`tool_calls.state`) の状態。
//
// `tool.rs` の `Database` メソッドがこの enum と中央遷移ルールを経由してのみ
// 状態を更新する。自由文字列での更新は禁止。
define_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum ToolState {
        Pending => "pending",
        Running => "running",
        Succeeded => "succeeded",
        Failed => "failed",
        Uncertain => "uncertain",
    }
}

// Turn実行の永続状態 (`turn_runs.state`)。
//
// `turn.rs` の `Database` メソッドが中央遷移ルール (`TurnRunState::can_transition`) を
// 経由してのみ状態を更新する。自由文字列での更新は禁止し、許可されて
// いない遷移はDB更新前に拒否する。
define_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum TurnRunState {
        Accepted => "accepted",
        InputCommitted => "input_committed",
        ModelPending => "model_pending",
        ModelCompleted => "model_completed",
        ToolsPending => "tools_pending",
        ToolsCompleted => "tools_completed",
        Completed => "completed",
        Failed => "failed",
        Cancelled => "cancelled",
        Uncertain => "uncertain",
    }
}

impl TurnRunState {
    /// 永続状態としてこれ以上遷移しない終端状態か。
    pub(crate) fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Uncertain
        )
    }

    /// 許可された状態遷移のみ true を返す中央遷移ルール。
    ///
    /// 任意のmoduleから自由文字列で状態を更新することを防ぐため、
    /// `Database` はこの関数で遷移を検証してからDB更新する。
    pub(crate) fn can_transition(from: Self, to: Self) -> bool {
        use TurnRunState::*;
        if from == to {
            return false;
        }
        if from.is_terminal() {
            return false;
        }
        match from {
            // A turn can only be discarded (cancelled) while it is still queued,
            // before the executor has started a model iteration. Once execution
            // has begun the turn is owned by its executor and must be finalized
            // by it (Failed/Completed/Uncertain), never discarded at the DB level.
            Accepted => matches!(to, InputCommitted | Failed | Uncertain | Cancelled),
            InputCommitted => matches!(to, ModelPending | Failed | Uncertain | Cancelled),
            ModelPending => matches!(to, ModelCompleted | Failed | Uncertain),
            ModelCompleted => matches!(
                to,
                ToolsPending | Completed | ModelPending | Failed | Uncertain
            ),
            ToolsPending => matches!(to, ToolsCompleted | Failed | Uncertain),
            ToolsCompleted => matches!(to, ModelPending | Completed | Failed | Uncertain),
            // 終端状態は上で弾いているのでここには来ない。
            Completed | Failed | Cancelled | Uncertain => false,
        }
    }
}

/// What a terminal Turn failure records.
///
/// The two texts serve different readers and must not be conflated: `kind` and
/// `diagnostic` stay in `turn_runs` for operators, while `public` is written
/// into the conversation, where anyone can read it. Internal diagnostics
/// (config fingerprints, payload decoding, resume validation) belong in
/// `diagnostic` only.
pub(crate) struct TurnFailure {
    /// Stable classification persisted as `turn_runs.error_kind`.
    pub(crate) kind: String,
    /// Operator-facing detail persisted as `turn_runs.error_message`.
    pub(crate) diagnostic: String,
    /// Conversation text. Must be safe to show a user.
    pub(crate) public: String,
    /// Recovery classification. Decides whether the failed Turn is recovered.
    pub(crate) class: FailureClass,
}

impl TurnFailure {
    /// A failure whose diagnostic text is already safe to show.
    pub(crate) fn shared(kind: &str, text: &str) -> Self {
        Self::with_public(kind, text, text)
    }

    /// A failure whose conversation text differs from its diagnostic.
    pub(crate) fn with_public(kind: &str, diagnostic: &str, public: &str) -> Self {
        Self {
            kind: kind.to_string(),
            diagnostic: diagnostic.to_string(),
            public: public.to_string(),
            class: FailureClass::Permanent,
        }
    }

    /// Sets the recovery classification of this failure.
    pub(crate) fn classified(mut self, class: FailureClass) -> Self {
        self.class = class;
        self
    }
}

define_enum! {
    /// Ledger a recovered run belongs to (`recoveries.source_kind`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum RecoverySource {
        Turn => "turn",
        Pulse => "pulse",
    }
}

define_enum! {
    /// Lifecycle of a planned recovery (`recoveries.state`).
    ///
    /// `pending` waits for `due_at`; `dispatched` started its recovery run;
    /// `superseded` became unnecessary because the conversation moved on;
    /// `abandoned` can no longer run (its target is gone or disabled).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum RecoveryState {
        Pending => "pending",
        Dispatched => "dispatched",
        Superseded => "superseded",
        Abandoned => "abandoned",
    }
}

// Tool再実行可能性の分類 (`tool_calls.idempotency_class`)。
//
// `read_only` は外部状態を変更しない。`idempotent` は同じ idempotency key
// で重複排除できる。`non_idempotent` は再実行で副作用が重複し得る。
// 未指定Toolは `non_idempotent` として扱い、名称から推測しない。
define_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum IdempotencyClass {
        ReadOnly => "read_only",
        Idempotent => "idempotent",
        NonIdempotent => "non_idempotent",
    }
}

define_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum SleepRunStatus {
        Running => "running",
        Success => "success",
        PartialFailure => "partial_failure",
        Failed => "failed",
        Skipped => "skipped",
    }
}

define_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum SleepRunTrigger {
        Manual => "manual",
        Scheduled => "scheduled",
        Backfill => "backfill",
    }
}

define_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum SleepStepName {
        EventExtraction => "event_extraction",
        EpisodicUpdate => "episodic_update",
        SemanticUpdate => "semantic_update",
    }
}

impl SleepStepName {
    pub(crate) const ALL: [Self; 3] = [
        Self::EventExtraction,
        Self::EpisodicUpdate,
        Self::SemanticUpdate,
    ];
}

define_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum SleepStepStatus {
        Pending => "pending",
        Running => "running",
        Success => "success",
        Failed => "failed",
        Skipped => "skipped",
    }
}

define_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum CheckpointSourceKind {
        Messages => "messages",
        EpisodeEvents => "episode_events",
    }
}

define_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum MemoryFile {
        Episodic => "episodic",
        Semantic => "semantic",
    }
}

define_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum PulseRunStatus {
        Running => "running",
        Success => "success",
        Failed => "failed",
        Skipped => "skipped",
    }
}

define_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum PulseOutputKind {
        Silent => "silent",
        Notify => "notify",
    }
}

define_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub(crate) enum EpisodeEventKind {
        #[serde(rename = "self")]
        Self_ => "self",
        Relationship => "relationship",
        World => "world",
        Feat => "feat",
        Anomaly => "anomaly",
        Decision => "decision",
        Insight => "insight",
        Rhythm => "rhythm",
    }
}

define_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub(crate) enum EpisodeEventCertainty {
        Stated => "stated",
        Derived => "derived",
        Tentative => "tentative",
    }
}

define_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum RollupGranularity {
        Week => "week",
        Month => "month",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SleepRunStep {
    pub sleep_run_id: String,
    pub step_name: SleepStepName,
    pub status: SleepStepStatus,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub error_message: Option<String>,
    pub metadata_json: Option<String>,
}

pub(crate) struct SleepStepResult<'a> {
    pub status: SleepStepStatus,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub error_message: Option<&'a str>,
    pub metadata_json: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SleepStepCheckpoint {
    pub agent_id: String,
    pub step_name: SleepStepName,
    pub source_kind: CheckpointSourceKind,
    pub source_id: String,
    pub cursor_at: String,
    pub cursor_id: String,
    pub updated_at: String,
}

/// A durable-pending turn surfaced by the dispatcher scan: enough to rebuild
/// and re-enqueue the turn without a follow-up per-row SELECT (no N+1).
#[derive(Debug, Clone)]
pub(crate) struct DurablePendingTurn {
    pub turn_id: String,
    /// `accepted_at` of the row, used as the pagination cursor so the scan can
    /// advance past already-seen turns (including busy ones still owned by the
    /// scheduler) to reach later pending turns without re-reading from the head.
    pub accepted_at: String,
    pub scheduled_request_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SleepRun {
    pub id: String,
    pub agent_id: String,
    pub status: SleepRunStatus,
    pub trigger: SleepRunTrigger,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub source_chats_json: String,
    pub source_digest_md: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MemorySnapshot {
    pub id: String,
    pub run_id: String,
    pub agent_id: String,
    pub file: MemoryFile,
    pub content_before: String,
    pub content_after: String,
    pub created_at: String,
}

/// Where to continue a run listing from: the `started_at` and id of the oldest
/// run already returned. The id breaks ties, so runs that share a `started_at`
/// are never lost across a page boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunCursor {
    pub started_at: String,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PulseRun {
    pub id: String,
    pub agent_id: String,
    pub intention_id: String,
    pub due_key: String,
    pub chat_id: Option<i64>,
    pub message_id: Option<String>,
    pub status: PulseRunStatus,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub output_kind: Option<PulseOutputKind>,
    pub output_text: Option<String>,
    pub error_message: Option<String>,
    /// Attention text the run was activated with; `None` for runs recorded
    /// before snapshots existed.
    pub attention_snapshot: Option<String>,
}

/// Reference to a conversation message that an episode event was extracted from.
///
/// Persisted as elements of the `episode_events.source_refs_json` array.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct EpisodeSourceRef {
    pub chat_id: i64,
    pub message_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EpisodeEvent {
    pub id: String,
    pub agent_id: String,
    pub experienced_at: String,
    pub encoded_at: String,
    pub kind: EpisodeEventKind,
    pub title: String,
    pub body_md: String,
    pub ripple_strength: i64,
    pub certainty: EpisodeEventCertainty,
    pub sleep_run_id: String,
    pub source_refs_json: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub recall_count: i64,
    pub last_recalled_at: Option<String>,
}

/// A derived summary rollup over a week or month of episode events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EpisodeRollup {
    pub id: String,
    pub agent_id: String,
    pub granularity: RollupGranularity,
    pub period_key: String,
    pub period_start: String,
    pub period_end_exclusive: String,
    pub summary_md: String,
    pub max_ripple: i64,
    pub event_count: i64,
    /// Fingerprint of the source events/week summaries used to produce this
    /// rollup. `None` marks a legacy row created before fingerprints existed;
    /// legacy rows are not auto-regenerated by the planner.
    pub source_fingerprint: Option<String>,
    pub generated_run_id: String,
    pub created_at: String,
    pub updated_at: String,
}

pub(crate) struct LlmUsageLogEntry<'a> {
    pub chat_id: i64,
    pub caller_channel: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub request_kind: &'a str,
    /// Raw prompt estimate (UTF-16 code units divided by 4) for the call.
    /// Used to rebuild calibration factors on startup. Required for every row.
    pub estimated_tokens: i64,
    /// Whether the request payload included tool definitions.
    pub has_tools: bool,
    /// Prompt tokens served from the provider's prompt cache. `None` when the
    /// provider does not report it.
    pub cached_input_tokens: Option<i64>,
}

const _: () = {
    const fn assert_display<T: fmt::Display>() {}

    assert_display::<SleepRun>();
    assert_display::<MemorySnapshot>();
    assert_display::<PulseRun>();
    assert_display::<SleepRunStep>();
};

impl fmt::Display for SleepRun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sleep_run({})", self.id)
    }
}

impl fmt::Display for MemorySnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "memory_snapshot({}, {})", self.id, self.file)
    }
}

impl fmt::Display for PulseRun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "pulse_run({})", self.id)
    }
}

impl fmt::Display for SleepRunStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "sleep_run_step({}, {})",
            self.sleep_run_id, self.step_name
        )
    }
}

pub async fn call_blocking<T, F>(db: Arc<Database>, f: F) -> Result<T, StorageError>
where
    T: Send + 'static,
    F: FnOnce(&Database) -> Result<T, StorageError> + Send + 'static,
{
    tokio::task::spawn_blocking(move || f(db.as_ref()))
        .await
        .map_err(|error| StorageError::TaskJoin(error.to_string()))?
}

impl Database {
    /// Constructs a `Database` without running a pre-migration backup.
    ///
    /// Only used by tests; production code must use [`Database::new_with_backup`]
    /// so the runtime can perform a backup before migrations touch the schema.
    #[cfg(test)]
    pub(crate) fn new(db_path: &Path) -> Result<Self, StorageError> {
        prepare_db_path(db_path)?;
        initialize_database_file(db_path)?;
        let pool = build_pool_and_migrate(db_path)?;
        Ok(Self {
            pool,
            installation_id: std::sync::OnceLock::new(),
            fault: std::sync::Mutex::new(FaultConfig::default()),
        })
    }

    /// Initializes the database with a pre-migration backup when `settings.enabled`
    /// is `true` and the DB file already exists. The backup runs against a raw
    /// connection before the pool is constructed. A failed pre-migration backup
    /// aborts startup before any irreversible schema change touches the existing
    /// database: it returns [`StorageError::MigrationBackupFailed`] rather than
    /// being logged and swallowed. When backup is disabled or the file does not
    /// yet exist, this function behaves exactly like [`Database::new`].
    pub(crate) fn new_with_backup(
        db_path: &Path,
        settings: &backup::BackupSettings,
    ) -> Result<Self, StorageError> {
        prepare_db_path(db_path)?;
        if db_path.exists() && settings.enabled {
            // A failed pre-migration backup must abort startup before
            // any irreversible schema change touches the existing database.
            // Continuing without the safety net would risk unrecoverable data
            // loss on a bad migration.
            if let Err(error) = backup::run_startup_backup(db_path, settings, "egopulse") {
                return Err(StorageError::MigrationBackupFailed {
                    detail: format!(
                        "pre-migration backup for {} failed: {error}",
                        db_path.display()
                    ),
                });
            }
        }
        initialize_database_file(db_path)?;
        let pool = build_pool_and_migrate(db_path)?;
        Ok(Self {
            pool,
            installation_id: std::sync::OnceLock::new(),
            fault: std::sync::Mutex::new(FaultConfig::default()),
        })
    }

    /// Constructs a `Database` for the secret DB (`secret.db`).
    ///
    /// Runs `run_secret_migrations` instead of `run_migrations`. The secret DB
    /// mirrors the primary schema but is isolated per secret group; it contains
    /// `chats`, `messages`, `sessions`, `tool_calls`, `llm_usage_logs`,
    /// `db_meta`, and `schema_migrations`.
    #[cfg(test)]
    pub(crate) fn new_secret(db_path: &Path) -> Result<Self, StorageError> {
        prepare_db_path(db_path)?;
        initialize_database_file(db_path)?;
        let pool = build_secret_pool_and_migrate(db_path)?;
        Ok(Self {
            pool,
            installation_id: std::sync::OnceLock::new(),
            fault: std::sync::Mutex::new(FaultConfig::default()),
        })
    }

    /// Constructs a `Database` for the secret DB with pre-migration backup.
    ///
    /// A failed pre-migration backup aborts startup before any schema change
    /// touches the existing secret database. When backup is disabled or the
    /// file does not yet exist, this behaves exactly like [`Database::new_secret`].
    pub(crate) fn new_secret_with_backup(
        db_path: &Path,
        settings: &backup::BackupSettings,
    ) -> Result<Self, StorageError> {
        prepare_db_path(db_path)?;
        if db_path.exists() && settings.enabled {
            if let Err(error) = backup::run_startup_backup(db_path, settings, "secret") {
                return Err(StorageError::MigrationBackupFailed {
                    detail: format!(
                        "pre-migration backup for secret db {} failed: {error}",
                        db_path.display()
                    ),
                });
            }
        }
        initialize_database_file(db_path)?;
        let pool = build_secret_pool_and_migrate(db_path)?;
        Ok(Self {
            pool,
            installation_id: std::sync::OnceLock::new(),
            fault: std::sync::Mutex::new(FaultConfig::default()),
        })
    }

    pub(crate) fn get_conn(&self) -> Result<PooledConn, StorageError> {
        // Test-only fault injection: fail the next `fail_next_get_conn`
        // connection acquisitions with a transient error so abnormal-path
        // recovery (retry / fail-closed) can be exercised deterministically.
        {
            let mut fault = self.fault.lock().expect("fault lock");
            if fault.fail_next_get_conn > 0 {
                fault.fail_next_get_conn -= 1;
                return Err(StorageError::InitFailed(
                    "injected storage fault (test)".to_string(),
                ));
            }
        }
        self.pool
            .get()
            .map_err(|e| StorageError::InitFailed(e.to_string()))
    }

    /// Test-only: forces the next `n` [`Database::get_conn`] calls to fail with a
    /// transient [`StorageError::InitFailed`] before succeeding again. No-op in
    /// production paths that do not call this method.
    #[cfg(test)]
    pub(crate) fn fault_inject_next_get_conn(&self, n: u32) {
        let mut fault = self.fault.lock().expect("fault lock");
        fault.fail_next_get_conn = n;
    }

    /// Creates a pool-backed Database without running migrations.
    /// Used by migration tests that need a specific schema version.
    #[cfg(test)]
    pub(crate) fn new_unchecked(db_path: &Path) -> Result<Self, StorageError> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        initialize_database_file(db_path)?;

        let manager = SqliteConnectionManager::new(db_path.to_path_buf());
        let pool = r2d2::Pool::builder()
            .max_size(4)
            .build(manager)
            .map_err(|e| StorageError::InitFailed(e.to_string()))?;
        Ok(Self {
            pool,
            installation_id: std::sync::OnceLock::new(),
            fault: std::sync::Mutex::new(FaultConfig::default()),
        })
    }
}

fn prepare_db_path(db_path: &Path) -> Result<(), StorageError> {
    let legacy_db = db_path
        .parent()
        .and_then(|runtime| runtime.parent())
        .map(|root| root.join("data").join("egopulse.db"))
        .unwrap_or_else(|| Path::new("data").join("egopulse.db"));
    if legacy_db.exists() && !db_path.exists() {
        return Err(StorageError::InitFailed(format!(
            "legacy_db_pending_migration: found {}, but {} does not exist. \
             run 'mv {} {}' to migrate.",
            legacy_db.display(),
            db_path.display(),
            legacy_db.display(),
            db_path.display(),
        )));
    }

    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn build_pool_and_migrate(db_path: &Path) -> Result<Pool, StorageError> {
    let manager = SqliteConnectionManager::new(db_path.to_path_buf());
    let pool = r2d2::Pool::builder()
        .max_size(4)
        .build(manager)
        .map_err(|e| StorageError::InitFailed(e.to_string()))?;

    {
        let conn = pool
            .get()
            .map_err(|e| StorageError::InitFailed(e.to_string()))?;
        migration::run_migrations(&conn)?;
    }
    Ok(pool)
}

fn build_secret_pool_and_migrate(db_path: &Path) -> Result<Pool, StorageError> {
    let manager = SqliteConnectionManager::new(db_path.to_path_buf());
    let pool = r2d2::Pool::builder()
        .max_size(4)
        .build(manager)
        .map_err(|e| StorageError::InitFailed(e.to_string()))?;

    {
        let conn = pool
            .get()
            .map_err(|e| StorageError::InitFailed(e.to_string()))?;
        migration::run_secret_migrations(&conn)?;
    }
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db_path(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join("runtime").join("egopulse.db")
    }

    #[test]
    fn database_new_initializes_wal_before_pooling_and_configures_busy_timeout() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = temp_db_path(&dir);

        // Act
        let db = Database::new(&db_path).expect("db");
        let conn = db.get_conn().expect("conn");
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode;", [], |row| row.get(0))
            .expect("journal_mode");
        let busy_timeout_ms: i64 = conn
            .query_row("PRAGMA busy_timeout;", [], |row| row.get(0))
            .expect("busy_timeout");

        // Assert
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        assert_eq!(busy_timeout_ms, SQLITE_BUSY_TIMEOUT.as_millis() as i64);
    }

    #[test]
    fn new_secret_opens_wal_database() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("secret.db");

        let db = Database::new_secret(&db_path).expect("secret db");
        let conn = db.get_conn().expect("conn");
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode;", [], |row| row.get(0))
            .expect("journal_mode");

        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
    }

    #[test]
    fn run_secret_migrations_creates_expected_tables() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("secret.db");

        let db = Database::new_secret(&db_path).expect("secret db");
        let conn = db.get_conn().expect("conn");
        let table_names: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .expect("prepare")
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query_map")
            .filter_map(std::result::Result::ok)
            .collect();

        for expected in &[
            "chats",
            "messages",
            "sessions",
            "llm_usage_logs",
            "db_meta",
            "schema_migrations",
        ] {
            assert!(
                table_names.iter().any(|t| t == expected),
                "missing table: {expected}"
            );
        }
        assert!(
            !table_names.iter().any(|t| t == "sleep_runs"),
            "sleep_runs must not exist in secret.db"
        );
    }

    #[test]
    fn run_secret_migrations_is_idempotent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("secret.db");

        let _db1 = Database::new_secret(&db_path).expect("first open");
        let db2 = Database::new_secret(&db_path).expect("second open");
        let conn = db2.get_conn().expect("conn");
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table'",
                [],
                |row| row.get(0),
            )
            .expect("count");
        assert!(count >= 6, "expected at least 6 tables, got {count}");
    }
}
