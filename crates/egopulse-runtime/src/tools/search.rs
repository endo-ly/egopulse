//! 検索ツール群 — grep / find / ls。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use std::{fs, io};

use async_trait::async_trait;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::time::timeout;

use egopulse_core::messages::ToolDefinition;

use super::bash_sandbox::BashSandbox;
use super::path_guard::{self, PathAccessMode, RuntimePathPolicy};
use super::text::{format_byte_limit, format_size, truncate_head};
use super::{
    DEFAULT_FIND_LIMIT, DEFAULT_GREP_LIMIT, DEFAULT_GREP_TIMEOUT_SECS, DEFAULT_LS_LIMIT,
    DEFAULT_MAX_BYTES, GREP_MAX_LINE_LENGTH, Tool, ToolErrorKind, ToolExecutionContext, ToolResult,
    schema_object,
};

/// Upper bound for the number of results `find` schedules and returns.
const MAX_FIND_LIMIT: usize = 10_000;

/// 相対パスを working_dir 基準に解決し、絶対パスはそのまま通す。
///
/// 機密パスと隔離境界の検査は `RuntimePathPolicy::check` で別途行う。
pub(crate) fn resolve_workspace_path(
    workspace_dir: &Path,
    requested_path: &str,
) -> Result<PathBuf, String> {
    let candidate = PathBuf::from(requested_path);
    let resolved = if candidate.is_absolute() {
        candidate
    } else {
        workspace_dir.join(candidate)
    };
    Ok(resolved)
}

/// grep パターンの長さおよび括弧のネスト深さを検証する。
///
/// ReDoS（Regular Expression Denial of Service）攻撃を防止するため、
/// パターン長は 1024 文字まで、開き括弧の連続ネスト深さは 10 までに制限する。
fn validate_grep_pattern(pattern: &str, literal: bool) -> Result<(), String> {
    const MAX_PATTERN_LEN: usize = 1024;
    const MAX_NESTING_DEPTH: usize = 10;

    let char_count = pattern.chars().count();
    if char_count > MAX_PATTERN_LEN {
        return Err(format!(
            "Pattern too long: {char_count} chars (max {MAX_PATTERN_LEN}). Use a shorter pattern or enable literal mode."
        ));
    }

    if !literal {
        let mut depth = 0usize;
        let mut in_char_class = false;
        let mut escaped = false;
        for ch in pattern.chars() {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' => escaped = true,
                '[' if !in_char_class => in_char_class = true,
                ']' if in_char_class => in_char_class = false,
                '(' if !in_char_class => {
                    depth += 1;
                    if depth > MAX_NESTING_DEPTH {
                        return Err(format!(
                            "Pattern nesting too deep: exceeds {MAX_NESTING_DEPTH} levels. Simplify the pattern or enable literal mode."
                        ));
                    }
                }
                ')' if !in_char_class => {
                    depth = depth.saturating_sub(1);
                }
                _ => {}
            }
        }
    }

    Ok(())
}

/// タイムアウト時にプロセスグループへ SIGKILL を送信し、終了を待機する。
async fn kill_on_timeout(child: &mut tokio::process::Child) {
    super::kill_process_group(child);
    let _ = child.wait().await;
}

/// Searches file contents via ripgrep with regex/literal and context line support.
pub(crate) struct GrepTool {
    pub(super) workspace_dir: PathBuf,
    policy: RuntimePathPolicy,
    sandbox: Arc<BashSandbox>,
}

