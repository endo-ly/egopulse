//! ファイルパスのセキュリティガード。
//!
//! 機密情報を含むパス（.ssh, .aws, .env など）へのアクセスをブロックする。

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use egopulse_core::conversation::ConversationScope;

use super::checked_path::CheckedPath;
use super::{GUARD_POLICY_NOTE, ToolExecutionContext};

const BLOCKED_DIRS: &[&str] = &[".ssh", ".aws", ".gnupg", ".kube"];

const BLOCKED_SUBPATHS: &[&[&str]] = &[&[".config", "gcloud"]];

const BLOCKED_FILE_NAMES: &[&str] = &[
    "auth.json",
    "credentials",
    "credentials.json",
    "token.json",
    "secrets.yaml",
    "secrets.json",
    "id_rsa",
    "id_rsa.pub",
    "id_ed25519",
    "id_ed25519.pub",
    "id_ecdsa",
    "id_ecdsa.pub",
    "id_dsa",
    "id_dsa.pub",
    ".netrc",
    ".npmrc",
];

const BLOCKED_ABSOLUTE: &[&str] = &[
    "/etc/shadow",
    "/etc/gshadow",
    "/etc/sudoers",
    "/proc/self/environ",
    "/proc/self/mem",
    "/proc/self/maps",
    "/proc/self/cmdline",
    "/proc/self/status",
    "/proc/self/mountinfo",
];

pub(crate) fn blocked_ripgrep_exclude_globs() -> Vec<String> {
    let mut globs = Vec::with_capacity(
        BLOCKED_DIRS.len() * 2 + BLOCKED_FILE_NAMES.len() * 2 + BLOCKED_SUBPATHS.len() * 2 + 2,
    );

    for dir in BLOCKED_DIRS {
        globs.push(format!("!{dir}/**"));
        globs.push(format!("!**/{dir}/**"));
    }
    globs.push("!.env*".to_string());
    globs.push("!**/.env*".to_string());

    for file in BLOCKED_FILE_NAMES {
        globs.push(format!("!{file}"));
        globs.push(format!("!**/{file}"));
    }
    for subpath in BLOCKED_SUBPATHS {
        let joined = subpath.join("/");
        globs.push(format!("!{joined}/**"));
        globs.push(format!("!**/{joined}/**"));
    }

    globs
}

pub(crate) fn blocked_fd_exclude_patterns() -> Vec<String> {
    let mut patterns = Vec::with_capacity(
        BLOCKED_DIRS.len() * 4 + BLOCKED_FILE_NAMES.len() * 2 + BLOCKED_SUBPATHS.len() * 4 + 2,
    );

    for dir in BLOCKED_DIRS {
        patterns.push((*dir).to_string());
        patterns.push(format!("**/{dir}"));
        patterns.push(format!("{dir}/**"));
        patterns.push(format!("**/{dir}/**"));
    }
    patterns.push(".env*".to_string());
    patterns.push("**/.env*".to_string());

    for file in BLOCKED_FILE_NAMES {
        patterns.push((*file).to_string());
        patterns.push(format!("**/{file}"));
    }
    for subpath in BLOCKED_SUBPATHS {
        let joined = subpath.join("/");
        patterns.push(joined.clone());
        patterns.push(format!("**/{joined}"));
        patterns.push(format!("{joined}/**"));
        patterns.push(format!("**/{joined}/**"));
    }

    patterns
}

/// ランタイムの隔離境界。構築時にパスを正規化して保持する。
#[derive(Debug, Clone)]
pub struct RuntimePathPolicy {
    runtime_dir: PathBuf,
    agents_dir: PathBuf,
    workspace_dir: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathAccessMode {
    Read,
    Write,
}

impl RuntimePathPolicy {
    /// Creates a policy for the runtime, agents, and workspace directories.
    pub fn new(runtime_dir: PathBuf, agents_dir: PathBuf, workspace_dir: PathBuf) -> Self {
        Self {
            runtime_dir: canonicalize_with_nonexistent_tail(&runtime_dir),
            agents_dir: canonicalize_with_nonexistent_tail(&agents_dir),
            workspace_dir: canonicalize_with_nonexistent_tail(&workspace_dir),
        }
    }

