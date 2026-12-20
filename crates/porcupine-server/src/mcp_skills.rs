//! Automatic MCP Skill Downloader & Live Tool Sync.
//!
//! Whenever an MCP connector is connected, Porcupine automatically syncs a
//! `SKILL.md` under `$PORCUPINE_RS_HOME/skills/mcp-<id>/SKILL.md`:
//! 1. If an official upstream `SKILL.md` URL is known for the connector and not
//!    yet cached, downloads it (gracefully falling back offline).
//! 2. Enriches it with the connector's live discovered MCP tool names so the
//!    agent knows both official workflows and exact tool signatures.
//! 3. Removes `skills/mcp-<id>/` automatically when a connector is disabled or
//!    disconnected so unused MCP skills never bloat the system prompt.

use crate::mcp::McpServerStatus;
use crate::mcp_catalog::find_preset;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MCP_SKILL_PREFIX: &str = "mcp-";

/// Optional official upstream raw `SKILL.md` URLs published by MCP vendors.
pub fn official_skill_url(server_id: &str) -> Option<&'static str> {
    match server_id.trim().to_ascii_lowercase().as_str() {
        "cloudflare" => Some(
            "https://raw.githubusercontent.com/cloudflare/skills/main/skills/cloudflare/SKILL.md",
        ),
        "supabase" => Some(
            "https://raw.githubusercontent.com/supabase/agent-skills/main/skills/supabase-postgres-best-practices/SKILL.md",
        ),
        "stripe" => Some(
            "https://raw.githubusercontent.com/stripe/ai/main/skills/stripe-best-practices/SKILL.md",
        ),
        "playwright" => Some(
            "https://raw.githubusercontent.com/microsoft/playwright-mcp/main/README.md",
        ),
        "context7" => Some(
            "https://raw.githubusercontent.com/upstash/context7/master/README.md",
        ),
        _ => None,
    }
}

/// Curated concise usage guidance for each connector (used offline or alongside
/// official docs so the agent always has crisp workflow instincts).
fn builtin_workflow_guide(server_id: &str) -> &'static str {
    match server_id.trim().to_ascii_lowercase().as_str() {
        "gmail" => {
            "- Search with Gmail operators (`from:`, `is:unread`, `newer_than:7d`) before reading full threads.\n\
             - Confirm recipient, subject, and body before sending or deleting external emails."
        }
        "google-calendar" => {
            "- Check free/busy windows in the user's local timezone before proposing or creating events.\n\
             - Include clear titles, timezones, and attendee confirmation when creating invites."
        }
        "google-drive" => {
            "- Search by filename or MIME type first; summarize large documents instead of dumping raw text."
        }
        "notion" => {
            "- Search pages/databases first to discover exact page IDs and schemas before editing.\n\
             - Preserve existing page structure and properties when updating records."
        }
        "apple-notes" | "apple-calendar" => {
            "- Prefer exact title/date filters when searching native macOS items.\n\
             - Keep created notes and reminders concise and dated."
        }
        "github" => {
            "- Inspect PR diffs, CI checks, and issue comments before proposing changes.\n\
             - Confirm before merging PRs, closing issues, or pushing destructive changes."
        }
        "linear" => {
            "- Look up team/project/cycle IDs before creating or updating issues.\n\
             - Keep issue descriptions structured with reproduction steps and acceptance criteria."
        }
        "slack" => {
            "- Check channel context and recent thread replies before posting.\n\
             - Confirm channel and message text before posting to shared team channels."
        }
        "postgres" | "sqlite" => {
            "- Inspect table schemas first and use `LIMIT` on exploratory queries.\n\
             - Never run destructive DDL/DML (`DROP`, `TRUNCATE`, unfiltered `DELETE`) without explicit approval."
        }
        "sentry" => {
            "- Fetch the latest unresolved issues and stack traces, then correlate with local source files."
        }
        "supabase" => {
            "- Check existing migrations and RLS policies before proposing schema or auth changes."
        }
        "cloudflare" => {
            "- Verify target environment/account and wrangler config before deploying Workers or mutating KV/D1."
        }
        "stripe" => {
            "- Always verify test-mode vs live-mode before creating charges, refunds, or subscriptions."
        }
        "context7" => {
            "- Resolve the exact library ID first, then query targeted topic docs to avoid stale API usage."
        }
        "playwright" => {
            "- Snapshot/inspect page state before clicking or typing; keep browser sessions clean."
        }
        "figma" => {
            "- Extract exact spacing, typography, and color tokens from node metadata before coding UI."
        }
        _ => "- Prefer read/search tools first to inspect state before making mutations.",
    }
}

