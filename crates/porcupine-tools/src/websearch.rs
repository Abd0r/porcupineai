//! `web_search`: free-tier search cascade with real HTTP and pure, unit-tested
//! parsers for every backend.
//!
//! Cascade order (first non-empty success wins):
//!  1. SearXNG   — when `SEARXNG_URL` is set
//!  2. Brave     — when `BRAVE_API_KEY` is set
//!  3. DuckDuckGo HTML (`html.duckduckgo.com`) then the Instant Answer API
//!  4. Wikipedia OpenSearch
//!  5. Mojeek HTML

use crate::util::{
    collapse_whitespace, decode_entities, object_schema, opt_nonempty, opt_u64, req_str,
};
use async_trait::async_trait;
use porcupine_core::{
    PorcupineError, Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::time::Duration;

const USER_AGENT: &str = "porcupine-rs/0.1";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const SNIPPET_MAX_CHARS: usize = 400;

/// Percent-encode everything except RFC 3986 unreserved characters.
const QUERY_ENCODE_SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// One normalized search hit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Searxng,
    Brave,
    Ddg,
    Wikipedia,
    Mojeek,
}

impl Backend {
    pub fn name(&self) -> &'static str {
        match self {
            Backend::Searxng => "searxng",
            Backend::Brave => "brave",
            Backend::Ddg => "ddg",
            Backend::Wikipedia => "wikipedia",
            Backend::Mojeek => "mojeek",
        }
    }
}

/// Resolve the requested backend string into an ordered list of backends.
pub fn resolve_backends(requested: &str) -> std::result::Result<Vec<Backend>, String> {
    match requested.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Ok(vec![
            Backend::Searxng,
            Backend::Brave,
            Backend::Ddg,
            Backend::Wikipedia,
            Backend::Mojeek,
        ]),
        "searxng" => Ok(vec![Backend::Searxng]),
        "brave" => Ok(vec![Backend::Brave]),
        "ddg" | "duckduckgo" => Ok(vec![Backend::Ddg]),
        "wikipedia" | "wiki" => Ok(vec![Backend::Wikipedia]),
        "mojeek" => Ok(vec![Backend::Mojeek]),
        other => Err(format!(
            "unknown backend `{other}`: expected auto|searxng|brave|ddg|wikipedia|mojeek"
        )),
    }
}

/// Strip HTML tags, decode entities and collapse whitespace.
pub fn strip_html(input: &str) -> String {
    static SCRIPT_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static STYLE_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static TAG_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let script_re = SCRIPT_RE
        .get_or_init(|| Regex::new(r"(?is)<script\b[^>]*>.*?</script>").expect("static regex"));
    let no_script = script_re.replace_all(input, " ");
    let style_re = STYLE_RE
        .get_or_init(|| Regex::new(r"(?is)<style\b[^>]*>.*?</style>").expect("static regex"));
    let no_style = style_re.replace_all(&no_script, " ");
    let tag_re = TAG_RE.get_or_init(|| Regex::new(r"(?s)<[^>]+>").expect("static regex"));
    let no_tags = tag_re.replace_all(&no_style, " ");
    collapse_whitespace(&decode_entities(&no_tags))
}

fn trim_to_snippet(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= SNIPPET_MAX_CHARS {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(SNIPPET_MAX_CHARS).collect();
        out.push('…');
        out
    }
}

/// Parse a SearXNG JSON response (`{ "results": [{title,url,content}] }`).
pub fn parse_searxng_json(body: &str, limit: usize) -> Vec<SearchResult> {
    let value: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let Some(results) = value.get("results").and_then(|r| r.as_array()) else {
        return Vec::new();
    };
    results
        .iter()
        .filter_map(|r| {
            let url = r.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
            let title = r.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
            if url.is_empty() {
                return None;
            }
            let content = r
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            Some(SearchResult {
                title: if title.is_empty() {
                    url.to_string()
                } else {
                    title.to_string()
                },
                url: url.to_string(),
                snippet: trim_to_snippet(content),
            })
        })
        .take(limit)
        .collect()
}

