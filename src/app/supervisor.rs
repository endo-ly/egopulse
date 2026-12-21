//! Ownership and ordered shutdown of everything the runtime runs.
//!
//! Every task that outlives a single call is spawned through
//! [`RuntimeSupervisor`], which records how it ended in [`RuntimeStatus`] so an
//! abnormal exit is never lost. The supervisor also holds the
//! [`InstanceGuard`], so no second process can use the state root while any
//! supervised work may still be running.

use std::fmt;
use std::fs::File;
use std::future::Future;
use std::io;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use egopulse_core::error::{EgoPulseError, StorageError};
use egopulse_core::observability::metrics;
use egopulse_core::observability::status::RuntimeStatus;
use egopulse_core::ports::TurnSupervisor;
use fs2::FileExt;
use futures_util::future::FutureExt;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Kind of a long-lived task: its metrics label and its importance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TaskKind {
    Channel,
    LocalApi,
    TurnDispatcher,
    McpReconnect,
    ConfigReload,
    SleepScheduler,
    PulseScheduler,
    BackupScheduler,
}

impl TaskKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Channel => "channel",
            Self::LocalApi => "local_api",
            Self::TurnDispatcher => "turn_dispatcher",
            Self::McpReconnect => "mcp_reconnect",
            Self::ConfigReload => "config_reload",
            Self::SleepScheduler => "sleep_scheduler",
            Self::PulseScheduler => "pulse_scheduler",
            Self::BackupScheduler => "backup_scheduler",
        }
    }

    /// Whether the runtime cannot keep serving turns without this task.
    ///
    /// A critical task runs until shutdown, so any earlier exit stops the
    /// runtime. Other tasks only have their failure recorded.
    fn is_critical(self) -> bool {
        match self {
            Self::Channel | Self::LocalApi | Self::TurnDispatcher => true,
            Self::McpReconnect
            | Self::ConfigReload
            | Self::SleepScheduler
            | Self::PulseScheduler
            | Self::BackupScheduler => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TaskResult {
    Completed,
    Failed(String),
    Panicked,
}

/// A long-lived task that has ended. Displays as an operator-facing summary.
#[derive(Clone, Debug)]
pub(super) struct TaskExit {
    kind: TaskKind,
    name: String,
    result: TaskResult,
}

impl TaskExit {
    pub(super) fn name(&self) -> &str {
        &self.name
    }

    fn record(&self, status: &RuntimeStatus) {
        let kind = self.kind.as_str();
        let (error_kind, detail) = match &self.result {
            TaskResult::Completed => {
                info!(task = %self.name, kind, "long-lived task exited normally");
                return;
            }
            TaskResult::Failed(message) => ("task_failure", message.clone()),
            TaskResult::Panicked => ("task_panic", format!("task '{}' panicked", self.name)),
        };

        warn!(task = %self.name, kind, error = %detail, "long-lived task failed");
        status.push_error("", error_kind, "", kind, &detail);
        metrics::inc_runtime_task_failures(kind);
        if self.kind.is_critical() {
            status.record_critical_task_failure(&self.to_string());
        }
    }
}

impl fmt::Display for TaskExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.kind.is_critical() {
            f.write_str("critical ")?;
        }
        write!(f, "task '{}' ({}) ", self.name, self.kind.as_str())?;
        match &self.result {
            TaskResult::Completed => f.write_str("exited unexpectedly"),
            TaskResult::Failed(message) => write!(f, "failed: {message}"),
            TaskResult::Panicked => f.write_str("panicked"),
        }
    }
}

/// How long shutdown waits for work to finish before aborting it.
#[derive(Clone, Copy, Debug)]
struct DrainDeadlines {
    turns: Duration,
    tasks: Duration,
}

impl Default for DrainDeadlines {
    fn default() -> Self {
        Self {
            turns: Duration::from_secs(30),
            tasks: Duration::from_secs(15),
        }
    }
}

/// Owns runtime tasks and orchestrates graceful shutdown.
pub(super) struct RuntimeSupervisor {
    runtime_status: Arc<RuntimeStatus>,
    tasks: Mutex<JoinSet<TaskExit>>,
    turns: Mutex<JoinSet<()>>,
    accepting_inputs: AtomicBool,
    shutdown_started: AtomicBool,
    /// Cancelled when shutdown begins, while in-flight turns still drain.
    intake_token: CancellationToken,
    /// Cancelled once turns have drained, telling long-lived tasks to stop.
    task_token: CancellationToken,
    deadlines: DrainDeadlines,
    _instance_guard: InstanceGuard,
}

