//! Lightweight browser tools (`browser_navigate`, `browser_extract`,
//! `browser_screenshot`) backed by headless Chrome/Chromium when installed
//! and `reqwest` HTTP fallback for text navigation/extraction.

use crate::util::{
    collapse_whitespace, decode_entities, object_schema, opt_str, opt_u64, req_str, resolve_path,
    truncate_chars,
};
use async_trait::async_trait;
use porcupine_core::{Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

const MAX_EXTRACT_CHARS: usize = 20_000;

#[derive(Debug, Default, Clone)]
struct PageState {
    url: String,
    html: String,
    text: String,
}

/// Shared session state passed across `browser_*` tools.
#[derive(Debug, Default, Clone)]
pub struct BrowserSession {
    state: Arc<RwLock<Option<PageState>>>,
}

impl BrowserSession {
    pub fn new() -> Self {
        Self::default()
    }
}

fn validate_url(raw: &str) -> std::result::Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        Ok(())
    } else {
        Err("URL must start with http:// or https://".to_string())
    }
}

fn find_chrome() -> Option<PathBuf> {
    if let Ok(env_bin) = std::env::var("PORCUPINE_CHROME_BIN") {
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            return Some(p);
        }
    }
    let candidates = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ];
    for c in candidates {
        let p = PathBuf::from(c);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn strip_html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut in_tag = false;
    let mut skip_depth = 0usize;
    let lower = html.to_ascii_lowercase();
    for (byte_idx, ch) in html.char_indices() {
        if ch == '<' {
            in_tag = true;
            if let Some(tail) = lower.get(byte_idx..) {
                if tail.starts_with("<script") || tail.starts_with("<style") {
                    skip_depth += 1;
                } else if tail.starts_with("</script") || tail.starts_with("</style") {
                    skip_depth = skip_depth.saturating_sub(1);
                }
            }
            out.push(' ');
        } else if ch == '>' {
            in_tag = false;
        } else if !in_tag && skip_depth == 0 {
            out.push(ch);
        }
    }
    collapse_whitespace(&decode_entities(&out))
}

async fn fetch_html(url: &str, timeout_ms: u64) -> std::result::Result<(String, &'static str), String> {
    if let Some(chrome) = find_chrome() {
        let output = tokio::time::timeout(
            Duration::from_millis(timeout_ms),
            tokio::process::Command::new(chrome)
                .args(["--headless=new", "--disable-gpu", "--no-sandbox", "--dump-dom", url])
                .output(),
        )
        .await;
        if let Ok(Ok(res)) = output {
            if res.status.success() && !res.stdout.is_empty() {
                return Ok((String::from_utf8_lossy(&res.stdout).into_owned(), "chrome"));
            }
        }
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(timeout_ms))
        .user_agent("porcupine-rs/0.1")
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client.get(url).send().await.map_err(|e| e.to_string())?;
    let body = resp.text().await.map_err(|e| e.to_string())?;
    Ok((body, "http"))
}

/// Navigate to a URL and store its rendered DOM/text in the shared session.
#[derive(Debug, Clone)]
pub struct BrowserNavigateTool {
    session: BrowserSession,
}

impl BrowserNavigateTool {
    pub fn new(session: BrowserSession) -> Self {
        Self { session }
    }
}

#[async_trait]
impl ToolTrait for BrowserNavigateTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser_navigate".to_string(),
            description: "Navigate to an HTTP(S) URL using headless Chrome (with HTTP fallback) \
                          and return a text preview."
                .to_string(),
            parameters: object_schema(
                json!({
                    "url": { "type": "string", "description": "HTTP(S) URL to open" },
                    "timeout_ms": { "type": "integer", "description": "Timeout in ms (default 15000)" }
                }),
                &["url"],
            ),
            risk: ToolRisk::Mutating,
            category: "browser".to_string(),
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        let url = req_str(&args, "browser_navigate", "url")?;
        if let Err(msg) = validate_url(&url) {
            return Ok(ToolOutput::error(format!("browser_navigate: {msg}")));
        }
        let timeout_ms = opt_u64(&args, "timeout_ms", 15_000).clamp(1_000, 60_000);
        let (html, backend) = match fetch_html(&url, timeout_ms).await {
            Ok(v) => v,
            Err(e) => {
                return Ok(ToolOutput::error(format!("browser_navigate: {e}")));
            }
        };
        let text = strip_html_to_text(&html);
        let preview = truncate_chars(&text, 4_000);
        if let Ok(mut guard) = self.session.state.write() {
            *guard = Some(PageState {
                url: url.clone(),
                html,
                text,
            });
        }
        Ok(ToolOutput::ok(format!(
            "loaded {url} via {backend}\n\n{preview}"
        ))
        .with_metadata(json!({ "url": url, "backend": backend })))
    }
}

/// Extract clean text from the currently loaded page.
#[derive(Debug, Clone)]
pub struct BrowserExtractTool {
    session: BrowserSession,
}

impl BrowserExtractTool {
    pub fn new(session: BrowserSession) -> Self {
        Self { session }
    }
}

