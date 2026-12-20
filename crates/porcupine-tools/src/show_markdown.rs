//! `show_markdown`: render a markdown document to the user.
//!
//! The TypeScript original (`packages/coding-agent/src/core/tools/show-markdown.ts`)
//! opens a full-screen markdown viewer and hands it the raw document. This
//! runtime has no viewer widget, so the tool renders the document to plain
//! text instead: headings, lists, code fences and block quotes are left
//! intact, while pipe tables are normalized into aligned ASCII tables so the
//! result reads well in a terminal, in the TUI transcript and in the HTTP API.
//!
//! The pure helper [`render_markdown_ascii`] does the work and is covered by
//! unit tests; [`ShowMarkdownTool`] is the `ToolTrait` wrapper that validates
//! the arguments (`title` + `markdown`), enforces the size cap and reports the
//! render metadata.

use crate::util::{object_schema, opt_str};
use async_trait::async_trait;
use porcupine_core::{Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait};

/// Maximum accepted markdown size, in bytes (200 KiB, matching
/// `SHOW_MARKDOWN_MAX_BYTES` in the TypeScript tool).
pub const SHOW_MARKDOWN_MAX_BYTES: usize = 200 * 1024;

/// Default render width used by the tool when the caller does not override it.
pub const DEFAULT_RENDER_WIDTH: usize = 100;

/// Smallest render width accepted (narrower widths would make tables useless).
pub const MIN_RENDER_WIDTH: usize = 20;

/// Title used when the caller passes none.
pub const DEFAULT_TITLE: &str = "Markdown";

/// Name of the tool as seen by the model.
pub const TOOL_NAME: &str = "show_markdown";

/// Trim a title, falling back to [`DEFAULT_TITLE`] when it is empty.
pub fn resolve_title(title: Option<&str>) -> String {
    title
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .unwrap_or(DEFAULT_TITLE)
        .to_string()
}

/// Render a markdown document to terminal-friendly ASCII.
///
/// * Pipe tables (`| a | b |` followed by a `|---|:-:|` separator row) are
///   rewritten as aligned ASCII tables: every column is padded to its widest
///   cell, and the whole table is bounded by `max_width` characters.
/// * Everything else — headings, lists, fenced code blocks, block quotes,
///   plain paragraphs — passes through byte for byte.
///
/// Never panics: malformed tables degrade to their original lines.
pub fn render_markdown_ascii(markdown: &str, max_width: usize) -> String {
    let max_width = max_width.max(MIN_RENDER_WIDTH);
    let normalized = markdown.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    let mut in_fence = false;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();

        // Fenced code blocks are copied verbatim: a `|` inside a fence is not
        // a table.
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            out.push(line.to_string());
            i += 1;
            continue;
        }

        if !in_fence {
            if let Some(rendered) = try_render_table(&lines, i, max_width) {
                let (block, next) = rendered;
                out.extend(block);
                i = next;
                continue;
            }
        }

        out.push(line.to_string());
        i += 1;
    }

    out.join("\n")
}

/// Try to render the table starting at `lines[start]`.
///
/// Returns the rendered block plus the index of the first line after the
/// table, or `None` when the lines are not a table (the caller then emits the
/// line unchanged).
fn try_render_table(
    lines: &[&str],
    start: usize,
    max_width: usize,
) -> Option<(Vec<String>, usize)> {
    let header = parse_row(lines[start])?;
    let separator = lines.get(start + 1)?;
    if !is_separator_row(separator) {
        return None;
    }
    // Separator column count must line up with the header, otherwise this is
    // not a real table.
    let sep_cells = split_cells(separator);
    if sep_cells.len() != header.len() {
        return None;
    }
    let aligns: Vec<Alignment> = sep_cells.iter().map(|c| alignment_of(c)).collect();

    let mut rows: Vec<Vec<String>> = vec![header];
    let mut end = start + 2;
    while end < lines.len() {
        let candidate = lines[end];
        if candidate.trim().is_empty() || !candidate.contains('|') {
            break;
        }
        // A fence or heading terminates the table even when it contains a pipe.
        let trimmed = candidate.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") || trimmed.starts_with('#') {
            break;
        }
        match parse_row(candidate) {
            Some(cells) => {
                rows.push(cells);
                end += 1;
            }
            None => break,
        }
    }

    let columns = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    if columns == 0 {
        return None;
    }
    // Pad ragged rows up to the widest row.
    for row in rows.iter_mut() {
        row.resize(columns, String::new());
    }
    // Extend the alignment list to cover every column.
    let mut aligns = aligns;
    aligns.resize(columns, Alignment::Left);

    let widths = column_widths(&rows, columns, max_width);
    let mut block: Vec<String> = Vec::with_capacity(rows.len() + 1);
    block.push(render_row(&rows[0], &widths, &aligns));
    block.push(render_separator(&widths));
    for row in rows.iter().skip(1) {
        block.push(render_row(row, &widths, &aligns));
    }
    Some((block, end))
}

