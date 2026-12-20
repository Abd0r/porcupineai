//! `literature`: durable JSONL reference store (`<home_dir>/literature.jsonl`)
//! plus live verification/search against Crossref, OpenAlex and arXiv.
//!
//! Every network source is queried independently; a failing source never
//! crashes the tool — its error is reported alongside the successful results.

use crate::util::{object_schema, opt_nonempty, opt_str, opt_u64, req_str};
use async_trait::async_trait;
use chrono::Utc;
use porcupine_core::{
    PorcupineError, Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

const USER_AGENT: &str = "porcupine-rs/0.1 (mailto:porcupine@example.invalid)";
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);

/// One stored reference.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reference {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default)]
    pub year: Option<u32>,
    #[serde(default)]
    pub venue: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub doi: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub grade: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub evidence: String,
    #[serde(default)]
    pub added_at: String,
    #[serde(default)]
    pub updated_at: String,
}

impl Reference {
    fn new(title: impl Into<String>) -> Self {
        let now = Utc::now().to_rfc3339();
        let id = format!("ref-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        Self {
            id,
            title: title.into(),
            authors: Vec::new(),
            year: None,
            venue: String::new(),
            url: String::new(),
            doi: String::new(),
            status: "to_read".to_string(),
            grade: "D".to_string(),
            notes: String::new(),
            evidence: String::new(),
            added_at: now.clone(),
            updated_at: now,
        }
    }

    fn touch(&mut self) {
        self.updated_at = Utc::now().to_rfc3339();
    }
}

/// The JSONL-backed store.
#[derive(Debug, Clone)]
pub struct LiteratureStore {
    path: PathBuf,
}

impl LiteratureStore {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn default_path(home_dir: &Path) -> PathBuf {
        home_dir.join("literature.jsonl")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load all references. Missing file -> empty list. Malformed lines are
    /// skipped (with the count returned so callers can warn).
    pub fn load(&self) -> Result<(Vec<Reference>, usize)> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
            Err(e) => {
                return Err(PorcupineError::Io(format!(
                    "read {}: {e}",
                    self.path.display()
                )))
            }
        };
        let mut refs = Vec::new();
        let mut bad = 0usize;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<Reference>(line) {
                Ok(r) => refs.push(r),
                Err(_) => bad += 1,
            }
        }
        Ok((refs, bad))
    }

    /// Rewrite the whole store atomically.
    pub fn save_all(&self, refs: &[Reference]) -> Result<()> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| PorcupineError::Io(format!("create {}: {e}", parent.display())))?;
        }
        let mut out = String::new();
        for r in refs {
            out.push_str(&serde_json::to_string(r)?);
            out.push('\n');
        }
        crate::util::atomic_write(&self.path, out.as_bytes(), true)
    }

    /// Append one reference as a JSONL line.
    pub fn append(&self, r: &Reference) -> Result<()> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| PorcupineError::Io(format!("create {}: {e}", parent.display())))?;
        }
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| PorcupineError::Io(format!("open {}: {e}", self.path.display())))?;
        writeln!(file, "{}", serde_json::to_string(r)?)
            .map_err(|e| PorcupineError::Io(format!("append {}: {e}", self.path.display())))?;
        Ok(())
    }

    pub fn get(&self, id: &str) -> Result<Option<Reference>> {
        let (refs, _) = self.load()?;
        Ok(refs.into_iter().find(|r| r.id == id))
    }

    pub fn find_by_doi(&self, doi: &str) -> Result<Option<Reference>> {
        let needle = normalize_doi(doi);
        let (refs, _) = self.load()?;
        Ok(refs
            .into_iter()
            .find(|r| !r.doi.is_empty() && normalize_doi(&r.doi) == needle))
    }
}

/// Normalize a DOI: lowercase, strip URL/resolver prefixes.
pub fn normalize_doi(raw: &str) -> String {
    let s = raw.trim();
    let s = s
        .strip_prefix("https://doi.org/")
        .or_else(|| s.strip_prefix("http://doi.org/"))
        .or_else(|| s.strip_prefix("https://dx.doi.org/"))
        .or_else(|| s.strip_prefix("http://dx.doi.org/"))
        .or_else(|| s.strip_prefix("doi:"))
        .unwrap_or(s);
    s.trim().to_ascii_lowercase()
}

fn require_grade(raw: Option<String>) -> std::result::Result<Option<String>, String> {
    match raw {
        None => Ok(None),
        Some(g) => {
            let up = g.trim().to_ascii_uppercase();
            match up.as_str() {
                "A" | "B" | "C" | "D" => Ok(Some(up)),
                other => Err(format!(
                    "invalid grade `{other}`: expected one of A, B, C, D"
                )),
            }
        }
    }
}

/// Parse a Crossref `works/{doi}` or `works?query=` JSON payload into references.
pub fn parse_crossref_works(body: &str, limit: usize) -> Vec<Reference> {
    let value: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let message = value.get("message");
    let items: Vec<serde_json::Value> = match message {
        Some(m) if m.get("items").is_some() => m
            .get("items")
            .and_then(|i| i.as_array())
            .cloned()
            .unwrap_or_default(),
        Some(m) if m.get("title").is_some() => vec![m.clone()],
        _ => Vec::new(),
    };
    items
        .into_iter()
        .filter_map(|item| some_ref_from_crossref(&item))
        .take(limit)
        .collect()
}

