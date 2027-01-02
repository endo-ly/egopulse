//! SecretRef 型と解決ロジック。
//!
//! YAML 内の任意の文字列フィールドを `{ source: env, id: VAR }` や `{ source: exec, command: "..." }` で
//! 外部シークレット参照として記述できるようにする。

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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

/// exec コマンドのデフォルトタイムアウト（秒）。
const EXEC_TIMEOUT_SECS: u64 = 10;

/// リーダースレッドが保持する stdout / stderr の最大バイト数。
const EXEC_OUTPUT_LIMIT_BYTES: usize = 64 * 1024;

struct CapturedOutput {
    bytes: Vec<u8>,
    truncated: bool,
}

type CapturedOutputResult = std::io::Result<CapturedOutput>;

fn spawn_output_reader<R: Read + Send + 'static>(
    mut reader: R,
    limit: usize,
    sender: mpsc::Sender<CapturedOutputResult>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut truncated = false;
        let mut buffer = [0u8; 8192];
        let result = loop {
            let read = match reader.read(&mut buffer) {
                Ok(0) => break Ok(CapturedOutput { bytes, truncated }),
                Ok(read) => read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => break Err(error),
            };
            let remaining = limit.saturating_sub(bytes.len());
            let keep = remaining.min(read);
            if keep > 0 {
                bytes.extend_from_slice(&buffer[..keep]);
            }
            if keep < read {
                truncated = true;
            }
        };
        let _ = sender.send(result);
    })
}

fn collect_output_reader(
    receiver: &mpsc::Receiver<CapturedOutputResult>,
    command: &str,
    deadline: Instant,
    timeout: Duration,
) -> Result<CapturedOutput, ConfigError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match receiver.recv_timeout(remaining) {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(error)) => Err(ConfigError::SecretRefExecFailed {
            command: command.to_string(),
            detail: error.to_string(),
        }),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(output_timeout_error(command, timeout)),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(ConfigError::SecretRefExecFailed {
            command: command.to_string(),
            detail: "output reader thread panicked".to_string(),
        }),
    }
}

fn timeout_error(command: &str, timeout: Duration) -> ConfigError {
    ConfigError::SecretRefExecFailed {
        command: command.to_string(),
        detail: format!("timed out after {}", format_timeout(timeout)),
    }
}

fn output_timeout_error(command: &str, timeout: Duration) -> ConfigError {
    ConfigError::SecretRefExecFailed {
        command: command.to_string(),
        detail: format!(
            "timed out waiting for command output after {}",
            format_timeout(timeout)
        ),
    }
}

fn format_timeout(timeout: Duration) -> String {
    if timeout.subsec_millis() == 0 {
        format!("{} seconds", timeout.as_secs())
    } else {
        format!("{} ms", timeout.as_millis())
    }
}

fn run_exec_command(command: &str) -> Result<ResolvedValue, ConfigError> {
    run_exec_command_with_timeout(command, Duration::from_secs(EXEC_TIMEOUT_SECS))
}

#[cfg(unix)]
fn kill_process_group_by_pid(pid: u32) {
    if let Ok(pgid) = libc::pid_t::try_from(pid) {
        let _ = unsafe { libc::kill(-pgid, libc::SIGKILL) };
    }
}

#[cfg(not(unix))]
fn kill_process_group_by_pid(_pid: u32) {}

fn kill_child_process_group(child: &mut std::process::Child, pid: u32) {
    kill_process_group_by_pid(pid);
    let _ = child.kill();
    let _ = child.wait();
}

fn run_exec_command_with_timeout(
    command: &str,
    timeout: Duration,
) -> Result<ResolvedValue, ConfigError> {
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
    let mut child = cmd.spawn().map_err(|e| ConfigError::SecretRefExecFailed {
        command: command.to_string(),
        detail: e.to_string(),
    })?;
    let child_pid = child.id();
    let deadline = Instant::now() + timeout;

    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        kill_child_process_group(&mut child, child_pid);
        return Err(ConfigError::SecretRefExecFailed {
            command: command.to_string(),
            detail: "failed to capture command output pipes".to_string(),
        });
    };
    let (stdout_sender, stdout_receiver) = mpsc::channel();
    let (stderr_sender, stderr_receiver) = mpsc::channel();
    let stdout_reader = spawn_output_reader(stdout, EXEC_OUTPUT_LIMIT_BYTES, stdout_sender);
    let stderr_reader = spawn_output_reader(stderr, EXEC_OUTPUT_LIMIT_BYTES, stderr_sender);

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout =
                    match collect_output_reader(&stdout_receiver, command, deadline, timeout) {
                        Ok(output) => output,
                        Err(error) => {
                            kill_process_group_by_pid(child_pid);
                            drop(stdout_reader);
                            drop(stderr_reader);
                            return Err(error);
                        }
                    };
                let stderr =
                    match collect_output_reader(&stderr_receiver, command, deadline, timeout) {
                        Ok(output) => output,
                        Err(error) => {
                            kill_process_group_by_pid(child_pid);
                            drop(stdout_reader);
                            drop(stderr_reader);
                            return Err(error);
                        }
                    };
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();

                if !status.success() {
                    let stderr_text = String::from_utf8_lossy(&stderr.bytes);
                    let truncated_suffix = if stderr.truncated { " [truncated]" } else { "" };
                    return Err(ConfigError::SecretRefExecFailed {
                        command: command.to_string(),
                        detail: format!("exit {status}: {stderr_text}{truncated_suffix}"),
                    });
                }

                if stdout.truncated {
                    return Err(ConfigError::SecretRefExecFailed {
                        command: command.to_string(),
                        detail: format!("stdout exceeded {EXEC_OUTPUT_LIMIT_BYTES} bytes"),
                    });
                }

                let value = String::from_utf8(stdout.bytes)
                    .map_err(|e| ConfigError::SecretRefExecFailed {
                        command: command.to_string(),
                        detail: e.to_string(),
                    })?
                    .trim()
                    .to_string();

                if value.is_empty() {
                    return Err(ConfigError::SecretRefExecFailed {
                        command: command.to_string(),
                        detail: "command produced empty output".into(),
                    });
                }

                return Ok(ResolvedValue::ExecRef {
                    value,
                    command: command.to_string(),
                });
            }
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                kill_child_process_group(&mut child, child_pid);
                drop(stdout_reader);
                drop(stderr_reader);
                return Err(timeout_error(command, timeout));
            }
            Err(e) => {
                kill_child_process_group(&mut child, child_pid);
                drop(stdout_reader);
                drop(stderr_reader);
                return Err(ConfigError::SecretRefExecFailed {
                    command: command.to_string(),
                    detail: e.to_string(),
                });
            }
        }
    }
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

fn parse_dotenv_contents(contents: &str) -> HashMap<String, String> {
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
        let dotenv = HashMap::new();
        let source = SecretSource::Exec {
            command: Some("sleep 11".into()),
        };
        let err = resolve_secret_ref(source, &dotenv).expect_err("should timeout");
        assert!(
            matches!(err, ConfigError::SecretRefExecFailed { ref detail, .. } if detail.contains("timed out after 10 seconds")),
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
