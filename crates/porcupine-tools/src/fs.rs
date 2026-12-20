//! Filesystem tools: `read`, `write`, `edit`.

use crate::util::{atomic_write, object_schema, opt_bool, opt_u64, req_str, req_str_alias};
use async_trait::async_trait;
use base64::Engine as _;
use porcupine_core::{
    ApprovalRequest, PorcupineError, Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk,
    ToolTrait,
};
use porcupine_sandbox::PolicyEngine;
use std::path::Path;

/// Maximum bytes read from a file in one `read` call (safety bound).
const READ_MAX_BYTES: u64 = 20 * 1024 * 1024;
/// Maximum raw image bytes encoded and attached for vision models.
const READ_IMAGE_MAX_BYTES: usize = 10 * 1024 * 1024;

/// Detect a supported image MIME type from magic bytes or file extension.
fn detect_image_mime(path: &Path, bytes: &[u8]) -> Option<&'static str> {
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
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        _ => None,
    }
}

/// Authorize a mutating tool call through the sandbox policy engine.
pub(crate) async fn authorize_mutation(
    tool: &str,
    summary: &str,
    risk: ToolRisk,
    ctx: &ToolContext,
) -> Result<()> {
    let engine = PolicyEngine::new(ctx.mode);
    let request = ApprovalRequest {
        tool: tool.to_string(),
        summary: summary.to_string(),
        command: None,
        reasons: Vec::new(),
        risk: Some(risk),
        kind: tool.to_string(),
    };
    match engine.authorize(&request, ctx.approval.as_ref()).await? {
        porcupine_sandbox::ApprovalOutcome::Allowed
        | porcupine_sandbox::ApprovalOutcome::AllowedAuto => Ok(()),
        porcupine_sandbox::ApprovalOutcome::Denied(reason) => Err(PorcupineError::ApprovalDenied(
            if reason.trim().is_empty() {
                format!("{tool} denied by policy")
            } else {
                reason
            },
        )),
    }
}

#[derive(Debug, Default, Clone)]
pub struct ReadTool;