impl RuntimeSupervisor {
    pub(super) fn new(runtime_status: Arc<RuntimeStatus>, instance_guard: InstanceGuard) -> Self {
        Self {
            runtime_status,
            tasks: Mutex::default(),
            turns: Mutex::default(),
            accepting_inputs: AtomicBool::new(true),
            shutdown_started: AtomicBool::new(false),
            intake_token: CancellationToken::new(),
            task_token: CancellationToken::new(),
            deadlines: DrainDeadlines::default(),
            _instance_guard: instance_guard,
        }
    }

    /// Token for listeners that must stop taking work as soon as shutdown
    /// begins, before in-flight turns have drained.
    pub(super) fn intake_token(&self) -> CancellationToken {
        self.intake_token.clone()
    }

    /// Spawns a task that runs until shutdown and records how it ends.
    pub(super) fn spawn_task<F>(&self, kind: TaskKind, name: impl Into<String>, task: F)
    where
        F: Future<Output = Result<(), EgoPulseError>> + Send + 'static,
    {
        let name = name.into();
        let status = Arc::clone(&self.runtime_status);
        self.tasks
            .lock()
            .expect("supervisor tasks lock")
            .spawn(async move {
                let result = match AssertUnwindSafe(task).catch_unwind().await {
                    Ok(Ok(())) => TaskResult::Completed,
                    Ok(Err(error)) => TaskResult::Failed(error.to_string()),
                    Err(_) => TaskResult::Panicked,
                };
                let exit = TaskExit { kind, name, result };
                exit.record(&status);
                exit
            });
        self.sync_owned_count();
    }

    /// Reaps finished tasks and returns the first critical one, if any.
    pub(super) fn reap_critical_exit(&self) -> Option<TaskExit> {
        let mut critical_exit = None;
        {
            let mut tasks = self.tasks.lock().expect("supervisor tasks lock");
            while let Some(joined) = tasks.try_join_next() {
                match joined {
                    Ok(exit) if exit.kind.is_critical() => {
                        critical_exit.get_or_insert(exit);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        warn!(%error, "long-lived task join failed");
                        metrics::inc_runtime_task_failures("join_error");
                    }
                }
            }
        }
        self.sync_owned_count();
        critical_exit
    }

    fn sync_owned_count(&self) {
        let count = self.tasks.lock().expect("supervisor tasks lock").len();
        self.runtime_status.set_owned_task_count(count);
        metrics::set_runtime_owned_tasks(count);
    }
}

#[async_trait::async_trait]
impl TurnSupervisor for RuntimeSupervisor {
    fn is_shutting_down(&self) -> bool {
        self.shutdown_started.load(Ordering::Acquire)
    }

    fn accepting_inputs(&self) -> bool {
        self.accepting_inputs.load(Ordering::Acquire)
    }

    fn start_accepting(&self) {
        self.accepting_inputs.store(true, Ordering::Release);
        self.runtime_status.set_accepting_inputs(true);
    }

    fn shutdown_token(&self) -> CancellationToken {
        self.task_token.clone()
    }

    /// A panicking turn is recorded but does not stop the runtime.
    fn spawn_turn(&self, turn: Pin<Box<dyn Future<Output = ()> + Send>>) {
        let status = Arc::clone(&self.runtime_status);
        self.turns
            .lock()
            .expect("supervisor turns lock")
            .spawn(async move {
                if AssertUnwindSafe(turn).catch_unwind().await.is_err() {
                    status.push_error(
                        "",
                        "turn_panic",
                        "",
                        "",
                        "agent turn task panicked; suppressed",
                    );
                    metrics::inc_runtime_task_failures("turn");
                }
            });
    }

