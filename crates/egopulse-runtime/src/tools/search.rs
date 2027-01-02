//! 検索ツール群 — grep / find / ls。

use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;
use std::{fs, io};

use async_trait::async_trait;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStdout, Command};
use tokio::time::timeout;

use egopulse_core::messages::ToolDefinition;

use super::bash_sandbox::BashSandbox;
use super::path_guard::{self, PathAccessMode, RuntimePathPolicy};
use super::text::{format_byte_limit, format_size, truncate_head};
use super::{
    DEFAULT_FIND_LIMIT, DEFAULT_GREP_LIMIT, DEFAULT_LS_LIMIT, DEFAULT_MAX_BYTES,
    GREP_MAX_LINE_LENGTH, Tool, ToolErrorKind, ToolExecutionContext, ToolResult, schema_object,
};
use crate::process_io::read_stderr_tail;

/// Upper bound of the `limit` parameter shared by `grep`, `find` and `ls`.
const MAX_RESULT_LIMIT: usize = 10_000;
/// Lines read beyond `limit`, so that records hidden by the path policy do not
/// crowd out visible ones.
const GREP_FILTER_MARGIN_LINES: usize = 50;
const DEFAULT_SEARCH_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound of search results held in memory. Wider than the output limit
/// because long lines are shortened after reading.
const SEARCH_READ_MAX_BYTES: usize = DEFAULT_MAX_BYTES * 2;
/// Notice for a search stopped at a [`ReadCap`].
const STOPPED_EARLY_NOTICE: &str = "Search stopped early because of too much output; results are incomplete. Refine pattern or narrow path";
const RG_EXIT_NO_MATCH: i32 = 1;
/// ripgrep exit code for an error, which may follow matches from other files.
const RG_EXIT_ERROR: i32 = 2;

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

/// Clamps a requested result limit to `1..=MAX_RESULT_LIMIT`.
fn resolve_limit(value: Option<u64>, default: usize) -> usize {
    value
        .map_or(default, |value| {
            usize::try_from(value).unwrap_or(MAX_RESULT_LIMIT)
        })
        .clamp(1, MAX_RESULT_LIMIT)
}

fn limit_schema(description: String) -> serde_json::Value {
    json!({
        "type": "integer",
        "minimum": 1,
        "maximum": MAX_RESULT_LIMIT,
        "description": description
    })
}

/// Explains a reached limit, suggesting a larger one only while it is allowed.
fn limit_reached_notice(limit: usize, unit: &str, refinement: &str) -> String {
    if limit >= MAX_RESULT_LIMIT {
        return format!("{limit} {unit} limit reached (maximum). To see the rest, {refinement}");
    }
    let next_limit = limit.saturating_mul(2).min(MAX_RESULT_LIMIT);
    format!("{limit} {unit} limit reached. Use limit={next_limit} for more, or {refinement}")
}

/// How much search output is read before the program is stopped.
struct ReadCap {
    lines: usize,
    bytes: usize,
}

struct SearchStdout {
    /// Newline-terminated records only.
    bytes: Vec<u8>,
    /// Reading stopped at a cap before the program finished its output.
    exceeded: bool,
}

/// Reads search output until EOF, or until it holds more than `cap`. An
/// unterminated final record is dropped.
async fn read_search_stdout(mut stdout: ChildStdout, cap: ReadCap) -> io::Result<SearchStdout> {
    let mut bytes = Vec::new();
    let mut line_count = 0usize;
    let mut exceeded = false;
    let mut chunk = [0u8; 8192];
    loop {
        let read = stdout.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
        line_count += chunk[..read].iter().filter(|&&byte| byte == b'\n').count();
        if line_count > cap.lines || bytes.len() > cap.bytes {
            exceeded = true;
            break;
        }
    }
    let complete_len = bytes
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |index| index + 1);
    bytes.truncate(complete_len);
    Ok(SearchStdout { bytes, exceeded })
}

struct SearchRun {
    status: ExitStatus,
    stdout: SearchStdout,
    stderr: String,
}