impl GrepTool {
    pub(crate) fn new(
        workspace_dir: PathBuf,
        policy: RuntimePathPolicy,
        sandbox: Arc<BashSandbox>,
    ) -> Self {
        Self {
            workspace_dir,
            policy,
            sandbox,
        }
    }
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "grep".to_string(),
            description: format!(
                "Search file contents for a pattern. Returns matching lines with file paths and line numbers. Respects .gitignore. Output is truncated to {DEFAULT_GREP_LIMIT} matches or {} (whichever is hit first). Long lines are truncated to {GREP_MAX_LINE_LENGTH} chars.",
                format_byte_limit(DEFAULT_MAX_BYTES)
            ),
            parameters: schema_object(
                json!({
                    "pattern": {
                        "type": "string",
                        "description": "Search pattern (regex or literal string)"
                    },
                    "path": {
                        "type": "string",
                        "description": "Directory or file to search (default: current directory)"
                    },
                    "glob": {
                        "type": "string",
                        "description": "Filter files by glob pattern, e.g. '*.ts' or '**/*.spec.ts'"
                    },
                    "ignoreCase": {
                        "type": "boolean",
                        "description": "Case-insensitive search (default: false)"
                    },
                    "literal": {
                        "type": "boolean",
                        "description": "Treat pattern as literal string instead of regex (default: false)"
                    },
                    "context": {
                        "type": "integer",
                        "description": "Number of lines to show before and after each match (default: 0)"
                    },
                    "limit": {
                        "type": "integer",
                        "description": format!("Maximum number of matches to return (default: {DEFAULT_GREP_LIMIT})")
                    }
                }),
                &["pattern"],
            ),
        }
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: &ToolExecutionContext,
    ) -> ToolResult {
        #[derive(serde::Deserialize)]
        struct Params {
            pattern: String,
            #[serde(default)]
            literal: Option<bool>,
            #[serde(default)]
            path: Option<String>,
            #[serde(default)]
            limit: Option<u64>,
            #[serde(default, rename = "ignoreCase")]
            ignore_case: Option<bool>,
            #[serde(default)]
            context: Option<u64>,
            #[serde(default)]
            glob: Option<String>,
        }

        let params: Params = match super::parse_params(input) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let pattern = &params.pattern;
        let literal = params.literal.unwrap_or(false);
        if let Err(error) = validate_grep_pattern(pattern, literal) {
            return ToolResult::error_with_kind(ToolErrorKind::InvalidInput, error);
        }
        let requested_path = params.path.as_deref().unwrap_or(".");
        let resolved = match resolve_workspace_path(&self.workspace_dir, requested_path) {
            Ok(path) => path,
            Err(error) => return ToolResult::error_with_kind(ToolErrorKind::GuardDenied, error),
        };
        if let Err(reason) = self.policy.check(&resolved, context, PathAccessMode::Read) {
            return ToolResult::error_with_kind(ToolErrorKind::GuardDenied, reason);
        }

        let limit = params
            .limit
            .map(|value| value.max(1) as usize)
            .unwrap_or(DEFAULT_GREP_LIMIT);
        let ignore_case = params.ignore_case.unwrap_or(false);
        let context_lines = params.context.map(|value| value as usize).unwrap_or(0);
        let file_glob = params.glob.as_deref();

        let (cwd, target) = command_scope_for_path(&resolved);
        let show_path = resolved.is_dir();
        let mut command = self.sandbox.command("rg", cwd);
        command.process_group(0).kill_on_drop(true);
        command
            .arg("--line-number")
            .arg("--with-filename")
            .arg("--null")
            .arg("--color=never")
            .arg("--hidden");
        if ignore_case {
            command.arg("--ignore-case");
        }
        if literal {
            command.arg("--fixed-strings");
        }
        if context_lines > 0 {
            command.arg("-C").arg(context_lines.to_string());
        }
        if let Some(file_glob) = file_glob {
            command.arg("--glob").arg(file_glob);
        }
        for blocked_glob in path_guard::blocked_ripgrep_exclude_globs() {
            command.arg("--glob").arg(blocked_glob);
        }
        for pattern in self.policy.search_exclude_patterns(cwd, context) {
            command.arg("--glob").arg(format!("!{pattern}"));
        }
        command
            .arg("-e")
            .arg(pattern)
            .arg("--")
            .arg(target)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return ToolResult::error_with_kind(
                    ToolErrorKind::Upstream,
                    "ripgrep (rg) is not available and could not be downloaded".to_string(),
                );
            }
            Err(error) => {
                return ToolResult::error_with_kind(
                    ToolErrorKind::Upstream,
                    format!("Failed to run ripgrep: {error}"),
                );
            }
        };

        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();

        let read_limit = limit;
        let stdout_fut = tokio::spawn(async move {
            let mut buf = Vec::new();
            let mut line_count = 0usize;
            let mut exceeded = false;
            if let Some(ref mut stdout) = stdout_pipe {
                let mut tmp = [0u8; 8192];
                loop {
                    match AsyncReadExt::read(stdout, &mut tmp).await {
                        Ok(0) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            line_count += tmp[..n].iter().filter(|&&b| b == b'\n').count();
                            if line_count > read_limit + 50 || buf.len() > DEFAULT_MAX_BYTES * 2 {
                                exceeded = true;
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
            (buf, exceeded)
        });
        let stderr_fut = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(ref mut stderr) = stderr_pipe {
                let _ = AsyncReadExt::read_to_end(stderr, &mut buf).await;
            }
            buf
        });

        let wait_result =
            timeout(Duration::from_secs(DEFAULT_GREP_TIMEOUT_SECS), child.wait()).await;

        match wait_result {
            Ok(Ok(status)) => {
                let (stdout_bytes, stdout_exceeded) = stdout_fut.await.unwrap_or_default();
                let stderr_bytes = stderr_fut.await.unwrap_or_default();
                if stdout_exceeded {
                    let _ = child.start_kill();
                }
                let stdout = String::from_utf8_lossy(&stdout_bytes);
                let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();

                // rg reports "no match" as a silent exit code 1; a sandbox that
                // fails to start rg exits with 1 and explains itself on stderr.
                if status.code() == Some(1) && stderr.is_empty() {
                    return ToolResult::success("No matches found".to_string());
                }
                if !status.success() {
                    return ToolResult::error_with_kind(
                        ToolErrorKind::ExitNonZero,
                        if stderr.is_empty() {
                            format!("ripgrep exited with code {}", status.code().unwrap_or(-1))
                        } else {
                            stderr
                        },
                    );
                }

                let mut lines_truncated = false;
                let lines = parse_grep_records(&stdout, cwd, show_path)
                    .into_iter()
                    .filter(|record| {
                        record.path.as_deref().is_none_or(|path| {
                            self.policy
                                .check(path, context, PathAccessMode::Read)
                                .is_ok()
                        })
                    })
                    .map(|record| {
                        let (truncated, was_truncated) = truncate_grep_line(&record.display);
                        lines_truncated |= was_truncated;
                        truncated
                    })
                    .collect::<Vec<_>>();
                let result_limit_reached = lines.len() > limit;
                let limited = if result_limit_reached {
                    lines[..limit].to_vec()
                } else {
                    lines
                };
                let mut notices = Vec::new();
                if result_limit_reached {
                    notices.push(format!(
                        "{limit} matches limit reached. Use limit={} for more, or refine pattern",
                        limit * 2
                    ));
                }
                let raw_output = limited.join("\n");
                let output_truncated =
                    truncate_head(&raw_output, usize::MAX, DEFAULT_MAX_BYTES).truncated;
                if output_truncated {
                    notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
                }
                if lines_truncated {
                    notices.push(format!(
                        "Some lines truncated to {GREP_MAX_LINE_LENGTH} chars. Use read tool to see full lines"
                    ));
                }
                finalize_listing_output(
                    raw_output,
                    notices,
                    json!({
                        "matchLimitReached": result_limit_reached.then_some(limit),
                        "linesTruncated": lines_truncated
                    }),
                    Some("No matches found"),
                )
            }
            Ok(Err(error)) => {
                let _ = stdout_fut.await;
                let _ = stderr_fut.await;
                ToolResult::error_with_kind(
                    ToolErrorKind::Upstream,
                    format!("Failed to run ripgrep: {error}"),
                )
            }
            Err(_) => {
                kill_on_timeout(&mut child).await;
                let _ = stdout_fut.await;
                let _ = stderr_fut.await;
                ToolResult::error_with_kind(
                    ToolErrorKind::Timeout,
                    format!(
                        "Grep timed out after {DEFAULT_GREP_TIMEOUT_SECS}s. Try a simpler pattern or narrow the search path."
                    ),
                )
            }
        }
    }
}