    /// Refuses new input, drains in-flight turns, then stops long-lived tasks.
    ///
    /// Turns drain first because they still need channels and workers to
    /// deliver their results. Whatever outlives its deadline is aborted, so a
    /// stuck task cannot block shutdown. Later calls are no-ops.
    async fn shutdown(&self) {
        if self.shutdown_started.swap(true, Ordering::AcqRel) {
            return;
        }
        info!("runtime supervisor: shutdown begun");
        self.accepting_inputs.store(false, Ordering::Release);
        self.runtime_status.set_accepting_inputs(false);
        self.runtime_status.set_shutdown_started(true);

        self.intake_token.cancel();
        drain("turns", &self.turns, self.deadlines.turns).await;
        self.task_token.cancel();
        drain("tasks", &self.tasks, self.deadlines.tasks).await;

        self.sync_owned_count();
        info!("runtime supervisor: shutdown complete");
    }
}

/// Waits for `slot` to finish within `deadline`, then aborts the rest.
///
/// The set is taken out so the lock is not held while waiting. Anything
/// spawned meanwhile is not drained; intake has already stopped by then.
async fn drain<T: 'static>(label: &'static str, slot: &Mutex<JoinSet<T>>, deadline: Duration) {
    let mut owned = std::mem::take(&mut *slot.lock().expect("supervisor drain lock"));
    let finished = tokio::time::timeout(deadline, async {
        while owned.join_next().await.is_some() {}
    })
    .await
    .is_ok();
    if finished {
        return;
    }

    let aborted = owned.len();
    owned.shutdown().await;
    if aborted > 0 {
        warn!(
            aborted,
            "runtime supervisor: aborted {label} after deadline"
        );
        metrics::inc_runtime_shutdown_aborts(aborted);
    }
}

// ---------------------------------------------------------------------------
// Instance lock
// ---------------------------------------------------------------------------

/// Exclusive OS lock on a state root, released when dropped or when the
/// process ends for any reason.
#[derive(Debug)]
pub(super) struct InstanceGuard {
    _file: File,
}

impl InstanceGuard {
    const FILE_NAME: &str = "runtime-instance.lock";

    pub(super) fn acquire(state_root: &Path) -> Result<Self, EgoPulseError> {
        std::fs::create_dir_all(state_root)
            .map_err(|source| lock_io_error("create state root", state_root, source))?;

        let lock_path = state_root.join(Self::FILE_NAME);
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|source| lock_io_error("open runtime instance lock", &lock_path, source))?;

        match file.try_lock_exclusive() {
            Ok(()) => Ok(Self { _file: file }),
            Err(source) if source.kind() == io::ErrorKind::WouldBlock => Err(
                EgoPulseError::RuntimeAlreadyRunning(lock_path.display().to_string()),
            ),
            Err(source) => Err(lock_io_error(
                "acquire runtime instance lock",
                &lock_path,
                source,
            )),
        }
    }
}

