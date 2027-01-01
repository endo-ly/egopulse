//! ファイル操作ツール群 — read / write / edit。

use std::cmp::min;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use base64::Engine;
use serde_json::json;

use egopulse_core::messages::{MessageContent, MessageContentPart, ToolDefinition};

use super::checked_path::CheckedPath;
use super::path_guard::{PathAccessMode, RuntimePathPolicy};
use super::search::resolve_workspace_path;
use super::text::{
    EditSpec, apply_edits_to_normalized_content, detect_line_ending, first_changed_line,
    format_size, generate_diff_string, normalize_newlines, restore_line_endings, strip_bom,
    truncate_head,
};
use super::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, Tool, ToolErrorKind, ToolExecutionContext, ToolResult,
    schema_object,
};

// ---------------------------------------------------------------------------
// ユーティリティ
// ---------------------------------------------------------------------------

/// Upper bound for reading a file into the `read` tool.
const MAX_READ_BYTES: u64 = 10 * 1024 * 1024;
/// Upper bound for reading a file into the `edit` tool.
const MAX_EDIT_BYTES: u64 = 10 * 1024 * 1024;

pub(crate) fn detect_supported_image_mime_type(bytes: &[u8], path: &Path) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }

    match path
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg") | Some("jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        _ => None,
    }
}

async fn read_bytes(path: CheckedPath, max_bytes: u64) -> io::Result<Vec<u8>> {
    tokio::task::spawn_blocking(move || {
        let mut bytes = Vec::new();
        path.open()?
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "file exceeds the maximum read size of {}",
                    format_size(max_bytes as usize)
                ),
            ));
        }
        Ok(bytes)
    })
    .await
    .map_err(io::Error::other)?
}

async fn write_bytes(path: CheckedPath, bytes: Vec<u8>) -> io::Result<()> {
    tokio::task::spawn_blocking(move || path.create()?.write_all(&bytes))
        .await
        .map_err(io::Error::other)?
}

/// Reads text files and images from the workspace, with line/byte truncation.
pub(crate) struct ReadTool {
    pub(super) workspace_dir: PathBuf,
    policy: RuntimePathPolicy,
}

impl ReadTool {
    pub(crate) fn new(workspace_dir: PathBuf, policy: RuntimePathPolicy) -> Self {
        Self {
            workspace_dir,
            policy,
        }
    }
}

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        "read"
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "read".to_string(),
            description: "Read the contents of a file. Supports text files and images (jpg, png, gif, webp). For text files, output is truncated to 2000 lines or 100KB (whichever is hit first). Use offset/limit for large files. When you need the full file, continue with offset until complete.".to_string(),
            parameters: schema_object(
                json!({
                    "path": {
                        "type": "string",
                        "description": "Path to the file to read (relative or absolute)"
                    },
                    "offset": {
                        "type": "integer",
                        "description": "Line number to start reading from (1-indexed)"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum number of lines to read"
                    }
                }),
                &["path"],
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
            path: String,
            #[serde(default)]
            offset: Option<u64>,
            #[serde(default)]
            limit: Option<u64>,
        }

        let params: Params = match super::parse_params(input) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let path = &params.path;
        let resolved = match resolve_workspace_path(&self.workspace_dir, path) {
            Ok(path) => path,
            Err(error) => return ToolResult::error_with_kind(ToolErrorKind::GuardDenied, error),
        };
        let checked = match self.policy.check(&resolved, context, PathAccessMode::Read) {
            Ok(checked) => checked,
            Err(reason) => return ToolResult::error_with_kind(ToolErrorKind::GuardDenied, reason),
        };

        let bytes = match read_bytes(checked, MAX_READ_BYTES).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return ToolResult::error_with_kind(
                    ToolErrorKind::NotFound,
                    format!("File not found: {path}"),
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
                return ToolResult::error_with_kind(
                    ToolErrorKind::InvalidInput,
                    format!("Failed to read file: {error}"),
                );
            }
            Err(error) => return ToolResult::error(format!("Failed to read file: {error}")),
        };

        if let Some(mime_type) = detect_supported_image_mime_type(&bytes, &resolved) {
            return image_read_result(&bytes, mime_type);
        }

        let content = match String::from_utf8(bytes) {
            Ok(content) => content,
            Err(_) => {
                return ToolResult::error(
                    "Failed to read file: file is not valid UTF-8 text or a supported image."
                        .to_string(),
                );
            }
        };

        let normalized = normalize_newlines(&content);
        let all_lines = normalized.split('\n').collect::<Vec<_>>();
        let start_line = params
            .offset
            .map(|value| value.saturating_sub(1) as usize)
            .unwrap_or(0);
        if start_line >= all_lines.len() && !all_lines.is_empty() {
            let requested = params.offset.unwrap_or(1);
            return ToolResult::error_with_kind(
                ToolErrorKind::InvalidInput,
                format!(
                    "Offset {requested} is beyond end of file ({} lines total)",
                    all_lines.len()
                ),
            );
        }

        let user_limit = params.limit.map(|value| value as usize);
        let selected_content = if let Some(limit) = user_limit {
            let end = min(start_line.saturating_add(limit), all_lines.len());
            all_lines[start_line..end].join("\n")
        } else {
            all_lines[start_line..].join("\n")
        };

        build_text_read_result(path, &all_lines, start_line, user_limit, &selected_content)
    }
}