impl ReadTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ToolTrait for ReadTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "read".to_string(),
            description: "Read a text file with line numbers, a Jupyter notebook (.ipynb), or an \
                          image file (PNG, JPEG, GIF, WebP — attached visually when the active \
                          model supports image input). Use offset (1-based line) and limit \
                          (default 2000 lines) to page through large text files. Paths are \
                          resolved against the working directory; absolute paths and `~` are \
                          supported."
                .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "path": { "type": "string", "description": "File path relative to cwd or absolute" },
                    "offset": { "type": "integer", "minimum": 1, "description": "1-based first line to return (default 1)" },
                    "limit": { "type": "integer", "minimum": 1, "description": "Maximum number of lines to return (default 2000)" }
                }),
                &["path"],
            ),
            risk: ToolRisk::ReadOnly,
            category: "filesystem".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let raw_path = req_str(&args, "read", "path")?;
        let offset = opt_u64(&args, "offset", 1).max(1);
        let limit = opt_u64(&args, "limit", 2000).max(1);
        let path = crate::util::resolve(ctx, &raw_path);

        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ToolOutput::error(format!(
                    "read: file not found: {}",
                    path.display()
                )));
            }
            Err(e) => {
                return Ok(ToolOutput::error(format!(
                    "read: cannot stat {}: {e}",
                    path.display()
                )));
            }
        };
        if meta.is_dir() {
            return Ok(ToolOutput::error(format!(
                "read: {} is a directory; use find or grep to list contents",
                path.display()
            )));
        }
        if meta.len() > READ_MAX_BYTES {
            return Ok(ToolOutput::error(format!(
                "read: {} is too large ({} bytes); use grep or bash tools to inspect it",
                path.display(),
                meta.len()
            )));
        }

        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                return Ok(ToolOutput::error(format!(
                    "read: cannot read {}: {e}",
                    path.display()
                )));
            }
        };

        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("ipynb"))
        {
            if let Some(nb) = crate::notebook::render_notebook_bytes(
                &bytes,
                crate::notebook::DEFAULT_MAX_CELL_OUTPUT_CHARS,
            ) {
                return Ok(ToolOutput::ok(nb.text).with_metadata(serde_json::json!({
                    "notebook": true,
                    "cells": nb.cell_count,
                    "images": nb.image_count,
                })));
            }
        }
        if let Some(mime) = detect_image_mime(&path, &bytes) {
            if bytes.len() > READ_IMAGE_MAX_BYTES {
                return Ok(ToolOutput::error(format!(
                    "read: image {} is too large ({} bytes, max {} bytes)",
                    path.display(),
                    bytes.len(),
                    READ_IMAGE_MAX_BYTES
                )));
            }
            let (eff_mime, eff_bytes) = crate::util::prepare_vision_image(&path, &bytes, mime);
            let b64 = base64::engine::general_purpose::STANDARD.encode(&eff_bytes);
            let label = path.display().to_string();
            let note = if eff_bytes.len() < bytes.len() {
                format!(
                    "Read image {label} ({eff_mime}, {} bytes; compressed from {} bytes)",
                    eff_bytes.len(),
                    bytes.len()
                )
            } else {
                format!("Read image {label} ({eff_mime}, {} bytes)", eff_bytes.len())
            };
            return Ok(ToolOutput::ok(note)
                .with_image(eff_mime.clone(), b64, Some(label))
                .with_metadata(serde_json::json!({
                    "image": true,
                    "mime_type": eff_mime,
                    "bytes": eff_bytes.len(),
                    "original_bytes": bytes.len(),
                })));
        }

        let total_bytes = bytes.len() as u64;
        if is_binary(&bytes) {
            return Ok(ToolOutput::error(format!(
                "read: {} looks like a binary file (contains NUL bytes); refusing to render text",
                path.display()
            )));
        }
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let lines: Vec<&str> = split_lines(&text);
        let total_lines = lines.len();

        if total_lines == 0 {
            return Ok(ToolOutput::ok(format!(
                "{} is empty (0 lines)",
                crate::util::display_path(ctx, &path)
            ))
            .with_metadata(serde_json::json!({
                "path": path.display().to_string(),
                "start_line": 0,
                "end_line": 0,
                "total_lines": 0,
                "bytes": total_bytes,
            })));
        }
        let start = offset as usize;
        if start > total_lines {
            return Ok(ToolOutput::error(format!(
                "read: offset {offset} is past end of file ({} has {total_lines} lines)",
                path.display()
            )));
        }
        let end = start.saturating_add(limit as usize - 1).min(total_lines);

        let mut out = String::new();
        for (idx, line) in lines.iter().enumerate().take(end).skip(start - 1) {
            out.push_str(&format!("{:>4}│ {}\n", idx + 1, line));
        }

        if end < total_lines {
            let remaining = total_lines - end;
            out.push_str(&format!(
                "\n… {} more line{} ({}-{} of {} shown); use offset={} to continue\n",
                remaining,
                if remaining == 1 { "" } else { "s" },
                start,
                end,
                total_lines,
                end + 1
            ));
        }

        Ok(ToolOutput::ok(out).with_metadata(serde_json::json!({
            "path": path.display().to_string(),
            "start_line": start,
            "end_line": end,
            "total_lines": total_lines,
            "bytes": total_bytes,
        })))
    }
}

/// Split text into lines without a trailing phantom empty line.
pub(crate) fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    trimmed
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
}

/// Heuristic binary detection: any NUL byte in the first 8 KiB.
pub(crate) fn is_binary(bytes: &[u8]) -> bool {
    let sample = &bytes[..bytes.len().min(8192)];
    sample.contains(&0)
}

/// Append a live LSP diagnostics block to a mutating tool's output when a
/// manager is attached. Never fails or blocks the edit: unavailable/disabled
/// servers simply produce no block.
async fn append_lsp_diagnostics(
    lsp: &Option<std::sync::Arc<crate::lsp::LspManager>>,
    path: &std::path::Path,
    content: &str,
) -> Option<String> {
    let manager = lsp.as_ref()?;
    let diags = manager.diagnostics_for_file(path, content).await;
    crate::lsp::format_diagnostics_block(&diags)
}