fn some_ref_from_crossref(item: &serde_json::Value) -> Option<Reference> {
    let titles = item.get("title").and_then(|t| t.as_array());
    let title = titles
        .and_then(|t| t.first())
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .trim();
    let doi = item
        .get("DOI")
        .and_then(|d| d.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if title.is_empty() && doi.is_empty() {
        return None;
    }
    let authors: Vec<String> = item
        .get("author")
        .and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|a| {
                    let given = a.get("given").and_then(|g| g.as_str()).unwrap_or("");
                    let family = a.get("family").and_then(|f| f.as_str()).unwrap_or("");
                    let full = format!("{} {}", given, family).trim().to_string();
                    if full.is_empty() {
                        a.get("name")
                            .and_then(|n| n.as_str())
                            .map(|s| s.to_string())
                    } else {
                        Some(full)
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let year = item
        .get("issued")
        .and_then(|i| i.get("date-parts"))
        .and_then(|d| d.as_array())
        .and_then(|arr| arr.first())
        .and_then(|first| first.as_array())
        .and_then(|y| y.first())
        .and_then(|y| y.as_i64())
        .and_then(|y| u32::try_from(y).ok());
    let venue = item
        .get("container-title")
        .and_then(|c| c.as_array())
        .and_then(|c| c.first())
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_string();
    let url = item
        .get("URL")
        .and_then(|u| u.as_str())
        .unwrap_or("")
        .to_string();
    let mut r = Reference::new(title);
    r.doi = doi;
    r.authors = authors;
    r.year = year;
    r.venue = venue;
    r.url = url;
    Some(r)
}

/// Parse an OpenAlex works response (`{ "results": [...] }`).
pub fn parse_openalex_works(body: &str, limit: usize) -> Vec<Reference> {
    let value: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let items: Vec<serde_json::Value> =
        if let Some(arr) = value.get("results").and_then(|r| r.as_array()) {
            arr.clone()
        } else if value.get("id").is_some() || value.get("display_name").is_some() {
            vec![value.clone()]
        } else {
            Vec::new()
        };
    items
        .into_iter()
        .filter_map(|item| {
            let title = item
                .get("display_name")
                .or_else(|| item.get("title"))
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .trim();
            let doi = item
                .get("doi")
                .and_then(|d| d.as_str())
                .unwrap_or("")
                .trim()
                .trim_start_matches("https://doi.org/")
                .to_string();
            if title.is_empty() && doi.is_empty() {
                return None;
            }
            let authors: Vec<String> = item
                .get("authorships")
                .and_then(|a| a.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|a| {
                            a.get("author")
                                .and_then(|au| au.get("display_name"))
                                .and_then(|n| n.as_str())
                                .map(|s| s.to_string())
                        })
                        .collect()
                })
                .unwrap_or_default();
            let year = item
                .get("publication_year")
                .and_then(|y| y.as_i64())
                .and_then(|y| u32::try_from(y).ok());
            let venue = item
                .get("primary_location")
                .and_then(|p| p.get("source"))
                .and_then(|s| s.get("display_name"))
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            let url = item
                .get("primary_location")
                .and_then(|p| p.get("landing_page_url"))
                .and_then(|u| u.as_str())
                .unwrap_or("")
                .to_string();
            let mut r = Reference::new(title);
            r.doi = doi;
            r.authors = authors;
            r.year = year;
            r.venue = venue;
            r.url = url;
            Some(r)
        })
        .take(limit)
        .collect()
}

/// Extract an arXiv id from an entry id/url like `http://arxiv.org/abs/2301.01234v2`.
pub fn extract_arxiv_id(raw: &str) -> Option<String> {
    let s = raw.trim();
    if let Some(rest) = s
        .strip_prefix("http://arxiv.org/abs/")
        .or_else(|| s.strip_prefix("https://arxiv.org/abs/"))
    {
        let id = rest.trim_end_matches('/');
        let id = id.split('v').next().unwrap_or(id);
        return Some(id.to_string());
    }
    // Old-style ids like cs/0112017 or new-style 2301.01234 (optional vN suffix).
    let re = regex::Regex::new(r"^(\d{4}\.\d{4,5})(v\d+)?$|^([a-z\-]+/\d{7})(v\d+)?$").ok()?;
    if re.is_match(s) {
        let base = match s.rsplit_once('v') {
            Some((head, tail)) if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) => {
                head
            }
            _ => s,
        };
        return Some(base.to_string());
    }
    None
}

/// Parse the arXiv Atom XML API response.
pub fn parse_arxiv_atom(xml: &str, limit: usize) -> Vec<Reference> {
    let entry_re = regex::Regex::new(r"(?s)<entry>(.*?)</entry>").expect("static regex");
    let id_re = regex::Regex::new(r"(?s)<id>(.*?)</id>").expect("static regex");
    let title_re = regex::Regex::new(r"(?s)<title>(.*?)</title>").expect("static regex");
    let summary_re = regex::Regex::new(r"(?s)<summary>(.*?)</summary>").expect("static regex");
    let published_re =
        regex::Regex::new(r"(?s)<published>(.*?)</published>").expect("static regex");
    let name_re = regex::Regex::new(r"(?s)<name>(.*?)</name>").expect("static regex");
    let mut out = Vec::new();
    for caps in entry_re.captures_iter(xml) {
        if out.len() >= limit {
            break;
        }
        let entry = &caps[1];
        let id_raw = id_re
            .captures(entry)
            .map(|c| c[1].trim().to_string())
            .unwrap_or_default();
        let title = title_re
            .captures(entry)
            .map(|c| crate::util::collapse_whitespace(&c[1]))
            .unwrap_or_default();
        if title.is_empty() {
            continue;
        }
        let summary = summary_re
            .captures(entry)
            .map(|c| crate::util::collapse_whitespace(&c[1]))
            .unwrap_or_default();
        let year = published_re
            .captures(entry)
            .and_then(|c| c[1].trim().get(..4).and_then(|y| y.parse::<u32>().ok()));
        let authors: Vec<String> = name_re
            .captures_iter(entry)
            .map(|c| crate::util::collapse_whitespace(&c[1]))
            .collect();
        let mut r = Reference::new(title);
        r.authors = authors;
        r.year = year;
        r.url = id_raw.clone();
        r.venue = "arXiv".to_string();
        r.notes = summary;
        if let Some(arxiv_id) = id_raw.rsplit('/').next() {
            r.evidence = format!("arXiv preprint {arxiv_id}");
        }
        out.push(r);
    }
    out
}

fn http_client() -> std::result::Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(HTTP_TIMEOUT)
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("build http client: {e}"))
}

