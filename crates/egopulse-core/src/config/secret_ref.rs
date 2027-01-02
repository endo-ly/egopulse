//! SecretRef 型と解決ロジック。
//!
//! YAML 内の任意の文字列フィールドを `{ source: env, id: VAR }` や `{ source: exec, command: "..." }` で
//! 外部シークレット参照として記述できるようにする。

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
#[cfg(unix)]
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use secrecy::SecretString;
use serde::Deserialize;

use crate::error::ConfigError;
use crate::util::write_atomic_private;

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "source", rename_all = "lowercase")]
pub enum SecretSource {
    Env {
        #[serde(default)]
        id: Option<String>,
    },
    Exec {
        #[serde(default)]
        command: Option<String>,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum StringOrRef {
    Literal(String),
    Ref(SecretSource),
}

/// Where an `env` secret was resolved from.
///
/// Only values that live in (or are being moved to) the config's `.env` may be
/// written there. A value that currently comes from the process environment is
/// managed outside Egopulse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvOrigin {
    Process,
    Dotenv,
}

#[derive(Clone, PartialEq)]
pub enum ResolvedValue {
    Literal(String),
    EnvRef {
        value: String,
        id: String,
        origin: EnvOrigin,
    },
    ExecRef {
        value: String,
        command: String,
    },
}

impl std::fmt::Debug for ResolvedValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Literal(_) => f
                .debug_struct("Literal")
                .field("value", &"<redacted>")
                .finish(),
            Self::EnvRef { id, .. } => f
                .debug_struct("EnvRef")
                .field("id", id)
                .field("value", &"<redacted>")
                .finish(),
            Self::ExecRef { command, .. } => f
                .debug_struct("ExecRef")
                .field("command", command)
                .field("value", &"<redacted>")
                .finish(),
        }
    }
}

impl ResolvedValue {
    pub fn value(&self) -> &str {
        match self {
            Self::Literal(v) | Self::EnvRef { value: v, .. } | Self::ExecRef { value: v, .. } => v,
        }
    }

    pub(crate) fn to_secret_string(&self) -> SecretString {
        SecretString::new(self.value().to_string().into_boxed_str())
    }

    pub(crate) fn to_yaml_value(&self) -> yaml_serde::Value {
        match self {
            Self::Literal(v) => yaml_serde::Value::String(v.clone()),
            Self::EnvRef { id, .. } => {
                let mut mapping = yaml_serde::Mapping::new();
                mapping.insert(
                    yaml_serde::Value::String("source".into()),
                    yaml_serde::Value::String("env".into()),
                );
                mapping.insert(
                    yaml_serde::Value::String("id".into()),
                    yaml_serde::Value::String(id.clone()),
                );
                yaml_serde::Value::Mapping(mapping)
            }
            Self::ExecRef { command, .. } => {
                let mut mapping = yaml_serde::Mapping::new();
                mapping.insert(
                    yaml_serde::Value::String("source".into()),
                    yaml_serde::Value::String("exec".into()),
                );
                mapping.insert(
                    yaml_serde::Value::String("command".into()),
                    yaml_serde::Value::String(command.clone()),
                );
                yaml_serde::Value::Mapping(mapping)
            }
        }
    }
}

/// Builds an env reference for a value that belongs in the config's `.env`.
pub fn env_resolved_value(id: impl Into<String>, value: impl Into<String>) -> ResolvedValue {
    ResolvedValue::EnvRef {
        id: id.into(),
        value: value.into(),
        origin: EnvOrigin::Dotenv,
    }
}

pub fn env_yaml_value(id: impl Into<String>) -> yaml_serde::Value {
    env_resolved_value(id, String::new()).to_yaml_value()
}

pub fn provider_api_key_env_name(provider_id: &str) -> String {
    let normalized = provider_id
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect::<String>();
    format!("{normalized}_API_KEY")
}

pub const WEB_AUTH_TOKEN_ENV_NAME: &str = "WEB_AUTH_TOKEN";
pub const DISCORD_BOT_TOKEN_ENV_NAME: &str = "DISCORD_BOT_TOKEN";
pub const TELEGRAM_BOT_TOKEN_ENV_NAME: &str = "TELEGRAM_BOT_TOKEN";
pub(crate) const CONFIG_SOURCE_GENERATION_PREFIX: &str = "# egopulse-config-generation: ";