    /// ランタイムの隔離境界を適用してパスを検査する。ファイル操作は、返した
    /// [`CheckedPath`] を通して行う。
    pub(crate) fn check(
        &self,
        resolved_path: &Path,
        context: &ToolExecutionContext,
        mode: PathAccessMode,
    ) -> Result<CheckedPath, String> {
        let normalized = check_static_path(resolved_path, Some(&self.workspace_dir))?;

        if normalized.starts_with(&self.runtime_dir) {
            return Err(access_denied(
                resolved_path,
                "is inside the runtime directory and cannot be accessed",
            ));
        }

        let Ok(relative) = normalized.strip_prefix(&self.agents_dir) else {
            return Ok(CheckedPath::new(normalized));
        };
        let Some(Component::Normal(owner)) = relative.components().next() else {
            return Err(access_denied(
                resolved_path,
                "is the agents directory and cannot be accessed directly",
            ));
        };
        if owner != OsStr::new(&context.agent_id) {
            return Err(access_denied(
                resolved_path,
                "belongs to another agent and cannot be accessed",
            ));
        }
        let inside_agent = relative
            .strip_prefix(Path::new(owner))
            .unwrap_or_else(|_| Path::new(""));
        if mode == PathAccessMode::Write && inside_agent.starts_with("memory") {
            return Err(access_denied(
                resolved_path,
                "is protected agent memory and cannot be modified",
            ));
        }
        if mode == PathAccessMode::Write && inside_agent.starts_with("voice") {
            return Err(access_denied(
                resolved_path,
                "is a protected voice file and cannot be modified",
            ));
        }
        if mode == PathAccessMode::Write && inside_agent == Path::new("PULSE.yaml") {
            return Err(access_denied(
                resolved_path,
                "must be edited through the pulse tool",
            ));
        }
        if context.scope == ConversationScope::Normal && inside_agent == Path::new("SECRET.md") {
            return Err(access_denied(
                resolved_path,
                "is a secret file and cannot be accessed in normal conversations",
            ));
        }
        Ok(CheckedPath::new(normalized))
    }

    /// 検索ルート配下の保護対象を、検索ルート起点の除外パターン（`/runtime` 形式）で返す。
    pub(crate) fn search_exclude_patterns(
        &self,
        search_root: &Path,
        context: &ToolExecutionContext,
    ) -> Vec<String> {
        let root = canonicalize_with_nonexistent_tail(search_root);
        let mut protected = vec![self.runtime_dir.clone(), self.agents_dir.clone()];
        if context.scope == ConversationScope::Normal {
            protected.push(self.agents_dir.join(&context.agent_id).join("SECRET.md"));
        }
        protected
            .iter()
            .filter_map(|path| path.strip_prefix(&root).ok())
            .filter(|relative| !relative.as_os_str().is_empty())
            .map(|relative| format!("/{}", escape_glob_literal(&relative.to_string_lossy())))
            .collect()
    }