async fn get_text(
    client: &reqwest::Client,
    url: &str,
    accept: &str,
) -> std::result::Result<String, String> {
    let resp = client
        .get(url)
        .header("Accept", accept)
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    resp.text().await.map_err(|e| format!("read body: {e}"))
}

const URL_ENCODE_SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

fn enc(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, URL_ENCODE_SET).to_string()
}

async fn search_crossref(
    client: &reqwest::Client,
    query: &str,
    limit: usize,
) -> std::result::Result<Vec<Reference>, String> {
    let url = format!(
        "https://api.crossref.org/works?query={}&rows={limit}&select=DOI,title,author,issued,container-title,URL",
        enc(query)
    );
    let body = get_text(client, &url, "application/json").await?;
    let refs = parse_crossref_works(&body, limit);
    if refs.is_empty() {
        Err("crossref returned no results".to_string())
    } else {
        Ok(refs)
    }
}

async fn search_openalex(
    client: &reqwest::Client,
    query: &str,
    limit: usize,
) -> std::result::Result<Vec<Reference>, String> {
    let url = format!(
        "https://api.openalex.org/works?search={}&per-page={limit}&mailto=porcupine@example.invalid",
        enc(query)
    );
    let body = get_text(client, &url, "application/json").await?;
    let refs = parse_openalex_works(&body, limit);
    if refs.is_empty() {
        Err("openalex returned no results".to_string())
    } else {
        Ok(refs)
    }
}

async fn search_arxiv(
    client: &reqwest::Client,
    query: &str,
    limit: usize,
) -> std::result::Result<Vec<Reference>, String> {
    let url = format!(
        "https://export.arxiv.org/api/query?search_query=all:{}&max_results={limit}",
        enc(query)
    );
    let body = get_text(client, &url, "application/atom+xml, application/xml").await?;
    let refs = parse_arxiv_atom(&body, limit);
    if refs.is_empty() {
        Err("arxiv returned no results".to_string())
    } else {
        Ok(refs)
    }
}

async fn verify_crossref(
    client: &reqwest::Client,
    doi: &str,
) -> std::result::Result<Reference, String> {
    let url = format!("https://api.crossref.org/works/{}", enc(doi));
    let body = get_text(client, &url, "application/json").await?;
    parse_crossref_works(&body, 1)
        .into_iter()
        .next()
        .ok_or_else(|| "crossref returned an unparseable record".to_string())
}

async fn verify_openalex(
    client: &reqwest::Client,
    doi: &str,
) -> std::result::Result<Reference, String> {
    let url = format!(
        "https://api.openalex.org/works/https://doi.org/{}?mailto=porcupine@example.invalid",
        enc(doi)
    );
    let body = get_text(client, &url, "application/json").await?;
    parse_openalex_works(&body, 1)
        .into_iter()
        .next()
        .ok_or_else(|| "openalex returned an unparseable record".to_string())
}

async fn snowball_openalex(
    client: &reqwest::Client,
    doi: &str,
    direction: &str,
    limit: usize,
) -> std::result::Result<Vec<Reference>, String> {
    let base = format!(
        "https://api.openalex.org/works/https://doi.org/{}?mailto=porcupine@example.invalid",
        enc(doi)
    );
    let body = get_text(client, &base, "application/json").await?;
    let value: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("parse openalex work: {e}"))?;
    let work_id = value
        .get("id")
        .and_then(|v| v.as_str())
        .and_then(|s| s.rsplit('/').next())
        .map(|s| s.to_string())
        .ok_or_else(|| "openalex work had no id".to_string())?;
    // OpenAlex exposes the reference list inline on the work (`referenced_works`,
    // an array of OpenAlex ids) and citations via the `cites:<id>` filter.
    let mut refs = Vec::new();
    if direction == "references" || direction == "both" || direction.is_empty() {
        let referenced: Vec<String> = value
            .get("referenced_works")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .filter_map(|s| s.rsplit('/').next())
                    .map(|s| s.to_string())
                    .collect()
            })
            .unwrap_or_default();
        if !referenced.is_empty() {
            let batch: Vec<String> = referenced.iter().take(limit).cloned().collect();
            let url = format!(
                "https://api.openalex.org/works?filter=openalex_id:{}&per-page={limit}&mailto=porcupine@example.invalid",
                batch.join("|")
            );
            if let Ok(body) = get_text(client, &url, "application/json").await {
                refs.extend(parse_openalex_works(&body, limit));
            }
        }
    }
    if direction == "cited_by" || direction == "both" || direction.is_empty() {
        let url = format!(
            "https://api.openalex.org/works?filter=cites:{work_id}&per-page={limit}&mailto=porcupine@example.invalid"
        );
        if let Ok(body) = get_text(client, &url, "application/json").await {
            refs.extend(parse_openalex_works(&body, limit));
        }
    }
    if refs.is_empty() {
        Err(format!("openalex snowball returned no {direction} works"))
    } else {
        Ok(refs)
    }
}

/// Escape a BibTeX field value.
fn bib_escape(s: &str) -> String {
    s.replace('{', "\\{").replace('}', "\\}")
}

/// Render one reference as a BibTeX entry.
pub fn format_bibtex(r: &Reference) -> String {
    let key_base = if !r.authors.is_empty() {
        r.authors[0]
            .split_whitespace()
            .last()
            .unwrap_or("anon")
            .to_ascii_lowercase()
    } else if !r.doi.is_empty() {
        r.doi.replace(|c: char| !c.is_ascii_alphanumeric(), "")
    } else {
        "ref".to_string()
    };
    let year = r
        .year
        .map(|y| y.to_string())
        .unwrap_or_else(|| "nd".to_string());
    let key = sanitize_bibkey(&format!("{key_base}{year}{}", r.id.replace('-', "")));
    let entry_type = if r.venue.eq_ignore_ascii_case("arXiv") || r.venue.is_empty() {
        "misc"
    } else {
        "article"
    };
    let authors = if r.authors.is_empty() {
        "Anonymous".to_string()
    } else {
        r.authors.join(" and ")
    };
    let mut out = format!("@{entry_type}{{{key},\n");
    out.push_str(&format!("  title = {{{}}},\n", bib_escape(&r.title)));
    out.push_str(&format!("  author = {{{}}},\n", bib_escape(&authors)));
    out.push_str(&format!("  year = {{{year}}},\n"));
    if !r.venue.is_empty() {
        out.push_str(&format!("  journal = {{{}}},\n", bib_escape(&r.venue)));
    }
    if !r.doi.is_empty() {
        out.push_str(&format!("  doi = {{{}}},\n", bib_escape(&r.doi)));
    }
    if !r.url.is_empty() {
        out.push_str(&format!("  url = {{{}}},\n", bib_escape(&r.url)));
    }
    if !r.notes.is_empty() {
        out.push_str(&format!("  note = {{{}}},\n", bib_escape(&r.notes)));
    }
    out.push_str("}\n");
    out
}