/// Collects search output and reaps the process, killing its group as soon as
/// a read cap is hit.
async fn collect_search_output(child: &mut Child, cap: ReadCap) -> io::Result<SearchRun> {
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(io::Error::other("search output is not piped"));
    };
    let read_and_reap = async {
        let stdout = read_search_stdout(stdout, cap).await?;
        if stdout.exceeded {
            super::kill_process_group(child);
        }
        let status = child.wait().await?;
        Ok::<_, io::Error>((stdout, status))
    };
    let (outcome, stderr) = tokio::join!(read_and_reap, read_stderr_tail(stderr));
    let (stdout, status) = outcome?;
    Ok(SearchRun {
        status,
        stdout,
        stderr: String::from_utf8_lossy(&stderr).trim().to_string(),
    })
}

/// Runs `command` in its own process group within [`DEFAULT_SEARCH_TIMEOUT`].
///
/// `tool` and `program` name the tool and the executable in error messages.
async fn run_search(
    mut command: Command,
    tool: &str,
    program: &str,
    cap: ReadCap,
) -> Result<SearchRun, ToolResult> {
    let run_error = |error: io::Error| {
        let message = if error.kind() == io::ErrorKind::NotFound {
            format!("{program} is not available and could not be downloaded")
        } else {
            format!("Failed to run {program}: {error}")
        };
        ToolResult::error_with_kind(ToolErrorKind::Upstream, message)
    };
    let mut child = command
        .process_group(0)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(run_error)?;

    match timeout(
        DEFAULT_SEARCH_TIMEOUT,
        collect_search_output(&mut child, cap),
    )
    .await
    {
        Ok(outcome) => outcome.map_err(run_error),
        Err(_) => {
            super::kill_process_group(&mut child);
            let _ = child.wait().await;
            Err(ToolResult::error_with_kind(
                ToolErrorKind::Timeout,
                format!(
                    "{tool} timed out after {}s. Try a simpler pattern or narrow the search path.",
                    DEFAULT_SEARCH_TIMEOUT.as_secs()
                ),
            ))
        }
    }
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
                "Search file contents for a pattern. Returns matching lines with file paths and line numbers. Respects .gitignore. Output is truncated to {DEFAULT_GREP_LIMIT} lines (matches plus context) or {} (whichever is hit first). Long lines are truncated to {GREP_MAX_LINE_LENGTH} chars.",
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
                    "limit": limit_schema(format!(
                        "Maximum number of output lines to return, counting matching lines and context lines together (default: {DEFAULT_GREP_LIMIT}, max: {MAX_RESULT_LIMIT})"
                    ))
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
        let requested_path = params.path.as_deref().unwrap_or(".");
        let resolved = match resolve_workspace_path(&self.workspace_dir, requested_path) {
            Ok(path) => path,
            Err(error) => return ToolResult::error_with_kind(ToolErrorKind::GuardDenied, error),
        };
        if let Err(reason) = self.policy.check(&resolved, context, PathAccessMode::Read) {
            return ToolResult::error_with_kind(ToolErrorKind::GuardDenied, reason);
        }

        let limit = resolve_limit(params.limit, DEFAULT_GREP_LIMIT);
        let ignore_case = params.ignore_case.unwrap_or(false);
        let context_lines = params.context.map(|value| value as usize).unwrap_or(0);
        let file_glob = params.glob.as_deref();

        let (cwd, target) = command_scope_for_path(&resolved);
        let show_path = resolved.is_dir();
        let mut command = self.sandbox.command("rg", cwd);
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
        command.arg("-e").arg(pattern).arg("--").arg(target);

        let cap = ReadCap {
            lines: limit.saturating_add(GREP_FILTER_MARGIN_LINES),
            bytes: SEARCH_READ_MAX_BYTES,
        };
        let SearchRun {
            status,
            stdout,
            stderr,
        } = match run_search(command, "Grep", "ripgrep (rg)", cap).await {
            Ok(run) => run,
            Err(error) => return error,
        };

        let mut lines_truncated = false;
        let mut lines = parse_grep_records(&String::from_utf8_lossy(&stdout.bytes), cwd, show_path)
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

        // A search stopped at a read cap was killed, so its exit status says
        // nothing about the matches collected before that.
        let partially_failed =
            status.code() == Some(RG_EXIT_ERROR) && (stdout.exceeded || !lines.is_empty());
        if !stdout.exceeded && !status.success() && !partially_failed {
            // rg reports "no match" as a silent exit code 1; a sandbox that
            // fails to start rg exits with 1 and explains itself on stderr.
            if status.code() == Some(RG_EXIT_NO_MATCH) && stderr.is_empty() {
                return ToolResult::success("No matches found".to_string());
            }
            return ToolResult::error_with_kind(
                ToolErrorKind::ExitNonZero,
                if stderr.is_empty() {
                    format!("ripgrep exited with code {}", status.code().unwrap_or(-1))
                } else {
                    stderr
                },
            );
        }

        let result_limit_reached = lines.len() > limit;
        lines.truncate(limit);
        let raw_output = lines.join("\n");
        let mut notices = Vec::new();
        if result_limit_reached {
            notices.push(limit_reached_notice(limit, "lines", "refine pattern"));
        }
        if truncate_head(&raw_output, usize::MAX, DEFAULT_MAX_BYTES).truncated {
            notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
        }
        if stdout.exceeded {
            notices.push(STOPPED_EARLY_NOTICE.to_string());
        }
        if lines_truncated {
            notices.push(format!(
                "Some lines truncated to {GREP_MAX_LINE_LENGTH} chars. Use read tool to see full lines"
            ));
        }
        if partially_failed {
            notices.push(if stderr.is_empty() {
                "Warning: some paths could not be searched".to_string()
            } else {
                format!("Warning: some paths could not be searched: {stderr}")
            });
        }
        finalize_listing_output(
            raw_output,
            notices,
            json!({
                "matchLimitReached": result_limit_reached.then_some(limit),
                "linesTruncated": lines_truncated
            }),
            Some(if stdout.exceeded {
                "No complete result line was collected"
            } else {
                "No matches found"
            }),
        )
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
                    "limit": limit_schema(format!(
                        "Maximum number of results (default: {DEFAULT_FIND_LIMIT}, max: {MAX_RESULT_LIMIT})"
                    ))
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

        let limit = resolve_limit(params.limit, DEFAULT_FIND_LIMIT);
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
            .arg(search_dir.to_string_lossy().to_string());

        // fd prefixes every result with the search directory, which is removed
        // below, so the prefix must not eat into the bytes left for results.
        let max_results = limit.saturating_add(1);
        let prefix_bytes = search_dir.as_os_str().len() + 1;
        let cap = ReadCap {
            lines: max_results,
            bytes: SEARCH_READ_MAX_BYTES + max_results * prefix_bytes,
        };
        let SearchRun {
            status,
            stdout: SearchStdout { bytes, exceeded },
            stderr,
        } = match run_search(command, "Find", "fd", cap).await {
            Ok(run) => run,
            Err(error) => return error,
        };

        let stdout = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
        if !exceeded && !status.success() && stdout.trim().is_empty() {
            return ToolResult::error_with_kind(
                ToolErrorKind::ExitNonZero,
                if stderr.is_empty() {
                    format!("fd exited with code {}", status.code().unwrap_or(-1))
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
        if results.is_empty() && !exceeded {
            return ToolResult::success("No files found matching pattern".to_string());
        }

        let result_limit_reached = results.len() > limit;
        if result_limit_reached {
            results.truncate(limit);
        }
        let mut notices = Vec::new();
        if result_limit_reached {
            notices.push(limit_reached_notice(limit, "results", "refine pattern"));
        }
        let raw_output = results.join("\n");
        let output_truncated = truncate_head(&raw_output, usize::MAX, DEFAULT_MAX_BYTES).truncated;
        if output_truncated {
            notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
        }
        if exceeded {
            notices.push(STOPPED_EARLY_NOTICE.to_string());
        }
        finalize_listing_output(
            raw_output,
            notices,
            json!({
                "resultLimitReached": result_limit_reached.then_some(limit)
            }),
            exceeded.then_some("No complete result line was collected"),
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
                    "limit": limit_schema(format!(
                        "Maximum number of entries to return (default: {DEFAULT_LS_LIMIT}, max: {MAX_RESULT_LIMIT})"
                    ))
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
        let limit = resolve_limit(params.limit, DEFAULT_LS_LIMIT);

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
            notices.push(limit_reached_notice(
                limit,
                "entries",
                "use find with a pattern",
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
    async fn search_tools_clamp_extreme_limit_and_do_not_suggest_exceeding_it() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (policy, workspace) = test_policy(dir.path());
        let many_files = workspace.join("many");
        std::fs::create_dir_all(&many_files).expect("many dir");
        for index in 0..=MAX_RESULT_LIMIT {
            std::fs::write(many_files.join(index.to_string()), "").expect("file");
        }
        std::fs::write(
            workspace.join("hits.txt"),
            "x\n".repeat(MAX_RESULT_LIMIT + 1),
        )
        .expect("hits");
        let context = crate::test_support::test_tool_context();
        let grep = GrepTool::new(workspace.clone(), policy.clone(), unsandboxed());
        let find = FindTool::new(workspace.clone(), policy.clone(), unsandboxed());
        let ls = LsTool::new(workspace, policy);

        // Act
        let grep_result = grep
            .execute(
                json!({"pattern": "x", "path": "hits.txt", "limit": u64::MAX}),
                &context,
            )
            .await;
        let find_result = find
            .execute(
                json!({"pattern": "*", "path": "many", "limit": u64::MAX}),
                &context,
            )
            .await;
        let ls_result = ls
            .execute(json!({"path": "many", "limit": u64::MAX}), &context)
            .await;

        // Assert
        for (name, result) in [
            ("grep", grep_result),
            ("find", find_result),
            ("ls", ls_result),
        ] {
            assert!(!result.is_error, "{name}: {}", result.content);
            let (body, notice) = result.content.split_once("\n\n[").expect(name);
            assert_eq!(body.lines().count(), MAX_RESULT_LIMIT, "{name}");
            assert!(
                notice.starts_with(&format!("{MAX_RESULT_LIMIT} ")),
                "{name}: {notice}"
            );
            assert!(!notice.contains("limit="), "{name}: {notice}");
        }
    }

    #[test]
    fn limit_notice_caps_the_suggested_limit() {
        // Arrange
        let limit = MAX_RESULT_LIMIT - 1;

        // Act
        let notice = limit_reached_notice(limit, "results", "refine pattern");

        // Assert
        assert!(
            notice.contains(&format!("Use limit={MAX_RESULT_LIMIT} for more")),
            "{notice}"
        );
    }

    #[test]
    fn search_tool_schemas_expose_the_limit_range() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (policy, workspace) = test_policy(dir.path());
        let tools: [Box<dyn Tool>; 3] = [
            Box::new(GrepTool::new(
                workspace.clone(),
                policy.clone(),
                unsandboxed(),
            )),
            Box::new(FindTool::new(
                workspace.clone(),
                policy.clone(),
                unsandboxed(),
            )),
            Box::new(LsTool::new(workspace, policy)),
        ];

        for tool in tools {
            // Act
            let definition = tool.definition();

            // Assert
            let limit = &definition.parameters["properties"]["limit"];
            assert_eq!(limit["minimum"], 1, "{}", tool.name());
            assert_eq!(limit["maximum"], MAX_RESULT_LIMIT, "{}", tool.name());
        }
    }

    #[tokio::test]
    async fn grep_returns_collected_matches_when_one_file_exceeds_the_read_cap() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (policy, workspace) = test_policy(dir.path());
        let line = format!("needle {}\n", "x".repeat(92));
        std::fs::write(
            workspace.join("big.txt"),
            line.repeat(SEARCH_READ_MAX_BYTES * 5 / line.len()),
        )
        .expect("big file");
        let context = crate::test_support::test_tool_context();
        let grep = GrepTool::new(workspace, policy, unsandboxed());

        // Act
        let result = grep
            .execute(
                json!({"pattern": "needle", "path": "big.txt", "limit": MAX_RESULT_LIMIT}),
                &context,
            )
            .await;

        // Assert
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.starts_with("1:needle x"));
        assert!(!result.content.contains("No matches found"));
        assert!(result.content.contains("Search stopped early"));
    }

    #[tokio::test]
    async fn grep_reports_early_stop_when_shortened_lines_fit_the_output_limits() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (policy, workspace) = test_policy(dir.path());
        let line = format!("needle {}\n", "x".repeat(3_000));
        std::fs::write(
            workspace.join("wide.txt"),
            line.repeat(SEARCH_READ_MAX_BYTES * 2 / line.len()),
        )
        .expect("wide file");
        let context = crate::test_support::test_tool_context();
        let grep = GrepTool::new(workspace, policy, unsandboxed());

        // Act
        let result = grep
            .execute(
                json!({"pattern": "needle", "path": "wide.txt", "limit": 1_000}),
                &context,
            )
            .await;

        // Assert
        assert!(!result.is_error, "{}", result.content);
        let (body, notice) = result.content.split_once("\n\n[").expect("notice");
        assert!(notice.contains("Search stopped early"), "{notice}");
        assert!(!notice.contains("limit reached"), "{notice}");
        assert!(
            body.lines()
                .all(|line| line.contains(":needle x") && line.ends_with("...")),
            "incomplete record in output"
        );
    }

    #[tokio::test]
    async fn grep_does_not_claim_no_matches_when_the_first_record_exceeds_the_read_cap() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (policy, workspace) = test_policy(dir.path());
        std::fs::write(
            workspace.join("minified.js"),
            format!("needle{}", "x".repeat(SEARCH_READ_MAX_BYTES * 2)),
        )
        .expect("minified file");
        let context = crate::test_support::test_tool_context();
        let grep = GrepTool::new(workspace, policy, unsandboxed());

        // Act
        let result = grep.execute(json!({"pattern": "needle"}), &context).await;

        // Assert
        assert!(!result.is_error, "{}", result.content);
        assert!(!result.content.contains("No matches found"));
        assert!(result.content.contains("Search stopped early"));
    }

    #[tokio::test]
    async fn grep_keeps_matches_and_warns_when_another_file_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;

        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (policy, workspace) = test_policy(dir.path());
        std::fs::write(workspace.join("open.txt"), "needle-open\n").expect("open file");
        let locked = workspace.join("locked.txt");
        std::fs::write(&locked, "needle-locked\n").expect("locked file");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
            .expect("permissions");
        let context = crate::test_support::test_tool_context();
        let grep = GrepTool::new(workspace, policy, unsandboxed());

        // Act
        let partial = grep.execute(json!({"pattern": "needle"}), &context).await;
        let failed = grep.execute(json!({"pattern": "absent"}), &context).await;

        // Assert
        assert!(!partial.is_error, "{}", partial.content);
        assert!(partial.content.contains("open.txt:1:needle-open"));
        assert!(
            partial.content.contains("some paths could not be searched")
                && partial.content.contains("locked.txt"),
            "{}",
            partial.content
        );
        assert_eq!(failed.error_kind, Some(ToolErrorKind::ExitNonZero));
    }

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        command
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn search_timeout_kills_the_process_group() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("descendant.pid");
        let command = shell(&format!(
            "sleep 60 & echo $! > '{0}.tmp'; mv '{0}.tmp' '{0}'; wait",
            pid_file.display()
        ));
        let cap = ReadCap { lines: 1, bytes: 1 };
        let descendant = async {
            while !pid_file.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // The child is running, so its deadline can pass without waiting.
            tokio::time::pause();
            let pid = std::fs::read_to_string(&pid_file).expect("pid");
            pid.trim().parse::<u32>().expect("numeric pid")
        };

        // Act
        let (result, descendant) = tokio::join!(run_search(command, "Find", "fd", cap), descendant);
        tokio::time::resume();

        // Assert
        let error = result.err().expect("timeout");
        assert_eq!(error.error_kind, Some(ToolErrorKind::Timeout));
        assert!(
            error.content.starts_with("Find timed out after"),
            "{}",
            error.content
        );
        timeout(Duration::from_secs(2), async {
            while crate::test_support::process_running(descendant) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("descendants must not outlive the search");
    }

    #[tokio::test]
    async fn search_stops_a_program_that_never_stops_printing() {
        // Arrange
        let cap = ReadCap {
            lines: 5,
            bytes: usize::MAX,
        };

        // Act
        let result = timeout(
            Duration::from_secs(10),
            run_search(shell("yes result.txt"), "Find", "fd", cap),
        )
        .await
        .expect("endless output must not block the search");

        // Assert
        let run = result.expect("partial output");
        assert!(run.stdout.exceeded);
        assert!(run.stdout.bytes.starts_with(b"result.txt\n"));
    }

    #[tokio::test]
    async fn find_returns_every_result_below_a_long_search_directory() {
        // Arrange: the absolute paths exceed the read cap, the results do not.
        let dir = tempfile::tempdir().expect("tempdir");
        let (policy, workspace) = test_policy(dir.path());
        let deep = workspace.join("d".repeat(200)).join("e".repeat(200));
        std::fs::create_dir_all(&deep).expect("deep dir");
        let count = SEARCH_READ_MAX_BYTES / 400 + 1;
        for index in 0..count {
            std::fs::write(deep.join(index.to_string()), "").expect("file");
        }
        let find = FindTool::new(workspace, policy, unsandboxed());

        // Act
        let result = find
            .execute(
                json!({"pattern": "*", "path": deep}),
                &crate::test_support::test_tool_context(),
            )
            .await;

        // Assert
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(result.content.lines().count(), count);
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