/// Writes content to a file, creating parent directories as needed.
pub(crate) struct WriteTool {
    pub(super) workspace_dir: PathBuf,
    policy: RuntimePathPolicy,
}

impl WriteTool {
    pub(crate) fn new(workspace_dir: PathBuf, policy: RuntimePathPolicy) -> Self {
        Self {
            workspace_dir,
            policy,
        }
    }
}

#[async_trait]
impl Tool for WriteTool {
    fn name(&self) -> &str {
        "write"
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "write".to_string(),
            description: "Write content to a file. Creates the file if it doesn't exist, overwrites if it does. Automatically creates parent directories.".to_string(),
            parameters: schema_object(
                json!({
                    "path": {
                        "type": "string",
                        "description": "Path to the file to write (relative or absolute)"
                    },
                    "content": {
                        "type": "string",
                        "description": "Content to write to the file"
                    }
                }),
                &["path", "content"],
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
            path: String,
            content: String,
        }

        let Params { path, content } = match super::parse_params(input) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let resolved = match resolve_workspace_path(&self.workspace_dir, &path) {
            Ok(path) => path,
            Err(error) => return ToolResult::error_with_kind(ToolErrorKind::GuardDenied, error),
        };
        let checked = match self.policy.check(&resolved, context, PathAccessMode::Write) {
            Ok(checked) => checked,
            Err(reason) => return ToolResult::error_with_kind(ToolErrorKind::GuardDenied, reason),
        };
        let byte_count = content.len();
        match write_bytes(checked, content.into_bytes()).await {
            Ok(()) => {
                ToolResult::success(format!("Successfully wrote {byte_count} bytes to {path}"))
            }
            Err(error) => ToolResult::error(format!("Failed to write file: {error}")),
        }
    }
}

/// Applies exact-match text replacements with fuzzy Unicode normalization and overlap detection.
pub(crate) struct EditTool {
    pub(super) workspace_dir: PathBuf,
    policy: RuntimePathPolicy,
}