fn sanitize_bibkey(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect()
}

fn render_ref(r: &Reference) -> String {
    let mut line = format!("{}  {}", r.id, r.title);
    let mut meta = Vec::new();
    if !r.authors.is_empty() {
        meta.push(r.authors.join(", "));
    }
    if let Some(y) = r.year {
        meta.push(y.to_string());
    }
    if !r.venue.is_empty() {
        meta.push(r.venue.clone());
    }
    if !r.doi.is_empty() {
        meta.push(format!("doi:{}", r.doi));
    }
    if !meta.is_empty() {
        line.push_str(&format!("\n  {}", meta.join(" · ")));
    }
    let mut tags = Vec::new();
    tags.push(format!(
        "grade {}",
        if r.grade.is_empty() { "-" } else { &r.grade }
    ));
    if !r.status.is_empty() {
        tags.push(format!("status {}", r.status));
    }
    if !r.url.is_empty() {
        tags.push(r.url.clone());
    }
    line.push_str(&format!("\n  {}", tags.join(" · ")));
    if !r.notes.is_empty() {
        line.push_str(&format!("\n  notes: {}", r.notes));
    }
    if !r.evidence.is_empty() {
        line.push_str(&format!("\n  evidence: {}", r.evidence));
    }
    line
}

/// Merge candidate references, deduping by DOI then normalized title.
fn merge_dedupe(mut all: Vec<Reference>, limit: usize) -> Vec<Reference> {
    let mut out: Vec<Reference> = Vec::new();
    for cand in all.drain(..) {
        let dup = out.iter().any(|existing| {
            let same_doi = !cand.doi.is_empty()
                && !existing.doi.is_empty()
                && normalize_doi(&cand.doi) == normalize_doi(&existing.doi);
            let same_title =
                !cand.title.is_empty() && existing.title.eq_ignore_ascii_case(&cand.title);
            same_doi || same_title
        });
        if !dup {
            out.push(cand);
        }
        if out.len() >= limit {
            break;
        }
    }
    out
}

#[derive(Debug, Default, Clone)]
pub struct LiteratureTool;

impl LiteratureTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ToolTrait for LiteratureTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "literature".to_string(),
            description: "Durable literature store (JSONL at <home>/literature.jsonl) plus research \
                          verification. Actions: add, list, show, update, search (Crossref + OpenAlex + \
                          arXiv), verify (DOI metadata check), snowball (OpenAlex references/cited_by), \
                          bibtex (export)."
                .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "action": {
                        "type": "string",
                        "enum": ["add", "list", "show", "update", "search", "verify", "snowball", "bibtex"],
                        "description": "Action to perform"
                    },
                    "id": { "type": "string", "description": "Reference id (show/update/verify/snowball)" },
                    "title": { "type": "string", "description": "Title (add/update; required for add)" },
                    "doi": { "type": "string", "description": "DOI (add/update/verify/snowball when no id)" },
                    "url": { "type": "string", "description": "URL (add/update)" },
                    "authors": {
                        "oneOf": [
                            { "type": "array", "items": { "type": "string" } },
                            { "type": "string" }
                        ],
                        "description": "Author names (add/update)"
                    },
                    "year": { "type": "integer", "description": "Publication year (add/update)" },
                    "venue": { "type": "string", "description": "Venue (add/update)" },
                    "grade": { "type": "string", "enum": ["A", "B", "C", "D"], "description": "Evidence grade: A peer-reviewed, B single study, C preprint, D unverified" },
                    "status": { "type": "string", "description": "Reading status, e.g. to_read | reading | reviewed | incorporated" },
                    "notes": { "type": "string", "description": "Free-form notes (add/update)" },
                    "evidence": { "type": "string", "description": "What the source actually shows (add/update)" },
                    "query": { "type": "string", "description": "Search query (search)" },
                    "direction": { "type": "string", "enum": ["references", "cited_by", "both"], "description": "Snowball direction (default both)" },
                    "limit": { "type": "integer", "minimum": 1, "description": "Max results (search/snowball; default 10)" }
                }),
                &["action"],
            ),
            risk: ToolRisk::Mutating,
            category: "research".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let action = req_str(&args, "literature", "action")?.to_ascii_lowercase();
        let store = LiteratureStore::at(LiteratureStore::default_path(&ctx.home_dir));
        match action.as_str() {
            "add" => Ok(store_add(&store, &args)),
            "list" => Ok(store_list(&store)),
            "show" => Ok(store_show(&store, &args)),
            "update" => Ok(store_update(&store, &args)),
            "bibtex" => Ok(store_bibtex(&store, &args)),
            "search" => Ok(net_search(&store, &args).await),
            "verify" => Ok(net_verify(&store, &args).await),
            "snowball" => Ok(net_snowball(&store, &args).await),
            other => Ok(ToolOutput::error(format!(
                "literature: unknown action `{other}` (expected add|list|show|update|search|verify|snowball|bibtex)"
            ))),
        }
    }
}