    /// 正規化済みパスが検索時に枝刈りすべき保護ディレクトリか判定する。
    pub(crate) fn is_protected_search_dir(&self, path: &Path) -> bool {
        path == self.runtime_dir || path == self.agents_dir
    }
}

fn access_denied(path: &Path, detail: &str) -> String {
    format!(
        "Access denied: '{}' {detail}.{GUARD_POLICY_NOTE}",
        path.display()
    )
}

fn check_static_path(path: &Path, workspace_dir: Option<&Path>) -> Result<PathBuf, String> {
    validate_symlink_safety(path, workspace_dir)?;
    let normalized = canonicalize_with_nonexistent_tail(path);
    if normalized != path {
        validate_symlink_safety(&normalized, workspace_dir)?;
    }
    if is_blocked(path, &normalized) {
        return Err(access_denied(
            path,
            "is a sensitive path and cannot be accessed",
        ));
    }
    Ok(normalized)
}

fn canonicalize_with_nonexistent_tail(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    for ancestor in absolute.ancestors() {
        if let Ok(canonical) = std::fs::canonicalize(ancestor) {
            let tail = absolute
                .strip_prefix(ancestor)
                .unwrap_or_else(|_| Path::new(""));
            return normalize_path(&canonical.join(tail));
        }
    }
    normalize_path(&absolute)
}

fn escape_glob_literal(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '\\' | '*' | '?' | '[' | ']' | '{' | '}' | '!') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

/// コマンド文字列内に含まれるパス参照がブロック対象か検査する。
/// `cat /home/user/.ssh/id_rsa` や `cat .env` などを検知する。
pub(crate) fn check_command_paths(command: &str) -> Result<(), String> {
    let normalized_command = normalize_command_path_like(command);
    for blocked in BLOCKED_ABSOLUTE {
        if contains_path_reference(&normalized_command, blocked) {
            return Err(format!(
                "Access denied: command references blocked path '{blocked}'.{GUARD_POLICY_NOTE}"
            ));
        }
    }
    check_proc_access(&normalized_command)?;
    check_blocked_files_in_command(&normalized_command)?;
    check_blocked_dirs_in_command(&normalized_command)?;
    check_blocked_subpaths_in_command(&normalized_command)?;
    Ok(())
}

fn check_blocked_files_in_command(command: &str) -> Result<(), String> {
    for token in command_word_tokens(command) {
        for component in token.split('/') {
            if component.is_empty() {
                continue;
            }
            if is_blocked_filename(component) {
                return Err(format!(
                    "Access denied: command references blocked file '{component}'. \
                     Sensitive files cannot be accessed through shell commands.{GUARD_POLICY_NOTE}"
                ));
            }
        }
    }
    Ok(())
}

fn check_blocked_dirs_in_command(lower: &str) -> Result<(), String> {
    for blocked in BLOCKED_DIRS {
        if contains_path_component(lower, blocked) {
            return Err(format!(
                "Access denied: command references blocked directory '{blocked}'.{GUARD_POLICY_NOTE}"
            ));
        }
    }
    Ok(())
}

fn check_blocked_subpaths_in_command(lower: &str) -> Result<(), String> {
    for blocked in BLOCKED_SUBPATHS {
        let subpath = blocked.join("/");
        if contains_path_reference(lower, &subpath) {
            return Err(format!(
                "Access denied: command references blocked path segment '{subpath}'.{GUARD_POLICY_NOTE}"
            ));
        }
    }
    Ok(())
}

fn contains_path_component(lower: &str, component: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut start = 0usize;
    while let Some(offset) = lower[start..].find(component) {
        let abs = start + offset;
        let end = abs + component.len();
        let preceded = if abs == 0 {
            true
        } else {
            is_path_prefix_boundary(bytes[abs - 1])
        };
        let followed = end >= bytes.len() || is_path_suffix_boundary(bytes[end]);
        if preceded && followed {
            return true;
        }
        start = abs + 1;
        if start >= lower.len() {
            break;
        }
    }
    false
}

fn contains_path_reference(lower: &str, needle: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut start = 0usize;
    while let Some(offset) = lower[start..].find(needle) {
        let abs = start + offset;
        let end = abs + needle.len();
        let preceded = abs == 0 || is_path_prefix_boundary(bytes[abs - 1]);
        let followed = end >= bytes.len() || is_path_suffix_boundary(bytes[end]);
        if preceded && followed {
            return true;
        }
        start = abs + 1;
        if start >= lower.len() {
            break;
        }
    }
    false
}

fn is_path_prefix_boundary(byte: u8) -> bool {
    matches!(
        byte,
        b'/' | b'\\'
            | b' '
            | b'\t'
            | b'\n'
            | b'\''
            | b'"'
            | b'`'
            | b';'
            | b'|'
            | b'&'
            | b'('
            | b')'
            | b'<'
            | b'>'
            | b'='
            | b':'
            | b','
    )
}

fn is_path_suffix_boundary(byte: u8) -> bool {
    if is_path_prefix_boundary(byte) {
        return true;
    }
    !matches!(
        byte,
        b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' | b'.' | b'/'
    )
}

/// `/proc/self/*` `/proc/<pid>/*` へのアクセスを包括的にブロックする。
fn check_proc_access(lower: &str) -> Result<(), String> {
    let mut start = 0usize;
    while let Some(offset) = lower[start..].find("/proc/") {
        let abs = start + offset;
        let after = &lower[abs + "/proc/".len()..];
        let segment = after.split('/').next().unwrap_or("");
        if matches!(segment, "self" | "thread-self")
            || (!segment.is_empty() && segment.chars().all(|c| c.is_ascii_digit()))
        {
            return Err(format!(
                "Access denied: command references /proc/*/..., which exposes process internals.{GUARD_POLICY_NOTE}"
            ));
        }
        start = abs + 1;
        if start >= lower.len() {
            break;
        }
    }
    Ok(())
}

fn normalize_command_path_like(command: &str) -> String {
    let mut normalized = String::with_capacity(command.len());
    let mut token = String::new();

    let flush = |token: &mut String, normalized: &mut String| {
        if token.is_empty() {
            return;
        }
        normalized.push_str(&normalize_path_token(token));
        token.clear();
    };

    for ch in command.chars() {
        let mapped = match ch {
            '\\' => '/',
            _ => ch.to_ascii_lowercase(),
        };
        if is_command_path_delimiter(mapped) {
            flush(&mut token, &mut normalized);
            normalized.push(mapped);
        } else {
            token.push(mapped);
        }
    }
    flush(&mut token, &mut normalized);
    normalized
}

fn is_command_path_delimiter(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            ';' | '|' | '&' | '(' | ')' | '\'' | '"' | '`' | ',' | '=' | ':'
        )
}