#[derive(Debug, Default, Clone)]
pub struct WriteTool {
    /// Optional live LSP manager used for post-write diagnostics.
    lsp: Option<std::sync::Arc<crate::lsp::LspManager>>,
}

impl WriteTool {
    pub fn new() -> Self {
        Self { lsp: None }
    }

    /// Write tool that reports live LSP diagnostics after each write.
    pub fn with_lsp(lsp: std::sync::Arc<crate::lsp::LspManager>) -> Self {
        Self { lsp: Some(lsp) }
    }
}

#[async_trait]
impl ToolTrait for WriteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "write".to_string(),
            description:
                "Create or overwrite a file with the given content. Parent directories are \
                          created automatically (disable with create_dirs=false). The write is \
                          atomic (temp file + rename in the same directory)."
                    .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "path": { "type": "string", "description": "File path relative to cwd or absolute" },
                    "content": { "type": "string", "description": "Full file content to write" },
                    "create_dirs": { "type": "boolean", "description": "Create missing parent directories (default true)" }
                }),
                &["path", "content"],
            ),
            risk: ToolRisk::Mutating,
            category: "filesystem".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let raw_path = req_str(&args, "write", "path")?;
        let content = req_str(&args, "write", "content")?;
        let create_dirs = opt_bool(&args, "create_dirs", true);
        let path = crate::util::resolve(ctx, &raw_path);
        let existed = path.exists();
        if path.is_dir() {
            return Ok(ToolOutput::error(format!(
                "write: {} is a directory",
                path.display()
            )));
        }
        authorize_mutation(
            "write",
            &format!(
                "{} {} ({} bytes)",
                if existed { "overwrite" } else { "create" },
                crate::util::display_path(ctx, &path),
                content.len()
            ),
            ToolRisk::Mutating,
            ctx,
        )
        .await?;

        if let Err(e) = atomic_write(&path, content.as_bytes(), create_dirs) {
            return Ok(ToolOutput::error(format!("write: {e}")));
        }
        let bytes = content.len();
        let mut output_text = format!(
            "{} {} ({bytes} bytes)",
            if existed { "overwrote" } else { "created" },
            crate::util::display_path(ctx, &path)
        );
        if let Some(block) = append_lsp_diagnostics(&self.lsp, &path, &content).await {
            output_text.push_str("\n\n");
            output_text.push_str(&block);
        }
        Ok(
            ToolOutput::ok(output_text).with_metadata(serde_json::json!({
                "path": path.display().to_string(),
                "bytes": bytes,
                "created": !existed,
            })),
        )
    }
}

#[derive(Debug, Default, Clone)]
pub struct EditTool {
    /// Optional live LSP manager used for post-edit diagnostics.
    lsp: Option<std::sync::Arc<crate::lsp::LspManager>>,
}

impl EditTool {
    pub fn new() -> Self {
        Self { lsp: None }
    }

    /// Edit tool that reports live LSP diagnostics after each edit.
    pub fn with_lsp(lsp: std::sync::Arc<crate::lsp::LspManager>) -> Self {
        Self { lsp: Some(lsp) }
    }
}