fn store_add(store: &LiteratureStore, args: &serde_json::Value) -> ToolOutput {
    let title = match opt_nonempty(args, "title") {
        Some(t) => t,
        None => return ToolOutput::error("literature: add requires a non-empty `title`"),
    };
    let grade = match require_grade(opt_nonempty(args, "grade")) {
        Ok(g) => g.unwrap_or_else(|| "D".to_string()),
        Err(e) => return ToolOutput::error(format!("literature: {e}")),
    };
    let mut r = Reference::new(title);
    r.grade = grade;
    if let Some(doi) = opt_nonempty(args, "doi") {
        r.doi = normalize_doi(&doi);
    }
    if let Some(url) = opt_nonempty(args, "url") {
        r.url = url;
    }
    r.authors = crate::plan::normalize_list(args.get("authors"));
    r.year = opt_u64(args, "year", 0).try_into().ok().filter(|y| *y > 0);
    if let Some(v) = opt_nonempty(args, "venue") {
        r.venue = v;
    }
    if let Some(v) = opt_nonempty(args, "status") {
        r.status = v;
    }
    if let Some(v) = opt_nonempty(args, "notes") {
        r.notes = v;
    }
    if let Some(v) = opt_nonempty(args, "evidence") {
        r.evidence = v;
    }
    // Dedupe by DOI when evident.
    if !r.doi.is_empty() {
        match store.find_by_doi(&r.doi) {
            Ok(Some(existing)) => {
                return ToolOutput::ok(format!(
                    "already in store: {}\n{}",
                    existing.id,
                    render_ref(&existing)
                ))
                .with_metadata(serde_json::json!({
                    "action": "add",
                    "reference": existing,
                    "duplicate": true,
                    "count": 1,
                }));
            }
            Ok(None) => {}
            Err(e) => return ToolOutput::error(format!("literature: {e}")),
        }
    }
    if let Err(e) = store.append(&r) {
        return ToolOutput::error(format!("literature: {e}"));
    }
    ToolOutput::ok(format!("added {}\n{}", r.id, render_ref(&r))).with_metadata(serde_json::json!({
        "action": "add",
        "reference": r,
        "duplicate": false,
        "count": 1,
    }))
}

fn store_list(store: &LiteratureStore) -> ToolOutput {
    let (refs, bad) = match store.load() {
        Ok(v) => v,
        Err(e) => return ToolOutput::error(format!("literature: {e}")),
    };
    if refs.is_empty() {
        return ToolOutput::ok("literature store is empty (use action=add to record a reference)")
            .with_metadata(serde_json::json!({"action": "list", "count": 0, "references": []}));
    }
    let mut out = format!("{} reference(s):\n", refs.len());
    for r in &refs {
        out.push_str(&format!(
            "{}  {}  [grade {}]\n",
            r.id,
            if r.title.is_empty() {
                "(untitled)"
            } else {
                &r.title
            },
            if r.grade.is_empty() { "-" } else { &r.grade }
        ));
    }
    if bad > 0 {
        out.push_str(&format!("warning: {bad} malformed line(s) skipped\n"));
    }
    ToolOutput::ok(out).with_metadata(serde_json::json!({
        "action": "list",
        "count": refs.len(),
        "references": refs,
    }))
}

fn find_target(
    store: &LiteratureStore,
    args: &serde_json::Value,
) -> std::result::Result<Option<Reference>, String> {
    if let Some(id) = opt_nonempty(args, "id") {
        return store.get(&id).map_err(|e| e.to_string());
    }
    if let Some(doi) = opt_nonempty(args, "doi") {
        return store.find_by_doi(&doi).map_err(|e| e.to_string());
    }
    Err("requires `id` or `doi`".to_string())
}

fn store_show(store: &LiteratureStore, args: &serde_json::Value) -> ToolOutput {
    match find_target(store, args) {
        Ok(Some(r)) => ToolOutput::ok(render_ref(&r)).with_metadata(serde_json::json!({
            "action": "show",
            "reference": r,
            "count": 1,
        })),
        Ok(None) => ToolOutput::error(format!(
            "literature: no reference found for {}",
            describe_selector(args)
        )),
        Err(e) => ToolOutput::error(format!("literature: show {e}")),
    }
}

fn describe_selector(args: &serde_json::Value) -> String {
    if let Some(id) = opt_nonempty(args, "id") {
        format!("id `{id}`")
    } else if let Some(doi) = opt_nonempty(args, "doi") {
        format!("doi `{doi}`")
    } else {
        "(no id/doi given)".to_string()
    }
}

fn store_update(store: &LiteratureStore, args: &serde_json::Value) -> ToolOutput {
    let (mut refs, bad) = match store.load() {
        Ok(v) => v,
        Err(e) => return ToolOutput::error(format!("literature: {e}")),
    };
    let _ = bad;
    let selector = find_target(store, args);
    let target_id: String = match selector {
        Ok(Some(r)) => r.id,
        Ok(None) => {
            return ToolOutput::error(format!(
                "literature: no reference found for {}",
                describe_selector(args)
            ))
        }
        Err(e) => return ToolOutput::error(format!("literature: update {e}")),
    };
    let Some(r) = refs.iter_mut().find(|r| r.id == target_id) else {
        return ToolOutput::error(format!("literature: reference {target_id} vanished"));
    };
    if let Some(v) = opt_nonempty(args, "title") {
        r.title = v;
    }
    if let Some(v) = opt_nonempty(args, "doi") {
        r.doi = normalize_doi(&v);
    }
    if let Some(v) = opt_nonempty(args, "url") {
        r.url = v;
    }
    if let Some(v) = opt_nonempty(args, "venue") {
        r.venue = v;
    }
    if args.get("authors").is_some() {
        r.authors = crate::plan::normalize_list(args.get("authors"));
    }
    if let Some(y) = args.get("year").and_then(|v| v.as_u64()) {
        r.year = u32::try_from(y).ok();
    }
    if let Some(g) = opt_nonempty(args, "grade") {
        match require_grade(Some(g)) {
            Ok(Some(g)) => r.grade = g,
            Ok(None) => {}
            Err(e) => return ToolOutput::error(format!("literature: {e}")),
        }
    }
    if let Some(v) = opt_nonempty(args, "status") {
        r.status = v;
    }
    if let Some(v) = opt_str(args, "notes") {
        r.notes = v;
    }
    if let Some(v) = opt_str(args, "evidence") {
        r.evidence = v;
    }
    r.touch();
    let updated = r.clone();
    if let Err(e) = store.save_all(&refs) {
        return ToolOutput::error(format!("literature: {e}"));
    }
    ToolOutput::ok(format!("updated {}\n{}", updated.id, render_ref(&updated))).with_metadata(
        serde_json::json!({
            "action": "update",
            "reference": updated,
            "count": 1,
        }),
    )
}