/// Finds files by glob pattern via fd, respecting .gitignore.
pub(crate) struct FindTool {
    pub(super) workspace_dir: PathBuf,
    policy: RuntimePathPolicy,
    sandbox: Arc<BashSandbox>,
}

impl FindTool {
    pub(crate) fn new(
        workspace_dir: PathBuf,
        policy: RuntimePathPolicy,
        sandbox: Arc<BashSandbox>,
    ) -> Self {
        Self {
            workspace_dir,
            policy,
            sandbox,
        }
    }
}

#[async_trait]
impl Tool for FindTool {
    fn name(&self) -> &str {
        "find"
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "find".to_string(),
            description: format!(
                "Search for files by glob pattern. Returns matching file paths relative to the search directory. Respects .gitignore. Output is truncated to {DEFAULT_FIND_LIMIT} results or {} (whichever is hit first).",
                format_byte_limit(DEFAULT_MAX_BYTES)
            ),
            parameters: schema_object(
                json!({
                    "pattern": {
                        "type": "string",
                        "description": "Glob pattern to match files, e.g. '*.ts', '**/*.json', or 'src/**/*.spec.ts'"
                    },
                    "path": {
                        "type": "string",
                        "description": "Directory to search in (default: current directory)"
                    },
                    "limit": {
                        "type": "integer",
                        "description": format!("Maximum number of results (default: {DEFAULT_FIND_LIMIT})")
                    }
                }),
                &["pattern"],
            ),
        }
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: &ToolExecutionContext,
    ) -> ToolResult {
        #[derive(serde::Deserialize)]
        struct Params {
            pattern: String,
            #[serde(default)]
            path: Option<String>,
            #[serde(default)]
            limit: Option<u64>,
        }

        let params: Params = match super::parse_params(input) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let requested_path = params.path.as_deref().unwrap_or(".");
        let resolved = match resolve_workspace_path(&self.workspace_dir, requested_path) {
            Ok(path) => path,
            Err(error) => return ToolResult::error_with_kind(ToolErrorKind::GuardDenied, error),
        };
        if let Err(reason) = self.policy.check(&resolved, context, PathAccessMode::Read) {
            return ToolResult::error_with_kind(ToolErrorKind::GuardDenied, reason);
        }

        let limit = params.limit.map_or(DEFAULT_FIND_LIMIT, |value| {
            value.clamp(1, MAX_FIND_LIMIT as u64) as usize
        });
        let search_dir = if resolved.is_dir() {
            resolved.clone()
        } else {
            resolved
                .parent()
                .unwrap_or(&self.workspace_dir)
                .to_path_buf()
        };

        let mut command = self.sandbox.command("fd", &self.workspace_dir);
        command
            .arg("--glob")
            .arg("--color=never")
            .arg("--hidden")
            .arg("--type")
            .arg("f")
            .arg("--max-results")
            .arg(limit.saturating_add(1).to_string());
        let ignore_files = tokio::task::spawn_blocking({
            let search_dir = search_dir.clone();
            let policy = self.policy.clone();
            move || collect_gitignore_files(&search_dir, &policy)
        })
        .await
        .unwrap_or_default();
        for ignore_file in ignore_files {
            command.arg("--ignore-file").arg(ignore_file);
        }
        for excluded in path_guard::blocked_fd_exclude_patterns() {
            command.arg("--exclude").arg(excluded);
        }
        for excluded in self.policy.search_exclude_patterns(&search_dir, context) {
            command.arg("--exclude").arg(excluded);
        }
        command
            .arg("--")
            .arg(&params.pattern)
            .arg(search_dir.to_string_lossy().to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let output = match command.output().await {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return ToolResult::error_with_kind(
                    ToolErrorKind::Upstream,
                    "fd is not available and could not be downloaded".to_string(),
                );
            }
            Err(error) => {
                return ToolResult::error_with_kind(
                    ToolErrorKind::Upstream,
                    format!("Failed to run fd: {error}"),
                );
            }
        };

        let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
        if !output.status.success() && stdout.trim().is_empty() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return ToolResult::error_with_kind(
                ToolErrorKind::ExitNonZero,
                if stderr.is_empty() {
                    format!("fd exited with code {}", output.status.code().unwrap_or(-1))
                } else {
                    stderr
                },
            );
        }

        let mut results = stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .filter_map(|line| {
                let path = Path::new(line);
                let resolved_path = if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    search_dir.join(path)
                };
                if self
                    .policy
                    .check(&resolved_path, context, PathAccessMode::Read)
                    .is_err()
                {
                    return None;
                }
                let relative = path
                    .strip_prefix(&search_dir)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .replace('\\', "/");
                if line.ends_with('/') || line.ends_with('\\') {
                    Some(format!("{relative}/"))
                } else {
                    Some(relative)
                }
            })
            .collect::<Vec<_>>();
        if results.is_empty() {
            return ToolResult::success("No files found matching pattern".to_string());
        }

        let result_limit_reached = results.len() > limit;
        if result_limit_reached {
            results.truncate(limit);
        }
        let mut notices = Vec::new();
        if result_limit_reached {
            notices.push(format!(
                "{limit} results limit reached. Use limit={} for more, or refine pattern",
                limit * 2
            ));
        }
        let raw_output = results.join("\n");
        let output_truncated = truncate_head(&raw_output, usize::MAX, DEFAULT_MAX_BYTES).truncated;
        if output_truncated {
            notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
        }
        finalize_listing_output(
            raw_output,
            notices,
            json!({
                "resultLimitReached": result_limit_reached.then_some(limit)
            }),
            None,
        )
    }
}

