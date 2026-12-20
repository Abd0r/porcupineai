//! `notebook_read`: parse and render Jupyter `.ipynb` notebooks as clean,
//! tagged, document-like text (matching TS `notebook-read.ts`).

use crate::util::{object_schema, opt_u64, req_str, resolve_path};
use async_trait::async_trait;
use porcupine_core::{Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait};
use serde_json::{json, Value};

/// Default character cap for any single cell output.
pub const DEFAULT_MAX_CELL_OUTPUT_CHARS: usize = 10_000;
const MAX_SOURCE_LINES: usize = 200;

/// Rendered notebook document plus counts of embedded images found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotebookRenderResult {
    pub text: String,
    pub cell_count: usize,
    pub image_count: usize,
}

fn join_field(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn cap_output(raw: &str, max_chars: usize, cell_idx: usize, out_idx: usize) -> String {
    let count = raw.chars().count();
    if count <= max_chars {
        return raw.to_string();
    }
    let head: String = raw.chars().take(max_chars.min(400)).collect();
    format!(
        "{head}\n[output truncated: {count} chars > {max_chars}; inspect with `jq '.cells[{cell_idx}].outputs[{out_idx}]' <file>`]"
    )
}

/// Parse raw `.ipynb` UTF-8 JSON bytes into a readable tagged representation.
/// Returns `None` if `bytes` is not a valid JSON object containing a `cells` array.
pub fn render_notebook_bytes(bytes: &[u8], max_cell_output_chars: usize) -> Option<NotebookRenderResult> {
    let root: Value = serde_json::from_slice(bytes).ok()?;
    let cells = root.get("cells")?.as_array()?;
    let mut out = String::new();
    let mut image_count = 0usize;

    for (idx, cell) in cells.iter().enumerate() {
        let num = idx + 1;
        let kind = cell
            .get("cell_type")
            .and_then(Value::as_str)
            .unwrap_or("raw");
        let exec = cell
            .get("execution_count")
            .and_then(Value::as_u64)
            .map(|n| format!(" [{n}]"))
            .unwrap_or_default();
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&format!("--- cell {num} ({kind}{exec}) ---\n"));

        let source = join_field(cell.get("source"));
        let lines: Vec<&str> = source.lines().collect();
        if lines.len() > MAX_SOURCE_LINES {
            for line in &lines[..MAX_SOURCE_LINES] {
                out.push_str(line);
                out.push('\n');
            }
            out.push_str(&format!(
                "[... {} more source lines omitted]\n",
                lines.len() - MAX_SOURCE_LINES
            ));
        } else if !source.is_empty() {
            out.push_str(&source);
            if !source.ends_with('\n') {
                out.push('\n');
            }
        }

        if let Some(outputs) = cell.get("outputs").and_then(Value::as_array) {
            for (oi, o) in outputs.iter().enumerate() {
                let otype = o.get("output_type").and_then(Value::as_str).unwrap_or("");
                match otype {
                    "stream" => {
                        let name = o.get("name").and_then(Value::as_str).unwrap_or("stdout");
                        let text = join_field(o.get("text"));
                        if !text.is_empty() {
                            let body = cap_output(text.trim_end(), max_cell_output_chars, idx, oi);
                            out.push_str(&format!("[{name}]\n{body}\n"));
                        }
                    }
                    "execute_result" | "display_data" => {
                        if let Some(data) = o.get("data").and_then(Value::as_object) {
                            if let Some(plain) = data.get("text/plain") {
                                let text = join_field(Some(plain));
                                if !text.trim().is_empty() {
                                    let body = cap_output(
                                        text.trim_end(),
                                        max_cell_output_chars,
                                        idx,
                                        oi,
                                    );
                                    out.push_str(&format!("[output]\n{body}\n"));
                                }
                            }
                            for mime in ["image/png", "image/jpeg", "image/svg+xml"] {
                                if let Some(v) = data.get(mime) {
                                    let b64_len = join_field(Some(v)).len();
                                    image_count += 1;
                                    out.push_str(&format!(
                                        "[image #{image_count}: {mime}, ~{b64_len} bytes base64]\n"
                                    ));
                                }
                            }
                        }
                    }
                    "error" => {
                        let ename = o.get("ename").and_then(Value::as_str).unwrap_or("Error");
                        let evalue = o.get("evalue").and_then(Value::as_str).unwrap_or("");
                        out.push_str(&format!("[error] {ename}: {evalue}\n"));
                        if let Some(tb) = o.get("traceback").and_then(Value::as_array) {
                            let joined = tb
                                .iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join("\n");
                            if !joined.is_empty() {
                                let body = cap_output(&joined, max_cell_output_chars, idx, oi);
                                out.push_str(&format!("{body}\n"));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    Some(NotebookRenderResult {
        text: out,
        cell_count: cells.len(),
        image_count,
    })
}

/// Standalone `notebook_read` tool.
#[derive(Debug, Default, Clone, Copy)]
pub struct NotebookReadTool;

impl NotebookReadTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ToolTrait for NotebookReadTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "notebook_read".to_string(),
            description: "Parse and read a Jupyter notebook (.ipynb) as numbered markdown/code \
                          cells with inline text outputs and image placeholders."
                .to_string(),
            parameters: object_schema(
                json!({
                    "path": { "type": "string", "description": "Path to the .ipynb file" },
                    "max_cell_output_chars": {
                        "type": "integer",
                        "description": "Max characters per cell output (default 10000)"
                    }
                }),
                &["path"],
            ),
            risk: ToolRisk::ReadOnly,
            category: "fs".to_string(),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let raw_path = req_str(&args, "notebook_read", "path")?;
        let cap = opt_u64(
            &args,
            "max_cell_output_chars",
            DEFAULT_MAX_CELL_OUTPUT_CHARS as u64,
        )
        .clamp(200, 100_000) as usize;
        let path = resolve_path(ctx, &raw_path);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                return Ok(ToolOutput::error(format!(
                    "notebook_read: cannot read {}: {e}",
                    path.display()
                )));
            }
        };
        let Some(rendered) = render_notebook_bytes(&bytes, cap) else {
            return Ok(ToolOutput::error(format!(
                "notebook_read: {} is not a valid Jupyter notebook JSON",
                path.display()
            )));
        };
        Ok(ToolOutput::ok(rendered.text).with_metadata(json!({
            "cells": rendered.cell_count,
            "images": rendered.image_count,
            "path": path.display().to_string(),
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_markdown_code_and_outputs() {
        let nb = json!({
            "cells": [
                { "cell_type": "markdown", "source": ["# Title\n", "hello"] },
                {
                    "cell_type": "code",
                    "execution_count": 2,
                    "source": ["print(1 + 1)"],
                    "outputs": [
                        { "output_type": "stream", "name": "stdout", "text": ["2\n"] },
                        { "output_type": "display_data", "data": { "image/png": "AAAA" } }
                    ]
                }
            ]
        });
        let res = render_notebook_bytes(nb.to_string().as_bytes(), 1000).unwrap();
        assert_eq!(res.cell_count, 2);
        assert_eq!(res.image_count, 1);
        assert!(res.text.contains("--- cell 1 (markdown) ---"));
        assert!(res.text.contains("# Title\nhello"));
        assert!(res.text.contains("--- cell 2 (code [2]) ---"));
        assert!(res.text.contains("[stdout]\n2"));
        assert!(res.text.contains("image/png"));
    }

    #[test]
    fn truncates_huge_output_with_jq_pointer() {
        let big = "x".repeat(2000);
        let nb = json!({
            "cells": [{
                "cell_type": "code",
                "source": "big",
                "outputs": [{ "output_type": "stream", "text": big }]
            }]
        });
        let res = render_notebook_bytes(nb.to_string().as_bytes(), 500).unwrap();
        assert!(res.text.contains("jq '.cells[0].outputs[0]'"));
    }
}