fn store_bibtex(store: &LiteratureStore, args: &serde_json::Value) -> ToolOutput {
    let (refs, _) = match store.load() {
        Ok(v) => v,
        Err(e) => return ToolOutput::error(format!("literature: {e}")),
    };
    let selected: Vec<&Reference> = if let Some(id) = opt_nonempty(args, "id") {
        match refs.iter().find(|r| r.id == id) {
            Some(r) => vec![r],
            None => return ToolOutput::error(format!("literature: no reference with id `{id}`")),
        }
    } else if let Some(doi) = opt_nonempty(args, "doi") {
        let needle = normalize_doi(&doi);
        match refs.iter().find(|r| normalize_doi(&r.doi) == needle) {
            Some(r) => vec![r],
            None => return ToolOutput::error(format!("literature: no reference with doi `{doi}`")),
        }
    } else {
        refs.iter().collect()
    };
    if selected.is_empty() {
        return ToolOutput::ok("literature store is empty; nothing to export")
            .with_metadata(serde_json::json!({"action": "bibtex", "count": 0, "bibtex": ""}));
    }
    let bib: String = selected
        .iter()
        .map(|r| format_bibtex(r))
        .collect::<Vec<_>>()
        .join("\n");
    ToolOutput::ok(&bib).with_metadata(serde_json::json!({
        "action": "bibtex",
        "count": selected.len(),
        "bibtex": bib,
    }))
}