pub fn resolve_string_or_ref(
    value: Option<StringOrRef>,
    dotenv: &HashMap<String, String>,
) -> Result<Option<ResolvedValue>, ConfigError> {
    let Some(inner) = value else { return Ok(None) };

    match inner {
        StringOrRef::Literal(s) => {
            let trimmed = s.trim().to_string();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(ResolvedValue::Literal(trimmed)))
            }
        }
        StringOrRef::Ref(source) => resolve_secret_ref(source, dotenv).map(Some),
    }
}

fn resolve_secret_ref(
    source: SecretSource,
    dotenv: &HashMap<String, String>,
) -> Result<ResolvedValue, ConfigError> {
    match source {
        SecretSource::Env { id: Some(id) } => {
            let id = id.trim().to_string();
            if id.is_empty() {
                return Err(ConfigError::SecretRefUnresolved {
                    reference: "env source with empty id".into(),
                });
            }
            if let Ok(val) = std::env::var(&id) {
                let trimmed = val.trim().to_string();
                if !trimmed.is_empty() {
                    return Ok(ResolvedValue::EnvRef {
                        value: trimmed,
                        id,
                        origin: EnvOrigin::Process,
                    });
                }
            }
            if let Some(val) = dotenv.get(&id) {
                let trimmed = val.trim().to_string();
                if !trimmed.is_empty() {
                    return Ok(ResolvedValue::EnvRef {
                        value: trimmed,
                        id,
                        origin: EnvOrigin::Dotenv,
                    });
                }
            }
            Err(ConfigError::SecretRefUnresolved {
                reference: format!("env:{id}"),
            })
        }
        SecretSource::Env { id: None } => Err(ConfigError::SecretRefUnresolved {
            reference: "env source missing id".into(),
        }),
        SecretSource::Exec {
            command: Some(command),
        } => {
            let command = command.trim().to_string();
            if command.is_empty() {
                return Err(ConfigError::SecretRefUnresolved {
                    reference: "exec source with empty command".into(),
                });
            }
            run_exec_command(&command)
        }
        SecretSource::Exec { command: None } => Err(ConfigError::SecretRefUnresolved {
            reference: "exec source missing command".into(),
        }),
    }
}

/// exec コマンドの期限。外部サービスへの認証や物理キーの操作を待てる長さにする。
const EXEC_TIMEOUT: Duration = Duration::from_secs(30);

/// stdout / stderr それぞれについて保持する最大バイト数。
const EXEC_OUTPUT_LIMIT_BYTES: usize = 64 * 1024;

/// 期限付きで待つ手段がない非 Unix 環境で、終了を確認する間隔。
const EXEC_POLL_INTERVAL: Duration = Duration::from_millis(10);

struct CapturedOutput {
    bytes: Vec<u8>,
    truncated: bool,
}

type OutputReader = thread::JoinHandle<io::Result<CapturedOutput>>;

fn run_exec_command(command: &str) -> Result<ResolvedValue, ConfigError> {
    run_exec_command_with_timeout(command, EXEC_TIMEOUT)
}

fn run_exec_command_with_timeout(
    command: &str,
    timeout: Duration,
) -> Result<ResolvedValue, ConfigError> {
    let failed = |detail: String| ConfigError::SecretRefExecFailed {
        command: command.to_string(),
        detail,
    };
    let io_failed = |error: io::Error| failed(error.to_string());

    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(io_failed)?;
    let deadline = Instant::now() + timeout;
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let stdout: OutputReader = thread::spawn(move || read_output(stdout, deadline));
    let stderr: OutputReader = thread::spawn(move || read_output(stderr, deadline));

    let exited = exited_by(&mut child, deadline);
    let stdout = join_output_reader(stdout, deadline);
    let stderr = join_output_reader(stderr, deadline);
    if stdout.is_err() || stderr.is_err() {
        kill_process_group(&mut child);
    }
    // Reaped last: until then no other process can take over the group ID.
    let status = child.wait().map_err(io_failed)?;

    if !exited.map_err(io_failed)? {
        return Err(failed(format!(
            "timed out after {}",
            format_timeout(timeout)
        )));
    }
    let output_failed = |error: io::Error| match error.kind() {
        io::ErrorKind::TimedOut => failed(format!(
            "timed out waiting for command output after {}",
            format_timeout(timeout)
        )),
        _ => io_failed(error),
    };
    let stdout = stdout.map_err(output_failed)?;
    let stderr = stderr.map_err(output_failed)?;

    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr.bytes);
        let truncated_suffix = if stderr.truncated { " [truncated]" } else { "" };
        return Err(failed(format!(
            "exit {status}: {stderr_text}{truncated_suffix}"
        )));
    }
    if stdout.truncated {
        return Err(failed(format!(
            "stdout exceeded {EXEC_OUTPUT_LIMIT_BYTES} bytes"
        )));
    }
    let value = String::from_utf8(stdout.bytes)
        .map_err(|error| failed(error.to_string()))?
        .trim()
        .to_string();
    if value.is_empty() {
        return Err(failed("command produced empty output".to_string()));
    }
    Ok(ResolvedValue::ExecRef {
        value,
        command: command.to_string(),
    })
}