/// How a column's cells are aligned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Alignment {
    Left,
    Center,
    Right,
}

fn alignment_of(separator_cell: &str) -> Alignment {
    let cell = separator_cell.trim();
    match (cell.starts_with(':'), cell.ends_with(':')) {
        (true, true) => Alignment::Center,
        (false, true) => Alignment::Right,
        _ => Alignment::Left,
    }
}

/// Split one table row into trimmed cells. Returns `None` when the line has no
/// pipe at all.
fn parse_row(line: &str) -> Option<Vec<String>> {
    if !line.contains('|') {
        return None;
    }
    Some(
        split_cells(line)
            .into_iter()
            .map(|c| c.trim().to_string())
            .collect(),
    )
}

/// Split a `| a | b |` line into its cells, dropping the optional leading and
/// trailing pipes.
fn split_cells(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let trimmed = trimmed.strip_suffix('|').unwrap_or(trimmed);
    trimmed.split('|').map(|c| c.to_string()).collect()
}

/// True when every cell of `line` is a markdown separator cell
/// (`---`, `:--`, `--:`, `:-:`), i.e. a header underline.
fn is_separator_row(line: &str) -> bool {
    if !line.contains('-') {
        return false;
    }
    let cells = split_cells(line);
    if cells.is_empty() {
        return false;
    }
    cells.iter().all(|cell| {
        let cell = cell.trim();
        !cell.is_empty()
            && cell.chars().any(|c| c == '-')
            && cell.chars().all(|c| matches!(c, '-' | ':'))
    })
}

/// Column widths padded to the widest cell, shrunk when the total would
/// exceed `max_width`.
fn column_widths(rows: &[Vec<String>], columns: usize, max_width: usize) -> Vec<usize> {
    let mut widths = vec![1usize; columns];
    for row in rows {
        for (idx, cell) in row.iter().enumerate() {
            let width = cell.chars().count();
            if width > widths[idx] {
                widths[idx] = width;
            }
        }
    }
    // Each column costs `width + 3` (space, content, space, pipe).
    let overhead = 3 * columns + 1;
    let content_budget = max_width.saturating_sub(overhead);
    let total: usize = widths.iter().sum();
    if total > content_budget && columns > 0 {
        // Shrink the widest columns first until the table fits.
        while widths.iter().sum::<usize>() > content_budget {
            let Some((widest, _)) = widths
                .iter()
                .enumerate()
                .filter(|(_, w)| **w > 1)
                .max_by_key(|(_, w)| **w)
            else {
                break;
            };
            widths[widest] -= 1;
        }
    }
    widths
}

fn render_row(cells: &[String], widths: &[usize], aligns: &[Alignment]) -> String {
    let mut out = String::from("|");
    for (idx, width) in widths.iter().enumerate() {
        let cell = cells.get(idx).map(String::as_str).unwrap_or("");
        let padded = pad_cell(
            cell,
            *width,
            aligns.get(idx).copied().unwrap_or(Alignment::Left),
        );
        out.push(' ');
        out.push_str(&padded);
        out.push(' ');
        out.push('|');
    }
    out
}