fn collect_gitignore_files(root: &Path, policy: &RuntimePathPolicy) -> Vec<PathBuf> {
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut results = Vec::new();
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                if should_skip_gitignore_dir(&path) || policy.is_protected_search_dir(&path) {
                    continue;
                }
                stack.push(path);
            } else if file_type.is_file()
                && path.file_name().and_then(|value| value.to_str()) == Some(".gitignore")
            {
                results.push(path);
            }
        }
    }
    results.sort();
    results
}

fn should_skip_gitignore_dir(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|value| value.to_str()),
        Some(".git") | Some("node_modules")
    )
}

/// Lists directory entries alphabetically with `/` suffix for subdirectories.
pub(crate) struct LsTool {
    pub(super) workspace_dir: PathBuf,
    policy: RuntimePathPolicy,
}

impl LsTool {
    pub(crate) fn new(workspace_dir: PathBuf, policy: RuntimePathPolicy) -> Self {
        Self {
            workspace_dir,
            policy,
        }
    }
}

#[async_trait]
impl Tool for LsTool {
    fn name(&self) -> &str {
        "ls"
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "ls".to_string(),
            description: format!(
                "List directory contents. Returns entries sorted alphabetically, with '/' suffix for directories. Includes dotfiles. Output is truncated to {DEFAULT_LS_LIMIT} entries or {} (whichever is hit first).",
                format_byte_limit(DEFAULT_MAX_BYTES)
            ),
            parameters: schema_object(
                json!({
                    "path": {
                        "type": "string",
                        "description": "Directory to list (default: current directory)"
                    },
                    "limit": {
                        "type": "integer",
                        "description": format!("Maximum number of entries to return (default: {DEFAULT_LS_LIMIT})")
                    }
                }),
                &[],
            ),
        }
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: &ToolExecutionContext,
    ) -> ToolResult {
        #[derive(serde::Deserialize)]
        struct Params {
            #[serde(default)]
            path: Option<String>,
            #[serde(default)]
            limit: Option<u64>,
        }

        let params: Params = match super::parse_params(input) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let requested_path = params.path.as_deref().unwrap_or(".");
        let resolved = match resolve_workspace_path(&self.workspace_dir, requested_path) {
            Ok(path) => path,
            Err(error) => return ToolResult::error_with_kind(ToolErrorKind::GuardDenied, error),
        };
        let checked = match self.policy.check(&resolved, context, PathAccessMode::Read) {
            Ok(checked) => checked,
            Err(reason) => return ToolResult::error_with_kind(ToolErrorKind::GuardDenied, reason),
        };
        let limit = params
            .limit
            .map(|value| value.max(1) as usize)
            .unwrap_or(DEFAULT_LS_LIMIT);

        let listed = tokio::task::spawn_blocking(move || checked.read_dir())
            .await
            .unwrap_or_else(|error| Err(io::Error::other(error)));
        let mut entries = match listed {
            Ok(entries) => entries
                .into_iter()
                .filter(|(name, _)| {
                    self.policy
                        .check(&resolved.join(name), context, PathAccessMode::Read)
                        .is_ok()
                })
                .map(|(name, is_dir)| {
                    let suffix = if is_dir { "/" } else { "" };
                    format!("{}{suffix}", name.to_string_lossy())
                })
                .collect::<Vec<_>>(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return ToolResult::error_with_kind(
                    ToolErrorKind::NotFound,
                    format!("Path not found: {}", resolved.display()),
                );
            }
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => {
                return ToolResult::error_with_kind(
                    ToolErrorKind::InvalidInput,
                    format!("Not a directory: {}", resolved.display()),
                );
            }
            Err(error) => return ToolResult::error(format!("Cannot read directory: {error}")),
        };

        entries.sort_by_key(|entry| entry.to_ascii_lowercase());
        if entries.is_empty() {
            return ToolResult::success("(empty directory)".to_string());
        }

        let entry_limit_reached = entries.len() > limit;
        let limited = if entry_limit_reached {
            entries[..limit].to_vec()
        } else {
            entries
        };
        let raw_output = limited.join("\n");
        let output_truncated = truncate_head(&raw_output, usize::MAX, DEFAULT_MAX_BYTES).truncated;
        let mut notices = Vec::new();
        if entry_limit_reached {
            notices.push(format!(
                "{limit} entries limit reached. Use limit={} for more",
                limit * 2
            ));
        }
        if output_truncated {
            notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
        }
        finalize_listing_output(
            raw_output,
            notices,
            json!({
                "entryLimitReached": entry_limit_reached.then_some(limit)
            }),
            None,
        )
    }
}

