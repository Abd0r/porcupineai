//! Shared helpers for argument parsing, path resolution and small formatting
//! utilities used by every tool in this crate.

use porcupine_core::{PorcupineError, Result, ToolContext};
use std::path::{Component, Path, PathBuf};

/// Fetch a required string argument.
pub fn req_str(args: &serde_json::Value, tool: &str, key: &str) -> Result<String> {
    match args.get(key) {
        Some(serde_json::Value::String(s)) => Ok(s.clone()),
        Some(other) if !other.is_null() => Ok(match other {
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Bool(b) => b.to_string(),
            _ => other.to_string(),
        }),
        _ => Err(PorcupineError::tool_args(
            tool,
            format!("missing required string argument `{key}`"),
        )),
    }
}

/// Fetch an optional string argument.
pub fn opt_str(args: &serde_json::Value, key: &str) -> Option<String> {
    match args.get(key) {
        Some(serde_json::Value::String(s)) => Some(s.clone()),
        Some(serde_json::Value::Number(n)) => Some(n.to_string()),
        Some(serde_json::Value::Bool(b)) => Some(b.to_string()),
        _ => None,
    }
}

/// Fetch an optional string argument, treating empty/whitespace as absent.
pub fn opt_nonempty(args: &serde_json::Value, key: &str) -> Option<String> {
    opt_str(args, key).filter(|s| !s.trim().is_empty())
}

/// Fetch a string from the first present key (alias support).
pub fn req_str_alias(args: &serde_json::Value, tool: &str, keys: &[&str]) -> Result<String> {
    for key in keys {
        if let Some(v) = args.get(*key) {
            if !v.is_null() {
                return req_str(args, tool, key);
            }
        }
    }
    Err(PorcupineError::tool_args(
        tool,
        format!("missing required string argument `{}`", keys.join("` or `")),
    ))
}

/// Fetch an optional u64 argument with a default and clamp.
pub fn opt_u64(args: &serde_json::Value, key: &str, default: u64) -> u64 {
    match args.get(key) {
        Some(serde_json::Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
            .unwrap_or(default),
        Some(serde_json::Value::String(s)) => s.trim().parse::<u64>().unwrap_or(default),
        _ => default,
    }
}

/// Fetch an optional bool argument.
pub fn opt_bool(args: &serde_json::Value, key: &str, default: bool) -> bool {
    match args.get(key) {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => true,
            "false" | "0" | "no" => false,
            _ => default,
        },
        Some(serde_json::Value::Number(n)) => n.as_i64().map(|v| v != 0).unwrap_or(default),
        _ => default,
    }
}

/// Expand a leading `~` or `~/...` against `$HOME`.
pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home);
            }
        }
        return PathBuf::from(raw);
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home).join(rest);
            }
        }
    }
    PathBuf::from(raw)
}

/// Resolve a user-supplied path against the context cwd (with `~` expansion).
pub fn resolve_path(ctx: &ToolContext, raw: &str) -> PathBuf {
    let expanded = expand_tilde(raw.trim());
    if expanded.is_absolute() {
        expanded
    } else {
        let cwd = if ctx.cwd.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            ctx.cwd.clone()
        };
        cwd.join(expanded)
    }
}

/// Best-effort lexical normalization (removes `.` and resolves `..` without
/// touching the filesystem) used for display paths.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Lexically normalize a user-supplied path against the context cwd.
pub fn resolve(ctx: &ToolContext, raw: &str) -> PathBuf {
    normalize_lexical(&resolve_path(ctx, raw))
}

/// Display a path relative to `ctx.cwd` when possible.
pub fn display_path(ctx: &ToolContext, path: &Path) -> String {
    let cwd = normalize_lexical(&ctx.cwd);
    let path = normalize_lexical(path);
    match path.strip_prefix(&cwd) {
        Ok(rel) if !rel.as_os_str().is_empty() => rel.to_string_lossy().replace('\\', "/"),
        _ => path.to_string_lossy().replace('\\', "/"),
    }
}

/// Truncate a string to at most `max_chars` characters (char-boundary safe)
/// appending an ellipsis marker when truncated.
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            return out;
        }
        out.push(ch);
    }
    out
}