#[async_trait]
impl ToolTrait for EditTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "edit".to_string(),
            description: "Replace an exact substring in a file. The old text must match exactly \
                          once unless replace_all=true. Aliases old_string/new_string are \
                          accepted. Returns a unified diff summary."
                .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "path": { "type": "string", "description": "File path relative to cwd or absolute" },
                    "old_text": { "type": "string", "description": "Exact text to find (alias: old_string)" },
                    "new_text": { "type": "string", "description": "Replacement text (alias: new_string)" },
                    "replace_all": { "type": "boolean", "description": "Replace every occurrence (default false)" }
                }),
                &["path", "old_text", "new_text"],
            ),
            risk: ToolRisk::Mutating,
            category: "filesystem".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let raw_path = req_str(&args, "edit", "path")?;
        let old_text = req_str_alias(&args, "edit", &["old_text", "old_string"])?;
        let new_text = req_str_alias(&args, "edit", &["new_text", "new_string"])?;
        let replace_all = opt_bool(&args, "replace_all", false);
        let path = crate::util::resolve(ctx, &raw_path);

        if old_text.is_empty() {
            return Ok(ToolOutput::error(
                "edit: old_text must not be empty; use write to create or replace a whole file",
            ));
        }
        if old_text == new_text {
            return Ok(ToolOutput::error(
                "edit: old_text and new_text are identical; nothing to change",
            ));
        }
        let original = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ToolOutput::error(format!(
                    "edit: file not found: {}",
                    path.display()
                )));
            }
            Err(e) => {
                return Ok(ToolOutput::error(format!(
                    "edit: cannot read {}: {e}",
                    path.display()
                )));
            }
        };

        let occurrences = count_occurrences(&original, &old_text);
        if occurrences == 0 {
            return Ok(ToolOutput::error(format!(
                "edit: old_text not found in {} (must match exactly, including whitespace)",
                crate::util::display_path(ctx, &path)
            )));
        }
        if occurrences > 1 && !replace_all {
            return Ok(ToolOutput::error(format!(
                "edit: old_text matches {occurrences} times in {}; add more surrounding context or set replace_all=true",
                crate::util::display_path(ctx, &path)
            )));
        }

        authorize_mutation(
            "edit",
            &format!(
                "edit {} ({} replacement{})",
                crate::util::display_path(ctx, &path),
                occurrences,
                if occurrences == 1 { "" } else { "s" }
            ),
            ToolRisk::Mutating,
            ctx,
        )
        .await?;

        let updated = if replace_all {
            original.replace(&old_text, &new_text)
        } else {
            original.replacen(&old_text, &new_text, 1)
        };
        if let Err(e) = atomic_write(&path, updated.as_bytes(), true) {
            return Ok(ToolOutput::error(format!("edit: {e}")));
        }

        let replacements = if replace_all { occurrences } else { 1 };
        let old_lines: Vec<&str> = original.split('\n').collect();
        let new_lines: Vec<&str> = updated.split('\n').collect();
        let ops = lcs_diff(&old_lines, &new_lines);
        let summary = diff_summary_from_ops(&ops);
        let diff = unified_diff_from_ops(
            &crate::util::display_path(ctx, &path),
            &old_lines,
            &new_lines,
            &ops,
            2,
        );
        let mut content = format!(
            "edited {} ({} replacement{}): +{} -{}\n{}",
            crate::util::display_path(ctx, &path),
            replacements,
            if replacements == 1 { "" } else { "s" },
            summary.added,
            summary.removed,
            diff
        );
        if let Some(block) = append_lsp_diagnostics(&self.lsp, &path, &updated).await {
            content.push_str("\n\n");
            content.push_str(&block);
        }
        Ok(ToolOutput::ok(content).with_metadata(serde_json::json!({
            "path": path.display().to_string(),
            "replacements": replacements,
            "lines_added": summary.added,
            "lines_removed": summary.removed,
            "diff": diff,
        })))
    }
}