/// Parse the Brave Web Search API JSON response.
pub fn parse_brave_json(body: &str, limit: usize) -> Vec<SearchResult> {
    let value: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let Some(results) = value
        .get("web")
        .and_then(|w| w.get("results"))
        .and_then(|r| r.as_array())
    else {
        return Vec::new();
    };
    results
        .iter()
        .filter_map(|r| {
            let url = r.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
            let title = r.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
            if url.is_empty() || title.is_empty() {
                return None;
            }
            let desc = r
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            Some(SearchResult {
                title: decode_entities(title),
                url: url.to_string(),
                snippet: trim_to_snippet(&decode_entities(desc)),
            })
        })
        .take(limit)
        .collect()
}

/// Parse the Wikipedia OpenSearch JSON array (`[query, [titles], [snippets], [urls]]`).
pub fn parse_wikipedia_json(body: &str, limit: usize) -> Vec<SearchResult> {
    let value: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let Some(arr) = value.as_array() else {
        return Vec::new();
    };
    let titles = arr
        .get(1)
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let snippets = arr
        .get(2)
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let urls = arr
        .get(3)
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for (i, title_val) in titles.iter().enumerate() {
        let title = title_val.as_str().unwrap_or("").trim().to_string();
        let url = urls
            .get(i)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if title.is_empty() && url.is_empty() {
            continue;
        }
        let snippet = snippets
            .get(i)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        out.push(SearchResult {
            title: if title.is_empty() { url.clone() } else { title },
            url,
            snippet: trim_to_snippet(&snippet),
        });
        if out.len() >= limit {
            break;
        }
    }
    out
}

/// Parse the DuckDuckGo Instant Answer API JSON (`AbstractURL`, `RelatedTopics`).
pub fn parse_ddg_instant_json(body: &str, limit: usize) -> Vec<SearchResult> {
    let value: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let mut out: Vec<SearchResult> = Vec::new();
    let heading = value.get("Heading").and_then(|v| v.as_str()).unwrap_or("");
    let abstract_url = value
        .get("AbstractURL")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let abstract_text = value
        .get("AbstractText")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !abstract_url.is_empty() && (!heading.is_empty() || !abstract_text.is_empty()) {
        out.push(SearchResult {
            title: if heading.is_empty() {
                abstract_url.to_string()
            } else {
                heading.to_string()
            },
            url: abstract_url.to_string(),
            snippet: trim_to_snippet(abstract_text),
        });
    }
    fn push_topics(topics: Option<&serde_json::Value>, out: &mut Vec<SearchResult>, limit: usize) {
        let Some(items) = topics.and_then(|t| t.as_array()) else {
            return;
        };
        for item in items {
            if out.len() >= limit {
                return;
            }
            if let Some(nested) = item.get("Topics") {
                push_topics(Some(nested), out, limit);
                continue;
            }
            let text = item.get("Text").and_then(|v| v.as_str()).unwrap_or("");
            let url = item.get("FirstURL").and_then(|v| v.as_str()).unwrap_or("");
            if text.is_empty() || url.is_empty() {
                continue;
            }
            let title = text.split(" - ").next().unwrap_or(text).trim().to_string();
            out.push(SearchResult {
                title,
                url: url.to_string(),
                snippet: trim_to_snippet(text),
            });
        }
    }
    push_topics(value.get("RelatedTopics"), &mut out, limit);
    out.truncate(limit);
    out
}

/// Normalize a DuckDuckGo redirect URL (`//duckduckgo.com/l/?uddg=<enc>&...`).
/// Returns `None` for DuckDuckGo ad redirects (`y.js`), which have no target URL.
fn decode_ddg_redirect(href: &str) -> Option<String> {
    let cleaned = href.trim();
    let candidate = if cleaned.starts_with("//") {
        format!("https:{cleaned}")
    } else if cleaned.starts_with('/') {
        format!("https://duckduckgo.com{cleaned}")
    } else {
        cleaned.to_string()
    };
    if candidate.contains("duckduckgo.com/y.js") {
        return None;
    }
    if let Some((_, rest)) = candidate.split_once("uddg=") {
        let enc = rest.split('&').next().unwrap_or("");
        if let Ok(decoded) = percent_encoding::percent_decode_str(enc).decode_utf8() {
            let s = decoded.to_string();
            if s.starts_with("http://") || s.starts_with("https://") {
                return Some(s);
            }
        }
    }
    if candidate.starts_with("http://") || candidate.starts_with("https://") {
        Some(candidate)
    } else {
        None
    }
}