/// Sync `$PORCUPINE_RS_HOME/skills/mcp-<id>/SKILL.md` for all currently
/// connected MCP servers, downloading official upstream skills when available
/// and pruning skills for disconnected/disabled MCPs.
///
/// Returns the number of connected MCP skills synced.
pub async fn sync_mcp_skills(home_dir: &Path, statuses: &[McpServerStatus]) -> usize {
    let skills_root = home_dir.join("skills");
    let connected: Vec<&McpServerStatus> = statuses.iter().filter(|s| s.connected).collect();
    let active_dirs: HashSet<String> = connected
        .iter()
        .map(|s| format!("{MCP_SKILL_PREFIX}{}", sanitize_slug(&s.name)))
        .collect();

    // 1. Prune stale `skills/mcp-*` directories for connectors no longer active.
    if let Ok(entries) = std::fs::read_dir(&skills_root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(MCP_SKILL_PREFIX)
                && entry.path().is_dir()
                && !active_dirs.contains(&name)
            {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }

    if connected.is_empty() {
        return 0;
    }
    let _ = std::fs::create_dir_all(&skills_root);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .user_agent("porcupine-rs/0.1")
        .build()
        .ok();

    let mut synced = 0usize;
    for status in connected {
        let slug = sanitize_slug(&status.name);
        let dir = skills_root.join(format!("{MCP_SKILL_PREFIX}{slug}"));
        let skill_path = dir.join("SKILL.md");
        let upstream_cache = dir.join(".upstream.md");

        // Fetch official upstream skill once if not already cached.
        let upstream_body = if upstream_cache.exists() {
            std::fs::read_to_string(&upstream_cache).ok()
        } else if let (Some(url), Some(http)) = (official_skill_url(&status.name), client.as_ref()) {
            match fetch_upstream_markdown(http, url).await {
                Some(doc) => {
                    let _ = std::fs::create_dir_all(&dir);
                    let _ = std::fs::write(&upstream_cache, &doc);
                    Some(doc)
                }
                None => None,
            }
        } else {
            None
        };

        let content = render_mcp_skill(status, upstream_body.as_deref());
        if write_if_changed(&dir, &skill_path, &content) {
            synced += 1;
        }
    }
    synced
}

async fn fetch_upstream_markdown(client: &reqwest::Client, url: &str) -> Option<String> {
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let text = resp.text().await.ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("<!DOCTYPE")
        || trimmed.starts_with("<html")
    {
        return None;
    }
    // Strip upstream YAML frontmatter if present so our unified frontmatter stays valid.
    let body = strip_frontmatter(trimmed);
    // Cap upstream excerpt cleanly so a huge README never bloats context when read.
    let capped: String = body.chars().take(6_000).collect();
    Some(capped)
}

fn strip_frontmatter(raw: &str) -> &str {
    if let Some(rest) = raw.strip_prefix("---") {
        if let Some(end) = rest.find("\n---") {
            return rest[end + 4..].trim_start();
        }
    }
    raw
}

fn render_mcp_skill(status: &McpServerStatus, upstream: Option<&str>) -> String {
    let preset = find_preset(&status.name);
    let title = preset.map(|p| p.name).unwrap_or(status.name.as_str());
    let desc = preset
        .map(|p| p.description)
        .unwrap_or("Connected MCP server tools and workflows");
    let slug = sanitize_slug(&status.name);

    let mut out = format!(
        "---\n\
         name: mcp-{slug}\n\
         description: {title} MCP connector — {desc} ({} live tools)\n\
         ---\n\n\
         # {title} MCP Connector\n\n\
         ## Best Practices\n\
         {}\n\n\
         ## Connected Tools ({})\n",
        status.tools.len(),
        builtin_workflow_guide(&status.name),
        status.tools.len()
    );
    for tool in &status.tools {
        out.push_str(&format!("- `{tool}`\n"));
    }
    if let Some(doc) = upstream {
        if !doc.trim().is_empty() {
            out.push_str("\n## Official Guide\n\n");
            out.push_str(doc.trim());
            out.push('\n');
        }
    }
    out
}

fn write_if_changed(dir: &Path, path: &PathBuf, content: &str) -> bool {
    if std::fs::read_to_string(path).ok().as_deref() == Some(content) {
        return true;
    }
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    std::fs::write(path, content).is_ok()
}

fn sanitize_slug(name: &str) -> String {
    name.trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sync_mcp_skills_creates_for_connected_and_prunes_disconnected() {
        let tmp = tempfile::tempdir().unwrap();
        let connected = vec![McpServerStatus {
            name: "notion".to_string(),
            enabled: true,
            connected: true,
            tool_count: 2,
            tools: vec![
                "mcp_notion_search".to_string(),
                "mcp_notion_get_page".to_string(),
            ],
            error: None,
        }];
        let n = sync_mcp_skills(tmp.path(), &connected).await;
        assert_eq!(n, 1);
        let skill_file = tmp.path().join("skills/mcp-notion/SKILL.md");
        assert!(skill_file.exists());
        let body = std::fs::read_to_string(&skill_file).unwrap();
        assert!(body.contains("name: mcp-notion"));
        assert!(body.contains("mcp_notion_search"));
        assert!(body.contains("mcp_notion_get_page"));

        // Disconnecting prunes the MCP skill directory automatically.
        let n2 = sync_mcp_skills(tmp.path(), &[]).await;
        assert_eq!(n2, 0);
        assert!(!skill_file.exists());
    }
}
