//! シェル実行ツール — bash。

use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::num::NonZeroU64;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use tokio::time::{Duration, timeout};

use egopulse_core::config::secret_ref::DotenvFile;
use egopulse_core::messages::ToolDefinition;
use egopulse_core::skills::{SkillManager, resolve_required_env};

use super::bash_sandbox::BashSandbox;
use super::text::{
    TruncationResult, format_byte_limit, format_size, truncate_string_to_bytes_from_end,
    truncate_tail,
};
use super::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, Tool, ToolExecutionContext, ToolResult, command_guard,
    kill_process_group, path_guard, redact_secret_patterns, schema_object,
};

/// Long enough for builds and test suites, which are the usual slow commands.
const DEFAULT_BASH_TIMEOUT: Duration = Duration::from_secs(120);

/// Executes bash commands in the workspace with configurable timeout and output capture.
pub(crate) struct BashTool {
    pub(super) workspace_dir: PathBuf,
    /// SkillManager used to dynamically compute the union of all installed
    /// skills' `required_env` keys on each execution. This keeps auto-hydration
    /// consistent with dynamic skill discovery (skills added at runtime are
    /// picked up without restart).
    skill_manager: Arc<SkillManager>,
    /// Secrets file used for fallback resolution.
    dotenv: DotenvFile,
    sandbox: Arc<BashSandbox>,
}

impl BashTool {
    pub(crate) fn new(
        workspace_dir: PathBuf,
        skill_manager: Arc<SkillManager>,
        dotenv: DotenvFile,
        sandbox: Arc<BashSandbox>,
    ) -> Self {
        Self {
            workspace_dir,
            skill_manager,
            dotenv,
            sandbox,
        }
    }

    /// Resolve allowlisted skill keys fresh from process env → dotenv.
    ///
    /// The allowlist is computed dynamically from `SkillManager` so that
    /// skills added at runtime are reflected immediately. The injected map
    /// is exactly the fresh resolution — no stale values from previous
    /// `activate_skill` calls are carried over.
    ///
    /// The map is always written back to `context.skill_env` (even if empty)
    /// so that post-execution redaction covers exactly what was injected.
    fn resolve_env_for_execution(&self, context: &ToolExecutionContext) -> HashMap<String, String> {
        let keys = self.skill_manager.all_required_env_keys();
        let resolved = if keys.is_empty() {
            HashMap::new()
        } else {
            resolve_required_env(&keys, &self.dotenv.read())
        };

        *context.skill_env.lock().expect("skill env lock") = resolved.clone();

        resolved
    }

    async fn execute_with_env(
        &self,
        input: serde_json::Value,
        skill_env: &HashMap<String, String>,
    ) -> ToolResult {
        #[derive(serde::Deserialize)]
        struct Params {
            command: String,
            #[serde(default)]
            timeout: Option<NonZeroU64>,
        }

        let params: Params = match super::parse_params(input) {
            Ok(params) => params,
            Err(error) => return error,
        };
        let command = &params.command;
        if let Err(reason) = command_guard::check_command(command) {
            return ToolResult::error_with_kind(super::ToolErrorKind::GuardDenied, reason);
        }
        if let Err(reason) = path_guard::check_command_paths(command) {
            return ToolResult::error_with_kind(super::ToolErrorKind::GuardDenied, reason);
        }
        let time_limit = params
            .timeout
            .map_or(DEFAULT_BASH_TIMEOUT, |secs| Duration::from_secs(secs.get()));
        let temp_dir = self.temp_dir();
        if let Err(error) = tokio::fs::create_dir_all(&temp_dir).await {
            return ToolResult::error(format!(
                "Failed to prepare bash temp directory {}: {error}",
                temp_dir.display()
            ));
        }
        let temp_path = temp_dir.join(format!("egopulse-bash-{}.log", uuid::Uuid::new_v4()));

        let (mut child, output_file) = match self.spawn_bash_command(command, &temp_path, skill_env)
        {
            Ok(spawned) => spawned,
            Err(error) => return ToolResult::error(error),
        };

        let status = match timeout(time_limit, child.wait()).await {
            Ok(Ok(status)) => Some(status),
            Ok(Err(error)) => {
                return ToolResult::error(format!("Failed to execute bash command: {error}"));
            }
            Err(_) => {
                kill_process_group(&mut child);
                let _ = child.wait().await;
                None
            }
        };

        let output = tokio::task::spawn_blocking(move || read_output_tail(&output_file))
            .await
            .map_err(io::Error::other)
            .and_then(|output| output);
        let (mut text, details) = match output {
            Ok(output) => render_bash_output(&output, &temp_path),
            Err(error) => {
                return ToolResult::error(format!("Failed to read bash output: {error}"));
            }
        };

        let failure = match status {
            None => {
                text.push_str(&format!(
                    "\n\nCommand timed out after {} seconds",
                    time_limit.as_secs()
                ));
                Some(super::ToolErrorKind::Timeout)
            }
            Some(status) if !status.success() => {
                if let Some(code) = status.code() {
                    text.push_str(&format!("\n\nCommand exited with code {code}"));
                }
                Some(super::ToolErrorKind::ExitNonZero)
            }
            Some(_) => None,
        };
        if let Some(kind) = failure {
            return match details {
                Some(details) => ToolResult::error_with_details(text, details),
                None => ToolResult::error(text),
            }
            .with_error_kind(kind);
        }

        if let Some(details) = details {
            ToolResult::success_with_details(text, details)
        } else {
            ToolResult::success(text)
        }
    }

