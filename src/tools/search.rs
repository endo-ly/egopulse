//! 検索ツール群 — grep / find / ls。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;

use crate::conversation::ConversationScope;
use crate::llm::ToolDefinition;

use super::path_guard::{self, PathAccessMode, RuntimePathPolicy};
use super::text::{format_size, truncate_head};
use super::{
    DEFAULT_FIND_LIMIT, DEFAULT_GREP_LIMIT, DEFAULT_GREP_TIMEOUT_SECS, DEFAULT_LS_LIMIT,
    DEFAULT_MAX_BYTES, GREP_MAX_LINE_LENGTH, Tool, ToolErrorKind, ToolExecutionContext, ToolResult,
    schema_object,
};

/// 相対パスを working_dir 基準に解決し、絶対パスはそのまま通す。
///
/// 機密パスと隔離境界の検査は `path_guard::check_path_with_policy` で別途行う。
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
}

impl GrepTool {
    pub(crate) fn new(workspace_dir: PathBuf, policy: RuntimePathPolicy) -> Self {
        Self {
            workspace_dir,
            policy,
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
            description: "Search file contents for a pattern. Returns matching lines with file paths and line numbers. Respects .gitignore. Output is truncated to 100 matches or 100KB (whichever is hit first). Long lines are truncated to 500 chars.".to_string(),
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
                        "description": "Maximum number of matches to return (default: 100)"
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
        if let Err(reason) = path_guard::check_path_with_policy(
            &resolved,
            &context.agent_id,
            context.scope,
            PathAccessMode::Read,
            &self.policy,
        ) {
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
        let mut command = Command::new("rg");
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
        for policy_glob in
            self.policy
                .ripgrep_search_excludes(cwd, &context.agent_id, context.scope)
        {
            command.arg("--glob").arg(policy_glob);
        }
        command
            .arg("-e")
            .arg(pattern)
            .arg("--")
            .arg(target)
            .current_dir(cwd)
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
                let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
                let stdout_is_empty = stdout_bytes
                    .iter()
                    .all(|byte| byte.is_ascii_whitespace() || *byte == 0);

                if stdout_is_empty && status.code() == Some(1) {
                    return ToolResult::success("No matches found".to_string());
                }
                if !status.success() && status.code() != Some(1) {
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
                let lines = parse_grep_records(&stdout_bytes, cwd, show_path)
                    .into_iter()
                    .filter(|record| {
                        record.path.as_deref().is_none_or(|path| {
                            path_guard::check_path_with_policy(
                                path,
                                &context.agent_id,
                                context.scope,
                                PathAccessMode::Read,
                                &self.policy,
                            )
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
}

impl FindTool {
    pub(crate) fn new(workspace_dir: PathBuf, policy: RuntimePathPolicy) -> Self {
        Self {
            workspace_dir,
            policy,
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
            description: "Search for files by glob pattern. Returns matching file paths relative to the search directory. Respects .gitignore. Output is truncated to 1000 results or 100KB (whichever is hit first).".to_string(),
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
                        "description": "Maximum number of results (default: 1000)"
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
        if let Err(reason) = path_guard::check_path_with_policy(
            &resolved,
            &context.agent_id,
            context.scope,
            PathAccessMode::Read,
            &self.policy,
        ) {
            return ToolResult::error_with_kind(ToolErrorKind::GuardDenied, reason);
        }

        let limit = params
            .limit
            .map(|value| value.max(1) as usize)
            .unwrap_or(DEFAULT_FIND_LIMIT);
        let search_dir = if resolved.is_dir() {
            resolved.clone()
        } else {
            resolved
                .parent()
                .unwrap_or(&self.workspace_dir)
                .to_path_buf()
        };

        let mut command = Command::new("fd");
        command
            .arg("--glob")
            .arg("--color=never")
            .arg("--hidden")
            .arg("--type")
            .arg("f")
            .arg("--max-results")
            .arg((limit + 1).to_string());
        let ignore_files = tokio::task::spawn_blocking({
            let search_dir = search_dir.clone();
            let policy = self.policy.clone();
            let agent_id = context.agent_id.clone();
            let scope = context.scope;
            move || collect_gitignore_files(&search_dir, &policy, &agent_id, scope)
        })
        .await
        .unwrap_or_default();
        for ignore_file in ignore_files {
            command.arg("--ignore-file").arg(ignore_file);
        }
        for excluded in path_guard::blocked_fd_exclude_patterns() {
            command.arg("--exclude").arg(excluded);
        }
        for excluded in
            self.policy
                .fd_search_excludes(&search_dir, &context.agent_id, context.scope)
        {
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
                if path_guard::check_path_with_policy(
                    &resolved_path,
                    &context.agent_id,
                    context.scope,
                    PathAccessMode::Read,
                    &self.policy,
                )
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

fn collect_gitignore_files(
    root: &Path,
    policy: &RuntimePathPolicy,
    agent_id: &str,
    scope: ConversationScope,
) -> Vec<PathBuf> {
    let mut results = Vec::new();
    let mut stack = vec![root.to_path_buf()];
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
                if should_skip_gitignore_dir(&path)
                    || path_guard::check_path_with_policy(
                        &path,
                        agent_id,
                        scope,
                        PathAccessMode::Read,
                        policy,
                    )
                    .is_err()
                {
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
            description: "List directory contents. Returns entries sorted alphabetically, with '/' suffix for directories. Includes dotfiles. Output is truncated to 500 entries or 100KB (whichever is hit first).".to_string(),
            parameters: schema_object(
                json!({
                    "path": {
                        "type": "string",
                        "description": "Directory to list (default: current directory)"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum number of entries to return (default: 500)"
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
        if let Err(reason) = path_guard::check_path_with_policy(
            &resolved,
            &context.agent_id,
            context.scope,
            PathAccessMode::Read,
            &self.policy,
        ) {
            return ToolResult::error_with_kind(ToolErrorKind::GuardDenied, reason);
        }
        if !resolved.exists() {
            return ToolResult::error_with_kind(
                ToolErrorKind::NotFound,
                format!("Path not found: {}", resolved.display()),
            );
        }
        if !resolved.is_dir() {
            return ToolResult::error_with_kind(
                ToolErrorKind::InvalidInput,
                format!("Not a directory: {}", resolved.display()),
            );
        }
        let limit = params
            .limit
            .map(|value| value.max(1) as usize)
            .unwrap_or(DEFAULT_LS_LIMIT);

        let mut entries = match tokio::fs::read_dir(&resolved).await {
            Ok(mut dir) => {
                let mut names = Vec::new();
                while let Some(entry) = dir.next_entry().await.ok().flatten() {
                    let entry_path = entry.path();
                    if path_guard::check_path_with_policy(
                        &entry_path,
                        &context.agent_id,
                        context.scope,
                        PathAccessMode::Read,
                        &self.policy,
                    )
                    .is_err()
                    {
                        continue;
                    }
                    let mut name = entry.file_name().to_string_lossy().to_string();
                    if let Ok(file_type) = entry.file_type().await {
                        if file_type.is_dir() {
                            name.push('/');
                        }
                    }
                    names.push(name);
                }
                names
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

fn parse_grep_records(stdout: &[u8], cwd: &Path, show_path: bool) -> Vec<GrepRecord> {
    let mut records = Vec::new();
    let mut pos = 0usize;
    while pos < stdout.len() {
        if stdout[pos..].starts_with(b"--\n") {
            records.push(GrepRecord {
                path: None,
                display: "--".to_string(),
            });
            pos += 3;
            continue;
        }
        if stdout[pos..] == *b"--" {
            records.push(GrepRecord {
                path: None,
                display: "--".to_string(),
            });
            break;
        }
        if stdout[pos] == b'\n' {
            pos += 1;
            continue;
        }
        let Some(nul_offset) = stdout[pos..].iter().position(|&byte| byte == 0) else {
            let end = stdout[pos..]
                .iter()
                .position(|&byte| byte == b'\n')
                .map(|offset| pos + offset)
                .unwrap_or(stdout.len());
            let raw = String::from_utf8_lossy(&stdout[pos..end]).into_owned();
            if !raw.is_empty() {
                records.push(GrepRecord {
                    path: None,
                    display: raw,
                });
            }
            pos = if end < stdout.len() { end + 1 } else { end };
            continue;
        };
        let nul = pos + nul_offset;
        let path = String::from_utf8_lossy(&stdout[pos..nul]).into_owned();
        let line_start = nul + 1;
        let line_end = stdout[line_start..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map(|offset| line_start + offset)
            .unwrap_or(stdout.len());
        let line_bytes = &stdout[line_start..line_end];
        let line = String::from_utf8_lossy(line_bytes).into_owned();
        let separator = grep_line_separator(line_bytes);
        let display = if show_path {
            format!("{path}{separator}{line}")
        } else {
            line
        };
        let resolved_path = if Path::new(&path).is_absolute() {
            PathBuf::from(&path)
        } else {
            cwd.join(&path)
        };
        records.push(GrepRecord {
            path: Some(resolved_path),
            display,
        });
        pos = if line_end < stdout.len() {
            line_end + 1
        } else {
            line_end
        };
    }
    records
}

fn grep_line_separator(line_bytes: &[u8]) -> char {
    let digit_count = line_bytes
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    match line_bytes.get(digit_count) {
        Some(b':') => ':',
        Some(b'-') => '-',
        Some(b'=') => '=',
        _ => ':',
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::ConversationScope;
    use serde_json::json;

    fn test_policy(state_root: &Path) -> (RuntimePathPolicy, PathBuf) {
        let config = crate::test_util::test_config(state_root.to_str().expect("utf8"));
        let workspace = config.workspace_dir().expect("workspace_dir");
        std::fs::create_dir_all(&workspace).expect("create workspace");
        (
            RuntimePathPolicy::new(config.runtime_dir(), config.agents_dir(), workspace.clone()),
            workspace,
        )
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
        let context = crate::test_util::test_tool_context();
        let grep = GrepTool::new(workspace.clone(), policy.clone());
        let find = FindTool::new(workspace.clone(), policy.clone());
        let ls = LsTool::new(workspace, policy);
        let targets = [
            "../runtime".to_string(),
            root.join("runtime").to_string_lossy().into_owned(),
        ];

        for target in targets {
            // Act
            let grep_result = grep
                .execute(json!({"pattern": "secret", "path": target}), &context)
                .await;
            let find_result = find
                .execute(json!({"pattern": "*", "path": target}), &context)
                .await;
            let ls_result = ls.execute(json!({"path": target}), &context).await;

            // Assert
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

        let other_agent = other_agent.to_string_lossy().into_owned();
        let other_grep = grep
            .execute(json!({"pattern": "other", "path": other_agent}), &context)
            .await;
        let other_find = find
            .execute(json!({"pattern": "*", "path": other_agent}), &context)
            .await;
        let other_ls = ls.execute(json!({"path": other_agent}), &context).await;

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
        let context = crate::test_util::test_tool_context();
        let grep = GrepTool::new(workspace.clone(), policy.clone());
        let find = FindTool::new(workspace.clone(), policy.clone());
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
        let normal_context = crate::test_util::test_tool_context();
        let mut secret_context = crate::test_util::test_tool_context();
        secret_context.scope = ConversationScope::Secret;
        let grep = GrepTool::new(workspace.clone(), policy.clone());
        let find = FindTool::new(workspace.clone(), policy.clone());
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

        // Act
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
        let context = crate::test_util::test_tool_context();
        let grep = GrepTool::new(workspace.clone(), policy.clone());
        let find = FindTool::new(workspace.clone(), policy);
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
        let context = crate::test_util::test_tool_context();
        let grep = GrepTool::new(workspace.clone(), policy.clone());
        let find = FindTool::new(workspace.clone(), policy);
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
        let ignore_files =
            collect_gitignore_files(root, &policy, "default", ConversationScope::Normal);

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
        let context = crate::test_util::test_tool_context();
        let grep = GrepTool::new(workspace, policy);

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
}