impl EditTool {
    pub(crate) fn new(workspace_dir: PathBuf, policy: RuntimePathPolicy) -> Self {
        Self {
            workspace_dir,
            policy,
        }
    }
}

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "edit".to_string(),
            description: "Edit a single file using exact text replacement. Every edits[].oldText must match a unique, non-overlapping region of the original file. If two changes affect the same block or nearby lines, merge them into one edit instead of emitting overlapping edits. Do not include large unchanged regions just to connect distant changes.".to_string(),
            parameters: schema_object(
                json!({
                    "path": {
                        "type": "string",
                        "description": "Path to the file to edit (relative or absolute)"
                    },
                    "edits": {
                        "type": "array",
                        "description": "One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits. If two changes touch the same block or nearby lines, merge them into one edit instead.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "oldText": {
                                    "type": "string",
                                    "description": "Exact text for one targeted replacement. It must be unique in the original file and must not overlap with any other edits[].oldText in the same call."
                                },
                                "newText": {
                                    "type": "string",
                                    "description": "Replacement text for this targeted edit."
                                }
                            },
                            "required": ["oldText", "newText"]
                        }
                    }
                }),
                &["path", "edits"],
            ),
        }
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: &ToolExecutionContext,
    ) -> ToolResult {
        let Some(path) = input.get("path").and_then(|value| value.as_str()) else {
            return ToolResult::error_with_kind(
                ToolErrorKind::InvalidInput,
                "Missing required parameter: path".to_string(),
            );
        };
        let edits = match parse_edits(&input) {
            Ok(edits) => edits,
            Err(error) => return ToolResult::error_with_kind(ToolErrorKind::InvalidInput, error),
        };
        let resolved = match resolve_workspace_path(&self.workspace_dir, path) {
            Ok(path) => path,
            Err(error) => return ToolResult::error_with_kind(ToolErrorKind::GuardDenied, error),
        };
        let checked = match self.policy.check(&resolved, context, PathAccessMode::Write) {
            Ok(checked) => checked,
            Err(reason) => return ToolResult::error_with_kind(ToolErrorKind::GuardDenied, reason),
        };

        let raw_content =
            match read_bytes(checked.clone(), MAX_EDIT_BYTES)
                .await
                .and_then(|bytes| {
                    String::from_utf8(bytes).map_err(|error| {
                        io::Error::new(io::ErrorKind::InvalidData, error.utf8_error())
                    })
                }) {
                Ok(content) => content,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return ToolResult::error_with_kind(
                        ToolErrorKind::NotFound,
                        format!("File not found: {path}"),
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
                    return ToolResult::error_with_kind(
                        ToolErrorKind::InvalidInput,
                        format!("Failed to read file: {error}"),
                    );
                }
                Err(error) => return ToolResult::error(format!("Failed to read file: {error}")),
            };

        let (bom, content_without_bom) = strip_bom(&raw_content);
        let original_ending = detect_line_ending(content_without_bom);
        let normalized_original = normalize_newlines(content_without_bom);
        let applied = match apply_edits_to_normalized_content(&normalized_original, &edits, path) {
            Ok(applied) => applied,
            Err(error) => return ToolResult::error_with_kind(ToolErrorKind::InvalidInput, error),
        };

        let final_content = format!(
            "{bom}{}",
            restore_line_endings(&applied.new_content, original_ending)
        );
        match write_bytes(checked, final_content.into_bytes()).await {
            Ok(()) => {
                let diff = generate_diff_string(path, &applied.base_content, &applied.new_content);
                let first_changed_line =
                    first_changed_line(&applied.base_content, &applied.new_content);
                ToolResult::success_with_details(
                    format!(
                        "Successfully edited {} with {} replacement(s).",
                        path,
                        edits.len()
                    ),
                    json!({
                        "diff": diff,
                        "firstChangedLine": first_changed_line
                    }),
                )
            }
            Err(error) => ToolResult::error(format!("Failed to write file: {error}")),
        }
    }
}

pub(crate) fn parse_edits(input: &serde_json::Value) -> Result<Vec<EditSpec>, String> {
    let mut parsed = Vec::new();
    if let Some(edits) = input.get("edits").and_then(|value| value.as_array()) {
        for edit in edits {
            parsed.push(parse_edit_spec(edit)?);
        }
    }

    if parsed.is_empty() {
        return Err(
            "Edit tool input is invalid. edits must contain at least one replacement.".to_string(),
        );
    }
    Ok(parsed)
}