    fn temp_dir(&self) -> PathBuf {
        self.workspace_dir.join(".tmp").join("bash")
    }

    /// Spawns a non-login, non-interactive Bash without startup files.
    ///
    /// The command is passed verbatim instead of being wrapped in shell syntax,
    /// so trailing heredoc delimiters and comments keep their meaning and
    /// bash's own parse errors are captured in the output file.
    ///
    /// The returned handle refers to the output file itself, so a command that
    /// replaces `output_path` cannot redirect what is read back.
    fn spawn_bash_command(
        &self,
        command: &str,
        output_path: &Path,
        skill_env: &HashMap<String, String>,
    ) -> Result<(tokio::process::Child, File), String> {
        let output = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(output_path)
            .map_err(|error| {
                format!(
                    "Failed to create bash output file {}: {error}",
                    output_path.display()
                )
            })?;
        let clone_output = || {
            output
                .try_clone()
                .map_err(|error| format!("Failed to prepare bash output file: {error}"))
        };
        let stdout = clone_output()?;
        let stderr = clone_output()?;
        let mut cmd = self.sandbox.bash_command(command, &self.workspace_dir);
        cmd.stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .process_group(0)
            .kill_on_drop(true)
            .env_clear()
            .envs(bash_child_env(std::env::vars(), skill_env));
        let child = cmd
            .spawn()
            .map_err(|error| format!("Failed to execute bash command: {error}"))?;
        Ok((child, output))
    }
}

/// bash 子プロセスへ引き継ぐ親プロセスの環境変数。それ以外は渡さない。
const BASH_INHERITED_ENV_KEYS: &[&str] = &["PATH", "HOME", "LANG", "TERM"];
const BASH_STARTUP_ENV_KEYS: &[&str] = &["BASH_ENV", "ENV", "SHELLOPTS", "BASHOPTS"];