/// Decode the handful of HTML entities that show up in search snippets.
pub fn decode_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        let tail = &rest[idx..];
        let semi = tail.find(';').filter(|p| *p <= 12);
        let Some(semi) = semi else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..semi];
        let replacement: Option<String> = match entity {
            "amp" => Some("&".to_string()),
            "lt" => Some("<".to_string()),
            "gt" => Some(">".to_string()),
            "quot" => Some("\"".to_string()),
            "apos" => Some("'".to_string()),
            "nbsp" => Some(" ".to_string()),
            "hellip" => Some("…".to_string()),
            "mdash" => Some("—".to_string()),
            "ndash" => Some("–".to_string()),
            "copy" => Some("©".to_string()),
            "reg" => Some("®".to_string()),
            other => {
                if let Some(hex) = other
                    .strip_prefix("#x")
                    .or_else(|| other.strip_prefix("#X"))
                {
                    u32::from_str_radix(hex, 16)
                        .ok()
                        .and_then(char::from_u32)
                        .map(|c| c.to_string())
                } else if let Some(dec) = other.strip_prefix('#') {
                    dec.parse::<u32>()
                        .ok()
                        .and_then(char::from_u32)
                        .map(|c| c.to_string())
                } else {
                    None
                }
            }
        };
        match replacement {
            Some(r) => {
                out.push_str(&r);
                rest = &tail[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Collapse ASCII/unicode whitespace runs into single spaces and trim.
pub fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_space = true;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(ch);
            last_space = false;
        }
    }
    out.trim().to_string()
}

/// Downscale and JPEG-compress oversized vision images (> 512 KiB, e.g. Retina
/// screenshots) using macOS `sips` (max edge 1568px, quality 82) to cut wire
/// bandwidth and session-DB bloat by ~15-18x with zero new crate dependencies.
/// Falls back to the original bytes on non-macOS or if `sips` fails.
pub fn prepare_vision_image(path: &Path, raw_bytes: &[u8], mime: &str) -> (String, Vec<u8>) {
    const COMPRESS_THRESHOLD_BYTES: usize = 512 * 1024;
    if raw_bytes.len() <= COMPRESS_THRESHOLD_BYTES || !cfg!(target_os = "macos") {
        return (mime.to_string(), raw_bytes.to_vec());
    }
    let tmp_out = std::env::temp_dir().join(format!(
        "porcupine-vision-{}-{}.jpg",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let ok = std::process::Command::new("sips")
        .args(["-Z", "1568", "-s", "format", "jpeg", "-s", "formatOptions", "82"])
        .arg(path)
        .arg("--out")
        .arg(&tmp_out)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let result = if ok {
        match std::fs::read(&tmp_out) {
            Ok(compressed) if !compressed.is_empty() && compressed.len() < raw_bytes.len() => {
                ("image/jpeg".to_string(), compressed)
            }
            _ => (mime.to_string(), raw_bytes.to_vec()),
        }
    } else {
        (mime.to_string(), raw_bytes.to_vec())
    };
    let _ = std::fs::remove_file(&tmp_out);
    result
}

/// Build a `ToolContext` rooted at `dir` for tests.
#[cfg(test)]
pub fn test_cwd(dir: &Path) -> ToolContext {
    ToolContext::new("test-session", dir)
}

/// Write `content` to `path` via a sibling temp file + rename (atomic on the
/// same filesystem). Creates parent directories when `create_dirs` is true.
pub fn atomic_write(path: &Path, content: &[u8], create_dirs: bool) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if create_dirs {
        if let Some(parent) = parent {
            std::fs::create_dir_all(parent).map_err(|e| {
                PorcupineError::Io(format!("create parent dir {}: {e}", parent.display()))
            })?;
        }
    }
    let parent_dir = parent.unwrap_or_else(|| Path::new("."));
    if !parent_dir.exists() {
        return Err(PorcupineError::Io(format!(
            "parent directory does not exist: {}",
            parent_dir.display()
        )));
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let tmp_name = format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    );
    let tmp_path = parent_dir.join(tmp_name);
    let write_res = std::fs::write(&tmp_path, content);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(PorcupineError::Io(format!(
            "write {}: {e}",
            tmp_path.display()
        )));
    }
    if let Err(e) = std::fs::rename(&tmp_path, path) {
        // Fall back to a direct copy for cross-device or locked targets.
        let copy_res = std::fs::copy(&tmp_path, path);
        let _ = std::fs::remove_file(&tmp_path);
        if copy_res.is_err() {
            return Err(PorcupineError::Io(format!(
                "rename to {}: {e}",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Basic structured logging helper so tools do not depend on `tracing` macros
/// directly in tests.
pub fn debug_log(tool: &str, msg: &str) {
    tracing::debug!(tool = tool, message = msg);
}

/// Convenience: build an error ToolOutput from a result error.
pub fn error_output(tool: &str, err: &PorcupineError) -> porcupine_core::ToolOutput {
    porcupine_core::ToolOutput::error(format!("{tool}: {err}"))
}

/// Build an object JSON schema from a list of (name, schema, required).
pub fn object_schema(properties: serde_json::Value, required: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": properties,
        "required": required,
    })
}