async fn net_search(store: &LiteratureStore, args: &serde_json::Value) -> ToolOutput {
    let _ = store;
    let query = match opt_nonempty(args, "query") {
        Some(q) => q,
        None => return ToolOutput::error("literature: search requires `query`"),
    };
    let limit = opt_u64(args, "limit", 10).clamp(1, 50) as usize;
    let client = match http_client() {
        Ok(c) => c,
        Err(e) => return ToolOutput::error(format!("literature: {e}")),
    };
    let (crossref, openalex, arxiv) = tokio::join!(
        search_crossref(&client, &query, limit),
        search_openalex(&client, &query, limit),
        search_arxiv(&client, &query, limit),
    );
    let mut errors: Vec<String> = Vec::new();
    let mut candidates: Vec<Reference> = Vec::new();
    for (name, res) in [
        ("crossref", crossref),
        ("openalex", openalex),
        ("arxiv", arxiv),
    ] {
        match res {
            Ok(mut refs) => candidates.append(&mut refs),
            Err(e) => errors.push(format!("{name}: {e}")),
        }
    }
    let merged = merge_dedupe(candidates, limit);
    if merged.is_empty() {
        return ToolOutput::error(format!(
            "literature: no search results for `{query}` ({})",
            errors.join("; ")
        ))
        .with_metadata(serde_json::json!({
            "action": "search",
            "count": 0,
            "results": [],
            "errors": errors,
        }));
    }
    let mut out = String::new();
    for (i, r) in merged.iter().enumerate() {
        let meta: Vec<String> = [
            r.authors.first().cloned().unwrap_or_default(),
            r.year.map(|y| y.to_string()).unwrap_or_default(),
            r.venue.clone(),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
        out.push_str(&format!(
            "{}. {} ({})\n   {}\n",
            i + 1,
            r.title,
            meta.join(" · "),
            if !r.doi.is_empty() {
                format!("https://doi.org/{}", r.doi)
            } else {
                r.url.clone()
            }
        ));
    }
    if !errors.is_empty() {
        out.push_str(&format!("source errors: {}\n", errors.join("; ")));
    }
    ToolOutput::ok(out).with_metadata(serde_json::json!({
        "action": "search",
        "count": merged.len(),
        "results": merged,
        "errors": errors,
    }))
}

async fn net_verify(store: &LiteratureStore, args: &serde_json::Value) -> ToolOutput {
    let (doi, maybe_ref) = if let Some(id) = opt_nonempty(args, "id") {
        match store.get(&id) {
            Ok(Some(r)) => (r.doi.clone(), Some(r)),
            Ok(None) => {
                return ToolOutput::error(format!("literature: no reference with id `{id}`"))
            }
            Err(e) => return ToolOutput::error(format!("literature: {e}")),
        }
    } else if let Some(doi) = opt_nonempty(args, "doi") {
        (normalize_doi(&doi), None)
    } else {
        return ToolOutput::error("literature: verify requires `id` or `doi`");
    };
    if doi.trim().is_empty() {
        return ToolOutput::error(
            "literature: the reference has no DOI; add one with action=update before verifying",
        );
    }
    let client = match http_client() {
        Ok(c) => c,
        Err(e) => return ToolOutput::error(format!("literature: {e}")),
    };
    let (crossref, openalex) = tokio::join!(
        verify_crossref(&client, &doi),
        verify_openalex(&client, &doi),
    );
    let mut errors = Vec::new();
    let crossref_ok = match &crossref {
        Ok(_) => true,
        Err(e) => {
            errors.push(format!("crossref: {e}"));
            false
        }
    };
    let openalex_ok = match &openalex {
        Ok(_) => true,
        Err(e) => {
            errors.push(format!("openalex: {e}"));
            false
        }
    };
    let mut out = String::new();
    out.push_str(&format!(
        "verify doi:{} — crossref: {}, openalex: {}\n",
        doi,
        if crossref_ok { "found" } else { "failed" },
        if openalex_ok { "found" } else { "failed" }
    ));
    if let Some(local) = &maybe_ref {
        let best = crossref.as_ref().ok().or(openalex.as_ref().ok());
        if let Some(remote) = best {
            let title_match = remote.title.eq_ignore_ascii_case(&local.title)
                || remote
                    .title
                    .to_ascii_lowercase()
                    .contains(&local.title.to_ascii_lowercase());
            out.push_str(&format!(
                "local title:  {}\nremote title: {}\n",
                local.title, remote.title
            ));
            out.push_str(&format!(
                "metadata match: {}\n",
                if title_match {
                    "yes"
                } else {
                    "no (title differs)"
                }
            ));
        }
    }
    if !errors.is_empty() {
        out.push_str(&format!("source errors: {}\n", errors.join("; ")));
    }
    let ok = crossref_ok || openalex_ok;
    let output = if ok {
        ToolOutput::ok(out)
    } else {
        ToolOutput::error(out)
    };
    output.with_metadata(serde_json::json!({
        "action": "verify",
        "doi": doi,
        "crossref": crossref_ok,
        "openalex": openalex_ok,
        "errors": errors,
        "verified": ok,
    }))
}

async fn net_snowball(store: &LiteratureStore, args: &serde_json::Value) -> ToolOutput {
    let doi = if let Some(id) = opt_nonempty(args, "id") {
        match store.get(&id) {
            Ok(Some(r)) => r.doi,
            Ok(None) => {
                return ToolOutput::error(format!("literature: no reference with id `{id}`"))
            }
            Err(e) => return ToolOutput::error(format!("literature: {e}")),
        }
    } else if let Some(doi) = opt_nonempty(args, "doi") {
        normalize_doi(&doi)
    } else {
        return ToolOutput::error("literature: snowball requires `id` or `doi`");
    };
    if doi.trim().is_empty() {
        return ToolOutput::error("literature: resolved reference has no DOI to snowball from");
    }
    let direction = opt_nonempty(args, "direction").unwrap_or_else(|| "both".to_string());
    if !matches!(direction.as_str(), "references" | "cited_by" | "both") {
        return ToolOutput::error(format!(
            "literature: invalid direction `{direction}` (expected references|cited_by|both)"
        ));
    }
    let limit = opt_u64(args, "limit", 10).clamp(1, 50) as usize;
    let client = match http_client() {
        Ok(c) => c,
        Err(e) => return ToolOutput::error(format!("literature: {e}")),
    };
    match snowball_openalex(&client, &doi, &direction, limit).await {
        Ok(refs) => {
            let merged = merge_dedupe(refs, limit);
            let mut out = format!(
                "snowball {direction} for doi:{doi}: {} result(s)\n",
                merged.len()
            );
            for r in &merged {
                out.push_str(&format!(
                    "- {} ({}) {}\n",
                    r.title,
                    r.year.map(|y| y.to_string()).unwrap_or_default(),
                    r.doi
                ));
            }
            ToolOutput::ok(out).with_metadata(serde_json::json!({
                "action": "snowball",
                "direction": direction,
                "doi": doi,
                "count": merged.len(),
                "results": merged,
            }))
        }
        Err(e) => ToolOutput::error(format!("literature: snowball failed: {e}")).with_metadata(
            serde_json::json!({
                "action": "snowball",
                "direction": direction,
                "doi": doi,
                "count": 0,
                "results": [],
                "errors": [e],
            }),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::test_cwd;

    fn ctx_with_home(tmp: &std::path::Path) -> ToolContext {
        test_cwd(tmp).with_home_dir(tmp)
    }

    async fn call(tool: &LiteratureTool, ctx: &ToolContext, args: serde_json::Value) -> ToolOutput {
        tool.execute(args, ctx).await.unwrap()
    }

    #[tokio::test]
    async fn add_list_show_update_bibtex_offline() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ctx_with_home(tmp.path());
        let tool = LiteratureTool::new();

        let list = call(&tool, &ctx, serde_json::json!({"action": "list"})).await;
        assert!(!list.is_error);
        assert_eq!(list.metadata.clone().unwrap()["count"], 0);

        let added = call(
            &tool,
            &ctx,
            serde_json::json!({
                "action": "add",
                "title": "Attention Is All You Need",
                "doi": "10.48550/arXiv.1706.03762",
                "authors": ["Ashish Vaswani", "Noam Shazeer"],
                "year": 2017,
                "venue": "NeurIPS",
                "grade": "A",
                "status": "reviewed",
                "notes": "transformer paper"
            }),
        )
        .await;
        assert!(!added.is_error, "{}", added.content);
        let meta = added.metadata.clone().unwrap();
        let id = meta["reference"]["id"].as_str().unwrap().to_string();
        assert_eq!(meta["reference"]["grade"], "A");
        assert_eq!(meta["reference"]["year"], 2017);
        assert!(added.content.contains("Attention Is All You Need"));

        // duplicate by DOI is reported, not duplicated
        let dup = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "add", "title": "Other title", "doi": "https://doi.org/10.48550/arxiv.1706.03762"}),
        )
        .await;
        assert!(!dup.is_error);
        assert_eq!(dup.metadata.clone().unwrap()["duplicate"], true);

        let listed = call(&tool, &ctx, serde_json::json!({"action": "list"})).await;
        assert_eq!(listed.metadata.clone().unwrap()["count"], 1);
        assert!(listed.content.contains("Attention Is All You Need"));

        let shown = call(&tool, &ctx, serde_json::json!({"action": "show", "id": id})).await;
        assert!(!shown.is_error);
        assert!(shown.content.contains("doi:10.48550/arxiv.1706.03762"));

        let missing = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "show", "id": "ref-nope"}),
        )
        .await;
        assert!(missing.is_error);
        assert!(missing.content.contains("no reference found"));

        let bad_grade = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "add", "title": "x", "grade": "Z"}),
        )
        .await;
        assert!(bad_grade.is_error);
        assert!(bad_grade.content.contains("invalid grade"));

        let updated = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "update", "id": id, "status": "incorporated", "grade": "A", "notes": "updated note"}),
        )
        .await;
        assert!(!updated.is_error, "{}", updated.content);
        let m = updated.metadata.clone().unwrap();
        assert_eq!(m["reference"]["status"], "incorporated");
        assert_eq!(m["reference"]["notes"], "updated note");

        let bib = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "bibtex", "id": id}),
        )
        .await;
        assert!(!bib.is_error, "{}", bib.content);
        assert!(bib.content.contains("@article{"));
        assert!(bib.content.contains("title = {Attention Is All You Need}"));
        assert!(bib
            .content
            .contains("author = {Ashish Vaswani and Noam Shazeer}"));
        assert!(bib.content.contains("year = {2017}"));
        assert!(bib.content.contains("doi = {10.48550/arxiv.1706.03762}"));
        assert!(bib.content.contains("journal = {NeurIPS}"));

        let bib_all = call(&tool, &ctx, serde_json::json!({"action": "bibtex"})).await;
        assert_eq!(bib_all.metadata.clone().unwrap()["count"], 1);

        // file is JSONL with one line
        let raw = std::fs::read_to_string(tmp.path().join("literature.jsonl")).unwrap();
        assert_eq!(raw.lines().count(), 1);
        assert!(serde_json::from_str::<Reference>(raw.lines().next().unwrap()).is_ok());
    }

    #[tokio::test]
    async fn update_by_doi_and_unknown_action() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ctx_with_home(tmp.path());
        let tool = LiteratureTool::new();
        call(
            &tool,
            &ctx,
            serde_json::json!({"action": "add", "title": "T", "doi": "10.1000/abc"}),
        )
        .await;
        let upd = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "update", "doi": "https://doi.org/10.1000/ABC", "venue": "J"}),
        )
        .await;
        assert!(!upd.is_error, "{}", upd.content);
        assert_eq!(upd.metadata.clone().unwrap()["reference"]["venue"], "J");

        let bad = call(&tool, &ctx, serde_json::json!({"action": "frobnicate"})).await;
        assert!(bad.is_error);
        assert!(bad.content.contains("unknown action"));

        let no_title = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "add", "doi": "10.1/x"}),
        )
        .await;
        assert!(no_title.is_error);
        assert!(no_title.content.contains("requires a non-empty `title`"));
    }

    #[test]
    fn parsers_handle_recorded_fixtures() {
        let crossref = r#"{"message":{"items":[
            {"title":["Deep Residual Learning"],"DOI":"10.1109/cvpr.2016.90","author":[{"given":"Kaiming","family":"He"}],"issued":{"date-parts":[[2016,6]]},"container-title":["CVPR"],"URL":"https://doi.org/10.1109/cvpr.2016.90"}
        ]}}"#;
        let refs = parse_crossref_works(crossref, 5);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].title, "Deep Residual Learning");
        assert_eq!(refs[0].doi, "10.1109/cvpr.2016.90");
        assert_eq!(refs[0].authors, vec!["Kaiming He".to_string()]);
        assert_eq!(refs[0].year, Some(2016));
        assert_eq!(refs[0].venue, "CVPR");

        let openalex = r#"{"results":[{"display_name":"OpenAlex Paper","doi":"https://doi.org/10.1234/abc","publication_year":2021,"authorships":[{"author":{"display_name":"Ada Lovelace"}}],"primary_location":{"source":{"display_name":"Nature"},"landing_page_url":"https://nature.com/x"}}]}"#;
        let refs = parse_openalex_works(openalex, 5);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].doi, "10.1234/abc");
        assert_eq!(refs[0].authors, vec!["Ada Lovelace".to_string()]);
        assert_eq!(refs[0].year, Some(2021));
        assert_eq!(refs[0].venue, "Nature");

        let atom = r#"<feed xmlns="http://www.w3.org/2005/Atom">
          <entry>
            <id>http://arxiv.org/abs/1706.03762v5</id>
            <title>Attention Is All
  You Need</title>
            <summary>The dominant sequence transduction models...</summary>
            <published>2017-06-12T17:57:34Z</published>
            <author><name>Ashish Vaswani</name></author>
            <author><name>Noam Shazeer</name></author>
          </entry>
        </feed>"#;
        let refs = parse_arxiv_atom(atom, 5);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].title, "Attention Is All You Need");
        assert_eq!(refs[0].year, Some(2017));
        assert_eq!(refs[0].authors.len(), 2);
        assert_eq!(refs[0].venue, "arXiv");
    }

    #[test]
    fn normalize_doi_and_bibtex_escaping() {
        assert_eq!(normalize_doi("https://doi.org/10.1000/ABC"), "10.1000/abc");
        assert_eq!(normalize_doi("doi:10.1000/ABC"), "10.1000/abc");
        let mut r = Reference::new("A {weird} title");
        r.authors = vec!["Doe, John".to_string()];
        r.year = Some(2020);
        let bib = format_bibtex(&r);
        assert!(bib.contains("A \\{weird\\} title"), "{bib}");
        assert!(bib.contains("@misc{"), "{bib}");
    }

    #[test]
    fn merge_dedupe_by_doi_and_title() {
        let mut a = Reference::new("Same Title");
        a.doi = "10.1/x".to_string();
        let mut b = Reference::new("Other Title");
        b.doi = "10.1/X".to_string();
        let c = Reference::new("same title");
        let merged = merge_dedupe(vec![a, b, c], 10);
        assert_eq!(merged.len(), 1);
    }

    #[tokio::test]
    async fn verify_without_doi_errors_offline() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ctx_with_home(tmp.path());
        let tool = LiteratureTool::new();
        let out = tool
            .execute(serde_json::json!({"action": "verify"}), &ctx)
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("requires `id` or `doi`"));

        let added = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "add", "title": "no doi"}),
        )
        .await;
        let id = added.metadata.unwrap()["reference"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let out = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "verify", "id": id}),
        )
        .await;
        assert!(out.is_error);
        assert!(out.content.contains("has no DOI"), "{}", out.content);
    }

    #[tokio::test]
    async fn search_requires_query() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ctx_with_home(tmp.path());
        let out = LiteratureTool::new()
            .execute(serde_json::json!({"action": "search"}), &ctx)
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("requires `query`"));
    }
}