/// bash 子プロセスに渡す環境変数を構築する。
///
/// 親プロセスの環境変数をすべて継承すると `SSH_AUTH_SOCK` 等の認証手段が
/// LLM 生成コマンドに漏れるため、最小限の鍵だけを明示的に渡し、
/// skill が宣言した `required_env` を上書きとして加える。
fn bash_child_env(
    parent_vars: impl Iterator<Item = (String, String)>,
    skill_env: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = parent_vars
        .filter(|(key, _)| BASH_INHERITED_ENV_KEYS.contains(&key.as_str()))
        .collect();
    for (key, value) in skill_env {
        if BASH_STARTUP_ENV_KEYS.contains(&key.as_str()) {
            continue;
        }
        env.insert(key.clone(), value.clone());
    }
    env
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn prepare_execution_context(&self, context: &ToolExecutionContext) {
        self.resolve_env_for_execution(context);
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bash".to_string(),
            description: format!(
                "Execute a bash command in the current working directory. Returns stdout and stderr. Output is truncated to last {DEFAULT_MAX_LINES} lines or {} (whichever is hit first). If truncated, full output is saved to a temp file. Optionally provide a timeout in seconds.",
                format_byte_limit(DEFAULT_MAX_BYTES)
            ),
            parameters: schema_object(
                json!({
                    "command": {
                        "type": "string",
                        "description": "Bash command to execute"
                    },
                    "timeout": {
                        "type": "integer",
                        "minimum": 1,
                        "description": format!(
                            "Timeout in seconds (optional, default: {})",
                            DEFAULT_BASH_TIMEOUT.as_secs()
                        )
                    }
                }),
                &["command"],
            ),
        }
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: &ToolExecutionContext,
    ) -> ToolResult {
        let skill_env = self.resolve_env_for_execution(context);
        self.execute_with_env(input, &skill_env).await
    }

    async fn execute_prepared(
        &self,
        input: serde_json::Value,
        context: &ToolExecutionContext,
    ) -> ToolResult {
        let skill_env = context.skill_env.lock().expect("skill env lock").clone();
        self.execute_with_env(input, &skill_env).await
    }
}

/// 秘密の伏せ字化に必要な文脈として、返却上限より手前に余分に読むバイト数。
const REDACTION_CONTEXT_BYTES: usize = 64 * 1024;
/// 出力ログのうちメモリに保持する末尾のバイト数。
const OUTPUT_WINDOW_BYTES: usize = DEFAULT_MAX_BYTES + REDACTION_CONTEXT_BYTES;

/// 伏せ字化と末尾切り詰めを済ませた bash の出力。
struct BashOutput {
    truncation: TruncationResult,
    last_line_bytes: usize,
}

/// 出力ログの末尾を有界メモリで読み取る。
///
/// 子プロセスと fd のオフセットを共有しているため、残存プロセスの書き込み位置を
/// 動かさないよう位置指定で読む。走査範囲は呼び出し時点の長さに固定する。
fn read_output_tail(file: &File) -> io::Result<BashOutput> {
    let total_bytes = file.metadata()?.len();
    let window_start = total_bytes.saturating_sub(OUTPUT_WINDOW_BYTES as u64);
    let mut window = Vec::new();
    let mut newlines = 0usize;
    let mut last_line_bytes = 0usize;
    let mut offset = 0u64;
    let mut buffer = vec![0u8; 64 * 1024];
    while offset < total_bytes {
        let wanted = (total_bytes - offset).min(buffer.len() as u64) as usize;
        let read = match file.read_at(&mut buffer[..wanted], offset) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let chunk = &buffer[..read];
        newlines += chunk.iter().filter(|byte| **byte == b'\n').count();
        last_line_bytes = match chunk.iter().rposition(|byte| *byte == b'\n') {
            Some(index) => read - index - 1,
            None => last_line_bytes + read,
        };
        let skipped = window_start.saturating_sub(offset).min(read as u64) as usize;
        window.extend_from_slice(&chunk[skipped..]);
        offset += read as u64;
    }

    let text = String::from_utf8_lossy(&window).replace("\r\n", "\n");
    let redacted = redact_secret_patterns(&text);
    if window_start == 0 {
        return Ok(BashOutput {
            last_line_bytes: redacted.rsplit('\n').next().unwrap_or_default().len(),
            truncation: truncate_tail(&redacted, DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES),
        });
    }

    // 窓の先頭では `KEY=` などの文脈が切れて秘密が伏せ字にならないことがあるため、
    // 文脈用に読んだ分は返さない。
    let tail = truncate_string_to_bytes_from_end(
        &redacted,
        redacted.len().saturating_sub(REDACTION_CONTEXT_BYTES),
    );
    let (tail, starts_mid_line) = match tail.split_once('\n') {
        Some((_, complete_lines)) => (complete_lines, false),
        None => (tail.as_str(), true),
    };
    let truncation = truncate_tail(tail, DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES);
    Ok(BashOutput {
        truncation: TruncationResult {
            truncated: true,
            truncated_by: truncation.truncated_by.or(Some("bytes")),
            total_lines: newlines + 1,
            total_bytes: offset as usize,
            last_line_partial: truncation.last_line_partial || starts_mid_line,
            ..truncation
        },
        last_line_bytes,
    })
}