fn format_timeout(timeout: Duration) -> String {
    if timeout.subsec_millis() == 0 {
        format!("{} seconds", timeout.as_secs())
    } else {
        format!("{} ms", timeout.as_millis())
    }
}

/// Waits for `child` to exit without reaping it. Unless it exits by `deadline`,
/// its process group is killed.
#[cfg(unix)]
fn exited_by(child: &mut Child, deadline: Instant) -> io::Result<bool> {
    let pid = child.id();
    let (sender, receiver) = mpsc::channel();
    let waiter = thread::spawn(move || {
        let _ = sender.send(wait_without_reaping(pid));
    });
    let exited = match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(waited) => waited.map(|()| true),
        Err(mpsc::RecvTimeoutError::Timeout) => Ok(false),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::Error::other("exit waiter panicked")),
    };
    if !matches!(exited, Ok(true)) {
        kill_process_group(child);
    }
    let _ = waiter.join();
    exited
}

#[cfg(not(unix))]
fn exited_by(child: &mut Child, deadline: Instant) -> io::Result<bool> {
    loop {
        if child.try_wait()?.is_some() {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            kill_process_group(child);
            return Ok(false);
        }
        thread::sleep(EXEC_POLL_INTERVAL);
    }
}

/// Blocks until the child exits and leaves it a zombie, so its PID stays valid
/// for the thread that may kill it.
#[cfg(unix)]
fn wait_without_reaping(pid: u32) -> io::Result<()> {
    loop {
        // SAFETY: `siginfo_t` is plain data that `waitid` only writes to.
        let waited = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if waited == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Must not be called after `child` was reaped.
fn kill_process_group(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(pgid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: the unreaped child still owns this process group ID.
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
    }
    let _ = child.kill();
}

/// Reads `pipe` to its end, keeping the first [`EXEC_OUTPUT_LIMIT_BYTES`].
///
/// On Unix it gives up at `deadline`, because a descendant that left the process
/// group survives the kill and can hold the pipe open forever.
fn read_output(
    #[cfg(unix)] mut pipe: impl Read + AsFd,
    #[cfg(not(unix))] mut pipe: impl Read,
    deadline: Instant,
) -> io::Result<CapturedOutput> {
    let mut output = CapturedOutput {
        bytes: Vec::new(),
        truncated: false,
    };
    let mut buffer = [0u8; 8192];
    loop {
        #[cfg(unix)]
        wait_readable(&pipe, deadline)?;
        #[cfg(not(unix))]
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let read = match pipe.read(&mut buffer) {
            Ok(0) => return Ok(output),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let keep = read.min(EXEC_OUTPUT_LIMIT_BYTES - output.bytes.len());
        output.bytes.extend_from_slice(&buffer[..keep]);
        output.truncated |= keep < read;
    }
}

/// Blocks until `pipe` has data or reached its end.
#[cfg(unix)]
fn wait_readable(pipe: &impl AsFd, deadline: Instant) -> io::Result<()> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut pollfd = libc::pollfd {
            fd: pipe.as_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = i32::try_from(remaining.as_millis() + 1).unwrap_or(i32::MAX);
        // SAFETY: `pollfd` is one valid entry for a descriptor borrowed by `pipe`.
        match unsafe { libc::poll(&mut pollfd, 1, timeout_ms) } {
            0 => {}
            -1 => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
            _ => return Ok(()),
        }
    }
}

/// Collects a reader. Where a blocked pipe read cannot be interrupted, a reader
/// that is still busy at `deadline` is left behind instead of waited for.
fn join_output_reader(reader: OutputReader, deadline: Instant) -> io::Result<CapturedOutput> {
    while cfg!(not(unix)) && !reader.is_finished() {
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        thread::sleep(EXEC_POLL_INTERVAL);
    }
    reader
        .join()
        .unwrap_or_else(|_| Err(io::Error::other("output reader thread panicked")))
}

fn read_dotenv_checked(path: &Path) -> Result<HashMap<String, String>, ConfigError> {
    let Some(contents) =
        crate::util::fs::read_optional_to_string_bounded(path, super::MAX_CONFIG_FILE_BYTES)
            .map_err(|source| ConfigError::ConfigReadFailed {
                path: path.to_path_buf(),
                source,
            })?
    else {
        return Ok(HashMap::new());
    };

    Ok(parse_dotenv_contents(&contents))
}

fn read_dotenv(path: &Path) -> HashMap<String, String> {
    read_dotenv_checked(path).unwrap_or_else(|error| {
        tracing::warn!("ignoring unreadable .env: {error}");
        HashMap::new()
    })
}

pub(super) fn parse_dotenv_contents(contents: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            let key = key.trim().to_string();
            let value = value.trim().to_string();
            if !key.is_empty() {
                map.insert(key, value);
            }
        }
    }
    map
}

