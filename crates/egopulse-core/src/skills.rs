//! スキルの発見・読み込み・カタログ生成。
//!
//! ワークスペース配下の `SKILL.md` を再帰的に走査し、frontmatter から
//! メタデータを抽出して利用可能スキルとして登録する。プロンプト予算に収まる
//! カタログの出力も行う。

use crate::error::ClassifiedError;
use crate::util::fs::read_to_string_bounded;
use crate::util::text::truncate_by_chars;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// Parsed skill metadata extracted from a SKILL.md frontmatter block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillMetadata {
    pub name: String,
    pub description: String,
    pub dir_path: PathBuf,
    pub platforms: Vec<String>,
    pub deps: Vec<String>,
    pub required_env: Vec<String>,
}

#[derive(Debug, Deserialize, Default)]
struct SkillFrontmatter {
    name: Option<String>,
    #[serde(default)]
    description: String,
    #[serde(default)]
    platforms: Vec<String>,
    #[serde(default)]
    deps: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    required_env: Vec<String>,
}

fn deserialize_string_or_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de;
    struct StringOrVec;

    impl<'de> de::Visitor<'de> for StringOrVec {
        type Value = Vec<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a string or a sequence of strings")
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            let trimmed = v.trim().to_string();
            if trimmed.is_empty() {
                Ok(vec![])
            } else {
                Ok(vec![trimmed])
            }
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
            Deserialize::deserialize(de::value::SeqAccessDeserializer::new(seq))
        }
    }

    deserializer.deserialize_any(StringOrVec)
}

/// A fully loaded skill with both metadata and the instruction body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSkill {
    pub metadata: SkillMetadata,
    pub instructions: String,
}

/// Discovers, validates, and loads skills from the workspace skill directories.
#[derive(Debug, Clone)]
pub struct SkillManager {
    user_skills_dir: PathBuf,
    builtin_skills_dir: PathBuf,
}

/// Character budget of the skills catalog. Skill names are always listed, so
/// only descriptions are dropped to stay within it.
const MAX_SKILLS_CATALOG_CHARS: usize = 12_000;
const MAX_SKILL_DESCRIPTION_CHARS: usize = 240;