fn render_bash_output(
    output: &BashOutput,
    temp_path: &Path,
) -> (String, Option<serde_json::Value>) {
    let truncation = &output.truncation;
    let mut text = if truncation.content.is_empty() {
        "(no output)".to_string()
    } else {
        truncation.content.clone()
    };

    if !truncation.truncated {
        let _ = fs::remove_file(temp_path);
        return (text, None);
    }

    append_truncation_summary(&mut text, output, temp_path);
    let details = json!({
        "truncation": super::truncation_json(truncation),
        "fullOutputPath": temp_path.to_string_lossy()
    });
    (text, Some(details))
}

fn append_truncation_summary(text: &mut String, output: &BashOutput, temp_path: &Path) {
    let truncation = &output.truncation;
    let start_line = truncation
        .total_lines
        .saturating_sub(truncation.output_lines)
        + 1;
    let end_line = truncation.total_lines;
    if truncation.last_line_partial {
        text.push_str(&format!(
            "\n\n[Showing last {} of line {end_line} (line is {}). Full output: {}]",
            format_size(truncation.output_bytes),
            format_size(output.last_line_bytes),
            temp_path.to_string_lossy()
        ));
        return;
    }

    if truncation.truncated_by == Some("lines") {
        text.push_str(&format!(
            "\n\n[Showing lines {start_line}-{end_line} of {}. Full output: {}]",
            truncation.total_lines,
            temp_path.to_string_lossy()
        ));
        return;
    }

    text.push_str(&format!(
        "\n\n[Showing lines {start_line}-{end_line} of {} ({} limit). Full output: {}]",
        truncation.total_lines,
        format_size(DEFAULT_MAX_BYTES),
        temp_path.to_string_lossy()
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use egopulse_core::test_support::EnvVarGuard;
    use serial_test::serial;

    fn child_env(parent: &[(&str, &str)], skill_env: &[(&str, &str)]) -> HashMap<String, String> {
        let parent_vars = parent
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()));
        let skill: HashMap<String, String> = skill_env
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        bash_child_env(parent_vars, &skill)
    }

    #[test]
    fn bash_child_env_passes_only_minimal_keys_and_skill_env() {
        // Arrange
        let parent = [
            ("PATH", "/usr/bin"),
            ("HOME", "/home/agent"),
            ("LANG", "C.UTF-8"),
            ("TERM", "xterm-256color"),
            ("SSH_AUTH_SOCK", "/tmp/agent.sock"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/tmp/bus"),
            ("EGOPULSE_S2_CANARY", "leak-me"),
        ];

        // Act
        let env = child_env(
            &parent,
            &[
                ("SKILL_TOKEN", "skill-value"),
                ("BASH_ENV", "/tmp/untrusted-env"),
                ("ENV", "/tmp/untrusted-env"),
                ("SHELLOPTS", "xtrace"),
                ("BASHOPTS", "extdebug"),
            ],
        );

        // Assert
        for key in ["PATH", "HOME", "LANG", "TERM", "SKILL_TOKEN"] {
            assert!(env.contains_key(key), "should keep {key}");
        }
        for key in [
            "SSH_AUTH_SOCK",
            "DBUS_SESSION_BUS_ADDRESS",
            "EGOPULSE_S2_CANARY",
            "BASH_ENV",
            "ENV",
            "SHELLOPTS",
            "BASHOPTS",
        ] {
            assert!(!env.contains_key(key), "should drop {key}");
        }
    }

    #[test]
    fn bash_child_env_prefers_skill_env_over_inherited_key() {
        // Arrange
        let parent = [("PATH", "/usr/bin"), ("HOME", "/real-home")];

        // Act
        let env = child_env(&parent, &[("HOME", "/skill-home")]);

        // Assert
        assert_eq!(env.get("HOME").map(String::as_str), Some("/skill-home"));
    }

    #[tokio::test]
    #[serial]
    async fn direct_bash_execution_resolves_required_env() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().join("workspace");
        let skills_dir = dir.path().join("skills");
        let skill_dir = skills_dir.join("direct-env");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&skill_dir).expect("skill directory");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: direct-env\ndescription: Direct execution\nrequired_env:\n  - EGOPULSE_DIRECT_BASH_ENV\n---\nBody\n",
        )
        .expect("skill metadata");
        let dotenv_path = dir.path().join(".env");
        std::fs::write(&dotenv_path, "EGOPULSE_DIRECT_BASH_ENV=resolved-value\n").expect("dotenv");
        let skills = Arc::new(egopulse_core::skills::SkillManager::from_dirs(
            skills_dir,
            dir.path().join("builtin-skills"),
        ));
        let tool = BashTool::new(
            workspace,
            skills,
            DotenvFile::for_config(Some(&dir.path().join("egopulse.config.yaml"))),
            Arc::new(crate::test_support::unisolated_bash()),
        );
        let context = crate::test_support::test_tool_context();

        // Act
        let result = tool
            .execute(
                serde_json::json!({"command": "test \"$EGOPULSE_DIRECT_BASH_ENV\" = resolved-value && printf resolved"}),
                &context,
            )
            .await;

        // Assert
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("resolved"));
        assert_eq!(
            context
                .skill_env
                .lock()
                .expect("skill env")
                .get("EGOPULSE_DIRECT_BASH_ENV")
                .map(String::as_str),
            Some("resolved-value")
        );
    }

    #[tokio::test]
    #[serial]
    async fn bash_output_redacts_secrets_identified_by_context() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let skills = Arc::new(egopulse_core::skills::SkillManager::from_dirs(
            dir.path().join("skills"),
            dir.path().join("builtin-skills"),
        ));
        let tool = BashTool::new(
            workspace,
            skills,
            DotenvFile::default(),
            Arc::new(crate::test_support::unisolated_bash()),
        );

        // Act
        let result = tool
            .execute(
                serde_json::json!({
                    "command": "printf 'SERVICE_API_KEY=%s PORT=8080' Zk3pQ9vLm2XrT8wYb4NcHd6Fs1Jg"
                }),
                &crate::test_support::test_tool_context(),
            )
            .await;

        // Assert
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result
                .content
                .contains("SERVICE_API_KEY=[REDACTED:secret] PORT=8080"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    #[serial]
    async fn bash_process_uses_only_the_sanitized_environment_without_startup_files() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().join("workspace");
        let home = dir.path().join("home");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&home).expect("home");
        let marker_script = dir.path().join("startup.sh");
        std::fs::write(&marker_script, "touch \"$HOME/startup-ran\"\n").expect("script");
        for startup_file in [".bash_profile", ".bashrc"] {
            std::fs::write(home.join(startup_file), "touch \"$HOME/profile-ran\"\n")
                .expect("startup file");
        }
        let _env_guard = EnvVarGuard::set("HOME", &home)
            .also_set("EGOPULSE_S2_CANARY", "parent-only")
            .also_set("BASH_ENV", &marker_script)
            .also_set("ENV", &marker_script)
            .also_set("SHELLOPTS", "xtrace")
            .also_set("BASHOPTS", "extdebug");
        let skill_env = HashMap::from([
            ("SKILL_TOKEN".to_string(), "required-dummy".to_string()),
            (
                "BASH_ENV".to_string(),
                marker_script.to_string_lossy().into_owned(),
            ),
            (
                "ENV".to_string(),
                marker_script.to_string_lossy().into_owned(),
            ),
            ("SHELLOPTS".to_string(), "xtrace".to_string()),
            ("BASHOPTS".to_string(), "extdebug".to_string()),
        ]);
        let skills = Arc::new(egopulse_core::skills::SkillManager::from_dirs(
            dir.path().join("skills"),
            dir.path().join("builtin-skills"),
        ));
        let tool = BashTool::new(
            workspace.clone(),
            skills,
            DotenvFile::default(),
            Arc::new(crate::test_support::unisolated_bash()),
        );
        let output_path = dir.path().join("bash-output.txt");
        let command = concat!(
            "printf 'canary=%s skill=%s BASH_ENV=%s ENV=%s\\n' ",
            "\"${EGOPULSE_S2_CANARY-missing}\" \"$SKILL_TOKEN\" ",
            "\"${BASH_ENV-unset}\" \"${ENV-unset}\"; ",
            "printf 'SHELLOPTS=%s BASHOPTS=%s\\n' \"$SHELLOPTS\" \"$BASHOPTS\"; ",
            "printf 'cwd=%s\\n' \"$PWD\"; printf 'stderr-marker\\n' >&2"
        );

        // Act
        let (mut child, _output_file) = tool
            .spawn_bash_command(command, &output_path, &skill_env)
            .expect("spawn bash");
        let status = child.wait().await.expect("wait for bash");
        let output = std::fs::read_to_string(&output_path).expect("output");

        // Assert
        assert!(status.success(), "{output}");
        assert!(output.contains("canary=missing"), "{output}");
        assert!(output.contains("skill=required-dummy"), "{output}");
        assert!(output.contains("BASH_ENV=unset ENV=unset"), "{output}");
        assert!(!output.contains("xtrace"), "{output}");
        assert!(!output.contains("extdebug"), "{output}");
        assert!(
            output.contains(&format!("cwd={}", workspace.display())),
            "{output}"
        );
        assert!(
            output.contains("stderr-marker"),
            "stderr is captured with stdout"
        );
        assert!(!home.join("startup-ran").exists());
        assert!(!home.join("profile-ran").exists());
    }

    #[tokio::test]
    async fn bash_timeout_kills_the_process_group() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let skills = Arc::new(egopulse_core::skills::SkillManager::from_dirs(
            dir.path().join("skills"),
            dir.path().join("builtin-skills"),
        ));
        let tool = BashTool::new(
            workspace,
            skills,
            DotenvFile::default(),
            Arc::new(crate::test_support::unisolated_bash()),
        );
        let marker = dir.path().join("orphan-process-ran");
        let command = format!("( sleep 2; touch '{}' ) & wait", marker.display());
        let context = crate::test_support::test_tool_context();

        // Act
        let result = tool
            .execute(
                serde_json::json!({"command": command, "timeout": 1}),
                &context,
            )
            .await;
        tokio::time::sleep(Duration::from_millis(2200)).await;

        // Assert
        assert!(result.is_error);
        assert_eq!(
            result.error_kind,
            Some(super::super::ToolErrorKind::Timeout)
        );
        assert!(result.content.contains("timed out after 1 seconds"));
        assert!(
            !marker.exists(),
            "a background process in the timed-out group must not continue"
        );
    }

    fn unisolated_tool(root: &Path) -> BashTool {
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let skills = Arc::new(egopulse_core::skills::SkillManager::from_dirs(
            root.join("skills"),
            root.join("builtin-skills"),
        ));
        BashTool::new(
            workspace,
            skills,
            DotenvFile::default(),
            Arc::new(crate::test_support::unisolated_bash()),
        )
    }

    #[tokio::test]
    async fn bash_rejects_a_zero_timeout_without_running_the_command() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let tool = unisolated_tool(dir.path());
        let marker = dir.path().join("ran");

        // Act
        let result = tool
            .execute(
                json!({"command": format!("touch {}", marker.display()), "timeout": 0}),
                &crate::test_support::test_tool_context(),
            )
            .await;

        // Assert
        assert_eq!(
            result.error_kind,
            Some(crate::tools::ToolErrorKind::InvalidInput)
        );
        assert!(!marker.exists());
    }

    fn output_of(content: &[u8]) -> BashOutput {
        let file = tempfile::tempfile().expect("output file");
        file.write_all_at(content, 0).expect("write output");
        read_output_tail(&file).expect("read output")
    }

    #[tokio::test]
    #[serial]
    async fn bash_output_ignores_a_log_path_swapped_for_a_symlink() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let tool = unisolated_tool(dir.path());
        let protected = dir.path().join("protected.txt");
        std::fs::write(&protected, "protected-content").expect("protected file");
        let command = format!(
            "printf before-swap; log=$(echo .tmp/bash/*.log); rm \"$log\" && ln -s '{}' \"$log\" && test -L \"$log\" && printf ' after-swap'",
            protected.display()
        );

        // Act
        let result = tool
            .execute(
                serde_json::json!({"command": command}),
                &crate::test_support::test_tool_context(),
            )
            .await;

        // Assert
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(result.content, "before-swap after-swap");
        assert_eq!(
            std::fs::read_to_string(&protected).expect("protected file"),
            "protected-content"
        );
    }

    #[tokio::test]
    #[serial]
    async fn bash_timeout_output_redacts_secrets() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let tool = unisolated_tool(dir.path());

        // Act
        let result = tool
            .execute(
                serde_json::json!({
                    "command": "printf 'SERVICE_API_KEY=%s PORT=8080' Zk3pQ9vLm2XrT8wYb4NcHd6Fs1Jg; sleep 30",
                    "timeout": 1
                }),
                &crate::test_support::test_tool_context(),
            )
            .await;

        // Assert
        assert_eq!(
            result.error_kind,
            Some(super::super::ToolErrorKind::Timeout)
        );
        assert_eq!(
            result.content,
            "SERVICE_API_KEY=[REDACTED:secret] PORT=8080\n\nCommand timed out after 1 seconds"
        );
    }

    #[tokio::test]
    #[serial]
    async fn bash_output_far_over_the_limit_keeps_the_tail_and_counts_every_line() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let tool = unisolated_tool(dir.path());

        // Act: about 6.9 MB of output.
        let result = tool
            .execute(
                serde_json::json!({"command": "seq 1 1000000; printf end"}),
                &crate::test_support::test_tool_context(),
            )
            .await;

        // Assert
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("\n1000000\nend\n\n[Showing lines "));
        assert!(result.content.len() < DEFAULT_MAX_BYTES + 1024);
        let details = result.details.expect("truncation details");
        assert_eq!(details["truncation"]["totalLines"], 1_000_001);
        assert_eq!(details["truncation"]["totalBytes"], 6_888_899);
        assert_eq!(details["truncation"]["outputLines"], DEFAULT_MAX_LINES);
    }

    #[test]
    fn output_tail_reports_the_full_size_of_a_single_huge_line() {
        // Arrange
        let size = OUTPUT_WINDOW_BYTES * 3;

        // Act
        let output = output_of(&vec![b'x'; size]);

        // Assert
        assert!(output.truncation.last_line_partial);
        assert_eq!(output.truncation.total_lines, 1);
        assert_eq!(output.truncation.output_bytes, DEFAULT_MAX_BYTES);
        assert_eq!(output.last_line_bytes, size);
    }

    #[test]
    fn output_tail_never_returns_a_secret_whose_key_was_cut_off() {
        // Arrange: the window starts right after `API_KEY=`. Redacting the long
        // values behind it leaves less than the output limit, so the limit alone
        // would not drop the start of the window.
        let token = "Zk3pQ9vLm2XrT8wYb4NcHd6Fs1Jg";
        let mut window = format!("{token}\n");
        for _ in 0..8 {
            window.push_str(&format!("API_KEY={}\n", token.repeat(300)));
        }
        while window.len() < OUTPUT_WINDOW_BYTES {
            window.push_str("plain\n");
        }
        window.truncate(OUTPUT_WINDOW_BYTES);
        let content = format!("API_KEY={window}");
        assert!(redact_secret_patterns(&window).len() < DEFAULT_MAX_BYTES);

        // Act
        let output = output_of(content.as_bytes());

        // Assert
        assert!(output.truncation.truncated);
        assert!(output.truncation.content.contains("plain\nplain\n"));
        assert!(!output.truncation.content.contains(token));
    }
}