/// `/` 区切りトークンの `.` と `..` を字句的に解決する。
fn normalize_path_token(token: &str) -> String {
    if !token.contains('/') {
        return token.to_string();
    }
    let absolute = token.starts_with('/');
    let trailing_slash = token.len() > 1 && token.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for segment in token.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let mut normalized = String::new();
    if absolute {
        normalized.push('/');
    }
    normalized.push_str(&parts.join("/"));
    if trailing_slash && !normalized.ends_with('/') {
        normalized.push('/');
    }
    if normalized.is_empty() {
        normalized.push('.');
    }
    normalized
}

fn command_word_tokens(command: &str) -> Vec<&str> {
    command
        .split(|ch: char| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    ';' | '|' | '&' | '(' | ')' | '\'' | '"' | '`' | ',' | '=' | ':'
                )
        })
        .filter(|token| !token.is_empty())
        .collect()
}

fn is_blocked_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with(".env") {
        return true;
    }
    BLOCKED_FILE_NAMES.contains(&lower.as_str())
}

/// `resolved` は `path` の正規化結果。
fn is_blocked(path: &Path, resolved: &Path) -> bool {
    let original_str = path.to_string_lossy();
    let resolved_str = resolved.to_string_lossy();
    for blocked in BLOCKED_ABSOLUTE {
        if original_str == *blocked || resolved_str == *blocked {
            return true;
        }
    }

    if is_proc_path(&original_str) || is_proc_path(&resolved_str) {
        return true;
    }

    let components: Vec<String> = resolved
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_string()),
            _ => None,
        })
        .collect();

    for component in &components {
        if BLOCKED_DIRS.contains(&component.as_str()) {
            return true;
        }
        if is_blocked_filename(component) {
            return true;
        }
    }

    for subpath in BLOCKED_SUBPATHS {
        if subpath.len() <= components.len() {
            for window in components.windows(subpath.len()) {
                let matches = window
                    .iter()
                    .zip(subpath.iter())
                    .all(|(a, b)| a.as_str() == *b);
                if matches {
                    return true;
                }
            }
        }
    }

    false
}