impl SkillManager {
    /// Create a manager scanning both user and built-in skill directories.
    pub fn from_dirs(
        user_skills_dir: impl Into<PathBuf>,
        builtin_skills_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            user_skills_dir: user_skills_dir.into(),
            builtin_skills_dir: builtin_skills_dir.into(),
        }
    }

    /// Scan the workspace for available skills, filtering by platform and dependency availability.
    pub fn discover_skills(&self) -> Vec<SkillMetadata> {
        let mut skills_by_name = BTreeMap::new();
        for candidate in self.discover_skill_dirs() {
            let skill_md = candidate.join("SKILL.md");
            let content = match read_to_string_bounded(&skill_md, MAX_SKILL_FILE_BYTES) {
                Ok(content) => content,
                Err(error) => {
                    tracing::warn!(
                        path = %skill_md.display(),
                        kind = ?error.kind(),
                        "skipping unreadable skill"
                    );
                    continue;
                }
            };
            let Some((meta, _body)) = parse_skill_md(&content, &candidate) else {
                continue;
            };
            if self.skill_is_available(&meta) {
                skills_by_name.entry(meta.name.clone()).or_insert(meta);
            }
        }

        skills_by_name.into_values().collect()
    }

    /// Load a skill by name. Returns an error listing available skills if not found.
    pub fn load_skill_checked(&self, name: &str) -> Result<LoadedSkill, String> {
        let mut available_names = Vec::new();

        for meta in self.discover_skills() {
            available_names.push(meta.name.clone());
            if meta.name != name {
                continue;
            }
            let skill_md = meta.dir_path.join("SKILL.md");
            let content = read_to_string_bounded(&skill_md, MAX_SKILL_FILE_BYTES)
                .map_err(|error| format!("failed to read skill '{name}': {error}"))?;
            let Some((_meta, body)) = parse_skill_md(&content, &meta.dir_path) else {
                return Err(format!("skill '{name}' exists but could not be parsed"));
            };
            return Ok(LoadedSkill {
                metadata: meta,
                instructions: body,
            });
        }

        if available_names.is_empty() {
            Err(format!(
                "Skill '{name}' not found. No skills are currently available."
            ))
        } else {
            Err(format!(
                "Skill '{name}' not found. Available skills: {}",
                available_names.join(", ")
            ))
        }
    }

    /// Returns the sorted, deduplicated union of all installed skills'
    /// `required_env` keys.
    ///
    /// Used as an allowlist for auto-hydration of environment variables
    /// into subprocess executions (e.g. `bash`), independent of whether
    /// `activate_skill` has been called in the current turn.
    pub fn all_required_env_keys(&self) -> Vec<String> {
        let mut keys = std::collections::BTreeSet::new();
        for skill in self.discover_skills() {
            for key in skill.required_env {
                let trimmed = key.trim().to_string();
                if !trimmed.is_empty() {
                    keys.insert(trimmed);
                }
            }
        }
        keys.into_iter().collect()
    }

    /// チャット表示用にプレーンテキストでスキル一覧を返す。
    pub fn list_skills_formatted(&self) -> String {
        let skills = self.discover_skills();
        if skills.is_empty() {
            return "No skills loaded.".to_string();
        }

        let mut out = String::from("Available skills:\n");
        for skill in &skills {
            out.push_str(&format!("- {} ({})\n", skill.name, skill.description));
        }
        out.pop();
        out
    }

    /// Build an XML-formatted skills catalog for injection into the system prompt.
    ///
    /// Every skill name is listed. Descriptions are added in name order while
    /// they fit in `MAX_SKILLS_CATALOG_CHARS`; a closing note reports how many
    /// were left out.
    pub fn build_skills_catalog(&self) -> String {
        const HEADER: &str = "<available_skills>\n";
        const FOOTER: &str = "</available_skills>";

        let mut skills = self.discover_skills();
        if skills.is_empty() {
            return String::new();
        }
        skills.sort_by_key(|skill| skill.name.to_ascii_lowercase());

        let omission_note = |omitted: usize| {
            format!(
                "- ({omitted} descriptions omitted for prompt budget; use activate_skill to load full instructions)\n"
            )
        };
        let required_chars = HEADER.len()
            + FOOTER.len()
            + omission_note(skills.len()).len()
            + skills
                .iter()
                .map(|skill| skill.name.chars().count() + "- \n".len())
                .sum::<usize>();
        let mut remaining_chars = MAX_SKILLS_CATALOG_CHARS.saturating_sub(required_chars);

        let mut omitted = 0usize;
        let mut out = String::from(HEADER);
        for skill in &skills {
            out.push_str("- ");
            out.push_str(&skill.name);
            if !skill.description.is_empty() {
                let description = format!(
                    ": {}",
                    truncate_by_chars(&skill.description, MAX_SKILL_DESCRIPTION_CHARS)
                );
                match remaining_chars.checked_sub(description.chars().count()) {
                    Some(rest) => {
                        remaining_chars = rest;
                        out.push_str(&description);
                    }
                    None => omitted += 1,
                }
            }
            out.push('\n');
        }
        if omitted > 0 {
            out.push_str(&omission_note(omitted));
        }
        out.push_str(FOOTER);
        out
    }

    /// Whether `skill` is installed in the built-in skills directory.
    pub fn is_builtin(&self, skill: &SkillMetadata) -> bool {
        skill.dir_path.starts_with(&self.builtin_skills_dir)
    }

    fn skill_is_available(&self, skill: &SkillMetadata) -> bool {
        platform_allowed(&skill.platforms) && missing_deps(&skill.deps).is_empty()
    }

    fn discover_skill_dirs(&self) -> Vec<PathBuf> {
        let mut candidates = Vec::new();

        // Highest priority: user skills (workspace/skills/*)
        collect_skill_dirs_direct_children(&self.user_skills_dir, &mut candidates);

        // Then recursively scan workspace for SKILL.md files.
        let Some(workspace_root) = self.user_skills_dir.parent() else {
            // Still scan builtin skills even when workspace has no parent
            if self.builtin_skills_dir != self.user_skills_dir {
                collect_skill_dirs_direct_children(&self.builtin_skills_dir, &mut candidates);
            }
            return candidates;
        };
        let Ok(user_skills_dir_canonical) = std::fs::canonicalize(&self.user_skills_dir) else {
            collect_skill_dirs_recursive(workspace_root, &self.user_skills_dir, &mut candidates);
            // Scan builtin skills even when user skills dir doesn't exist yet
            if self.builtin_skills_dir != self.user_skills_dir {
                collect_skill_dirs_direct_children(&self.builtin_skills_dir, &mut candidates);
            }
            return candidates;
        };

        collect_skill_dirs_recursive(workspace_root, &user_skills_dir_canonical, &mut candidates);

        // Built-in skills: state_root/skills/*
        if self.builtin_skills_dir != self.user_skills_dir {
            collect_skill_dirs_direct_children(&self.builtin_skills_dir, &mut candidates);
        }

        candidates
    }
}