/// 秘密の実値を保存する `.env`。Config ファイルと同じディレクトリに置く。
///
/// Config ファイルを持たない構成（テストなど）では存在せず、読み取りは空になる。
#[derive(Clone, Debug, Default)]
pub struct DotenvFile {
    path: Option<PathBuf>,
}

impl DotenvFile {
    pub fn for_config(config_path: Option<&Path>) -> Self {
        Self {
            path: config_path
                .and_then(Path::parent)
                .map(|dir| dir.join(".env")),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// 内容を読む。ファイルが無い場合は空を返す。
    pub fn read(&self) -> HashMap<String, String> {
        self.path.as_deref().map(read_dotenv).unwrap_or_default()
    }
}

pub(crate) fn save_dotenv(
    path: &Path,
    entries: &[(String, String)],
    generation: Option<&str>,
    removed_keys: &[String],
) -> Result<(), ConfigError> {
    let mut existing = read_dotenv_checked(path)?;

    for key in removed_keys {
        existing.remove(key);
    }
    for (key, value) in entries {
        validate_dotenv_value(key, value)?;
        existing.insert(key.clone(), value.clone());
    }

    let parent = path.parent().ok_or_else(|| ConfigError::ConfigNotFound {
        path: path.to_path_buf(),
    })?;
    fs::create_dir_all(parent).map_err(|source| ConfigError::ConfigReadFailed {
        path: parent.to_path_buf(),
        source,
    })?;

    let mut lines: Vec<String> = existing
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    lines.sort();

    let generation_line = generation
        .map(|value| format!("{CONFIG_SOURCE_GENERATION_PREFIX}{value}\n"))
        .unwrap_or_default();
    let content = format!("{generation_line}{}\n", lines.join("\n"));

    write_atomic_private(path, content.as_bytes()).map_err(|source| {
        ConfigError::ConfigReadFailed {
            path: path.to_path_buf(),
            source,
        }
    })?;

    Ok(())
}

fn validate_dotenv_value(key: &str, value: &str) -> Result<(), ConfigError> {
    if value.contains('\n') || value.contains('\r') {
        return Err(ConfigError::SecretRefUnresolved {
            reference: format!("dotenv:{key}: values must not contain newlines"),
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::EnvVarGuard;
    use serial_test::serial;
    use std::io::Write;

    #[test]
    fn dotenv_file_lives_next_to_the_config_file() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(".env"), "KEY=value\n").expect("write dotenv");

        // Act
        let dotenv = DotenvFile::for_config(Some(&dir.path().join("egopulse.config.yaml")));

        // Assert
        assert_eq!(dotenv.path(), Some(dir.path().join(".env").as_path()));
        assert_eq!(dotenv.read().get("KEY").map(String::as_str), Some("value"));
    }

    #[test]
    fn dotenv_file_is_absent_without_a_config_file() {
        let dotenv = DotenvFile::for_config(None);

        assert_eq!(dotenv.path(), None);
        assert!(dotenv.read().is_empty());
    }

    #[test]
    #[serial]
    fn secret_ref_env_resolves_from_process_env() {
        let _guard = EnvVarGuard::set("EGOPULSE_TEST_SECRET_1", "from-process");
        let dotenv = HashMap::new();

        let source = SecretSource::Env {
            id: Some("EGOPULSE_TEST_SECRET_1".into()),
        };
        let result = resolve_secret_ref(source, &dotenv).expect("resolve");
        assert_eq!(result.value(), "from-process");
        assert!(matches!(
            result,
            ResolvedValue::EnvRef {
                origin: EnvOrigin::Process,
                ..
            }
        ));
    }

    #[test]
    #[serial]
    fn secret_ref_env_resolves_from_dotenv() {
        let _guard = EnvVarGuard::set("EGOPULSE_TEST_SECRET_2_DOTENV", "");

        let mut dotenv = HashMap::new();
        dotenv.insert(
            "EGOPULSE_TEST_SECRET_2_DOTENV".to_string(),
            "from-dotenv".to_string(),
        );

        let source = SecretSource::Env {
            id: Some("EGOPULSE_TEST_SECRET_2_DOTENV".into()),
        };
        let result = resolve_secret_ref(source, &dotenv).expect("resolve from dotenv");
        assert_eq!(result.value(), "from-dotenv");
        assert!(matches!(
            result,
            ResolvedValue::EnvRef {
                origin: EnvOrigin::Dotenv,
                ..
            }
        ));
    }

    #[test]
    #[serial]
    fn secret_ref_env_prefers_process_env_over_dotenv() {
        let _guard = EnvVarGuard::set("EGOPULSE_TEST_SECRET_3", "from-process");
        let mut dotenv = HashMap::new();
        dotenv.insert(
            "EGOPULSE_TEST_SECRET_3".to_string(),
            "from-dotenv".to_string(),
        );

        let source = SecretSource::Env {
            id: Some("EGOPULSE_TEST_SECRET_3".into()),
        };
        let result = resolve_secret_ref(source, &dotenv).expect("resolve");
        assert_eq!(result.value(), "from-process");
        assert!(matches!(
            result,
            ResolvedValue::EnvRef {
                origin: EnvOrigin::Process,
                ..
            }
        ));
    }

    #[test]
    #[serial]
    fn secret_ref_env_unresolved_returns_error() {
        let _guard = EnvVarGuard::set("EGOPULSE_TEST_SECRET_4_MISSING", "");
        let dotenv = HashMap::new();

        let source = SecretSource::Env {
            id: Some("EGOPULSE_TEST_SECRET_4_MISSING".into()),
        };
        let err = resolve_secret_ref(source, &dotenv).expect_err("should fail");
        assert!(
            matches!(err, ConfigError::SecretRefUnresolved { .. }),
            "expected SecretRefUnresolved, got {err:?}"
        );
    }

    #[test]
    #[serial]
    fn secret_ref_exec_captures_stdout() {
        let dotenv = HashMap::new();
        let source = SecretSource::Exec {
            command: Some("echo hello-world".into()),
        };
        let result = resolve_secret_ref(source, &dotenv).expect("resolve exec");
        assert_eq!(result.value(), "hello-world");
    }

    #[test]
    #[serial]
    fn secret_ref_exec_failure_returns_error() {
        let dotenv = HashMap::new();
        let source = SecretSource::Exec {
            command: Some("false".into()),
        };
        let err = resolve_secret_ref(source, &dotenv).expect_err("should fail");
        assert!(
            matches!(err, ConfigError::SecretRefExecFailed { .. }),
            "expected SecretRefExecFailed, got {err:?}"
        );
    }

    #[test]
    #[serial]
    fn secret_ref_exec_times_out() {
        let err = run_exec_command_with_timeout("sleep 11", Duration::from_millis(50))
            .expect_err("should timeout");
        assert!(
            matches!(err, ConfigError::SecretRefExecFailed { ref detail, .. } if detail.contains("timed out after 50 ms")),
            "expected timeout error, got {err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn secret_ref_exec_times_out_when_grandchild_holds_output_pipes() {
        // Arrange: the shell exits immediately while a background grandchild
        // writes its PID and holds the inherited stdout/stderr pipes open.
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("grandchild.pid");
        let command = format!("sleep 30 & echo $! > {}", pid_file.display());
        let timeout = Duration::from_millis(150);

        // Act
        let started = Instant::now();
        let result = run_exec_command_with_timeout(&command, timeout);
        let elapsed = started.elapsed();

        // Assert: the shell exited immediately, output collection timed out,
        // and the process group kill terminated the lingering grandchild.
        let err = result.expect_err("must time out instead of waiting for pipe EOF");
        assert!(
            matches!(
                err,
                ConfigError::SecretRefExecFailed { ref detail, .. }
                    if detail.contains("waiting for command output")
            ),
            "expected output-collection timeout error, got {err:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "timeout took too long: {elapsed:?}"
        );
        let grandchild_pid: libc::pid_t = fs::read_to_string(&pid_file)
            .expect("grandchild pid file")
            .trim()
            .parse()
            .expect("grandchild pid");
        let check_deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < check_deadline {
            if unsafe { libc::kill(grandchild_pid, 0) } != 0 {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("grandchild process {grandchild_pid} survived timeout cleanup");
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[serial]
    fn timed_out_exec_closes_pipes_held_by_a_detached_descendant() {
        // Arrange: a new session escapes the process group kill. Once the
        // timeout has passed it reports whether anyone still reads its stdout.
        let dir = tempfile::tempdir().expect("tempdir");
        let report = dir.path().join("report");
        let script = dir.path().join("detached.sh");
        fs::write(
            &script,
            format!(
                "trap '' PIPE\nsleep 0.6\n\
                 if echo late; then result=open; else result=closed; fi 2>/dev/null\n\
                 echo $result > {0}.tmp && mv {0}.tmp {0}\n",
                report.display()
            ),
        )
        .expect("write script");
        let command = format!("setsid sh {} &", script.display());

        // Act
        let error = run_exec_command_with_timeout(&command, Duration::from_millis(300))
            .expect_err("must not wait for the descendant");

        // Assert
        assert!(
            matches!(error, ConfigError::SecretRefExecFailed { ref detail, .. } if detail.contains("waiting for command output")),
            "expected output-collection timeout error, got {error:?}"
        );
        let check_deadline = Instant::now() + Duration::from_secs(5);
        while !report.exists() && Instant::now() < check_deadline {
            thread::sleep(Duration::from_millis(20));
        }
        let pipe = fs::read_to_string(&report).expect("descendant report");
        assert_eq!(pipe.trim(), "closed", "a reader outlived the command");
    }

    #[test]
    #[serial]
    fn secret_ref_exec_drains_large_output_without_blocking() {
        // Arrange
        let dotenv = HashMap::new();
        let source = SecretSource::Exec {
            command: Some("yes x | head -c 200000".into()),
        };

        // Act
        let err = resolve_secret_ref(source, &dotenv).expect_err("should reject oversized output");

        // Assert
        assert!(
            matches!(err, ConfigError::SecretRefExecFailed { ref detail, .. } if detail.contains("stdout exceeded")),
            "expected oversized-output error, got {err:?}"
        );
    }

    #[test]
    #[serial]
    fn secret_ref_exec_drains_large_stderr_without_blocking() {
        // Arrange
        let dotenv = HashMap::new();
        let source = SecretSource::Exec {
            command: Some("yes e | head -c 200000 >&2; exit 1".into()),
        };

        // Act
        let err = resolve_secret_ref(source, &dotenv).expect_err("should fail");

        // Assert
        assert!(
            matches!(err, ConfigError::SecretRefExecFailed { ref detail, .. } if detail.contains("exit") && detail.contains("[truncated]")),
            "expected truncated stderr error, got {err:?}"
        );
    }

    #[test]
    #[serial]
    fn secret_ref_literal_value_unchanged() {
        let dotenv = HashMap::new();
        let result =
            resolve_string_or_ref(Some(StringOrRef::Literal("my-api-key".into())), &dotenv)
                .expect("resolve")
                .expect("some");
        assert_eq!(result.value(), "my-api-key");
    }

    #[test]
    fn resolved_value_to_yaml_restores_env_ref() {
        let rv = ResolvedValue::EnvRef {
            value: "secret".into(),
            id: "OPENAI_API_KEY".into(),
            origin: EnvOrigin::Dotenv,
        };
        let yaml_val = rv.to_yaml_value();

        let mapping = yaml_val.as_mapping().expect("mapping");
        assert_eq!(
            mapping.get(yaml_serde::Value::String("source".into())),
            Some(&yaml_serde::Value::String("env".into()))
        );
        assert_eq!(
            mapping.get(yaml_serde::Value::String("id".into())),
            Some(&yaml_serde::Value::String("OPENAI_API_KEY".into()))
        );
    }

    #[test]
    fn resolved_value_to_yaml_restores_exec_ref() {
        let rv = ResolvedValue::ExecRef {
            value: "secret".into(),
            command: "pass show discord/token".into(),
        };
        let yaml_val = rv.to_yaml_value();

        let mapping = yaml_val.as_mapping().expect("mapping");
        assert_eq!(
            mapping.get(yaml_serde::Value::String("source".into())),
            Some(&yaml_serde::Value::String("exec".into()))
        );
        assert_eq!(
            mapping.get(yaml_serde::Value::String("command".into())),
            Some(&yaml_serde::Value::String("pass show discord/token".into()))
        );
    }

    #[test]
    fn read_dotenv_parses_key_value_pairs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".env");
        let mut f = fs::File::create(&path).expect("create");
        write!(f, "KEY1=value1\n# comment\n\nKEY2=value2\n").expect("write");

        let map = read_dotenv(&path);
        assert_eq!(map.get("KEY1").map(|s| s.as_str()), Some("value1"));
        assert_eq!(map.get("KEY2").map(|s| s.as_str()), Some("value2"));
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn read_dotenv_checked_treats_missing_file_as_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let map = read_dotenv_checked(&dir.path().join(".env")).expect("missing is empty");
        assert!(map.is_empty());
    }

    #[test]
    fn read_dotenv_checked_propagates_non_missing_io_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".env");
        fs::create_dir(&path).expect("create .env directory");

        let error = read_dotenv_checked(&path).expect_err("directory is a read error");

        assert!(
            matches!(error, ConfigError::ConfigReadFailed { .. }),
            "expected ConfigReadFailed, got {error:?}"
        );
    }

    #[test]
    fn save_dotenv_propagates_existing_dotenv_read_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".env");
        fs::create_dir(&path).expect("create .env directory");

        let error = save_dotenv(&path, &[("KEY".into(), "value".into())], None, &[])
            .expect_err("directory must not be overwritten");

        assert!(
            matches!(error, ConfigError::ConfigReadFailed { .. }),
            "expected ConfigReadFailed, got {error:?}"
        );
    }

    #[test]
    fn save_dotenv_preserves_unrelated_keys() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".env");