fn lock_io_error(operation: &'static str, path: &Path, source: io::Error) -> EgoPulseError {
    StorageError::PathIo {
        operation,
        path: path.to_path_buf(),
        source,
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTLE: Duration = Duration::from_millis(50);

    fn supervisor() -> RuntimeSupervisor {
        let state_root = tempfile::tempdir().expect("tempdir");
        let guard = InstanceGuard::acquire(state_root.path()).expect("instance lock");
        RuntimeSupervisor::new(Arc::new(RuntimeStatus::new()), guard)
    }

    fn flag() -> (Arc<AtomicBool>, Arc<AtomicBool>) {
        let flag = Arc::new(AtomicBool::new(false));
        (Arc::clone(&flag), flag)
    }

    #[tokio::test]
    async fn panicking_turn_is_recorded_without_stopping_the_runtime() {
        // Arrange
        let supervisor = supervisor();

        // Act
        supervisor.spawn_turn(Box::pin(async { panic!("boom") }));
        tokio::time::sleep(SETTLE).await;

        // Assert
        let errors = supervisor.runtime_status.recent_errors();
        assert!(errors.iter().any(|error| error.error_kind == "turn_panic"));
        assert!(!supervisor.is_shutting_down());
    }

    #[tokio::test]
    async fn critical_failure_is_reaped_and_published() {
        // Arrange
        let supervisor = supervisor();

        // Act
        supervisor.spawn_task(TaskKind::Channel, "web", async {
            Err(EgoPulseError::Internal("channel died".to_string()))
        });
        tokio::time::sleep(SETTLE).await;
        let exit = supervisor.reap_critical_exit().expect("critical exit");

        // Assert
        let summary = "critical task 'web' (channel) failed: internal_error: channel died";
        assert_eq!(exit.to_string(), summary);
        let published = supervisor.runtime_status.snapshot().critical_task_failure;
        assert_eq!(published.as_deref(), Some(summary));
    }

    #[tokio::test]
    async fn critical_task_returning_ok_is_still_an_unexpected_exit() {
        // Arrange
        let supervisor = supervisor();

        // Act
        supervisor.spawn_task(TaskKind::Channel, "web", async { Ok(()) });
        tokio::time::sleep(SETTLE).await;
        let exit = supervisor.reap_critical_exit().expect("critical exit");

        // Assert
        assert_eq!(exit.result, TaskResult::Completed);
    }

    #[tokio::test]
    async fn non_critical_failure_is_recorded_but_not_surfaced() {
        // Arrange
        let supervisor = supervisor();

        // Act
        supervisor.spawn_task(TaskKind::BackupScheduler, "backup-scheduler", async {
            Err(EgoPulseError::Internal("backup failed".to_string()))
        });
        tokio::time::sleep(SETTLE).await;

        // Assert
        assert!(supervisor.reap_critical_exit().is_none());
        let snapshot = supervisor.runtime_status.snapshot();
        assert!(snapshot.critical_task_failure.is_none());
        assert!(
            snapshot
                .recent_errors
                .iter()
                .any(|error| error.error_kind == "task_failure")
        );
    }

    #[tokio::test]
    async fn shutdown_drains_turns_before_stopping_tasks() {
        // Arrange
        let supervisor = supervisor();
        let (turn_done, turn_finished) = flag();
        let (task_saw_turn_done, observed) = flag();
        let turn_result = Arc::clone(&turn_done);
        let stop = supervisor.shutdown_token();
        supervisor.spawn_turn(Box::pin(async move {
            tokio::time::sleep(SETTLE).await;
            turn_done.store(true, Ordering::SeqCst);
        }));
        supervisor.spawn_task(TaskKind::McpReconnect, "mcp-reconnect", async move {
            stop.cancelled().await;
            task_saw_turn_done.store(turn_result.load(Ordering::SeqCst), Ordering::SeqCst);
            Ok(())
        });

        // Act
        supervisor.shutdown().await;

        // Assert
        assert!(turn_finished.load(Ordering::SeqCst));
        assert!(observed.load(Ordering::SeqCst));
        assert!(supervisor.is_shutting_down());
        assert!(!supervisor.accepting_inputs());
    }

    #[tokio::test]
    async fn shutdown_aborts_work_that_outlives_its_deadline() {
        // Arrange
        let mut supervisor = supervisor();
        supervisor.deadlines = DrainDeadlines {
            turns: SETTLE,
            tasks: SETTLE,
        };
        supervisor.spawn_turn(Box::pin(std::future::pending()));
        supervisor.spawn_task(TaskKind::Channel, "stuck", std::future::pending());

        // Act
        let shutdown = tokio::time::timeout(Duration::from_secs(2), supervisor.shutdown()).await;

        // Assert
        assert!(shutdown.is_ok(), "a stuck task must not block shutdown");
    }

    #[tokio::test]
    async fn repeated_shutdown_returns_immediately() {
        // Arrange
        let supervisor = supervisor();
        supervisor.shutdown().await;

        // Act
        let second = tokio::time::timeout(Duration::from_millis(100), supervisor.shutdown()).await;

        // Assert
        assert!(second.is_ok());
    }

    #[test]
    fn instance_lock_is_exclusive_per_state_root_until_dropped() {
        // Arrange
        let root = tempfile::tempdir().expect("tempdir");
        let other_root = tempfile::tempdir().expect("tempdir");
        let guard = InstanceGuard::acquire(root.path()).expect("first lock");

        // Act
        let same_root = InstanceGuard::acquire(root.path());
        let distinct_root = InstanceGuard::acquire(other_root.path());
        drop(guard);
        let after_release = InstanceGuard::acquire(root.path());

        // Assert
        assert!(matches!(
            same_root,
            Err(EgoPulseError::RuntimeAlreadyRunning(_))
        ));
        assert!(distinct_root.is_ok());
        assert!(after_release.is_ok());
    }
}