fn collect_skill_dirs_direct_children(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if path.join("SKILL.md").is_file() {
            out.push(path);
        }
    }
}

fn collect_skill_dirs_recursive(
    root: &Path,
    prioritized_skills_dir: &Path,
    out: &mut Vec<PathBuf>,
) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };

    for entry in entries.flatten() {
        // `DirEntry::file_type` does not follow symlinks, so a linked directory
        // is skipped and a link cycle cannot recurse forever.
        if !entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
            continue;
        }
        let path = entry.path();
        if should_skip_directory(&path, prioritized_skills_dir) {
            continue;
        }
        if path.join("SKILL.md").is_file() {
            out.push(path.clone());
        }
        collect_skill_dirs_recursive(&path, prioritized_skills_dir, out);
    }
}

fn should_skip_directory(path: &Path, prioritized_skills_dir: &Path) -> bool {
    if path == prioritized_skills_dir {
        return true;
    }

    path.file_name()
        .and_then(|value| value.to_str())
        .is_some_and(is_excluded_dir_name)
}

/// Directories never scanned for skills or listed as skill files.
fn is_excluded_dir_name(name: &str) -> bool {
    matches!(
        name,
        ".git" | ".gradle" | "node_modules" | "target" | "build" | "dist"
    )
}

/// Upper bound on files listed for one skill directory.
const MAX_SKILL_FILES: usize = 200;
/// Upper bound on the size of a skill file served for reading.
const MAX_SKILL_FILE_BYTES: u64 = 256 * 1024;

/// A file bundled with a skill, relative to the skill directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillFile {
    pub path: String,
    pub bytes: u64,
}

/// Failure to read a bundled skill file.
#[derive(Debug, thiserror::Error)]
pub enum SkillFileError {
    /// Missing, not a regular file, or outside the skill directory.
    #[error("skill file not found")]
    NotFound,
    #[error("skill file exceeds {MAX_SKILL_FILE_BYTES} bytes")]
    TooLarge,
    #[error("skill file is not utf-8 text")]
    NotText,
    #[error("failed to read skill file: {0}")]
    Io(#[from] std::io::Error),
}

impl ClassifiedError for SkillFileError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::NotFound => "skill_file_not_found",
            Self::TooLarge => "skill_file_too_large",
            Self::NotText => "skill_file_not_text",
            Self::Io(_) => "skill_file_io_failed",
        }
    }
}

/// Lists the files bundled with the skill in `dir` (everything except its
/// `SKILL.md`), sorted by path. Hidden entries, excluded build directories,
/// and symlinks are skipped; at most `MAX_SKILL_FILES` entries are returned.
///
/// # Errors
///
/// Returns an I/O error when `dir` cannot be read.
pub fn list_skill_files(dir: &Path) -> std::io::Result<Vec<SkillFile>> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        for entry in std::fs::read_dir(&current)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with('.') {
                continue;
            }
            let file_type = entry.file_type()?;
            let path = entry.path();
            if file_type.is_dir() {
                if !is_excluded_dir_name(name) {
                    pending.push(path);
                }
            } else if file_type.is_file() && path != dir.join("SKILL.md") {
                let relative = path.strip_prefix(dir).unwrap_or(&path);
                files.push(SkillFile {
                    path: relative.to_string_lossy().replace('\\', "/"),
                    bytes: entry.metadata()?.len(),
                });
            }
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    if files.len() > MAX_SKILL_FILES {
        tracing::warn!(
            path = %dir.display(),
            total = files.len(),
            limit = MAX_SKILL_FILES,
            "skill file listing truncated"
        );
        files.truncate(MAX_SKILL_FILES);
    }
    Ok(files)
}

/// Whether a skill serves the file at `relative`: no hidden segment, and no
/// excluded build directory on the way down. [`list_skill_files`] applies this
/// same rule, so a file it does not list cannot be read either.
fn is_served_relative_path(relative: &Path) -> bool {
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let std::path::Component::Normal(name) = component else {
            return false;
        };
        let Some(name) = name.to_str() else {
            return false;
        };
        if name.starts_with('.') {
            return false;
        }
        // The last segment names the file itself, not a directory to walk.
        if components.peek().is_some() && is_excluded_dir_name(name) {
            return false;
        }
    }
    true
}

