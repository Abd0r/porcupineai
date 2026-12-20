//! `web_extract`: fetch an http(s) URL and return cleaned, whitespace-collapsed
//! text with script/style removed.

use crate::util::{collapse_whitespace, decode_entities, object_schema, opt_u64, req_str};
use async_trait::async_trait;
use porcupine_core::{Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait};
use regex::Regex;
use std::time::Duration;

const USER_AGENT: &str = "porcupine-rs/0.1";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Default, Clone)]
pub struct WebExtractTool;

impl WebExtractTool {
    pub fn new() -> Self {
        Self
    }
}

/// Extract readable text from an HTML document.
pub fn extract_text(html: &str) -> String {
    let mut without_blocks = html.to_string();
    for tag in ["script", "style", "noscript", "svg", "template"] {
        let re = Regex::new(&format!(r"(?is)<{tag}\b[^>]*>.*?</{tag}>")).expect("static regex");
        without_blocks = re.replace_all(&without_blocks, " ").into_owned();
    }
    // Turn block-level closers into line breaks so paragraphs remain readable.
    let breaks =
        Regex::new(r"(?i)</(p|div|li|h[1-6]|tr|section|article|header|footer|br)>|<br\s*/?>")
            .expect("static regex");
    let with_breaks = breaks.replace_all(&without_blocks, "\n");
    let comments = Regex::new(r"(?s)<!--.*?-->").expect("static regex");
    let no_comments = comments.replace_all(&with_breaks, " ");
    let tags = Regex::new(r"(?s)<[^>]+>").expect("static regex");
    let no_tags = tags.replace_all(&no_comments, " ");
    let decoded = decode_entities(&no_tags);
    let mut lines = Vec::new();
    for line in decoded.lines() {
        let collapsed = collapse_whitespace(line);
        if !collapsed.is_empty() {
            lines.push(collapsed);
        }
    }
    lines.join("\n")
}

/// Validate that the URL is http/https and syntactically acceptable.
pub fn validate_url(raw: &str) -> std::result::Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|e| format!("invalid url `{raw}`: {e}"))?;
    match url.scheme() {
        "http" | "https" => Ok(url),
        other => Err(format!(
            "unsupported url scheme `{other}`: only http and https are allowed"
        )),
    }
}

#[async_trait]
impl ToolTrait for WebExtractTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "web_extract".to_string(),
            description: "Fetch an http/https URL (20s timeout) and return cleaned text with \
                          script/style/tags removed, entities decoded and whitespace collapsed. \
                          Errors on non-2xx responses or non-http(s) schemes."
                .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "url": { "type": "string", "description": "Absolute http or https URL to fetch" },
                    "max_chars": { "type": "integer", "minimum": 1, "description": "Maximum characters of extracted text to return (default 12000)" }
                }),
                &["url"],
            ),
            risk: ToolRisk::ReadOnly,
            category: "research".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let _ = ctx;
        let raw_url = req_str(&args, "web_extract", "url")?;
        let max_chars = opt_u64(&args, "max_chars", 12000).max(1) as usize;
        let url = match validate_url(&raw_url) {
            Ok(u) => u,
            Err(e) => return Ok(ToolOutput::error(format!("web_extract: {e}"))),
        };
        let client = match reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(Duration::from_secs(10))
            .build()
        {
            Ok(c) => c,
            Err(e) => return Ok(ToolOutput::error(format!("web_extract: http client: {e}"))),
        };
        let resp = match client
            .get(url.clone())
            .header(
                "Accept",
                "text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.8",
            )
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                return Ok(ToolOutput::error(format!(
                    "web_extract: request to {url} failed: {e}"
                )))
            }
        };
        let status = resp.status();
        if !status.is_success() {
            return Ok(ToolOutput::error(format!(
                "web_extract: {url} returned HTTP {}",
                status.as_u16()
            ))
            .with_metadata(serde_json::json!({
                "url": url.to_string(),
                "status": status.as_u16(),
                "bytes": 0,
                "truncated": false,
            })));
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let body = match resp.text().await {
            Ok(b) => b,
            Err(e) => {
                return Ok(ToolOutput::error(format!(
                    "web_extract: reading {url} failed: {e}"
                )))
            }
        };
        let bytes = body.len();
        let is_html = content_type.contains("html")
            || content_type.contains("xml")
            || content_type.is_empty();
        let text = if is_html && body.contains('<') {
            extract_text(&body)
        } else {
            collapse_whitespace(&body)
        };
        let total_chars = text.chars().count();
        let truncated = total_chars > max_chars;
        let out_text: String = if truncated {
            let mut s: String = text.chars().take(max_chars).collect();
            s.push_str(&format!(
                "\n… [truncated: {total_chars} chars extracted, {max_chars} shown]"
            ));
            s
        } else {
            text
        };
        let content = if out_text.trim().is_empty() {
            format!("web_extract: {url} returned no readable text ({bytes} bytes)")
        } else {
            out_text
        };
        Ok(ToolOutput::ok(content).with_metadata(serde_json::json!({
            "url": url.to_string(),
            "status": status.as_u16(),
            "bytes": bytes,
            "truncated": truncated,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_text_strips_scripts_and_collapses() {
        let html = r#"<!doctype html>
<html><head><title>T</title><style>.a{color:red}</style>
<script>alert('hi')</script></head>
<body>
  <h1>Hello   World</h1>
  <p>First &amp; second <b>bold</b> line.</p>
  <p>Second paragraph&nbsp;here.</p>
  <!-- a comment -->
  <noscript>enable js</noscript>
</body></html>"#;
        let text = extract_text(html);
        assert!(text.contains("Hello World"), "{text}");
        assert!(text.contains("First & second bold line."), "{text}");
        assert!(text.contains("Second paragraph here."), "{text}");
        assert!(!text.contains("alert"));
        assert!(!text.contains("color:red"));
        assert!(!text.contains("enable js"));
        assert!(!text.contains("a comment"));
        assert!(!text.contains("  "));
        assert!(!text.contains('<'));
    }

    #[test]
    fn validate_url_rejects_non_http_and_garbage() {
        assert!(validate_url("https://example.com/a?b=c").is_ok());
        assert!(validate_url("http://localhost:8080/x").is_ok());
        let err = validate_url("file:///etc/passwd").unwrap_err();
        assert!(err.contains("unsupported url scheme"), "{err}");
        let err = validate_url("ftp://example.com/x").unwrap_err();
        assert!(err.contains("unsupported url scheme"), "{err}");
        assert!(validate_url("not a url").is_err());
    }

    #[tokio::test]
    async fn web_extract_rejects_invalid_scheme_before_network() {
        let ctx = crate::util::test_cwd(std::path::Path::new("."));
        let out = WebExtractTool::new()
            .execute(serde_json::json!({"url": "file:///etc/passwd"}), &ctx)
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("unsupported url scheme"));
    }
}