fn is_proc_path(path: &str) -> bool {
    if let Some(after) = path.strip_prefix("/proc/") {
        let segment = after.split('/').next().unwrap_or("");
        matches!(segment, "self" | "thread-self")
            || (!segment.is_empty() && segment.chars().all(|c| c.is_ascii_digit()))
    } else {
        false
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut parts: Vec<Component> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(parts.last(), Some(Component::Normal(_))) {
                    parts.pop();
                } else if matches!(parts.last(), Some(Component::RootDir)) {
                } else {
                    parts.push(component);
                }
            }
            _ => parts.push(component),
        }
    }
    parts.iter().collect()
}

fn validate_symlink_safety(path: &Path, workspace_dir: Option<&Path>) -> Result<(), String> {
    let mut cur = PathBuf::new();
    // Set while `cur` is still on the way down to the workspace, where symlinks
    // belong to the OS or the operator rather than to the agent.
    let mut approaching = workspace_dir;
    for component in path.components() {
        match component {
            Component::RootDir => cur.push(Path::new("/")),
            Component::Prefix(prefix) => cur.push(prefix.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => match cur.components().next_back() {
                Some(Component::Normal(_)) => {
                    cur.pop();
                }
                Some(Component::RootDir) => {}
                _ => cur.push(component.as_os_str()),
            },
            Component::Normal(part) => {
                cur.push(part);
                if let Some(workspace) = approaching {
                    if std::fs::canonicalize(&cur)
                        .is_ok_and(|canonical| workspace.starts_with(canonical))
                    {
                        continue;
                    }
                    approaching = None;
                }
                let meta = match std::fs::symlink_metadata(&cur) {
                    Ok(meta) => meta,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(format!(
                            "failed to inspect path component '{}': {error}",
                            cur.display()
                        ));
                    }
                };
                if meta.file_type().is_symlink() {
                    if cur == Path::new("/tmp") || cur == Path::new("/var") {
                        continue;
                    }
                    return Err(format!("symlink component detected at '{}'", cur.display()));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path_is_blocked(path: &str) -> bool {
        let path = Path::new(path);
        is_blocked(path, &canonicalize_with_nonexistent_tail(path))
    }

    #[test]
    fn blocked_path_matrix_covers_sensitive_locations_and_traversal() {
        let blocked = [
            "/home/user/.ssh/id_rsa",
            "/home/user/.ssh/config",
            "/home/user/.aws/credentials",
            "/home/user/.gnupg/private-keys-v1.d",
            "/home/user/.kube/config",
            "/home/user/.config/gcloud/credentials.db",
            "/project/.env",
            "/project/.env.local",
            "/project/.env.production",
            "/project/.env.development",
            "/project/.env.test",
            "/project/.env.staging",
            "/project/.envrc",
            "/project/credentials.json",
            "/project/token.json",
            "/project/secrets.yaml",
            "/project/secrets.json",
            "/home/user/.codex/auth.json",
            "/root/.codex/auth.json",
            "/project/auth.json",
            "/home/user/id_rsa",
            "/home/user/id_ed25519",
            "/proc/self/environ",
            "/proc/self/mem",
            "/proc/self/maps",
            "/proc/self/cmdline",
            "/proc/self/fd/3",
            "/proc/thread-self/environ",
            "/proc/thread-self/mem",
            "/proc/1/environ",
            "/proc/123/mem",
            "/tmp/../etc/shadow",
            "/home/user/project/../../.ssh/id_rsa",
        ];

        for path in blocked {
            assert!(path_is_blocked(path), "should block: {path}");
        }
    }

    #[test]
    fn allowed_path_matrix_avoids_proc_and_file_false_positives() {
        let allowed = [
            "/proc/cpuinfo",
            "/proc/meminfo",
            "/proc/",
            "/home/user/project/main.rs",
            "/tmp/test.txt",
            "src/config.rs",
        ];

        for path in allowed {
            assert!(!path_is_blocked(path), "should allow: {path}");
        }
    }

    #[test]
    fn check_static_path_returns_error_for_blocked() {
        let result = check_static_path(Path::new("/home/user/.ssh/id_rsa"), None);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Access denied"));
    }

    #[test]
    fn command_path_guard_preserves_blocked_and_allowed_boundaries() {
        let cases = [
            ("find ~/.ssh -type f -exec cat {} +", false),
            ("tar czf - /home/user/.aws", false),
            ("tar czf - ~/.config/gcloud", false),
            ("cat /home/user/.config/gcloud/credentials.db", false),
            ("cat .env.test", false),
            ("cat ./config/.env.staging", false),
            ("cat .envrc", false),
            ("cat /etc//shadow", false),
            ("cat /proc//self/environ", false),
            ("cat /proc/thread-self/environ", false),
            ("cat /proc/../proc/self/environ", false),
            ("cat /etc/../proc/thread-self/mem", false),
            ("cat /proc/self/../thread-self/environ", false),
            ("cat /home/user/.ssh/../.ssh/id_rsa", false),
            ("cat ~/.config/gcloud/../gcloud/credentials.db", false),
            ("cat /proc/", true),
            ("cat /etc/shadow.bak", true),
            ("echo credentials-json", true),
        ];

        for (command, allowed) in cases {
            assert_eq!(
                check_command_paths(command).is_ok(),
                allowed,
                "command: {command}"
            );
        }
    }

    #[test]
    fn command_path_guard_checks_escaped_quotes_and_command_substitutions() {
        // The escaped quote keeps the argument quoted, so `#` is data and the
        // command substitution still executes.
        let command = r#"printf '%s\n' "safe\" # $(cat ~/.ssh/id_rsa)" ; echo done"#;

        assert!(
            check_command_paths(command).is_err(),
            "the command substitution still references a blocked path"
        );
    }

    #[test]
    fn search_exclude_patterns_include_sensitive_targets() {
        let globs = blocked_ripgrep_exclude_globs();
        assert!(globs.iter().any(|g| g == "!**/.ssh/**"));
        assert!(globs.iter().any(|g| g == "!**/.env*"));
        assert!(globs.iter().any(|g| g == "!**/.config/gcloud/**"));

        let patterns = blocked_fd_exclude_patterns();
        assert!(patterns.iter().any(|p| p == ".ssh"));
        assert!(patterns.iter().any(|p| p == "**/.env*"));
        assert!(patterns.iter().any(|p| p == "**/.config/gcloud/**"));
    }

    fn new_policy(root: &Path) -> RuntimePathPolicy {
        RuntimePathPolicy::new(
            root.join("runtime"),
            root.join("agents"),
            root.join("workspace"),
        )
    }

    #[test]
    fn policy_enforces_runtime_agent_and_protected_file_boundaries() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let policy = new_policy(root);
        let cases = [
            (
                "runtime dir",
                root.join("runtime"),
                ConversationScope::Normal,
                PathAccessMode::Read,
                false,
            ),
            (
                "runtime db write",
                root.join("runtime/egopulse.db"),
                ConversationScope::Normal,
                PathAccessMode::Write,
                false,
            ),
            (
                "agents dir",
                root.join("agents"),
                ConversationScope::Normal,
                PathAccessMode::Read,
                false,
            ),
            (
                "other agent soul read",
                root.join("agents/other/SOUL.md"),
                ConversationScope::Normal,
                PathAccessMode::Read,
                false,
            ),
            (
                "other agent memory write",
                root.join("agents/other/memory/episodic.md"),
                ConversationScope::Normal,
                PathAccessMode::Write,
                false,
            ),
            (
                "own memory read",
                root.join("agents/default/memory/episodic.md"),
                ConversationScope::Normal,
                PathAccessMode::Read,
                true,
            ),
            (
                "own memory write",
                root.join("agents/default/memory/episodic.md"),
                ConversationScope::Normal,
                PathAccessMode::Write,
                false,
            ),
            (
                "own pulse read",
                root.join("agents/default/PULSE.yaml"),
                ConversationScope::Normal,
                PathAccessMode::Read,
                true,
            ),
            (
                "own pulse write",
                root.join("agents/default/PULSE.yaml"),
                ConversationScope::Normal,
                PathAccessMode::Write,
                false,
            ),
            (
                "secret file normal read",
                root.join("agents/default/SECRET.md"),
                ConversationScope::Normal,
                PathAccessMode::Read,
                false,
            ),
            (
                "secret file normal write",
                root.join("agents/default/SECRET.md"),
                ConversationScope::Normal,
                PathAccessMode::Write,
                false,
            ),
            (
                "secret file secret read",
                root.join("agents/default/SECRET.md"),
                ConversationScope::Secret,
                PathAccessMode::Read,
                true,
            ),
            (
                "secret file secret write",
                root.join("agents/default/SECRET.md"),
                ConversationScope::Secret,
                PathAccessMode::Write,
                true,
            ),
            (
                "own voice read",
                root.join("agents/default/voice/lyre.gguf"),
                ConversationScope::Normal,
                PathAccessMode::Read,
                true,
            ),
            (
                "own voice write",
                root.join("agents/default/voice"),
                ConversationScope::Normal,
                PathAccessMode::Write,
                false,
            ),
            (
                "own voice nested write",
                root.join("agents/default/voice/sub/lyre.gguf"),
                ConversationScope::Normal,
                PathAccessMode::Write,
                false,
            ),
            (
                "own voice-like prefix write",
                root.join("agents/default/voice-notes.txt"),
                ConversationScope::Normal,
                PathAccessMode::Write,
                true,
            ),
            (
                "own soul write",
                root.join("agents/default/SOUL.md"),
                ConversationScope::Normal,
                PathAccessMode::Write,
                true,
            ),
            (
                "workspace nested runtime",
                root.join("workspace/my-app/runtime/out.txt"),
                ConversationScope::Normal,
                PathAccessMode::Write,
                true,
            ),
        ];

        let mut context = crate::test_support::test_tool_context();

        // Act
        let mut results = Vec::new();
        for (label, path, scope, mode, allowed) in cases {
            context.scope = scope;
            let result = policy.check(&path, &context, mode);
            results.push((label, result, allowed));
        }

        // Assert
        for (label, result, allowed) in results {
            assert_eq!(result.is_ok(), allowed, "{label}: {result:?}");
            if let Err(error) = result {
                assert!(error.contains("Access denied"), "{label}: {error}");
                assert!(error.contains(GUARD_POLICY_NOTE), "{label}: {error}");
            }
        }
    }

    #[test]
    fn policy_handles_symlinked_parent_and_nonexistent_tail_bypass() {
        use std::os::unix::fs::symlink;

        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let real_root = dir.path().join("deep/real");
        std::fs::create_dir_all(real_root.join("workspace")).expect("workspace");
        std::fs::create_dir_all(real_root.join("runtime")).expect("runtime");
        std::fs::create_dir_all(real_root.join("agents")).expect("agents");
        std::fs::write(real_root.join("workspace/notes.txt"), "ok").expect("note");
        let link_root = dir.path().join("link");
        symlink(&real_root, &link_root).expect("symlink");
        let policy = RuntimePathPolicy::new(
            link_root.join("runtime"),
            link_root.join("agents"),
            link_root.join("workspace"),
        );
        let context = crate::test_support::test_tool_context();

        // Act
        let allowed = policy.check(
            &link_root.join("workspace/notes.txt"),
            &context,
            PathAccessMode::Read,
        );
        let relative_bypass = policy.check(
            &link_root.join("workspace/../runtime/new.db"),
            &context,
            PathAccessMode::Write,
        );
        let symlink_parent_dotdot_bypass = policy.check(
            &dir.path().join("link/../real/runtime/new.db"),
            &context,
            PathAccessMode::Write,
        );

        // Assert
        assert!(allowed.is_ok(), "{allowed:?}");
        let error = relative_bypass.expect_err("protected nonexistent tail must be denied");
        assert!(error.contains("runtime directory"), "{error}");
        let error = symlink_parent_dotdot_bypass
            .expect_err("symlinked parent plus dotdot with nonexistent tail must be denied");
        assert!(error.contains("runtime directory"), "{error}");
    }

    #[test]
    fn policy_rejects_symlink_targets_behind_nonexistent_traversal() {
        use std::os::unix::fs::symlink;

        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(root.join("runtime")).expect("runtime");
        std::fs::create_dir_all(root.join("agents/other")).expect("other agent");
        symlink(root.join("runtime"), workspace.join("runtime-link")).expect("runtime link");
        symlink(root.join("agents/other"), workspace.join("other-link")).expect("other link");
        symlink(
            root.join("runtime/broken-target.db"),
            workspace.join("broken-link"),
        )
        .expect("broken link");
        let policy = new_policy(root);
        let context = crate::test_support::test_tool_context();
        let targets = [
            (
                "runtime link",
                workspace.join("nope/../runtime-link/new.db"),
            ),
            (
                "other agent link",
                workspace.join("nope/../other-link/new.db"),
            ),
            ("broken link", workspace.join("nope/../broken-link")),
        ];

        // Act
        let results: Vec<_> = targets
            .into_iter()
            .map(|(label, path)| {
                let result = policy.check(&path, &context, PathAccessMode::Write);
                (label, result)
            })
            .collect();

        // Assert
        for (label, result) in results {
            let error = result.expect_err(label);
            assert!(
                error.contains("symlink component detected"),
                "{label}: {error}"
            );
        }
    }

    #[test]
    fn search_excludes_only_protected_directories_below_search_root() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state_root = dir.path().join("state");
        std::fs::create_dir_all(state_root.join("workspace")).expect("workspace");
        let policy = new_policy(&state_root);

        let context = crate::test_support::test_tool_context();

        // Act
        let from_parent = policy.search_exclude_patterns(dir.path(), &context);
        let from_state_root = policy.search_exclude_patterns(&state_root, &context);
        let from_workspace =
            policy.search_exclude_patterns(&state_root.join("workspace"), &context);

        // Assert
        assert!(
            from_parent.contains(&"/state/runtime".to_string()),
            "{from_parent:?}"
        );
        assert!(
            from_parent.contains(&"/state/agents".to_string()),
            "{from_parent:?}"
        );
        assert!(
            from_state_root.contains(&"/runtime".to_string()),
            "{from_state_root:?}"
        );
        assert!(
            from_state_root.contains(&"/agents".to_string()),
            "{from_state_root:?}"
        );
        assert!(from_workspace.is_empty(), "{from_workspace:?}");
    }

    #[test]
    fn search_excludes_secret_md_only_in_normal_scope_and_resolves_symlink_roots() {
        use std::os::unix::fs::symlink;

        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state_root = dir.path().join("state");
        let agent_dir = state_root.join("agents/default");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        let policy = new_policy(&state_root);
        let link_root = dir.path().join("link");
        symlink(&state_root, &link_root).expect("symlink");
        let context = crate::test_support::test_tool_context();
        let mut secret_context = context.clone();
        secret_context.scope = ConversationScope::Secret;

        // Act
        let normal = policy.search_exclude_patterns(&agent_dir, &context);
        let secret = policy.search_exclude_patterns(&agent_dir, &secret_context);
        let via_link = policy.search_exclude_patterns(&link_root, &context);

        // Assert
        assert_eq!(normal, vec!["/SECRET.md".to_string()]);
        assert!(secret.is_empty(), "{secret:?}");
        assert!(via_link.contains(&"/runtime".to_string()), "{via_link:?}");
        assert!(via_link.contains(&"/agents".to_string()), "{via_link:?}");
    }
}