fn image_read_result(bytes: &[u8], mime_type: &str) -> ToolResult {
    const MAX_IMAGE_SIZE: usize = 10 * 1024 * 1024;
    if bytes.len() > MAX_IMAGE_SIZE {
        return ToolResult::error_with_kind(
            ToolErrorKind::InvalidInput,
            format!(
                "Image file too large ({}). Maximum size is {}.",
                format_size(bytes.len()),
                format_size(MAX_IMAGE_SIZE)
            ),
        );
    }

    let preview = format!("Read image file [{mime_type}]");
    let data_url = format!(
        "data:{mime_type};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    );
    ToolResult::success_with_llm_content(
        preview.clone(),
        MessageContent::parts(vec![
            MessageContentPart::Text { text: preview },
            MessageContentPart::Image {
                image_url: data_url,
                detail: Some("auto".to_string()),
            },
        ]),
    )
}

fn build_text_read_result(
    path: &str,
    all_lines: &[&str],
    start_line: usize,
    user_limit: Option<usize>,
    selected_content: &str,
) -> ToolResult {
    let truncation = truncate_head(selected_content, DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES);
    let start_display = start_line.saturating_add(1);
    let total_lines = all_lines.len();
    let mut output = if truncation.first_line_exceeds_limit {
        let first_line_size = format_size(
            all_lines
                .get(start_line)
                .map(|line| line.len())
                .unwrap_or(0),
        );
        format!(
            "[Line {start_display} is {first_line_size}, exceeds {} limit. Use bash: sed -n '{start_display}p' {} | head -c {}]",
            format_size(DEFAULT_MAX_BYTES),
            super::text::shell_quote(path),
            DEFAULT_MAX_BYTES
        )
    } else {
        truncation.content.clone()
    };

    if truncation.truncated && !truncation.first_line_exceeds_limit {
        append_truncation_notice(&mut output, &truncation, start_display, total_lines);
        return ToolResult::success_with_details(
            output,
            json!({
                "truncation": super::truncation_json(&truncation)
            }),
        );
    }

    let requested_end = user_limit.map(|limit| start_line.saturating_add(limit));
    if let Some(requested_end) = requested_end.filter(|end| *end < all_lines.len()) {
        let remaining = all_lines.len().saturating_sub(requested_end);
        let next_offset = requested_end.saturating_add(1);
        output.push_str(&format!(
            "\n\n[{remaining} more lines in file. Use offset={next_offset} to continue.]"
        ));
    }

    ToolResult::success(output)
}

fn append_truncation_notice(
    output: &mut String,
    truncation: &super::text::TruncationResult,
    start_display: usize,
    total_lines: usize,
) {
    let end_display = start_display.saturating_add(truncation.output_lines.saturating_sub(1));
    let next_offset = end_display.saturating_add(1);
    if truncation.truncated_by == Some("lines") {
        output.push_str(&format!(
            "\n\n[Showing lines {start_display}-{end_display} of {total_lines}. Use offset={next_offset} to continue.]"
        ));
        return;
    }

    output.push_str(&format!(
        "\n\n[Showing lines {start_display}-{end_display} of {total_lines} ({} limit). Use offset={next_offset} to continue.]",
        format_size(DEFAULT_MAX_BYTES)
    ));
}

fn parse_edit_spec(edit: &serde_json::Value) -> Result<EditSpec, String> {
    let Some(old_text) = edit.get("oldText").and_then(|value| value.as_str()) else {
        return Err("Each edit must include oldText".to_string());
    };
    let Some(new_text) = edit.get("newText").and_then(|value| value.as_str()) else {
        return Err("Each edit must include newText".to_string());
    };

    Ok(EditSpec {
        old_text: old_text.to_string(),
        new_text: new_text.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_policy;
    use egopulse_core::conversation::ConversationScope;
    use serde_json::json;

    #[test]
    fn parse_edits_rejects_top_level_replacement_fields() {
        let input = json!({
            "oldText": "before",
            "newText": "after",
        });

        let error = parse_edits(&input).expect_err("top-level replacement fields are invalid");

        assert_eq!(
            error,
            "Edit tool input is invalid. edits must contain at least one replacement."
        );
    }

    #[test]
    fn parse_edits_accepts_edits_array() {
        let input = json!({
            "edits": [{
                "oldText": "before",
                "newText": "after",
            }],
        });

        let edits = parse_edits(&input).expect("edits array");

        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].old_text, "before");
        assert_eq!(edits[0].new_text, "after");
    }

    #[tokio::test]
    async fn read_write_edit_reject_runtime_paths_relative_and_absolute() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let (policy, workspace) = test_policy(root);
        std::fs::create_dir_all(root.join("runtime")).expect("runtime");
        let runtime_file = root.join("runtime/egopulse.db");
        std::fs::write(&runtime_file, "secret-runtime-content").expect("runtime file");
        let context = crate::test_support::test_tool_context();
        let read = ReadTool::new(workspace.clone(), policy.clone());
        let write = WriteTool::new(workspace.clone(), policy.clone());
        let edit = EditTool::new(workspace, policy);
        let targets = [
            PathBuf::from("../runtime/egopulse.db"),
            runtime_file.clone(),
        ];

        for target in targets {
            let target = target.to_string_lossy().into_owned();

            // Act
            let read_result = read.execute(json!({"path": target}), &context).await;
            let write_result = write
                .execute(json!({"path": target, "content": "changed"}), &context)
                .await;
            let edit_result = edit
                .execute(
                    json!({
                        "path": target,
                        "edits": [{"oldText": "secret", "newText": "changed"}]
                    }),
                    &context,
                )
                .await;

            // Assert
            assert_eq!(
                read_result.error_kind,
                Some(ToolErrorKind::GuardDenied),
                "read {target}"
            );
            assert!(!read_result.content.contains("secret-runtime-content"));
            assert_eq!(
                write_result.error_kind,
                Some(ToolErrorKind::GuardDenied),
                "write {target}"
            );
            assert_eq!(
                edit_result.error_kind,
                Some(ToolErrorKind::GuardDenied),
                "edit {target}"
            );
            assert_eq!(
                std::fs::read_to_string(&runtime_file).expect("runtime file"),
                "secret-runtime-content"
            );
        }
    }

    #[tokio::test]
    async fn write_and_edit_reject_agent_memory_and_pulse_updates() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let (policy, workspace) = test_policy(root);
        let memory_file = root.join("agents/default/memory/episodic.md");
        let pulse_file = root.join("agents/default/PULSE.yaml");
        std::fs::create_dir_all(memory_file.parent().expect("memory parent")).expect("memory dir");
        std::fs::create_dir_all(pulse_file.parent().expect("pulse parent")).expect("pulse dir");
        std::fs::write(&memory_file, "original-memory").expect("memory file");
        std::fs::write(&pulse_file, "original-pulse").expect("pulse file");
        let context = crate::test_support::test_tool_context();
        let write = WriteTool::new(workspace.clone(), policy.clone());
        let edit = EditTool::new(workspace, policy);
        let targets = [memory_file.clone(), pulse_file.clone()];

        for target in targets {
            let target = target.to_string_lossy().into_owned();

            // Act
            let write_result = write
                .execute(json!({"path": target, "content": "changed"}), &context)
                .await;
            let edit_result = edit
                .execute(
                    json!({
                        "path": target,
                        "edits": [{"oldText": "original", "newText": "changed"}]
                    }),
                    &context,
                )
                .await;

            // Assert
            assert_eq!(
                write_result.error_kind,
                Some(ToolErrorKind::GuardDenied),
                "write {target}"
            );
            assert_eq!(
                edit_result.error_kind,
                Some(ToolErrorKind::GuardDenied),
                "edit {target}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&memory_file).expect("memory file"),
            "original-memory"
        );
        assert_eq!(
            std::fs::read_to_string(&pulse_file).expect("pulse file"),
            "original-pulse"
        );
    }

    #[tokio::test]
    async fn read_write_and_edit_reject_other_agent_files() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let (policy, workspace) = test_policy(root);
        let other_soul = root.join("agents/other/SOUL.md");
        let other_memory = root.join("agents/other/memory/episodic.md");
        std::fs::create_dir_all(other_memory.parent().expect("memory parent")).expect("memory dir");
        std::fs::create_dir_all(other_soul.parent().expect("soul parent")).expect("agent dir");
        std::fs::write(&other_soul, "other-soul").expect("other soul");
        std::fs::write(&other_memory, "other-memory").expect("other memory");
        let context = crate::test_support::test_tool_context();
        let read = ReadTool::new(workspace.clone(), policy.clone());
        let write = WriteTool::new(workspace.clone(), policy.clone());
        let edit = EditTool::new(workspace, policy);

        for target in [&other_soul, &other_memory] {
            let target = target.to_string_lossy().into_owned();

            // Act
            let read_result = read.execute(json!({"path": target}), &context).await;
            let write_result = write
                .execute(json!({"path": target, "content": "changed"}), &context)
                .await;
            let edit_result = edit
                .execute(
                    json!({
                        "path": target,
                        "edits": [{"oldText": "other", "newText": "changed"}]
                    }),
                    &context,
                )
                .await;

            // Assert
            assert_eq!(
                read_result.error_kind,
                Some(ToolErrorKind::GuardDenied),
                "read {target}"
            );
            assert_eq!(
                write_result.error_kind,
                Some(ToolErrorKind::GuardDenied),
                "write {target}"
            );
            assert_eq!(
                edit_result.error_kind,
                Some(ToolErrorKind::GuardDenied),
                "edit {target}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&other_soul).expect("other soul"),
            "other-soul"
        );
        assert_eq!(
            std::fs::read_to_string(&other_memory).expect("other memory"),
            "other-memory"
        );
    }

    #[tokio::test]
    async fn normal_scope_rejects_secret_md_and_secret_scope_allows_read() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let (policy, workspace) = test_policy(root);
        let secret_file = root.join("agents/default/SECRET.md");
        std::fs::create_dir_all(secret_file.parent().expect("secret parent")).expect("agent dir");
        std::fs::write(&secret_file, "secret-content").expect("secret file");
        let target = secret_file.to_string_lossy().into_owned();
        let read = ReadTool::new(workspace.clone(), policy.clone());
        let write = WriteTool::new(workspace, policy);
        let normal_context = crate::test_support::test_tool_context();
        let mut secret_context = crate::test_support::test_tool_context();
        secret_context.scope = ConversationScope::Secret;

        // Act
        let normal_read = read.execute(json!({"path": target}), &normal_context).await;
        let normal_write = write
            .execute(
                json!({"path": target, "content": "changed"}),
                &normal_context,
            )
            .await;
        let secret_read = read.execute(json!({"path": target}), &secret_context).await;

        // Assert
        assert_eq!(normal_read.error_kind, Some(ToolErrorKind::GuardDenied));
        assert!(!normal_read.content.contains("secret-content"));
        assert_eq!(normal_write.error_kind, Some(ToolErrorKind::GuardDenied));
        assert!(!secret_read.is_error, "{}", secret_read.content);
        assert!(secret_read.content.contains("secret-content"));
        assert_eq!(
            std::fs::read_to_string(&secret_file).expect("secret file"),
            "secret-content"
        );
    }

    #[tokio::test]
    async fn write_rejects_symlink_targets_behind_nonexistent_traversal() {
        use std::os::unix::fs::symlink;

        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let (policy, workspace) = test_policy(root);
        std::fs::create_dir_all(root.join("runtime")).expect("runtime");
        std::fs::create_dir_all(root.join("agents/other")).expect("other agent");
        symlink(root.join("runtime"), workspace.join("runtime-link")).expect("runtime link");
        symlink(root.join("agents/other"), workspace.join("other-link")).expect("other link");
        symlink(
            root.join("runtime/broken-target.db"),
            workspace.join("broken-link"),
        )
        .expect("broken link");
        let context = crate::test_support::test_tool_context();
        let write = WriteTool::new(workspace.clone(), policy);
        let cases = [
            ("nope/../runtime-link/new.db", root.join("runtime/new.db")),
            (
                "nope/../other-link/new.db",
                root.join("agents/other/new.db"),
            ),
            ("nope/../broken-link", root.join("runtime/broken-target.db")),
        ];

        // Act
        let mut results = Vec::new();
        for (path, protected_target) in &cases {
            let result = write
                .execute(json!({"path": path, "content": "changed"}), &context)
                .await;
            results.push((path, result, protected_target));
        }

        // Assert
        for (path, result, protected_target) in results {
            assert_eq!(
                result.error_kind,
                Some(ToolErrorKind::GuardDenied),
                "write {path}"
            );
            assert!(
                !protected_target.exists(),
                "{path} created a protected file"
            );
        }
        assert!(!workspace.join("nope").exists());
    }

    #[tokio::test]
    async fn read_handles_large_limit_without_overflow() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (policy, workspace) = test_policy(dir.path());
        std::fs::write(workspace.join("notes.txt"), "line1\nline2\n").expect("write");
        let read = ReadTool::new(workspace, policy);
        let context = crate::test_support::test_tool_context();

        // Act
        let result = read
            .execute(
                json!({"path": "notes.txt", "offset": 1, "limit": u64::MAX}),
                &context,
            )
            .await;

        // Assert
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("line1"));
        assert!(result.content.contains("line2"));
    }

    #[tokio::test]
    async fn read_rejects_files_over_size_limit_as_invalid_input() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (policy, workspace) = test_policy(dir.path());
        let path = workspace.join("huge.txt");
        let file = std::fs::File::create(&path).expect("create");
        file.set_len(MAX_READ_BYTES + 1).expect("set length");
        let read = ReadTool::new(workspace, policy);
        let context = crate::test_support::test_tool_context();

        // Act
        let result = read.execute(json!({"path": "huge.txt"}), &context).await;

        // Assert
        assert_eq!(result.error_kind, Some(ToolErrorKind::InvalidInput));
        assert!(
            result.content.contains("maximum read size"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn edit_rejects_files_over_size_limit_as_invalid_input() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let (policy, workspace) = test_policy(dir.path());
        let path = workspace.join("huge.txt");
        let file = std::fs::File::create(&path).expect("create");
        file.set_len(MAX_EDIT_BYTES + 1).expect("set length");
        let edit = EditTool::new(workspace, policy);
        let context = crate::test_support::test_tool_context();

        // Act
        let result = edit
            .execute(
                json!({
                    "path": "huge.txt",
                    "edits": [{"oldText": "a", "newText": "b"}]
                }),
                &context,
            )
            .await;

        // Assert
        assert_eq!(result.error_kind, Some(ToolErrorKind::InvalidInput));
        assert!(
            result.content.contains("maximum read size"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn workspace_with_symlinked_parent_allows_reads_and_blocks_protected_write() {
        use std::os::unix::fs::symlink;

        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let real_root = dir.path().join("real");
        std::fs::create_dir_all(real_root.join("workspace")).expect("workspace");
        std::fs::create_dir_all(real_root.join("runtime")).expect("runtime");
        std::fs::create_dir_all(real_root.join("agents")).expect("agents");
        std::fs::write(real_root.join("workspace/notes.txt"), "symlink-ok").expect("note");
        let link_root = dir.path().join("link");
        symlink(&real_root, &link_root).expect("symlink");
        let workspace = link_root.join("workspace");
        let policy = RuntimePathPolicy::new(
            link_root.join("runtime"),
            link_root.join("agents"),
            workspace.clone(),
        );
        let context = crate::test_support::test_tool_context();
        let read = ReadTool::new(workspace.clone(), policy.clone());
        let write = WriteTool::new(workspace, policy);
        symlink(
            real_root.join("runtime/broken-target.db"),
            real_root.join("workspace/broken-link"),
        )
        .expect("broken symlink");

        // Act
        let read_result = read.execute(json!({"path": "notes.txt"}), &context).await;
        let write_result = write
            .execute(
                json!({"path": "../runtime/new.db", "content": "changed"}),
                &context,
            )
            .await;
        let broken_link_write = write
            .execute(
                json!({"path": "broken-link", "content": "changed"}),
                &context,
            )
            .await;

        // Assert
        assert!(!read_result.is_error, "{}", read_result.content);
        assert!(read_result.content.contains("symlink-ok"));
        assert_eq!(write_result.error_kind, Some(ToolErrorKind::GuardDenied));
        assert!(!real_root.join("runtime/new.db").exists());
        assert_eq!(
            broken_link_write.error_kind,
            Some(ToolErrorKind::GuardDenied)
        );
        assert!(!real_root.join("runtime/broken-target.db").exists());
    }
}