fn finalize_listing_output(
    raw_output: String,
    notices: Vec<String>,
    mut details: serde_json::Value,
    empty_output_message: Option<&str>,
) -> ToolResult {
    let truncation = truncate_head(&raw_output, usize::MAX, DEFAULT_MAX_BYTES);
    let mut text = if truncation.content.is_empty() {
        empty_output_message.unwrap_or_default().to_string()
    } else {
        truncation.content.clone()
    };

    if notices.is_empty() {
        return ToolResult::success(text);
    }

    text.push_str(&format!("\n\n[{}]", notices.join(". ")));
    if let serde_json::Value::Object(fields) = &mut details {
        fields.insert(
            "truncation".to_string(),
            if truncation.truncated {
                super::truncation_json(&truncation)
            } else {
                serde_json::Value::Null
            },
        );
    }
    ToolResult::success_with_details(text, details)
}

pub(crate) fn truncate_grep_line(line: &str) -> (String, bool) {
    if line.chars().count() <= GREP_MAX_LINE_LENGTH {
        return (line.to_string(), false);
    }
    (
        format!(
            "{}...",
            line.chars().take(GREP_MAX_LINE_LENGTH).collect::<String>()
        ),
        true,
    )
}

pub(crate) fn command_scope_for_path(path: &Path) -> (&Path, &str) {
    if path.is_dir() {
        (path, ".")
    } else {
        (
            path.parent().unwrap_or_else(|| Path::new(".")),
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("."),
        )
    }
}

struct GrepRecord {
    path: Option<PathBuf>,
    display: String,
}

/// Splits `rg --null` output into records. Lines without a NUL (context
/// separators and binary-file notices) carry no path.
fn parse_grep_records(stdout: &str, cwd: &Path, show_path: bool) -> Vec<GrepRecord> {
    stdout
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let Some((path, rest)) = line.split_once('\0') else {
                return GrepRecord {
                    path: None,
                    display: line.to_string(),
                };
            };
            let display = if show_path {
                format!("{path}{}{rest}", grep_line_separator(rest))
            } else {
                rest.to_string()
            };
            GrepRecord {
                path: Some(cwd.join(path)),
                display,
            }
        })
        .collect()
}

