use napi_derive::napi;
use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

#[napi(object)]
#[derive(Debug, Clone)]
pub struct SessionFileMeta {
    pub path: String,
    pub mtime_ms: f64,
    pub size_bytes: f64,
}

/// Fast single-pass JSONL validator/normalizer using `memchr` newline scanning.
/// Filters out empty or malformed JSON lines and returns a single valid JSON array string
/// so Node.js can parse the entire multi-MB session with one `JSON.parse()` call instead of
/// thousands of individual `JSON.parse(line)` calls and `try/catch` frames.
#[napi]
pub fn compact_session_jsonl_to_json_array(content: String) -> String {
    let bytes = content.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() + 2);
    out.push(b'[');
    let mut first = true;
    let mut start = 0usize;

    while start < bytes.len() {
        let end = match memchr::memchr(b'\n', &bytes[start..]) {
            Some(rel) => start + rel,
            None => bytes.len(),
        };
        let slice = &bytes[start..end];
        // Trim ASCII whitespace
        let mut s = 0;
        let mut e = slice.len();
        while s < e && slice[s].is_ascii_whitespace() {
            s += 1;
        }
        while e > s && slice[e - 1].is_ascii_whitespace() {
            e -= 1;
        }
        let trimmed = &slice[s..e];
        if !trimmed.is_empty()
            && trimmed[0] == b'{'
            && serde_json::from_slice::<serde::de::IgnoredAny>(trimmed).is_ok()
        {
            if !first {
                out.push(b',');
            }
            out.extend_from_slice(trimmed);
            first = false;
        }
        start = end + 1;
    }

    out.push(b']');
    // Safe because every appended slice was validated by serde_json (valid UTF-8 JSON).
    unsafe { String::from_utf8_unchecked(out) }
}

/// Scan a session directory and return `.jsonl` files sorted by modification time (newest first).
#[napi]
pub fn list_session_files_sorted(session_dir: String) -> Vec<SessionFileMeta> {
    let dir_path = Path::new(&session_dir);
    let Ok(read_dir) = fs::read_dir(dir_path) else {
        return Vec::new();
    };

    let mut files: Vec<SessionFileMeta> = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        files.push(SessionFileMeta {
            path: path.to_string_lossy().into_owned(),
            mtime_ms,
            size_bytes: meta.len() as f64,
        });
    }

    files.sort_by(|a, b| b.mtime_ms.total_cmp(&a.mtime_ms));
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compacts_valid_lines_and_skips_malformed() {
        let input = "{\"type\":\"session\",\"version\":3}\nnot-json\n\n{\"type\":\"message\",\"id\":\"1\"}\n".to_string();
        let arr = compact_session_jsonl_to_json_array(input);
        assert_eq!(
            arr,
            "[{\"type\":\"session\",\"version\":3},{\"type\":\"message\",\"id\":\"1\"}]"
        );
    }
}