/// Parse DuckDuckGo HTML results page. Handles both the `result__a` link
/// markup and the older `result-link` class, extracting snippets from
/// `result__snippet` when present.
pub fn parse_ddg_html(body: &str, limit: usize) -> Vec<SearchResult> {
    static LINK_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static LINK_ALT_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static SNIPPET_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let link_re = LINK_RE.get_or_init(|| {
        Regex::new(r#"(?is)<a[^>]*class="[^"]*result__a[^"]*"[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#)
            .expect("static regex")
    });
    let link_alt_re = LINK_ALT_RE.get_or_init(|| {
        Regex::new(r#"(?is)<a[^>]*href="([^"]+)"[^>]*class="[^"]*result__a[^"]*"[^>]*>(.*?)</a>"#)
            .expect("static regex")
    });
    let snippet_re = SNIPPET_RE.get_or_init(|| {
        Regex::new(
            r#"(?is)<(?:a|div|td)[^>]*class="[^"]*result__snippet[^"]*"[^>]*>(.*?)</(?:a|div|td)>"#,
        )
        .expect("static regex")
    });

    let snippets: Vec<String> = snippet_re
        .captures_iter(body)
        .map(|c| trim_to_snippet(&strip_html(&c[1])))
        .collect();

    let mut links: Vec<(String, String)> = Vec::new();
    for caps in link_re.captures_iter(body) {
        let title = strip_html(&caps[2]);
        let Some(url) = decode_ddg_redirect(&caps[1]) else {
            continue;
        };
        if !title.is_empty() {
            links.push((title, url));
        }
    }
    if links.is_empty() {
        for caps in link_alt_re.captures_iter(body) {
            let title = strip_html(&caps[2]);
            let Some(url) = decode_ddg_redirect(&caps[1]) else {
                continue;
            };
            if !title.is_empty() {
                links.push((title, url));
            }
        }
    }

    let mut out: Vec<SearchResult> = Vec::new();
    for (idx, (title, url)) in links.into_iter().enumerate() {
        if out.len() >= limit {
            break;
        }
        if out.iter().any(|r| r.url == url) {
            continue;
        }
        let snippet = snippets.get(idx).cloned().unwrap_or_default();
        out.push(SearchResult {
            title,
            url,
            snippet,
        });
    }
    out
}

/// Parse Mojeek HTML search results.
pub fn parse_mojeek_html(body: &str, limit: usize) -> Vec<SearchResult> {
    static LINK_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static LINK_ALT_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static SNIPPET_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let link_re = LINK_RE.get_or_init(|| {
        Regex::new(
            r#"(?is)<a[^>]*class="[^"]*title[^"]*"[^>]*href="(https?://[^"]+)"[^>]*>(.*?)</a>"#,
        )
        .expect("static regex")
    });
    let link_alt_re = LINK_ALT_RE.get_or_init(|| {
        Regex::new(
            r#"(?is)<a[^>]*href="(https?://[^"]+)"[^>]*class="[^"]*title[^"]*"[^>]*>(.*?)</a>"#,
        )
        .expect("static regex")
    });
    let snippet_re = SNIPPET_RE.get_or_init(|| {
        Regex::new(r#"(?is)<p[^>]*class="[^"]*s[^"]*"[^>]*>(.*?)</p>"#).expect("static regex")
    });
    let snippets: Vec<String> = snippet_re
        .captures_iter(body)
        .map(|c| trim_to_snippet(&strip_html(&c[1])))
        .collect();

    let mut links: Vec<(String, String)> = Vec::new();
    for caps in link_re.captures_iter(body) {
        let title = strip_html(&caps[2]);
        if !title.is_empty() {
            links.push((title, caps[1].to_string()));
        }
    }
    if links.is_empty() {
        for caps in link_alt_re.captures_iter(body) {
            let title = strip_html(&caps[2]);
            if !title.is_empty() {
                links.push((title, caps[1].to_string()));
            }
        }
    }
    let mut out: Vec<SearchResult> = Vec::new();
    for (idx, (title, url)) in links.into_iter().enumerate() {
        if out.len() >= limit {
            break;
        }
        if out.iter().any(|r| r.url == url) {
            continue;
        }
        out.push(SearchResult {
            title,
            url,
            snippet: snippets.get(idx).cloned().unwrap_or_default(),
        });
    }
    out
}

fn http_client() -> Result<reqwest::Client> {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(c) = CLIENT.get() {
        return Ok(c.clone());
    }
    let built = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(Duration::from_secs(8))
        .build()
        .map_err(|e| PorcupineError::Network(format!("build http client: {e}")))?;
    Ok(CLIENT.get_or_init(|| built).clone())
}

async fn fetch_text(
    client: &reqwest::Client,
    url: &str,
    headers: &[(&str, &str)],
) -> std::result::Result<String, String> {
    let mut req = client
        .get(url)
        .header("Accept", "application/json, text/html;q=0.9,*/*;q=0.8");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    resp.text().await.map_err(|e| format!("read body: {e}"))
}

/// Default local SearXNG endpoint (matches TS Porcupine `web-search.ts`).
pub const DEFAULT_SEARXNG_URL: &str = "http://127.0.0.1:8888";

/// Resolve the SearXNG base URL from `SEARXNG_URL`, `PORCUPINE_SEARXNG_URL`,
/// or the local default `http://127.0.0.1:8888`. Explicitly setting the env var
/// to `off`, `none`, or `0` disables SearXNG.
pub fn resolve_searxng_base() -> Option<String> {
    for key in ["SEARXNG_URL", "PORCUPINE_SEARXNG_URL"] {
        if let Ok(raw) = std::env::var(key) {
            let trimmed = raw.trim().trim_end_matches('/');
            if trimmed.is_empty() {
                continue;
            }
            if matches!(trimmed.to_ascii_lowercase().as_str(), "off" | "none" | "0") {
                return None;
            }
            return Some(trimmed.to_string());
        }
    }
    Some(DEFAULT_SEARXNG_URL.to_string())
}

async fn search_searxng(
    client: &reqwest::Client,
    query: &str,
    limit: usize,
) -> std::result::Result<Vec<SearchResult>, String> {
    let base = resolve_searxng_base().ok_or_else(|| "searxng disabled".to_string())?;
    let url = format!(
        "{base}/search?q={}&format=json&language=en",
        percent_encoding::utf8_percent_encode(query, QUERY_ENCODE_SET)
    );
    let body = fetch_text(client, &url, &[]).await?;
    let hits = parse_searxng_json(&body, limit);
    if hits.is_empty() {
        Err("searxng returned no results".to_string())
    } else {
        Ok(hits)
    }
}

async fn search_brave(
    client: &reqwest::Client,
    query: &str,
    limit: usize,
) -> std::result::Result<Vec<SearchResult>, String> {
    let key = std::env::var("BRAVE_API_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "BRAVE_API_KEY not set".to_string())?;
    let url = format!(
        "https://api.search.brave.com/res/v1/web/search?q={}&count={limit}",
        percent_encoding::utf8_percent_encode(query, QUERY_ENCODE_SET)
    );
    let body = fetch_text(
        client,
        &url,
        &[
            ("Accept", "application/json"),
            ("X-Subscription-Token", &key),
        ],
    )
    .await?;
    let hits = parse_brave_json(&body, limit);
    if hits.is_empty() {
        Err("brave returned no results".to_string())
    } else {
        Ok(hits)
    }
}

async fn search_ddg(
    client: &reqwest::Client,
    query: &str,
    limit: usize,
) -> std::result::Result<Vec<SearchResult>, String> {
    let encoded = percent_encoding::utf8_percent_encode(query, QUERY_ENCODE_SET).to_string();
    let html_url = format!("https://html.duckduckgo.com/html/?q={encoded}");
    let last_err: String = match fetch_text(client, &html_url, &[]).await {
        Ok(body) => {
            let hits = parse_ddg_html(&body, limit);
            if !hits.is_empty() {
                return Ok(hits);
            }
            "ddg html returned no results".to_string()
        }
        Err(e) => format!("ddg html: {e}"),
    };
    let ia_url =
        format!("https://api.duckduckgo.com/?q={encoded}&format=json&no_html=1&skip_disambig=1");
    match fetch_text(client, &ia_url, &[]).await {
        Ok(body) => {
            let hits = parse_ddg_instant_json(&body, limit);
            if hits.is_empty() {
                Err(format!(
                    "{last_err}; ddg instant answer returned no results"
                ))
            } else {
                Ok(hits)
            }
        }
        Err(e) => Err(format!("{last_err}; ddg instant: {e}")),
    }
}

async fn search_wikipedia(
    client: &reqwest::Client,
    query: &str,
    limit: usize,
) -> std::result::Result<Vec<SearchResult>, String> {
    let url = format!(
        "https://en.wikipedia.org/w/api.php?action=opensearch&origin=*&format=json&limit={limit}&search={}",
        percent_encoding::utf8_percent_encode(query, QUERY_ENCODE_SET)
    );
    let body = fetch_text(client, &url, &[]).await?;
    let hits = parse_wikipedia_json(&body, limit);
    if hits.is_empty() {
        Err("wikipedia returned no results".to_string())
    } else {
        Ok(hits)
    }
}

async fn search_mojeek(
    client: &reqwest::Client,
    query: &str,
    limit: usize,
) -> std::result::Result<Vec<SearchResult>, String> {
    let url = format!(
        "https://www.mojeek.com/search?q={}",
        percent_encoding::utf8_percent_encode(query, QUERY_ENCODE_SET)
    );
    let body = fetch_text(client, &url, &[]).await?;
    let hits = parse_mojeek_html(&body, limit);
    if hits.is_empty() {
        Err("mojeek returned no results".to_string())
    } else {
        Ok(hits)
    }
}

#[derive(Debug, Default, Clone)]
pub struct WebSearchTool;

impl WebSearchTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ToolTrait for WebSearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "web_search".to_string(),
            description: "Search the public web through a free cascade: SearXNG (SEARXNG_URL / PORCUPINE_SEARXNG_URL / http://127.0.0.1:8888), \
                          Brave (when BRAVE_API_KEY is set), DuckDuckGo HTML/Instant Answer, Wikipedia \
                          OpenSearch, Mojeek. Returns numbered title/url/snippet results. Never invents \
                          results: when every backend fails the error lists each backend's failure."
                .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "query": { "type": "string", "description": "Search query" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 15, "description": "Max results (default 8)" },
                    "backend": { "type": "string", "enum": ["auto", "searxng", "brave", "ddg", "wikipedia", "mojeek"], "description": "Optional backend force (default auto cascade)" }
                }),
                &["query"],
            ),
            risk: ToolRisk::ReadOnly,
            category: "research".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let _ = ctx;
        let query = req_str(&args, "web_search", "query")?;
        if query.trim().is_empty() {
            return Ok(ToolOutput::error("web_search: query must not be empty"));
        }
        let limit = opt_u64(&args, "limit", 8).clamp(1, 15) as usize;
        let requested = opt_nonempty(&args, "backend").unwrap_or_else(|| "auto".to_string());
        let backends = match resolve_backends(&requested) {
            Ok(b) => b,
            Err(e) => return Ok(ToolOutput::error(e)),
        };
        let client = match http_client() {
            Ok(c) => c,
            Err(e) => return Ok(ToolOutput::error(format!("web_search: {e}"))),
        };

        let mut failures: Vec<String> = Vec::new();
        for backend in backends {
            let result = match backend {
                Backend::Searxng => search_searxng(&client, &query, limit).await,
                Backend::Brave => search_brave(&client, &query, limit).await,
                Backend::Ddg => search_ddg(&client, &query, limit).await,
                Backend::Wikipedia => search_wikipedia(&client, &query, limit).await,
                Backend::Mojeek => search_mojeek(&client, &query, limit).await,
            };
            match result {
                Ok(hits) if !hits.is_empty() => {
                    let mut text = String::new();
                    for (i, hit) in hits.iter().enumerate() {
                        text.push_str(&format!("{}. {}\n   {}\n", i + 1, hit.title, hit.url));
                        if !hit.snippet.is_empty() {
                            text.push_str(&format!("   {}\n", hit.snippet));
                        }
                    }
                    let results_json: Vec<serde_json::Value> = hits
                        .iter()
                        .map(|h| {
                            serde_json::json!({
                                "title": h.title,
                                "url": h.url,
                                "snippet": h.snippet,
                            })
                        })
                        .collect();
                    return Ok(ToolOutput::ok(text).with_metadata(serde_json::json!({
                        "backend": backend.name(),
                        "results": results_json,
                        "tried": failures,
                    })));
                }
                Ok(_) => failures.push(format!("{}: no results", backend.name())),
                Err(e) => failures.push(format!("{}: {e}", backend.name())),
            }
        }
        Ok(ToolOutput::error(format!(
            "web_search: all backends failed for `{query}`: {}",
            failures.join("; ")
        ))
        .with_metadata(serde_json::json!({
            "backend": serde_json::Value::Null,
            "results": [],
            "tried": failures,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_html_removes_tags_scripts_and_decodes() {
        let html = "<html><head><style>body{color:red}</style><script>var x = 1 < 2;</script></head>\
                    <body><h1>Hello &amp; Welcome</h1><p>Some &quot;quoted&quot; text &#39;here&#39; &#x2014; ok</p></body></html>";
        let out = strip_html(html);
        assert!(!out.contains("<"));
        assert!(!out.contains("var x"));
        assert!(!out.contains("color:red"));
        assert!(out.contains("Hello & Welcome"));
        assert!(out.contains("\"quoted\""));
        assert!(out.contains("'here'"));
        assert!(out.contains("—"));
        assert!(!out.contains("  "));
    }

    #[test]
    fn parse_ddg_html_fixture() {
        let fixture = r#"
        <div class="result results_links results_links_deep web-result ">
          <div class="links_main links_deep result__body">
            <h2 class="result__title">
              <a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fdoc.rust-lang.org%2Fbook%2F&amp;rut=abc">The Rust Programming Language</a>
            </h2>
            <a class="result__snippet" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fdoc.rust-lang.org%2Fbook%2F">A language empowering everyone to build reliable &amp; efficient software.</a>
          </div>
        </div>
        <div class="result results_links results_links_deep web-result ">
          <div class="links_main links_deep result__body">
            <h2 class="result__title">
              <a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fwww.rust-lang.org%2F&amp;rut=def">Rust Programming Language</a>
            </h2>
            <a class="result__snippet" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fwww.rust-lang.org%2F">Official site.</a>
          </div>
        </div>"#;
        let hits = parse_ddg_html(fixture, 8);
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_eq!(hits[0].title, "The Rust Programming Language");
        assert_eq!(hits[0].url, "https://doc.rust-lang.org/book/");
        assert!(hits[0].snippet.contains("A language empowering everyone"));
        assert!(hits[0].snippet.contains("& efficient"));
        assert_eq!(hits[1].url, "https://www.rust-lang.org/");
        assert_eq!(hits[1].snippet, "Official site.");
        // limit respected
        assert_eq!(parse_ddg_html(fixture, 1).len(), 1);
    }

    #[test]
    fn parse_ddg_html_alt_class_order() {
        let fixture = r#"<a href="https://example.com/page" class="result__a">Example Title</a>"#;
        let hits = parse_ddg_html(fixture, 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].url, "https://example.com/page");
        assert_eq!(hits[0].title, "Example Title");
    }

    #[test]
    fn parse_ddg_instant_fixture() {
        let fixture = r#"{
          "Heading": "Rust (programming language)",
          "AbstractURL": "https://en.wikipedia.org/wiki/Rust_(programming_language)",
          "AbstractText": "Rust is a multi-paradigm, general-purpose programming language.",
          "RelatedTopics": [
            {"Text": "Cargo - Rust package manager", "FirstURL": "https://duckduckgo.com/Cargo"},
            {"Name": "Group", "Topics": [
              {"Text": "rustc - compiler", "FirstURL": "https://duckduckgo.com/rustc"}
            ]}
          ]
        }"#;
        let hits = parse_ddg_instant_json(fixture, 10);
        assert_eq!(hits.len(), 3, "{hits:?}");
        assert_eq!(hits[0].title, "Rust (programming language)");
        assert!(hits[0].snippet.starts_with("Rust is a multi-paradigm"));
        assert_eq!(hits[1].title, "Cargo");
        assert_eq!(hits[1].url, "https://duckduckgo.com/Cargo");
        assert_eq!(hits[2].title, "rustc");
    }

    #[test]
    fn parse_brave_json_fixture() {
        let fixture = r#"{
          "web": {
            "results": [
              {"title": "Rust Docs", "url": "https://doc.rust-lang.org/", "description": "Documentation for the Rust &amp; tools"},
              {"title": "Crates.io", "url": "https://crates.io/", "description": "The Rust package registry"}
            ]
          }
        }"#;
        let hits = parse_brave_json(fixture, 8);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].url, "https://doc.rust-lang.org/");
        assert!(hits[0].snippet.contains("Rust & tools"));
        assert_eq!(parse_brave_json(fixture, 1).len(), 1);
        assert!(parse_brave_json("not json", 8).is_empty());
        assert!(parse_brave_json("{}", 8).is_empty());
    }

    #[test]
    fn parse_wikipedia_fixture() {
        let fixture = r#"["rust", ["Rust", "Rust (programming language)", "Rust (fungus)"], ["", "A programming language", "A genus of fungi"], ["https://en.wikipedia.org/wiki/Rust", "https://en.wikipedia.org/wiki/Rust_(programming_language)", "https://en.wikipedia.org/wiki/Rust_(fungus)"]]"#;
        let hits = parse_wikipedia_json(fixture, 8);
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[1].title, "Rust (programming language)");
        assert_eq!(hits[1].snippet, "A programming language");
        assert_eq!(
            hits[1].url,
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
        assert_eq!(parse_wikipedia_json(fixture, 2).len(), 2);
    }

    #[test]
    fn parse_searxng_fixture() {
        let fixture = r#"{"results": [
            {"title": "SearXNG result", "url": "https://example.org/a", "content": "A snippet about the thing"},
            {"title": "", "url": "https://example.org/b", "content": ""},
            {"title": "No url", "content": "ignored-without-url"}
        ]}"#;
        let hits = parse_searxng_json(fixture, 8);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "SearXNG result");
        assert_eq!(hits[1].title, "https://example.org/b");
    }

    #[test]
    fn parse_mojeek_fixture() {
        let fixture = r#"<ul class="results-standard">
          <li><h2><a class="title" href="https://www.rust-lang.org/">Rust Programming Language</a></h2>
          <p class="s">A language empowering everyone.</p></li>
          <li><h2><a class="title" href="https://doc.rust-lang.org/book/">The Rust Book</a></h2>
          <p class="s">Learn Rust.</p></li>
        </ul>"#;
        let hits = parse_mojeek_html(fixture, 8);
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_eq!(hits[0].title, "Rust Programming Language");
        assert_eq!(hits[0].url, "https://www.rust-lang.org/");
        assert_eq!(hits[0].snippet, "A language empowering everyone.");
        assert_eq!(hits[1].url, "https://doc.rust-lang.org/book/");
    }

    #[test]
    fn resolve_backends_handles_auto_and_unknown() {
        let auto = resolve_backends("auto").unwrap();
        assert_eq!(auto.len(), 5);
        assert_eq!(auto[0], Backend::Searxng);
        assert_eq!(resolve_backends("brave").unwrap(), vec![Backend::Brave]);
        assert!(resolve_backends("hotmail").is_err());
        assert_eq!(resolve_backends("DuckDuckGo").unwrap(), vec![Backend::Ddg]);
    }

    #[test]
    fn snippet_truncation_is_char_safe() {
        let long = "é".repeat(1000);
        let trimmed = trim_to_snippet(&long);
        assert!(trimmed.chars().count() <= SNIPPET_MAX_CHARS + 1);
    }
}