#[async_trait]
impl ToolTrait for BrowserExtractTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser_extract".to_string(),
            description: "Extract plain text from the currently navigated browser page."
                .to_string(),
            parameters: object_schema(
                json!({
                    "raw_html": { "type": "boolean", "description": "Return raw HTML instead of text (default false)" },
                    "max_chars": { "type": "integer", "description": "Max characters to return (default 20000)" }
                }),
                &[],
            ),
            risk: ToolRisk::ReadOnly,
            category: "browser".to_string(),
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        let max_chars = opt_u64(&args, "max_chars", MAX_EXTRACT_CHARS as u64).clamp(200, 50_000)
            as usize;
        let raw = args
            .get("raw_html")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let guard = self.session.state.read().ok().and_then(|g| g.clone());
        let Some(page) = guard else {
            return Ok(ToolOutput::error(
                "browser_extract: no page loaded (call browser_navigate first)",
            ));
        };
        let content = if raw { page.html } else { page.text };
        Ok(ToolOutput::ok(truncate_chars(&content, max_chars))
            .with_metadata(json!({ "url": page.url })))
    }
}

/// Capture a PNG screenshot of the current or given URL via headless Chrome.
#[derive(Debug, Clone)]
pub struct BrowserScreenshotTool {
    session: BrowserSession,
}

impl BrowserScreenshotTool {
    pub fn new(session: BrowserSession) -> Self {
        Self { session }
    }
}

#[async_trait]
impl ToolTrait for BrowserScreenshotTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser_screenshot".to_string(),
            description: "Capture a PNG screenshot of the current (or supplied) URL using headless Chrome."
                .to_string(),
            parameters: object_schema(
                json!({
                    "url": { "type": "string", "description": "Optional URL (defaults to current page)" },
                    "path": { "type": "string", "description": "Optional output PNG path" },
                    "width": { "type": "integer", "description": "Viewport width (default 1280)" },
                    "height": { "type": "integer", "description": "Viewport height (default 800)" }
                }),
                &[],
            ),
            risk: ToolRisk::Mutating,
            category: "browser".to_string(),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let url = match opt_str(&args, "url") {
            Some(u) => u,
            None => match self.session.state.read().ok().and_then(|g| g.clone()) {
                Some(p) => p.url,
                None => {
                    return Ok(ToolOutput::error(
                        "browser_screenshot: pass `url` or call browser_navigate first",
                    ));
                }
            },
        };
        if let Err(msg) = validate_url(&url) {
            return Ok(ToolOutput::error(format!("browser_screenshot: {msg}")));
        }
        let Some(chrome) = find_chrome() else {
            return Ok(ToolOutput::error(
                "browser_screenshot: Chrome/Chromium not found (set PORCUPINE_CHROME_BIN)",
            ));
        };
        let w = opt_u64(&args, "width", 1280).clamp(320, 3840);
        let h = opt_u64(&args, "height", 800).clamp(240, 2160);
        let out_path = match opt_str(&args, "path") {
            Some(p) => resolve_path(ctx, &p),
            None => {
                let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S");
                ctx.cwd
                    .join(".porcupine/screenshots")
                    .join(format!("page-{ts}.png"))
            }
        };
        if let Some(parent) = out_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let shot_arg = format!("--screenshot={}", out_path.display());
        let size_arg = format!("--window-size={w},{h}");
        let status = tokio::time::timeout(
            Duration::from_secs(20),
            tokio::process::Command::new(chrome)
                .args([
                    "--headless=new",
                    "--disable-gpu",
                    "--no-sandbox",
                    &size_arg,
                    &shot_arg,
                    &url,
                ])
                .status(),
        )
        .await;
        match status {
            Ok(Ok(s)) if s.success() => Ok(ToolOutput::ok(format!(
                "saved browser screenshot of {url} to {}",
                out_path.display()
            ))
            .with_metadata(json!({ "url": url, "path": out_path.display().to_string() }))),
            Ok(Ok(s)) => Ok(ToolOutput::error(format!(
                "browser_screenshot: Chrome exited with {s}"
            ))),
            Ok(Err(e)) => Ok(ToolOutput::error(format!("browser_screenshot: {e}"))),
            Err(_) => Ok(ToolOutput::error("browser_screenshot: timed out after 20s")),
        }
    }
}

/// Construct the three `browser_*` tools sharing one session.
pub fn browser_tools() -> Vec<Arc<dyn ToolTrait>> {
    let session = BrowserSession::new();
    vec![
        Arc::new(BrowserNavigateTool::new(session.clone())),
        Arc::new(BrowserExtractTool::new(session.clone())),
        Arc::new(BrowserScreenshotTool::new(session)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_http_urls_only() {
        assert!(validate_url("https://example.com").is_ok());
        assert!(validate_url("http://127.0.0.1:8080").is_ok());
        assert!(validate_url("file:///etc/passwd").is_err());
        assert!(validate_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn strips_scripts_and_tags() {
        let html = "<html><head><script>bad()</script></head><body><h1>Hi</h1><p>World &amp; co</p></body></html>";
        let text = strip_html_to_text(html);
        assert_eq!(text, "Hi World & co");
    }
}