/// Count (possibly overlapping-free) occurrences of `needle` in `haystack`.
pub(crate) fn count_occurrences(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    let mut count = 0usize;
    let mut idx = 0usize;
    while let Some(pos) = haystack[idx..].find(needle) {
        count += 1;
        idx += pos + needle.len();
        if idx >= haystack.len() {
            break;
        }
    }
    count
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DiffStat {
    pub added: usize,
    pub removed: usize,
}

/// Longest-common-subsequence line diff statistic.
#[allow(dead_code)]
pub(crate) fn diff_summary(old: &[&str], new: &[&str]) -> DiffStat {
    let ops = lcs_diff(old, new);
    diff_summary_from_ops(&ops)
}

fn diff_summary_from_ops(ops: &[DiffOp]) -> DiffStat {
    let mut stat = DiffStat::default();
    for op in ops {
        match op {
            DiffOp::Insert(_) => stat.added += 1,
            DiffOp::Delete(_) => stat.removed += 1,
            DiffOp::Equal(..) => {}
        }
    }
    stat
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DiffOp {
    Equal(usize, usize),
    Delete(usize),
    Insert(usize),
}

/// Classic LCS table diff over lines. Produces a deterministic op list.
fn lcs_diff(old: &[&str], new: &[&str]) -> Vec<DiffOp> {
    let n = old.len();
    let m = new.len();
    // Guard against pathological memory: fall back to a naive replace-all.
    if n.saturating_mul(m) > 4_000_000 {
        let mut ops = Vec::with_capacity(n + m);
        for i in 0..n {
            ops.push(DiffOp::Delete(i));
        }
        for j in 0..m {
            ops.push(DiffOp::Insert(j));
        }
        return ops;
    }
    // Single flat `Vec<u32>` DP table (1 heap allocation, 4 B/cell instead of
    // `n + 1` nested `Vec<usize>` allocations at 8 B/cell).
    let cols = m + 1;
    let mut table = vec![0u32; (n + 1) * cols];
    for i in (0..n).rev() {
        let row = i * cols;
        let next_row = (i + 1) * cols;
        for j in (0..m).rev() {
            table[row + j] = if old[i] == new[j] {
                table[next_row + j + 1] + 1
            } else {
                table[next_row + j].max(table[row + j + 1])
            };
        }
    }
    let mut ops = Vec::with_capacity(n.max(m));
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if old[i] == new[j] {
            ops.push(DiffOp::Equal(i, j));
            i += 1;
            j += 1;
        } else if table[(i + 1) * cols + j] >= table[i * cols + j + 1] {
            ops.push(DiffOp::Delete(i));
            i += 1;
        } else {
            ops.push(DiffOp::Insert(j));
            j += 1;
        }
    }
    while i < n {
        ops.push(DiffOp::Delete(i));
        i += 1;
    }
    while j < m {
        ops.push(DiffOp::Insert(j));
        j += 1;
    }
    ops
}

/// Render a compact unified diff with `context` lines around each change.
#[allow(dead_code)]
pub(crate) fn unified_diff(path: &str, old: &[&str], new: &[&str], context: usize) -> String {
    let ops = lcs_diff(old, new);
    unified_diff_from_ops(path, old, new, &ops, context)
}

fn unified_diff_from_ops(
    path: &str,
    old: &[&str],
    new: &[&str],
    ops: &[DiffOp],
    context: usize,
) -> String {
    // Build hunk-able change positions.
    let mut changed: Vec<usize> = Vec::new();
    for (idx, op) in ops.iter().enumerate() {
        if !matches!(op, DiffOp::Equal(..)) {
            changed.push(idx);
        }
    }
    if changed.is_empty() {
        return String::new();
    }
    // Group change indices into hunk ranges (op-index ranges).
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    let mut start = changed[0].saturating_sub(context);
    let mut end = (changed[0] + context + 1).min(ops.len());
    for &c in &changed[1..] {
        let c_start = c.saturating_sub(context);
        let c_end = (c + context + 1).min(ops.len());
        if c_start <= end {
            end = end.max(c_end);
        } else {
            hunks.push((start, end));
            start = c_start;
            end = c_end;
        }
    }
    hunks.push((start, end));

    let old_pos: Vec<usize> = {
        let mut v = Vec::with_capacity(ops.len() + 1);
        let mut oi = 0usize;
        v.push(0);
        for op in ops {
            match op {
                DiffOp::Equal(..) | DiffOp::Delete(_) => oi += 1,
                DiffOp::Insert(_) => {}
            }
            v.push(oi);
        }
        v
    };
    let new_pos: Vec<usize> = {
        let mut v = Vec::with_capacity(ops.len() + 1);
        let mut ni = 0usize;
        v.push(0);
        for op in ops {
            match op {
                DiffOp::Equal(..) | DiffOp::Insert(_) => ni += 1,
                DiffOp::Delete(_) => {}
            }
            v.push(ni);
        }
        v
    };

    let mut out = String::new();
    out.push_str(&format!("--- a/{path}\n+++ b/{path}\n"));
    for (hs, he) in hunks {
        let old_start = old_pos[hs] + 1;
        let new_start = new_pos[hs] + 1;
        let old_count = old_pos[he] - old_pos[hs];
        let new_count = new_pos[he] - new_pos[hs];
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            old_start, old_count, new_start, new_count
        ));
        for op in &ops[hs..he] {
            match op {
                DiffOp::Equal(i, _) => out.push_str(&format!(" {}\n", old[*i])),
                DiffOp::Delete(i) => out.push_str(&format!("-{}\n", old[*i])),
                DiffOp::Insert(j) => out.push_str(&format!("+{}\n", new[*j])),
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::test_cwd;
    use porcupine_core::InteractionMode;

    #[tokio::test]
    async fn read_line_ranges_and_notices() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.txt");
        std::fs::write(&p, "one\ntwo\nthree\nfour\nfive\n").unwrap();
        let ctx = test_cwd(tmp.path());
        let tool = ReadTool::new();
        let out = tool
            .execute(
                serde_json::json!({"path": "a.txt", "offset": 2, "limit": 2}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("   2│ two"));
        assert!(out.content.contains("   3│ three"));
        assert!(!out.content.contains("one"));
        assert!(out.content.contains("more lines"));
        let meta = out.metadata.unwrap();
        assert_eq!(meta["start_line"], 2);
        assert_eq!(meta["end_line"], 3);
        assert_eq!(meta["total_lines"], 5);
    }

    #[tokio::test]
    async fn read_full_file_has_no_truncation_notice() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("b.txt"), "alpha\nbeta\n").unwrap();
        let ctx = test_cwd(tmp.path());
        let out = ReadTool::new()
            .execute(serde_json::json!({"path": "b.txt"}), &ctx)
            .await
            .unwrap();
        assert!(out.content.contains("   1│ alpha"));
        assert!(out.content.contains("   2│ beta"));
        assert!(!out.content.contains("more line"));
    }

    #[tokio::test]
    async fn read_missing_and_binary_and_directory_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_cwd(tmp.path());
        let tool = ReadTool::new();
        let missing = tool
            .execute(serde_json::json!({"path": "nope.txt"}), &ctx)
            .await
            .unwrap();
        assert!(missing.is_error);
        assert!(missing.content.contains("file not found"));

        std::fs::write(tmp.path().join("bin.dat"), [0u8, 1, 2, 3]).unwrap();
        let bin = tool
            .execute(serde_json::json!({"path": "bin.dat"}), &ctx)
            .await
            .unwrap();
        assert!(bin.is_error);
        assert!(bin.content.contains("binary"));

        let dir = tool
            .execute(serde_json::json!({"path": "."}), &ctx)
            .await
            .unwrap();
        assert!(dir.is_error);
        assert!(dir.content.contains("directory"));
    }

    #[tokio::test]
    async fn read_offset_past_end_errors() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("c.txt"), "a\nb\n").unwrap();
        let ctx = test_cwd(tmp.path());
        let out = ReadTool::new()
            .execute(serde_json::json!({"path": "c.txt", "offset": 99}), &ctx)
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("past end of file"));
    }

    #[tokio::test]
    async fn write_creates_parents_and_reports_created() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_cwd(tmp.path());
        let tool = WriteTool::new();
        let out = tool
            .execute(
                serde_json::json!({"path": "deep/dir/x.txt", "content": "hello\n"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        let meta = out.metadata.unwrap();
        assert_eq!(meta["created"], true);
        assert_eq!(meta["bytes"], 6);
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("deep/dir/x.txt")).unwrap(),
            "hello\n"
        );

        let again = tool
            .execute(
                serde_json::json!({"path": "deep/dir/x.txt", "content": "bye"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(again.metadata.unwrap()["created"], false);
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("deep/dir/x.txt")).unwrap(),
            "bye"
        );
    }

    #[tokio::test]
    async fn write_can_refuse_to_create_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_cwd(tmp.path());
        let out = WriteTool::new()
            .execute(
                serde_json::json!({"path": "missing/y.txt", "content": "x", "create_dirs": false}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("does not exist"));
    }

    #[tokio::test]
    async fn edit_replaces_unique_text_with_diff() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("code.rs");
        std::fs::write(&file, "fn main() {\n    println!(\"hi\");\n}\n").unwrap();
        let ctx = test_cwd(tmp.path());
        let out = EditTool::new()
            .execute(
                serde_json::json!({
                    "path": "code.rs",
                    "old_string": "println!(\"hi\")",
                    "new_string": "println!(\"bye\")"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        let meta = out.metadata.clone().unwrap();
        assert_eq!(meta["replacements"], 1);
        assert_eq!(meta["lines_added"], 1);
        assert_eq!(meta["lines_removed"], 1);
        let diff = meta["diff"].as_str().unwrap();
        assert!(diff.contains("-    println!(\"hi\");"));
        assert!(diff.contains("+    println!(\"bye\");"));
        assert!(diff.contains("@@"));
        assert!(out.content.contains("edited code.rs"));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "fn main() {\n    println!(\"bye\");\n}\n"
        );
    }

    #[tokio::test]
    async fn edit_rejects_ambiguous_and_missing_and_handles_replace_all() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("dup.txt");
        std::fs::write(&file, "x x x\n").unwrap();
        let ctx = test_cwd(tmp.path());
        let tool = EditTool::new();
        let amb = tool
            .execute(
                serde_json::json!({"path": "dup.txt", "old_text": "x", "new_text": "y"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(amb.is_error);
        assert!(amb.content.contains("matches 3 times"));

        let none = tool
            .execute(
                serde_json::json!({"path": "dup.txt", "old_text": "zzz", "new_text": "y"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(none.is_error);
        assert!(none.content.contains("not found"));

        let all = tool
            .execute(
                serde_json::json!({"path": "dup.txt", "old_text": "x", "new_text": "y", "replace_all": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!all.is_error, "{}", all.content);
        assert_eq!(all.metadata.unwrap()["replacements"], 3);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "y y y\n");
    }

    #[tokio::test]
    async fn edit_requires_approval_in_ask_mode() {
        use porcupine_core::{ApprovalCallback, ApprovalDecision, ApprovalRequest};
        struct Deny;
        #[async_trait]
        impl ApprovalCallback for Deny {
            async fn request_approval(&self, _r: ApprovalRequest) -> ApprovalDecision {
                ApprovalDecision::Deny
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("f.txt"), "abc").unwrap();
        let ctx = test_cwd(tmp.path())
            .with_mode(InteractionMode::Ask)
            .with_approval(std::sync::Arc::new(Deny));
        let res = EditTool::new()
            .execute(
                serde_json::json!({"path": "f.txt", "old_text": "a", "new_text": "z"}),
                &ctx,
            )
            .await;
        assert!(res.is_err());
        assert!(matches!(
            res.unwrap_err(),
            PorcupineError::ApprovalDenied(_)
        ));
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("f.txt")).unwrap(),
            "abc"
        );
    }

    #[test]
    fn unified_diff_matches_expected_shape() {
        let old = vec!["a", "b", "c", "d", "e"];
        let new = vec!["a", "b", "C", "d", "e"];
        let diff = unified_diff("f", &old, &new, 1);
        assert!(diff.starts_with("--- a/f\n+++ b/f\n"), "{diff}");
        assert!(diff.contains("@@ -2,3 +2,3 @@\n b\n-c\n+C\n d\n"), "{diff}");
        assert!(
            !diff.contains(" a\n"),
            "context window must start at the change: {diff}"
        );
        let stat = diff_summary(&old, &new);
        assert_eq!(stat.added, 1);
        assert_eq!(stat.removed, 1);
    }

    #[test]
    fn count_occurrences_counts_non_overlapping() {
        assert_eq!(count_occurrences("aaaa", "aa"), 2);
        assert_eq!(count_occurrences("abc", ""), 0);
        assert_eq!(count_occurrences("xyz", "q"), 0);
    }

    #[tokio::test]
    async fn read_image_returns_base64_attachment_with_detected_mime() {
        let tmp = tempfile::tempdir().unwrap();
        // Minimal valid PNG header + IHDR bytes (contains NUL bytes that used to trigger is_binary).
        let png: Vec<u8> = vec![
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
        ];
        std::fs::write(tmp.path().join("shot.png"), &png).unwrap();
        let ctx = test_cwd(tmp.path());
        let out = ReadTool::new()
            .execute(serde_json::json!({"path": "shot.png"}), &ctx)
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].mime_type, "image/png");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&out.images[0].data)
            .unwrap();
        assert_eq!(decoded, png);
    }
}