/// Reads a UTF-8 text file bundled with the skill in `dir`.
///
/// `relative` is resolved inside `dir`; paths that escape it (via `..`,
/// absolute paths, or symlinks) and paths the skill does not serve (hidden
/// files, excluded directories) are reported as [`SkillFileError::NotFound`].
///
/// # Errors
///
/// See [`SkillFileError`].
pub fn read_skill_file(dir: &Path, relative: &str) -> Result<String, SkillFileError> {
    let root = dir.canonicalize()?;
    let path = root
        .join(relative)
        .canonicalize()
        .map_err(|_| SkillFileError::NotFound)?;
    // Check the canonical path, so a symlink is judged by what it resolves to.
    let Ok(served) = path.strip_prefix(&root) else {
        return Err(SkillFileError::NotFound);
    };
    if !is_served_relative_path(served) || !path.is_file() {
        return Err(SkillFileError::NotFound);
    }
    read_to_string_bounded(&path, MAX_SKILL_FILE_BYTES).map_err(|error| match error.kind() {
        std::io::ErrorKind::FileTooLarge => SkillFileError::TooLarge,
        std::io::ErrorKind::InvalidData => SkillFileError::NotText,
        _ => SkillFileError::Io(error),
    })
}

fn parse_skill_md(content: &str, dir_path: &Path) -> Option<(SkillMetadata, String)> {
    let content = content.replace("\r\n", "\n");
    let trimmed = content.trim_start();
    let rest = trimmed.strip_prefix("---")?;
    let rest = rest.strip_prefix('\n')?;
    let end = rest.find("\n---")?;
    let frontmatter = &rest[..end];
    let body = rest[end + 4..].trim().to_string();
    let parsed: SkillFrontmatter = yaml_serde::from_str(frontmatter).ok()?;
    let name = parsed.name?.trim().to_string();
    if name.is_empty() {
        return None;
    }

    Some((
        SkillMetadata {
            name,
            description: parsed.description.trim().to_string(),
            dir_path: dir_path.to_path_buf(),
            platforms: parsed.platforms,
            deps: parsed.deps,
            required_env: parsed.required_env,
        },
        body,
    ))
}

fn current_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "unknown"
    }
}

fn normalize_platform(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "macos" | "osx" => "darwin".to_string(),
        other => other.to_string(),
    }
}

fn platform_allowed(platforms: &[String]) -> bool {
    if platforms.is_empty() {
        return true;
    }

    let current = current_platform();
    platforms.iter().any(|platform| {
        let normalized = normalize_platform(platform);
        normalized == "*" || normalized == "all" || normalized == current
    })
}

fn missing_deps(deps: &[String]) -> Vec<String> {
    deps.iter()
        .filter(|dep| !command_exists(dep))
        .cloned()
        .collect()
}

#[cfg(target_os = "windows")]
fn command_exists(command: &str) -> bool {
    if command.trim().is_empty() {
        return true;
    }

    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };

    let pathext_default = ".COM;.EXE;.BAT;.CMD";
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| pathext_default.to_string());
    let executable_extensions: Vec<&str> = pathext.split(';').collect();

    let command_candidates: Vec<std::path::PathBuf> = if command.contains('.') {
        vec![command.into()]
    } else {
        let mut candidates = vec![command.into()];
        candidates.extend(
            executable_extensions
                .iter()
                .map(|ext| format!("{command}{ext}").into()),
        );
        candidates
    };

    std::env::split_paths(&path_var).any(|base| {
        command_candidates.iter().any(|candidate| {
            let full_path = base.join(candidate);
            full_path.is_file() && is_executable(&full_path)
        })
    })
}

#[cfg(not(target_os = "windows"))]
fn command_exists(command: &str) -> bool {
    if command.trim().is_empty() {
        return true;
    }

    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };

    std::env::split_paths(&path_var).any(|base| {
        let candidate = base.join(command);
        candidate.is_file() && is_executable(&candidate)
    })
}

#[cfg(unix)]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(_path: &std::path::Path) -> bool {
    true
}