        save_dotenv(
            &path,
            &[("EXISTING_KEY".into(), "existing-value".into())],
            None,
            &[],
        )
        .expect("save first");

        save_dotenv(&path, &[("NEW_KEY".into(), "new-value".into())], None, &[])
            .expect("save second");

        let map = read_dotenv(&path);
        assert_eq!(
            map.get("EXISTING_KEY").map(|s| s.as_str()),
            Some("existing-value")
        );
        assert_eq!(map.get("NEW_KEY").map(|s| s.as_str()), Some("new-value"));
    }

    #[test]
    fn save_dotenv_removes_only_requested_keys() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".env");
        fs::write(&path, "KEEP=keep\nREMOVE=remove\n").expect("write dotenv");

        save_dotenv(&path, &[], None, &["REMOVE".to_string()]).expect("save");

        let map = read_dotenv(&path);
        assert_eq!(map.get("KEEP").map(String::as_str), Some("keep"));
        assert!(!map.contains_key("REMOVE"));
    }

    #[test]
    fn save_dotenv_creates_with_0600_permissions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".env");

        save_dotenv(
            &path,
            &[("TEST_KEY".into(), "test-value".into())],
            None,
            &[],
        )
        .expect("save");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = fs::metadata(&path).expect("metadata");
            let mode = meta.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "expected 0600, got {mode:o}");
        }
    }

    #[test]
    fn save_dotenv_rejects_values_with_newlines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".env");

        let error = save_dotenv(
            &path,
            &[("TEST_KEY".into(), "line1\nline2".into())],
            None,
            &[],
        )
        .expect_err("save");

        assert!(matches!(error, ConfigError::SecretRefUnresolved { .. }));
    }

    #[test]
    fn save_dotenv_corrects_existing_permissions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".env");
        fs::write(&path, "TEST_KEY=old-value\n").expect("write");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        }

        save_dotenv(&path, &[("TEST_KEY".into(), "new-value".into())], None, &[]).expect("save");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "expected 0600, got {mode:o}");
        }
    }

    #[test]
    fn provider_api_key_env_name_normalizes_provider_id() {
        assert_eq!(provider_api_key_env_name("openai"), "OPENAI_API_KEY");
        assert_eq!(
            provider_api_key_env_name("open-router custom"),
            "OPEN_ROUTER_CUSTOM_API_KEY"
        );
    }
}