fn render_separator(widths: &[usize]) -> String {
    let mut out = String::from("|");
    for width in widths {
        out.push(' ');
        out.push_str(&"-".repeat(*width));
        out.push(' ');
        out.push('|');
    }
    out
}

/// Truncate `cell` to `width` characters and pad it according to `align`.
fn pad_cell(cell: &str, width: usize, align: Alignment) -> String {
    let mut text = cell.to_string();
    let count = text.chars().count();
    if count > width {
        // Truncate with an ellipsis marker, keeping the cell exactly `width`.
        let keep = width.saturating_sub(1);
        text = text.chars().take(keep).collect::<String>();
        if width > 0 {
            text.push('…');
        }
    }
    let count = text.chars().count();
    let pad = width.saturating_sub(count);
    match align {
        Alignment::Right => format!("{}{}", " ".repeat(pad), text),
        Alignment::Center => {
            let left = pad / 2;
            let right = pad - left;
            format!("{}{}{}", " ".repeat(left), text, " ".repeat(right))
        }
        Alignment::Left => format!("{}{}", text, " ".repeat(pad)),
    }
}

/// Build the notice block shown to the user: title banner, rendered body and
/// a short footer. `max_width` bounds the table rendering only.
fn render_notice(title: &str, markdown: &str, max_width: usize) -> (String, usize) {
    let rendered = render_markdown_ascii(markdown, max_width);
    let line_count = rendered.lines().count();
    let mut out = String::new();
    out.push_str("=== ");
    out.push_str(title);
    out.push_str(" ===\n");
    out.push_str(&rendered);
    if !rendered.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!(
        "=== end {title} ({line_count} lines, {} chars) ===",
        markdown.chars().count()
    ));
    (out, line_count)
}

/// `show_markdown` tool: render an inline markdown document for the user.
#[derive(Debug, Default, Clone, Copy)]
pub struct ShowMarkdownTool;