/// Resolve skill-required env vars from process env → dotenv.
///
/// Returns a map of successfully resolved key-value pairs.
/// Logs warnings for missing keys but does NOT fail the skill activation.
pub fn resolve_required_env(
    keys: &[String],
    dotenv: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut resolved = HashMap::new();
    for key in keys {
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim().to_string();
            if !trimmed.is_empty() {
                resolved.insert(key.to_string(), trimmed);
                continue;
            }
        }
        if let Some(val) = dotenv.get(key) {
            let trimmed = val.trim().to_string();
            if !trimmed.is_empty() {
                resolved.insert(key.to_string(), trimmed);
                continue;
            }
        }
        tracing::warn!(key, "skill required_env not found in process env or .env");
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::{MAX_SKILL_DESCRIPTION_CHARS, MAX_SKILLS_CATALOG_CHARS, SkillManager};

    fn create_skill(root: &std::path::Path, name: &str, body: &str) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).expect("create skill dir");
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Description for {name}\n---\n{body}\n"),
        )
        .expect("write skill");
    }

    fn create_skill_at(dir: &std::path::Path, name: &str, body: &str) {
        std::fs::create_dir_all(dir).expect("create skill dir");
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Description for {name}\n---\n{body}\n"),
        )
        .expect("write skill");
    }

    #[test]
    fn discovers_and_loads_skill() {
        let dir = tempfile::tempdir().expect("tempdir");
        let skills_dir = dir.path().join("workspace").join("skills");
        create_skill(&skills_dir, "pdf", "Use the PDF workflow.");

        let manager = SkillManager::from_dirs(skills_dir.clone(), skills_dir);
        let skills = manager.discover_skills();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "pdf");

        let loaded = manager.load_skill_checked("pdf").expect("load skill");
        assert_eq!(loaded.metadata.name, "pdf");
        assert!(loaded.instructions.contains("PDF workflow"));
    }

    #[test]
    fn builds_catalog_for_prompt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let skills_dir = dir.path().join("workspace").join("skills");
        create_skill(&skills_dir, "pdf", "Use the PDF workflow.");
        let manager = SkillManager::from_dirs(skills_dir.clone(), skills_dir);

        let catalog = manager.build_skills_catalog();
        assert!(catalog.contains("<available_skills>"));
        assert!(catalog.contains("pdf: Description for pdf"));
        assert!(!catalog.contains("omitted"));
    }

    #[test]
    fn catalog_over_budget_keeps_every_name_and_omits_only_descriptions() {
        // Arrange: the descriptions alone exceed the catalog budget.
        let dir = tempfile::tempdir().expect("tempdir");
        let skills_dir = dir.path().join("workspace").join("skills");
        let description = "d".repeat(MAX_SKILL_DESCRIPTION_CHARS + 10);
        let total = MAX_SKILLS_CATALOG_CHARS / MAX_SKILL_DESCRIPTION_CHARS + 10;
        for index in 0..total {
            write(
                &skills_dir.join(format!("skill-{index:03}/SKILL.md")),
                format!("---\nname: skill-{index:03}\ndescription: {description}\n---\nBody\n")
                    .as_bytes(),
            );
        }
        let manager = SkillManager::from_dirs(skills_dir.clone(), skills_dir);

        // Act
        let catalog = manager.build_skills_catalog();

        // Assert
        let name_only = (0..total)
            .filter(|index| {
                let name = format!("- skill-{index:03}");
                let line = catalog
                    .lines()
                    .find(|line| line.starts_with(&name))
                    .expect("every skill name is listed");
                line == name
            })
            .count();
        let described = catalog
            .matches(&format!(
                ": {}...\n",
                "d".repeat(MAX_SKILL_DESCRIPTION_CHARS - 3)
            ))
            .count();
        assert!(name_only > 0 && described > 20, "{name_only} / {described}");
        assert_eq!(name_only + described, total);
        assert!(catalog.contains(&format!("- ({name_only} descriptions omitted")));
        assert!(catalog.chars().count() <= MAX_SKILLS_CATALOG_CHARS);
    }

    #[test]
    fn catalog_lists_every_name_even_when_names_exceed_the_budget() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let skills_dir = dir.path().join("workspace").join("skills");
        let names: Vec<String> = (0..70)
            .map(|index| format!("{index:02}-{}", "n".repeat(200)))
            .collect();
        for name in &names {
            create_skill(&skills_dir, name, "Body.");
        }
        let manager = SkillManager::from_dirs(skills_dir.clone(), skills_dir);

        // Act
        let catalog = manager.build_skills_catalog();

        // Assert
        for name in &names {
            assert!(catalog.contains(&format!("- {name}\n")), "missing {name}");
        }
        assert!(catalog.contains("- (70 descriptions omitted"));
    }

    #[test]
    fn discover_skills_skips_oversized_skill_md() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let skills_dir = dir.path().join("workspace").join("skills");
        create_skill(&skills_dir, "small", "Body.");
        create_skill(
            &skills_dir,
            "huge",
            &"a".repeat(super::MAX_SKILL_FILE_BYTES as usize),
        );
        let manager = SkillManager::from_dirs(skills_dir.clone(), skills_dir);

        // Act
        let skills = manager.discover_skills();

        // Assert
        let names: Vec<_> = skills.iter().map(|skill| skill.name.as_str()).collect();
        assert_eq!(names, ["small"]);
    }

    #[cfg(unix)]
    #[test]
    fn recursive_scan_does_not_follow_symlinked_directories() {
        // Arrange: a link cycle, and a link to a skill outside the workspace.
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().join("workspace");
        create_skill(&workspace.join("notes"), "inside", "Body.");
        create_skill(&dir.path().join("elsewhere"), "outside", "Body.");
        std::os::unix::fs::symlink(&workspace, workspace.join("notes/cycle")).expect("cycle");
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), workspace.join("linked"))
            .expect("link");
        let mut candidates = Vec::new();

        // Act
        super::collect_skill_dirs_recursive(&workspace, &workspace.join("skills"), &mut candidates);

        // Assert
        assert_eq!(candidates, vec![workspace.join("notes/inside")]);
    }

    #[test]
    fn discovers_skills_recursively_under_workspace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().join("workspace");
        let skills_dir = workspace.join("skills");
        create_skill(&skills_dir, "pdf", "Use the PDF workflow.");
        create_skill_at(
            &workspace.join("features").join("images").join("resize"),
            "resize",
            "Use the resize workflow.",
        );

        let manager = SkillManager::from_dirs(skills_dir.clone(), skills_dir);
        let skills = manager.discover_skills();

        assert_eq!(skills.len(), 2);
        assert!(skills.iter().any(|skill| skill.name == "pdf"));
        assert!(skills.iter().any(|skill| skill.name == "resize"));
    }

    #[test]
    fn prefers_workspace_skills_dir_on_duplicate_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().join("workspace");
        let skills_dir = workspace.join("skills");
        create_skill(&skills_dir, "pdf", "Preferred instructions.");
        create_skill_at(
            &workspace.join("notes").join("pdf-copy"),
            "pdf",
            "Fallback instructions.",
        );

        let manager = SkillManager::from_dirs(skills_dir.clone(), skills_dir.clone());
        let loaded = manager.load_skill_checked("pdf").expect("load skill");

        assert_eq!(loaded.metadata.dir_path, skills_dir.join("pdf"));
        assert!(loaded.instructions.contains("Preferred instructions."));
    }

    #[test]
    fn ignores_skills_inside_excluded_build_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().join("workspace");
        let skills_dir = workspace.join("skills");
        create_skill(&skills_dir, "pdf", "Use the PDF workflow.");
        create_skill_at(
            &workspace
                .join("node_modules")
                .join("some-package")
                .join("skill"),
            "ignored",
            "Should not be discovered.",
        );

        let manager = SkillManager::from_dirs(skills_dir.clone(), skills_dir);
        let skills = manager.discover_skills();

        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "pdf");
    }

    #[test]
    fn list_skills_formatted_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let skills_dir = dir.path().join("workspace").join("skills");

        let manager = SkillManager::from_dirs(skills_dir.clone(), skills_dir);
        let formatted = manager.list_skills_formatted();

        assert_eq!(formatted, "No skills loaded.");
    }

    #[test]
    fn list_skills_formatted_multiple() {
        let dir = tempfile::tempdir().expect("tempdir");
        let skills_dir = dir.path().join("workspace").join("skills");
        create_skill(&skills_dir, "pdf", "Use the PDF workflow.");
        create_skill(&skills_dir, "docx", "Use the DOCX workflow.");

        let manager = SkillManager::from_dirs(skills_dir.clone(), skills_dir);
        let formatted = manager.list_skills_formatted();

        assert!(formatted.starts_with("Available skills:\n"));
        assert!(formatted.contains("- pdf (Description for pdf)"));
        assert!(formatted.contains("- docx (Description for docx)"));
    }

    #[test]
    fn discovers_builtin_skill_after_expand() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_root = dir.path();
        crate::builtin_skills::expand_builtin_skills(state_root).expect("expand");

        let user_skills_dir = state_root.join("workspace").join("skills");
        let builtin_skills_dir = state_root.join("skills");
        let manager = SkillManager::from_dirs(&user_skills_dir, builtin_skills_dir);

        let skills = manager.discover_skills();
        assert!(
            skills.iter().any(|s| s.name == "egopulse"),
            "builtin egopulse skill should be discoverable after expand"
        );

        let loaded = manager
            .load_skill_checked("egopulse")
            .expect("load egopulse");
        assert!(
            loaded.instructions.contains("EgoPulse"),
            "loaded instructions should contain EgoPulse"
        );
    }

    #[test]
    fn user_skill_overrides_builtin_with_same_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_root = dir.path();
        crate::builtin_skills::expand_builtin_skills(state_root).expect("expand");

        let user_skills_dir = state_root.join("workspace").join("skills");
        let builtin_skills_dir = state_root.join("skills");
        create_skill(&user_skills_dir, "egopulse", "Custom user override.");

        let manager = SkillManager::from_dirs(&user_skills_dir, builtin_skills_dir);

        let loaded = manager.load_skill_checked("egopulse").expect("load");
        assert!(
            loaded.instructions.contains("Custom user override"),
            "user skill should take priority over builtin"
        );
        assert_eq!(
            loaded.metadata.dir_path,
            user_skills_dir.join("egopulse"),
            "loaded skill should come from user skills dir"
        );
    }

    #[test]
    fn is_builtin_distinguishes_builtin_and_user_skills() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let user_skills_dir = dir.path().join("workspace").join("skills");
        let builtin_skills_dir = dir.path().join("skills");
        create_skill(&user_skills_dir, "mine", "User skill.");
        create_skill(&builtin_skills_dir, "shipped", "Built-in skill.");
        let manager = SkillManager::from_dirs(&user_skills_dir, &builtin_skills_dir);

        // Act
        let builtin: Vec<_> = manager
            .discover_skills()
            .iter()
            .map(|skill| (skill.name.clone(), manager.is_builtin(skill)))
            .collect();

        // Assert
        assert_eq!(
            builtin,
            vec![("mine".to_string(), false), ("shipped".to_string(), true)]
        );
    }

    #[test]
    fn parses_required_env_from_frontmatter() {
        let dir = tempfile::tempdir().expect("tempdir");
        let skills_dir = dir.path().join("workspace").join("skills");
        let skill_dir = skills_dir.join("agentmail");
        std::fs::create_dir_all(&skill_dir).expect("dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: agentmail\ndescription: AgentMail skill\nrequired_env:\n  - AGENTMAIL_API_KEY\n  - AGENTMAIL_BASE_URL\n---\nInstructions here\n",
        ).expect("write");

        let manager = SkillManager::from_dirs(skills_dir.clone(), skills_dir);
        let skills = manager.discover_skills();
        assert_eq!(skills.len(), 1);
        assert_eq!(
            skills[0].required_env,
            vec!["AGENTMAIL_API_KEY", "AGENTMAIL_BASE_URL"]
        );
    }

    #[test]
    fn required_env_defaults_to_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let skills_dir = dir.path().join("workspace").join("skills");
        create_skill(&skills_dir, "basic", "No required_env field.");

        let manager = SkillManager::from_dirs(skills_dir.clone(), skills_dir);
        let skills = manager.discover_skills();
        assert_eq!(skills.len(), 1);
        assert!(skills[0].required_env.is_empty());
    }

    #[test]
    fn required_env_accepts_scalar_string() {
        let dir = tempfile::tempdir().expect("tempdir");
        let skills_dir = dir.path().join("workspace").join("skills");
        let skill_dir = skills_dir.join("scalar-skill");
        std::fs::create_dir_all(&skill_dir).expect("dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: scalar-skill\ndescription: Scalar test\nrequired_env: SINGLE_KEY\n---\nBody\n",
        )
        .expect("write");

        let manager = SkillManager::from_dirs(skills_dir.clone(), skills_dir);
        let skills = manager.discover_skills();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].required_env, vec!["SINGLE_KEY"]);
    }

    #[test]
    fn resolve_required_env_finds_process_env() {
        let _guard = crate::test_support::EnvVarGuard::set("EGOPULSE_TEST_SKILL_KEY", "test-value");
        let dotenv = std::collections::HashMap::new();
        let result = super::resolve_required_env(&["EGOPULSE_TEST_SKILL_KEY".to_string()], &dotenv);
        assert_eq!(result.get("EGOPULSE_TEST_SKILL_KEY").unwrap(), "test-value");
    }

    #[test]
    fn resolve_required_env_falls_back_to_dotenv() {
        let _guard = crate::test_support::EnvVarGuard::set("EGOPULSE_TEST_DOTENV_KEY", "");
        let mut dotenv = std::collections::HashMap::new();
        dotenv.insert(
            "EGOPULSE_TEST_DOTENV_KEY".to_string(),
            "dotenv-value".to_string(),
        );
        let result =
            super::resolve_required_env(&["EGOPULSE_TEST_DOTENV_KEY".to_string()], &dotenv);
        assert_eq!(
            result.get("EGOPULSE_TEST_DOTENV_KEY").unwrap(),
            "dotenv-value"
        );
    }

    #[test]
    fn resolve_required_env_skips_missing_keys() {
        let _guard = crate::test_support::EnvVarGuard::set("EGOPULSE_MISSING_KEY_XYZ", "");
        let dotenv = std::collections::HashMap::new();
        let result =
            super::resolve_required_env(&["EGOPULSE_MISSING_KEY_XYZ".to_string()], &dotenv);
        assert!(result.is_empty());
    }

    // --- bundled skill files ---

    fn write(path: &std::path::Path, content: &[u8]) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, content).expect("write");
    }

    #[test]
    fn list_skill_files_returns_bundled_files_except_skill_md() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let skill = dir.path().join("notes");
        create_skill_at(&skill, "notes", "Body.");
        write(&skill.join("references/guide.md"), b"# Guide");
        write(&skill.join("scripts/run.sh"), b"echo hi");
        write(&skill.join(".git/HEAD"), b"ref");
        write(&skill.join("node_modules/pkg/index.js"), b"x");

        // Act
        let files = super::list_skill_files(&skill).expect("list");

        // Assert
        assert_eq!(
            files,
            vec![
                super::SkillFile {
                    path: "references/guide.md".to_string(),
                    bytes: 7
                },
                super::SkillFile {
                    path: "scripts/run.sh".to_string(),
                    bytes: 7
                },
            ]
        );
    }

    #[test]
    fn read_skill_file_returns_text_inside_the_skill_dir() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let skill = dir.path().join("notes");
        create_skill_at(&skill, "notes", "Body.");
        write(&skill.join("references/guide.md"), b"# Guide");

        // Act
        let content = super::read_skill_file(&skill, "references/guide.md").expect("read");

        // Assert
        assert_eq!(content, "# Guide");
    }

    #[test]
    fn read_skill_file_rejects_paths_the_listing_does_not_serve() {
        // Arrange: files the skill keeps out of its listing.
        let dir = tempfile::tempdir().expect("tempdir");
        let skill = dir.path().join("notes");
        create_skill_at(&skill, "notes", "Body.");
        write(&skill.join(".env"), b"TOKEN=secret");
        write(&skill.join(".git/config"), b"[remote]");
        write(&skill.join("node_modules/pkg/index.js"), b"x");
        write(&skill.join("references/guide.md"), b"# Guide");

        // Act
        let env = super::read_skill_file(&skill, ".env");
        let git = super::read_skill_file(&skill, ".git/config");
        let vendored = super::read_skill_file(&skill, "node_modules/pkg/index.js");
        let dotted = super::read_skill_file(&skill, "./references/guide.md");

        // Assert: the same rule the listing applies, so nothing hidden leaks.
        assert!(matches!(env, Err(super::SkillFileError::NotFound)));
        assert!(matches!(git, Err(super::SkillFileError::NotFound)));
        assert!(matches!(vendored, Err(super::SkillFileError::NotFound)));
        assert_eq!(dotted.expect("read"), "# Guide");
    }

    #[test]
    fn read_skill_file_rejects_paths_outside_the_skill_dir() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let skill = dir.path().join("notes");
        create_skill_at(&skill, "notes", "Body.");
        write(&dir.path().join("secret.txt"), b"top secret");

        // Act
        let escaped = super::read_skill_file(&skill, "../secret.txt");
        let absolute = super::read_skill_file(
            &skill,
            dir.path().join("secret.txt").to_str().expect("utf-8 path"),
        );
        let missing = super::read_skill_file(&skill, "nope.md");

        // Assert
        assert!(matches!(escaped, Err(super::SkillFileError::NotFound)));
        assert!(matches!(absolute, Err(super::SkillFileError::NotFound)));
        assert!(matches!(missing, Err(super::SkillFileError::NotFound)));
    }

    #[test]
    fn read_skill_file_rejects_binary_and_oversized_files() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let skill = dir.path().join("notes");
        create_skill_at(&skill, "notes", "Body.");
        write(&skill.join("logo.png"), &[0x89, 0x50, 0xff, 0xfe]);
        let oversized = vec![b'a'; (super::MAX_SKILL_FILE_BYTES + 1) as usize];
        write(&skill.join("huge.txt"), &oversized);

        // Act
        let binary = super::read_skill_file(&skill, "logo.png");
        let huge = super::read_skill_file(&skill, "huge.txt");

        // Assert
        assert!(matches!(binary, Err(super::SkillFileError::NotText)));
        assert!(matches!(huge, Err(super::SkillFileError::TooLarge)));
    }
}