/// Returns the separator rg uses for this line: `:` for a match, `-` for context.
fn grep_line_separator(numbered_line: &str) -> char {
    let after_number = numbered_line.trim_start_matches(|ch: char| ch.is_ascii_digit());
    if after_number.starts_with('-') {
        '-'
    } else {
        ':'
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_policy;
    use egopulse_core::conversation::ConversationScope;
    use serde_json::json;

    fn unsandboxed() -> Arc<BashSandbox> {
        Arc::new(crate::test_support::unisolated_bash())
    }

    #[tokio::test]
    async fn grep_find_ls_reject_runtime_and_other_agent_paths() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let (policy, workspace) = test_policy(root);
        std::fs::create_dir_all(root.join("runtime")).expect("runtime");
        std::fs::write(root.join("runtime/egopulse.db"), "secret-runtime-content")
            .expect("runtime file");
        let other_agent = root.join("agents/other");
        std::fs::create_dir_all(other_agent.join("memory")).expect("other agent");
        std::fs::write(other_agent.join("SOUL.md"), "other-soul").expect("other soul");
        let context = crate::test_support::test_tool_context();
        let grep = GrepTool::new(workspace.clone(), policy.clone(), unsandboxed());
        let find = FindTool::new(workspace.clone(), policy.clone(), unsandboxed());
        let ls = LsTool::new(workspace, policy);
        let targets = [
            "../runtime".to_string(),
            root.join("runtime").to_string_lossy().into_owned(),
        ];

        // Act
        let mut results = Vec::new();
        for target in targets {
            let grep_result = grep
                .execute(json!({"pattern": "secret", "path": target}), &context)
                .await;
            let find_result = find
                .execute(json!({"pattern": "*", "path": target}), &context)
                .await;
            let ls_result = ls.execute(json!({"path": target}), &context).await;
            results.push((target, grep_result, find_result, ls_result));
        }
        let other_agent = other_agent.to_string_lossy().into_owned();
        let other_grep = grep
            .execute(json!({"pattern": "other", "path": other_agent}), &context)
            .await;
        let other_find = find
            .execute(json!({"pattern": "*", "path": other_agent}), &context)
            .await;
        let other_ls = ls.execute(json!({"path": other_agent}), &context).await;

        // Assert
        for (target, grep_result, find_result, ls_result) in results {
            assert_eq!(
                grep_result.error_kind,
                Some(ToolErrorKind::GuardDenied),
                "grep {target}"
            );
            assert!(!grep_result.content.contains("secret-runtime-content"));
            assert_eq!(
                find_result.error_kind,
                Some(ToolErrorKind::GuardDenied),
                "find {target}"
            );
            assert_eq!(
                ls_result.error_kind,
                Some(ToolErrorKind::GuardDenied),
                "ls {target}"
            );
        }
        assert_eq!(other_grep.error_kind, Some(ToolErrorKind::GuardDenied));
        assert_eq!(other_find.error_kind, Some(ToolErrorKind::GuardDenied));
        assert_eq!(other_ls.error_kind, Some(ToolErrorKind::GuardDenied));
    }

    #[tokio::test]
    async fn search_tools_exclude_protected_dirs_but_keep_workspace_runtime_directories() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let (policy, workspace) = test_policy(root);
        std::fs::create_dir_all(root.join("runtime")).expect("runtime");
        std::fs::create_dir_all(root.join("agents/default")).expect("agents");
        std::fs::create_dir_all(workspace.join("my-app/runtime")).expect("workspace runtime");
        std::fs::write(root.join("runtime/secret.txt"), "hidden-runtime-marker").expect("secret");
        std::fs::write(
            workspace.join("my-app/runtime/app.txt"),
            "visible-runtime-marker",
        )
        .expect("visible");
        let context = crate::test_support::test_tool_context();
        let grep = GrepTool::new(workspace.clone(), policy.clone(), unsandboxed());
        let find = FindTool::new(workspace.clone(), policy.clone(), unsandboxed());
        let ls = LsTool::new(workspace, policy);
        let search_root = root.to_string_lossy().into_owned();

        // Act
        let grep_result = grep
            .execute(
                json!({"pattern": "runtime-marker", "path": search_root}),
                &context,
            )
            .await;
        let find_result = find
            .execute(json!({"pattern": "*.txt", "path": search_root}), &context)
            .await;
        let ls_result = ls.execute(json!({"path": search_root}), &context).await;

        // Assert
        assert!(!grep_result.is_error, "{}", grep_result.content);
        assert!(grep_result.content.contains("visible-runtime-marker"));
        assert!(!grep_result.content.contains("hidden-runtime-marker"));
        assert!(!find_result.is_error, "{}", find_result.content);
        assert!(
            find_result
                .content
                .contains("workspace/my-app/runtime/app.txt"),
            "{}",
            find_result.content
        );
        assert!(!find_result.content.contains("runtime/secret.txt"));
        assert!(!ls_result.is_error, "{}", ls_result.content);
        assert!(ls_result.content.contains("workspace/"));
        assert!(!ls_result.content.contains("runtime/"));
        assert!(!ls_result.content.contains("agents/"));
    }

    #[tokio::test]
    async fn normal_scope_hides_secret_md_for_search_tools_and_secret_scope_allows_it() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let (policy, workspace) = test_policy(root);
        let agent_dir = root.join("agents/default");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::write(agent_dir.join("notes.md"), "public-marker\n").expect("notes");
        let secret_lines = std::iter::repeat_n("secret-leak-token", 200)
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(agent_dir.join("SECRET.md"), format!("{secret_lines}\n")).expect("secret");
        let agent_path = agent_dir.to_string_lossy().into_owned();
        let normal_context = crate::test_support::test_tool_context();
        let mut secret_context = crate::test_support::test_tool_context();
        secret_context.scope = ConversationScope::Secret;
        let grep = GrepTool::new(workspace.clone(), policy.clone(), unsandboxed());
        let find = FindTool::new(workspace.clone(), policy.clone(), unsandboxed());
        let ls = LsTool::new(workspace, policy);

        // Act
        let normal_grep = grep
            .execute(
                json!({
                    "pattern": "secret-leak-token|public-marker",
                    "path": agent_path,
                    "limit": 1
                }),
                &normal_context,
            )
            .await;
        let normal_find = find
            .execute(json!({"pattern": "*", "path": agent_path}), &normal_context)
            .await;
        let normal_ls = ls
            .execute(json!({"path": agent_path}), &normal_context)
            .await;
        let secret_grep = grep
            .execute(
                json!({
                    "pattern": "secret-leak-token",
                    "path": agent_path,
                    "limit": 1
                }),
                &secret_context,
            )
            .await;
        let secret_find = find
            .execute(json!({"pattern": "*", "path": agent_path}), &secret_context)
            .await;
        let secret_ls = ls
            .execute(json!({"path": agent_path}), &secret_context)
            .await;

        // Assert
        assert!(!normal_grep.is_error, "{}", normal_grep.content);
        assert!(normal_grep.content.contains("public-marker"));
        assert!(!normal_grep.content.contains("secret-leak-token"));
        assert!(!normal_grep.content.contains("SECRET.md"));
        assert!(!normal_find.is_error, "{}", normal_find.content);
        assert!(normal_find.content.contains("notes.md"));
        assert!(!normal_find.content.contains("SECRET.md"));
        assert!(!normal_ls.is_error, "{}", normal_ls.content);
        assert!(normal_ls.content.contains("notes.md"));
        assert!(!normal_ls.content.contains("SECRET.md"));
        assert!(!secret_grep.is_error, "{}", secret_grep.content);
        assert!(secret_grep.content.contains("SECRET.md"));
        assert!(secret_grep.content.contains("secret-leak-token"));
        assert!(!secret_find.is_error, "{}", secret_find.content);
        assert!(secret_find.content.contains("SECRET.md"));
        assert!(!secret_ls.is_error, "{}", secret_ls.content);
        assert!(secret_ls.content.contains("SECRET.md"));
    }

    #[tokio::test]
    async fn search_tools_escape_glob_special_characters_in_protected_directories() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("state[1]");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(root.join("runtime")).expect("runtime");
        std::fs::write(root.join("runtime/secret.txt"), "secret-glob-marker").expect("secret");
        std::fs::write(workspace.join("public.txt"), "public-glob-marker").expect("public");
        let policy =
            RuntimePathPolicy::new(root.join("runtime"), root.join("agents"), workspace.clone());
        let context = crate::test_support::test_tool_context();
        let grep = GrepTool::new(workspace.clone(), policy.clone(), unsandboxed());
        let find = FindTool::new(workspace.clone(), policy, unsandboxed());
        let search_root = dir.path().to_string_lossy().into_owned();

        // Act
        let grep_result = grep
            .execute(
                json!({"pattern": "glob-marker", "path": search_root}),
                &context,
            )
            .await;
        let find_result = find
            .execute(json!({"pattern": "*.txt", "path": search_root}), &context)
            .await;

        // Assert
        assert!(!grep_result.is_error, "{}", grep_result.content);
        assert!(grep_result.content.contains("public-glob-marker"));
        assert!(!grep_result.content.contains("secret-glob-marker"));
        assert!(!find_result.is_error, "{}", find_result.content);
        assert!(
            find_result.content.contains("public.txt"),
            "{}",
            find_result.content
        );
        assert!(!find_result.content.contains("secret.txt"));
    }

    #[tokio::test]
    async fn search_tools_exclude_protected_dirs_when_root_is_symlink() {
        use std::os::unix::fs::symlink;

        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let real_root = dir.path().join("real");
        let real_workspace = real_root.join("workspace");
        std::fs::create_dir_all(&real_workspace).expect("workspace");
        std::fs::create_dir_all(real_root.join("runtime")).expect("runtime");
        std::fs::create_dir_all(real_root.join("agents")).expect("agents");
        std::fs::write(
            real_root.join("runtime/secret.txt"),
            "secret-symlink-marker",
        )
        .expect("secret");
        std::fs::write(real_workspace.join("public.txt"), "public-symlink-marker").expect("public");
        let link_root = dir.path().join("link");
        symlink(&real_root, &link_root).expect("symlink");
        let workspace = link_root.join("workspace");
        let policy = RuntimePathPolicy::new(
            link_root.join("runtime"),
            link_root.join("agents"),
            workspace.clone(),
        );
        let context = crate::test_support::test_tool_context();
        let grep = GrepTool::new(workspace.clone(), policy.clone(), unsandboxed());
        let find = FindTool::new(workspace.clone(), policy, unsandboxed());
        let search_root = link_root.to_string_lossy().into_owned();

        // Act
        let grep_result = grep
            .execute(
                json!({"pattern": "symlink-marker", "path": search_root}),
                &context,
            )
            .await;
        let find_result = find
            .execute(json!({"pattern": "*.txt", "path": search_root}), &context)
            .await;

        // Assert
        assert!(!grep_result.is_error, "{}", grep_result.content);
        assert!(grep_result.content.contains("public-symlink-marker"));
        assert!(!grep_result.content.contains("secret-symlink-marker"));
        assert!(!find_result.is_error, "{}", find_result.content);
        assert!(
            find_result.content.contains("public.txt"),
            "{}",
            find_result.content
        );
        assert!(!find_result.content.contains("secret.txt"));
    }

    #[test]
    fn collect_gitignore_files_prunes_protected_directories() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let workspace = root.join("workspace");
        let workspace_ignore = workspace.join(".gitignore");
        let nested_runtime_ignore = workspace.join("my-app/runtime/.gitignore");
        let runtime_ignore = root.join("runtime/.gitignore");
        let agents_ignore = root.join("agents/default/.gitignore");
        for (path, content) in [
            (&workspace_ignore, "target\n"),
            (&nested_runtime_ignore, "*.log\n"),
            (&runtime_ignore, "*\n"),
            (&agents_ignore, "*\n"),
        ] {
            std::fs::create_dir_all(path.parent().expect("ignore parent")).expect("ignore dir");
            std::fs::write(path, content).expect("ignore file");
        }
        std::fs::create_dir_all(&workspace).expect("workspace");
        let policy =
            RuntimePathPolicy::new(root.join("runtime"), root.join("agents"), workspace.clone());

        // Act
        let ignore_files = collect_gitignore_files(root, &policy);

        // Assert
        assert!(ignore_files.contains(&workspace_ignore), "{ignore_files:?}");
        assert!(
            ignore_files.contains(&nested_runtime_ignore),
            "{ignore_files:?}"
        );
        assert!(
            !ignore_files
                .iter()
                .any(|path| path.starts_with(root.join("runtime"))),
            "{ignore_files:?}"
        );
        assert!(
            !ignore_files
                .iter()
                .any(|path| path.starts_with(root.join("agents"))),
            "{ignore_files:?}"
        );
    }

    #[tokio::test]
    async fn grep_preserves_output_format_for_colon_paths_context_and_single_file() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let (policy, workspace) = test_policy(root);
        let target_dir = workspace.join("dir:with-colon");
        std::fs::create_dir_all(&target_dir).expect("target dir");
        std::fs::write(
            target_dir.join("a-b.txt"),
            "before1\nneedle-one\nafter1\ngap-one\ngap-two\ngap-three\nbefore2\nneedle-two\nafter2\n",
        )
        .expect("target file");
        let context = crate::test_support::test_tool_context();
        let grep = GrepTool::new(workspace, policy, unsandboxed());

        // Act
        let directory_result = grep
            .execute(
                json!({
                    "pattern": "needle",
                    "path": ".",
                    "context": 1
                }),
                &context,
            )
            .await;
        let single_result = grep
            .execute(
                json!({
                    "pattern": "needle",
                    "path": "dir:with-colon/a-b.txt",
                    "context": 1
                }),
                &context,
            )
            .await;

        // Assert
        assert!(!directory_result.is_error, "{}", directory_result.content);
        assert_eq!(
            directory_result.content.lines().collect::<Vec<_>>(),
            vec![
                "./dir:with-colon/a-b.txt-1-before1",
                "./dir:with-colon/a-b.txt:2:needle-one",
                "./dir:with-colon/a-b.txt-3-after1",
                "--",
                "./dir:with-colon/a-b.txt-7-before2",
                "./dir:with-colon/a-b.txt:8:needle-two",
                "./dir:with-colon/a-b.txt-9-after2",
            ]
        );
        assert!(!single_result.is_error, "{}", single_result.content);
        assert_eq!(
            single_result.content.lines().collect::<Vec<_>>(),
            vec![
                "1-before1",
                "2:needle-one",
                "3-after1",
                "--",
                "7-before2",
                "8:needle-two",
                "9-after2",
            ]
        );
    }

    #[tokio::test]
    async fn find_clamps_extreme_limit_without_overflow() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let (policy, workspace) = test_policy(root);
        std::fs::write(workspace.join("a.txt"), "a").expect("file");
        let context = crate::test_support::test_tool_context();
        let find = FindTool::new(workspace, policy, unsandboxed());

        // Act
        let result = find
            .execute(json!({"pattern": "*.txt", "limit": u64::MAX}), &context)
            .await;

        // Assert
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("a.txt"), "{}", result.content);
    }

    #[test]
    fn parse_grep_records_keeps_binary_notice_and_following_hit() {
        // Arrange
        let cwd = Path::new("/workspace");
        let stdout = "binary.bin: binary file matches (found \"\\0\" byte around offset 6)\nnormal.txt\x001:needle\r\n";

        // Act
        let records = parse_grep_records(stdout, cwd, true);

        // Assert
        assert_eq!(records.len(), 2);
        assert!(records[0].path.is_none());
        assert_eq!(
            records[0].display,
            "binary.bin: binary file matches (found \"\\0\" byte around offset 6)"
        );
        assert_eq!(
            records[1].path.as_deref(),
            Some(Path::new("/workspace/normal.txt"))
        );
        assert_eq!(records[1].display, "normal.txt:1:needle");
    }
}