impl ShowMarkdownTool {
    /// New tool instance (stateless).
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ToolTrait for ShowMarkdownTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: TOOL_NAME.to_string(),
            description: "Display a markdown document (file path or inline content) to the user in \
a full-screen scrollable rendered viewer. Pass either `path` to a local .md file, `content` \
(or `markdown`), and an optional `title`. Use this to present plans, reports, or docs instead \
of dumping raw markdown into the reply."
                .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "path": {
                        "type": "string",
                        "description": "Path to a local markdown file to display (max 200 KB)"
                    },
                    "content": {
                        "type": "string",
                        "description": "Raw markdown content to display (max 200 KB)"
                    },
                    "markdown": {
                        "type": "string",
                        "description": "Alias for `content` (raw markdown document to display, max 200 KB)"
                    },
                    "title": {
                        "type": "string",
                        "description": "Title shown in the viewer title bar (defaults to the file name or \"Markdown\")"
                    },
                    "width": {
                        "type": "number",
                        "description": "Optional table render width in characters (default 100, min 20)"
                    }
                }),
                &[],
            ),
            risk: ToolRisk::ReadOnly,
            category: "output".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let inline = opt_str(&args, "content").or_else(|| opt_str(&args, "markdown"));
        let path_arg = opt_str(&args, "path");
        let (markdown, resolved_path) = if let Some(text) = inline {
            (text, None)
        } else if let Some(raw_path) = path_arg.filter(|p| !p.trim().is_empty()) {
            let candidate = std::path::PathBuf::from(&raw_path);
            let full = if candidate.is_absolute() {
                candidate
            } else {
                ctx.cwd.join(candidate)
            };
            match tokio::fs::metadata(&full).await {
                Ok(meta) => {
                    if meta.len() as usize > SHOW_MARKDOWN_MAX_BYTES {
                        return Ok(ToolOutput::error(format!(
                            "{TOOL_NAME}: file is {} bytes, which exceeds the {}KB limit",
                            meta.len(),
                            SHOW_MARKDOWN_MAX_BYTES / 1024
                        )));
                    }
                }
                Err(e) => {
                    return Ok(ToolOutput::error(format!(
                        "{TOOL_NAME}: cannot read '{}': {e}",
                        full.display()
                    )));
                }
            }
            match tokio::fs::read_to_string(&full).await {
                Ok(text) => (text, Some(full.display().to_string())),
                Err(e) => {
                    return Ok(ToolOutput::error(format!(
                        "{TOOL_NAME}: failed to read '{}': {e}",
                        full.display()
                    )));
                }
            }
        } else {
            return Ok(ToolOutput::error(format!(
                "{TOOL_NAME}: missing required field `path`, `content`, or `markdown`"
            )));
        };
        if markdown.trim().is_empty() {
            return Ok(ToolOutput::error(format!(
                "{TOOL_NAME}: `markdown` must not be empty"
            )));
        }
        let bytes = markdown.len();
        if bytes > SHOW_MARKDOWN_MAX_BYTES {
            return Ok(ToolOutput::error(format!(
                "{TOOL_NAME}: document is {bytes} bytes, which exceeds the {}KB limit \
({SHOW_MARKDOWN_MAX_BYTES} bytes)",
                SHOW_MARKDOWN_MAX_BYTES / 1024
            )));
        }
        let default_from_path = resolved_path.as_deref().and_then(|p| {
            std::path::Path::new(p)
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
        });
        let title = resolve_title(
            opt_str(&args, "title")
                .as_deref()
                .or(default_from_path.as_deref()),
        );
        let width = args
            .get("width")
            .and_then(|v| v.as_u64())
            .map(|w| w as usize)
            .unwrap_or(DEFAULT_RENDER_WIDTH)
            .max(MIN_RENDER_WIDTH);

        let (content, line_count) = render_notice(&title, &markdown, width);
        Ok(ToolOutput::ok(content).with_metadata(serde_json::json!({
            "title": title,
            "bytes": bytes,
            "chars": markdown.chars().count(),
            "lines": line_count,
            "width": width,
            "truncated": false,
            "markdown_viewer": {
                "title": title,
                "content": markdown,
                "path": resolved_path,
            }
        })))
    }

    fn read_only(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::test_cwd;

    fn ctx(dir: &std::path::Path) -> ToolContext {
        test_cwd(dir)
    }

    async fn call(args: serde_json::Value) -> ToolOutput {
        let tmp = tempfile::tempdir().unwrap();
        let tool = ShowMarkdownTool::new();
        tool.execute(args, &ctx(tmp.path())).await.unwrap()
    }

    #[test]
    fn tool_definition_is_read_only_and_named() {
        let def = ShowMarkdownTool::new().definition();
        assert_eq!(def.name, "show_markdown");
        assert_eq!(def.risk, ToolRisk::ReadOnly);
        assert!(def.description.contains("markdown"));
        assert_eq!(def.parameters["required"], serde_json::json!([]));
        assert_eq!(def.parameters["properties"]["title"]["type"], "string");
        assert_eq!(def.parameters["properties"]["path"]["type"], "string");
        assert_eq!(def.parameters["properties"]["content"]["type"], "string");
        assert_eq!(def.parameters["properties"]["markdown"]["type"], "string");
        assert!(ShowMarkdownTool::new().read_only());
    }

    #[test]
    fn table_cells_are_padded_to_the_widest_column() {
        let md = "| a | b |\n|---|---|\n| 1 | two |\n| three | 4 |";
        let out = render_markdown_ascii(md, 100);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 4, "{out}");
        // Widest col 1 = "three" (5), widest col 2 = "two" (3).
        assert_eq!(lines[0], "| a     | b   |");
        assert_eq!(lines[1], "| ----- | --- |");
        assert_eq!(lines[2], "| 1     | two |");
        assert_eq!(lines[3], "| three | 4   |");
        // Every row has identical width.
        let width = lines[0].chars().count();
        for line in &lines {
            assert_eq!(line.chars().count(), width, "{line:?}");
        }
    }

    #[test]
    fn ragged_rows_are_padded_to_the_header_width() {
        let md = "| name | note |\n|---|---|\n| x |\n| y | y note | extra |";
        let out = render_markdown_ascii(md, 100);
        let lines: Vec<&str> = out.lines().collect();
        // The last row introduced a third column, so the table has 3 columns.
        assert_eq!(lines[0].chars().count(), lines[2].chars().count(), "{out}");
        assert_eq!(lines[1].matches('|').count(), 4, "{out}");
        assert_eq!(lines[2].matches('|').count(), 4, "{out}");
        assert_eq!(lines[0].matches('|').count(), 4, "{out}");
        assert!(lines[2].starts_with("| x    |        |"), "{out}");
    }

    #[test]
    fn alignment_markers_are_honoured() {
        let md = "| left | center | right |\n|:---|:---:|---:|\n| a | b | c |";
        let out = render_markdown_ascii(md, 100);
        let lines: Vec<&str> = out.lines().collect();
        // middle column centered: width 6 ("center"), "b" padded 2/3.
        assert!(lines[2].contains("|   b    |"), "{out}");
        // right column right-aligned: width 5 ("right"), "c" padded left.
        assert!(lines[2].ends_with("|     c |"), "{out}");
    }

    #[test]
    fn non_table_markdown_passes_through_unchanged() {
        let md = "# Title\n\nSome text with a | pipe but no separator.\n\n- one\n- two\n\n```rust\nfn main() {}\n```\n\n> quote | not a table";
        let out = render_markdown_ascii(md, 100);
        assert_eq!(out, md);
    }

    #[test]
    fn pipes_inside_code_fences_are_not_tables() {
        let md = "```\n| a | b |\n|---|---|\n| 1 | 2 |\n```";
        let out = render_markdown_ascii(md, 100);
        assert_eq!(out, md);
    }

    #[test]
    fn table_followed_by_prose_stops_at_the_blank_line() {
        let md = "| a | b |\n|---|---|\n| 1 | 2 |\n\nAfter the table.";
        let out = render_markdown_ascii(md, 100);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "| a | b |");
        assert_eq!(lines[1], "| - | - |");
        assert_eq!(lines[2], "| 1 | 2 |");
        assert_eq!(lines[3], "");
        assert_eq!(lines[4], "After the table.");
    }

    #[test]
    fn malformed_tables_degrade_to_the_original_lines() {
        // Separator column count mismatch -> not a table.
        let md = "| a | b |\n|---|\n| 1 | 2 |";
        assert_eq!(render_markdown_ascii(md, 100), md);
        // No separator row at all.
        let md = "| a | b |\n| 1 | 2 |";
        assert_eq!(render_markdown_ascii(md, 100), md);
        // Bare pipes / empty cells never panic.
        let md = "|\n|\n";
        let _ = render_markdown_ascii(md, 100);
        let md = "||||\n|-|-|-|-|\n||||";
        let _ = render_markdown_ascii(md, 100);
        // Unicode cells are measured in chars, not bytes.
        let md = "| é | 日本 |\n|---|---|\n| ü | x |";
        let out = render_markdown_ascii(md, 100);
        assert!(out.contains("日本"), "{out}");
    }

    #[test]
    fn narrow_width_shrinks_columns_and_truncates_cells() {
        let md = "| column one | column two | column three |\n|---|---|---|\n| aaaaaaaaaa | bbbbbbbbbb | cccccccccc |";
        let out = render_markdown_ascii(md, 30);
        for line in out.lines() {
            assert!(
                line.chars().count() <= 30 + 1,
                "line too wide: {line:?} ({})",
                line.chars().count()
            );
        }
        assert!(out.contains('…'), "expected truncation: {out}");
    }

    #[test]
    fn width_is_floored_to_the_minimum() {
        let md = "| a | b |\n|---|---|\n| 1 | 2 |";
        let out = render_markdown_ascii(md, 0);
        assert!(out.contains("| a | b |"), "{out}");
    }

    #[test]
    fn empty_markdown_renders_empty() {
        assert_eq!(render_markdown_ascii("", 100), "");
        assert_eq!(render_markdown_ascii("   \n  ", 100), "   \n  ");
    }

    #[test]
    fn crlf_input_is_normalized() {
        let md = "| a | b |\r\n|---|---|\r\n| 1 | 2 |";
        let out = render_markdown_ascii(md, 100);
        assert!(!out.contains('\r'), "{out}");
        assert_eq!(out.lines().count(), 3);
    }

    #[tokio::test]
    async fn execute_renders_a_titled_notice() {
        let out = call(serde_json::json!({
            "title": "  Q3 report  ",
            "markdown": "# Findings\n\n| metric | value |\n|---|---|\n| latency | 12ms |\n"
        }))
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.starts_with("=== Q3 report ===\n"),
            "{}",
            out.content
        );
        assert!(out.content.contains("# Findings"), "{}", out.content);
        assert!(
            out.content.contains("| metric  | value |"),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("| latency | 12ms  |"),
            "{}",
            out.content
        );
        assert!(out.content.contains("=== end Q3 report"), "{}", out.content);
        let meta = out.metadata.unwrap();
        assert_eq!(meta["title"], "Q3 report");
        assert_eq!(meta["truncated"], false);
        assert!(meta["lines"].as_u64().unwrap() >= 5);
    }

    #[tokio::test]
    async fn execute_defaults_the_title() {
        let out = call(serde_json::json!({"markdown": "hello"})).await;
        assert!(!out.is_error);
        assert!(
            out.content.starts_with("=== Markdown ==="),
            "{}",
            out.content
        );
        assert_eq!(out.metadata.unwrap()["title"], "Markdown");
    }

    #[tokio::test]
    async fn execute_rejects_empty_markdown() {
        for args in [
            serde_json::json!({"markdown": ""}),
            serde_json::json!({"markdown": "   \n\t "}),
        ] {
            let out = call(args).await;
            assert!(out.is_error, "{}", out.content);
            assert!(out.content.contains("must not be empty"), "{}", out.content);
        }
    }

    #[tokio::test]
    async fn execute_rejects_a_missing_markdown_argument() {
        let out = call(serde_json::json!({"title": "no body"})).await;
        assert!(out.is_error);
        assert!(out.content.contains("markdown"), "{}", out.content);
    }

    #[tokio::test]
    async fn execute_rejects_a_document_over_the_size_cap() {
        let big = "x".repeat(SHOW_MARKDOWN_MAX_BYTES + 1);
        let out = call(serde_json::json!({"markdown": big})).await;
        assert!(out.is_error);
        assert!(out.content.contains("exceeds"), "{}", out.content);
        assert!(
            out.content
                .contains(&format!("{}KB", SHOW_MARKDOWN_MAX_BYTES / 1024)),
            "{}",
            out.content
        );
    }

    #[tokio::test]
    async fn execute_accepts_a_document_at_the_size_cap() {
        let exact = "x".repeat(SHOW_MARKDOWN_MAX_BYTES);
        let out = call(serde_json::json!({"markdown": exact})).await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.metadata.unwrap()["bytes"], SHOW_MARKDOWN_MAX_BYTES);
    }

    #[tokio::test]
    async fn execute_never_panics_on_malformed_markdown() {
        for md in [
            "|",
            "||\n|-|",
            "| a |\n|--|--|\n| b | c | d |",
            "```\nunterminated fence",
            "| a | b |\n|---|---|\n",
            "\u{feff}| a | b |\n|---|---|\n| 1 | 2 |",
        ] {
            let out = call(serde_json::json!({"markdown": md})).await;
            assert!(
                !out.is_error,
                "unexpected error for {md:?}: {}",
                out.content
            );
        }
    }

    #[tokio::test]
    async fn execute_honours_an_explicit_width() {
        let md = "| a | b |\n|---|---|\n| aaaaaaaaaa | bbbbbbbbbb |";
        let out = call(serde_json::json!({"markdown": md, "width": 24})).await;
        assert!(!out.is_error);
        assert_eq!(out.metadata.unwrap()["width"], 24);
    }
}
