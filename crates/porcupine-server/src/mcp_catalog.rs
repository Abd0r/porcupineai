//! Curated 20-MCP Connector Catalog.
//!
//! All 20 presets are zero-bloat metadata descriptors (zero extra runtime
//! dependencies). Connectors stay dormant until enabled via `/mcp` (or
//! automatically connected when all of their required environment credentials
//! are already present in the environment and the user has not explicitly
//! disabled them in `settings.json`).

use porcupine_core::{McpServerConfig, McpServerTransport};
use std::collections::BTreeMap;

/// Transport template for a curated MCP connector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetTransport {
    Stdio {
        command: &'static str,
        args: &'static [&'static str],
    },
    Http {
        url: &'static str,
        /// Optional `Authorization: Bearer <ENV>` header backed by an env var.
        bearer_env: Option<&'static str>,
    },
}

/// One curated MCP connector entry in [`MCP_CATALOG`].
#[derive(Debug, Clone, Copy)]
pub struct McpPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub category: &'static str,
    pub description: &'static str,
    pub transport: PresetTransport,
    /// Environment variables required before this connector can authenticate.
    pub required_env: &'static [&'static str],
    /// Short setup hint shown when credentials are missing.
    pub setup_hint: &'static str,
}

/// Curated 20-connector MCP catalog.
pub const MCP_CATALOG: &[McpPreset] = &[
    // --- Personal & Productivity ---
    McpPreset {
        id: "gmail",
        name: "Gmail",
        category: "Personal",
        description: "Official Google Gmail MCP — search, read, draft, and send emails",
        transport: PresetTransport::Http {
            url: "https://gmailmcp.googleapis.com/mcp/v1",
            bearer_env: Some("GOOGLE_ACCESS_TOKEN"),
        },
        required_env: &["GOOGLE_ACCESS_TOKEN"],
        setup_hint: "Run `/mcp auth google [credentials.json]` (or `/mcp auth gmail`) for Google OAuth 2.0",
    },
    McpPreset {
        id: "google-calendar",
        name: "Google Calendar",
        category: "Personal",
        description: "Official Google Calendar MCP — events, free/busy slots, and invites",
        transport: PresetTransport::Http {
            url: "https://calendarmcp.googleapis.com/mcp/v1",
            bearer_env: Some("GOOGLE_ACCESS_TOKEN"),
        },
        required_env: &["GOOGLE_ACCESS_TOKEN"],
        setup_hint: "Run `/mcp auth google [credentials.json]` (or `/mcp auth google-calendar`) for Google OAuth 2.0",
    },
    McpPreset {
        id: "google-drive",
        name: "Google Drive",
        category: "Personal",
        description: "Official Google Drive MCP — search and read Drive files & Docs",
        transport: PresetTransport::Http {
            url: "https://drivemcp.googleapis.com/mcp/v1",
            bearer_env: Some("GOOGLE_ACCESS_TOKEN"),
        },
        required_env: &["GOOGLE_ACCESS_TOKEN"],
        setup_hint: "Run `/mcp auth google [credentials.json]` (or `/mcp auth google-drive`) for Google OAuth 2.0",
    },
    McpPreset {
        id: "notion",
        name: "Notion",
        category: "Personal",
        description: "Search, read, and update Notion pages and databases",
        transport: PresetTransport::Http {
            url: "https://mcp.notion.com/mcp",
            bearer_env: Some("NOTION_TOKEN"),
        },
        required_env: &["NOTION_TOKEN"],
        setup_hint: "Run `/mcp auth notion` for 1-click OAuth (or set NOTION_TOKEN)",
    },
    McpPreset {
        id: "apple-notes",
        name: "Apple Notes",
        category: "macOS",
        description: "Search, read, and create native macOS Apple Notes",
        transport: PresetTransport::Stdio {
            command: "npx",
            args: &["-y", "mcp-apple-notes"],
        },
        required_env: &[],
        setup_hint: "macOS native — enable with `/mcp enable apple-notes`",
    },
    McpPreset {
        id: "apple-calendar",
        name: "Apple Calendar",
        category: "macOS",
        description: "Read and create native macOS Calendar events & Reminders",
        transport: PresetTransport::Stdio {
            command: "npx",
            args: &["-y", "apple-mcp"],
        },
        required_env: &[],
        setup_hint: "macOS native — enable with `/mcp enable apple-calendar`",
    },
    McpPreset {
        id: "obsidian",
        name: "Obsidian",
        category: "Personal",
        description: "Search, read, and update notes in your local Obsidian vault",
        transport: PresetTransport::Stdio {
            command: "npx",
            args: &["-y", "mcp-obsidian"],
        },
        required_env: &["OBSIDIAN_VAULT_PATH"],
        setup_hint: "Set OBSIDIAN_VAULT_PATH to your local Obsidian vault folder",
    },
    McpPreset {
        id: "todoist",
        name: "Todoist",
        category: "Personal",
        description: "Manage Todoist tasks, projects, and due dates",
        transport: PresetTransport::Stdio {
            command: "npx",
            args: &["-y", "@abhiz123/todoist-mcp-server"],
        },
        required_env: &["TODOIST_API_TOKEN"],
        setup_hint: "Set TODOIST_API_TOKEN from Todoist Integrations settings",
    },
    // --- Engineering & DevOps ---
    McpPreset {
        id: "github",
        name: "GitHub",
        category: "Engineering",
        description: "Inspect PRs, issues, CI runs, branches, and code search",
        transport: PresetTransport::Stdio {
            command: "npx",
            args: &["-y", "@modelcontextprotocol/server-github"],
        },
        required_env: &["GITHUB_PERSONAL_ACCESS_TOKEN"],
        setup_hint: "Set GITHUB_PERSONAL_ACCESS_TOKEN (classic or fine-grained PAT)",
    },
    McpPreset {
        id: "linear",
        name: "Linear",
        category: "Engineering",
        description: "Read and update Linear issues, cycles, and projects",
        transport: PresetTransport::Http {
            url: "https://mcp.linear.app/mcp",
            bearer_env: Some("LINEAR_API_KEY"),
        },
        required_env: &["LINEAR_API_KEY"],
        setup_hint: "Set LINEAR_API_KEY from Linear Settings → Security & Access",
    },
    McpPreset {
        id: "slack",
        name: "Slack",
        category: "Engineering",
        description: "Read channels, search threads, and post Slack messages",
        transport: PresetTransport::Stdio {
            command: "npx",
            args: &["-y", "@modelcontextprotocol/server-slack"],
        },
        required_env: &["SLACK_BOT_TOKEN", "SLACK_TEAM_ID"],
        setup_hint: "Set SLACK_BOT_TOKEN (xoxb-...) and SLACK_TEAM_ID",
    },
    McpPreset {
        id: "postgres",
        name: "PostgreSQL",
        category: "Engineering",
        description: "Inspect schemas and run read-only SQL queries on Postgres",
        transport: PresetTransport::Stdio {
            command: "npx",
            args: &["-y", "@modelcontextprotocol/server-postgres"],
        },
        required_env: &["POSTGRES_URL"],
        setup_hint: "Set POSTGRES_URL (e.g. postgresql://user:pass@localhost:5432/db)",
    },
    McpPreset {
        id: "sqlite",
        name: "SQLite",
        category: "Engineering",
        description: "Query and inspect local SQLite databases",
        transport: PresetTransport::Stdio {
            command: "npx",
            args: &["-y", "mcp-server-sqlite-npx"],
        },
        required_env: &["SQLITE_DB_PATH"],
        setup_hint: "Set SQLITE_DB_PATH to your .sqlite/.db file",
    },
    McpPreset {
        id: "sentry",
        name: "Sentry",
        category: "Engineering",
        description: "Fetch Sentry issues, stack traces, and release health",
        transport: PresetTransport::Http {
            url: "https://mcp.sentry.dev/mcp",
            bearer_env: Some("SENTRY_AUTH_TOKEN"),
        },
        required_env: &["SENTRY_AUTH_TOKEN"],
        setup_hint: "Set SENTRY_AUTH_TOKEN from Sentry Auth Tokens settings",
    },
    McpPreset {
        id: "supabase",
        name: "Supabase",
        category: "Engineering",
        description: "Manage Supabase Postgres, auth, storage, and edge functions",
        transport: PresetTransport::Http {
            url: "https://mcp.supabase.com/mcp",
            bearer_env: Some("SUPABASE_ACCESS_TOKEN"),
        },
        required_env: &["SUPABASE_ACCESS_TOKEN"],
        setup_hint: "Run `/mcp auth supabase` for 1-click OAuth (or set SUPABASE_ACCESS_TOKEN)",
    },
    McpPreset {
        id: "cloudflare",
        name: "Cloudflare",
        category: "Engineering",
        description: "Manage Cloudflare Workers, KV, D1, and R2 buckets",
        transport: PresetTransport::Http {
            url: "https://bindings.mcp.cloudflare.com/mcp",
            bearer_env: Some("CLOUDFLARE_API_TOKEN"),
        },
        required_env: &["CLOUDFLARE_API_TOKEN"],
        setup_hint: "Run `/mcp auth cloudflare` for 1-click OAuth (or set CLOUDFLARE_API_TOKEN)",
    },
    McpPreset {
        id: "stripe",
        name: "Stripe",
        category: "Business",
        description: "Inspect Stripe customers, payments, subscriptions, and invoices",
        transport: PresetTransport::Http {
            url: "https://mcp.stripe.com",
            bearer_env: Some("STRIPE_SECRET_KEY"),
        },
        required_env: &["STRIPE_SECRET_KEY"],
        setup_hint: "Run `/mcp auth stripe` for 1-click OAuth (or set STRIPE_SECRET_KEY)",
    },
    // --- Research, Browser & Design ---
    McpPreset {
        id: "context7",
        name: "Context7",
        category: "Research",
        description: "Fetch up-to-date, version-specific documentation for any library",
        transport: PresetTransport::Stdio {
            command: "npx",
            args: &["-y", "@upstash/context7-mcp"],
        },
        required_env: &[],
        setup_hint: "No key needed — enable with `/mcp enable context7`",
    },
    McpPreset {
        id: "playwright",
        name: "Playwright",
        category: "Browser",
        description: "Full headless/headed browser automation and DOM inspection",
        transport: PresetTransport::Stdio {
            command: "npx",
            args: &["-y", "@playwright/mcp"],
        },
        required_env: &[],
        setup_hint: "No key needed — enable with `/mcp enable playwright`",
    },
    McpPreset {
        id: "figma",
        name: "Figma",
        category: "Design",
        description: "Inspect Figma frames, components, styles, and design tokens",
        transport: PresetTransport::Http {
            url: "https://mcp.figma.com/mcp",
            bearer_env: Some("FIGMA_ACCESS_TOKEN"),
        },
        required_env: &["FIGMA_ACCESS_TOKEN"],
        setup_hint: "Set FIGMA_ACCESS_TOKEN from Figma Account Settings → Personal Access Tokens",
    },
];

impl McpPreset {
    /// True when this preset supports browser OAuth (`/mcp auth <id>`).
    pub fn supports_oauth(&self) -> bool {
        self.oauth_url().is_some() || crate::mcp_oauth::is_google_mcp(self.id)
    }

    /// Remote HTTP URL when this preset supports native MCP OAuth 2.1 browser sign-in.
    pub fn oauth_url(&self) -> Option<&'static str> {
        match self.transport {
            PresetTransport::Http { url, .. } => Some(url),
            PresetTransport::Stdio { .. } => None,
        }
    }
}

/// Look up a curated MCP preset by case-insensitive id.
pub fn find_preset(id: &str) -> Option<&'static McpPreset> {
    let needle = id.trim();
    MCP_CATALOG
        .iter()
        .find(|p| p.id.eq_ignore_ascii_case(needle))
}

/// Return any required environment variables not present in either the process
/// environment or `existing`'s explicit `env`/`headers`.
pub fn missing_env_vars(
    preset: &McpPreset,
    existing: Option<&McpServerConfig>,
) -> Vec<&'static str> {
    preset
        .required_env
        .iter()
        .copied()
        .filter(|var| {
            let in_process = std::env::var(var)
                .ok()
                .is_some_and(|v| !v.trim().is_empty());
            if in_process {
                return false;
            }
            if let Some(cfg) = existing {
                match &cfg.transport {
                    McpServerTransport::Stdio { env, .. } => {
                        if env.get(*var).is_some_and(|v| !v.trim().is_empty()) {
                            return false;
                        }
                    }
                    McpServerTransport::Http { headers, .. } => {
                        if headers
                            .get("Authorization")
                            .is_some_and(|v| !v.trim().is_empty())
                        {
                            return false;
                        }
                    }
                }
            }
            true
        })
        .collect()
}

/// Convert a [`McpPreset`] into a concrete [`McpServerConfig`], injecting any
/// `extra_env` overrides (and reading current process env for HTTP bearer headers).
pub fn preset_to_config(
    preset: &McpPreset,
    extra_env: &BTreeMap<String, String>,
) -> McpServerConfig {
    preset_to_config_with_oauth(preset, extra_env, None)
}

/// Like [`preset_to_config`], injecting an OAuth bearer token when signed in.
pub fn preset_to_config_with_oauth(
    preset: &McpPreset,
    extra_env: &BTreeMap<String, String>,
    oauth_token: Option<&str>,
) -> McpServerConfig {
    let transport = match preset.transport {
        PresetTransport::Stdio { command, args } => {
            let mut env = extra_env.clone();
            for var in preset.required_env {
                if !env.contains_key(*var) {
                    if let Ok(val) = std::env::var(var) {
                        if !val.trim().is_empty() {
                            env.insert((*var).to_string(), val);
                        }
                    }
                }
            }
            let mut final_args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            if preset.id == "postgres" {
                if let Some(url) = env.get("POSTGRES_URL") {
                    final_args.push(url.clone());
                }
            } else if preset.id == "sqlite" {
                if let Some(path) = env.get("SQLITE_DB_PATH") {
                    final_args.push(path.clone());
                }
            } else if preset.id == "obsidian" {
                if let Some(path) = env.get("OBSIDIAN_VAULT_PATH") {
                    final_args.push(path.clone());
                }
            }
            McpServerTransport::Stdio {
                command: command.to_string(),
                args: final_args,
                env,
            }
        }
        PresetTransport::Http { url, bearer_env } => {
            let mut headers = BTreeMap::new();
            let token = oauth_token
                .filter(|t| !t.trim().is_empty())
                .map(str::to_string)
                .or_else(|| {
                    bearer_env.and_then(|var| {
                        extra_env
                            .get(var)
                            .cloned()
                            .or_else(|| std::env::var(var).ok())
                            .filter(|v| !v.trim().is_empty())
                    })
                });
            if let Some(tok) = token {
                headers.insert("Authorization".to_string(), format!("Bearer {tok}"));
            }
            McpServerTransport::Http {
                url: url.to_string(),
                headers,
            }
        }
    };
    McpServerConfig {
        name: preset.id.to_string(),
        transport,
        enabled: true,
        allowed_tools: Vec::new(),
    }
}

/// Automatically discover any curated MCP connectors that are either signed in
/// via OAuth (`mcp_oauth.json`, refreshed automatically) or have all required
/// environment credentials present, while respecting explicitly disabled entries.
pub async fn auto_discover_connected_presets_with_auth(
    existing: &[McpServerConfig],
    home_dir: &std::path::Path,
) -> Vec<McpServerConfig> {
    let mut out = Vec::new();
    let empty = BTreeMap::new();
    for preset in MCP_CATALOG {
        let already_configured = existing
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case(preset.id));
        if already_configured {
            continue;
        }
        if let Some(tok) = crate::mcp_oauth::ensure_fresh_mcp_token(home_dir, preset.id).await {
            let mut env = empty.clone();
            if crate::mcp_oauth::is_google_mcp(preset.id) {
                env.insert("GOOGLE_ACCESS_TOKEN".to_string(), tok.clone());
                let creds = home_dir.join(crate::mcp_oauth::GOOGLE_CLIENT_FILE);
                let tokens = home_dir.join(crate::mcp_oauth::GOOGLE_TOKENS_FILE);
                if creds.exists() {
                    let c = creds.display().to_string();
                    for var in preset.required_env {
                        env.insert((*var).to_string(), c.clone());
                    }
                }
                if tokens.exists() {
                    env.insert(
                        "GOOGLE_OAUTH_TOKENS_PATH".to_string(),
                        tokens.display().to_string(),
                    );
                }
            }
            out.push(preset_to_config_with_oauth(preset, &env, Some(&tok)));
            continue;
        }
        if !preset.required_env.is_empty() && missing_env_vars(preset, None).is_empty() {
            out.push(preset_to_config(preset, &empty));
        }
    }
    out
}

/// Automatically discover any curated MCP connectors whose required credentials
/// are already present in the environment and that are not already configured
/// (enabled or explicitly disabled) in `existing`.
pub fn auto_discover_connected_presets(existing: &[McpServerConfig]) -> Vec<McpServerConfig> {
    let mut out = Vec::new();
    let empty = BTreeMap::new();
    for preset in MCP_CATALOG {
        // Only auto-connect credential-backed presets; zero-env presets stay
        // opt-in via `/mcp enable <id>` so we never surprise-spawn browsers.
        if preset.required_env.is_empty() {
            continue;
        }
        let already_configured = existing
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case(preset.id));
        if already_configured {
            continue;
        }
        if missing_env_vars(preset, None).is_empty() {
            out.push(preset_to_config(preset, &empty));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn catalog_has_20_unique_presets() {
        assert_eq!(MCP_CATALOG.len(), 20);
        let ids: HashSet<&str> = MCP_CATALOG.iter().map(|p| p.id).collect();
        assert_eq!(ids.len(), 20);
        assert!(find_preset("gmail").is_some());
        assert!(find_preset("NOTION").is_some());
        assert!(find_preset("github").is_some());
        assert!(find_preset("context7").is_some());
    }

    #[test]
    fn preset_to_config_injects_extra_env_and_http_bearer() {
        let linear = find_preset("linear").unwrap();
        let mut env = BTreeMap::new();
        env.insert("LINEAR_API_KEY".to_string(), "lin_test_123".to_string());
        let cfg = preset_to_config(linear, &env);
        assert_eq!(cfg.name, "linear");
        assert!(cfg.enabled);
        match cfg.transport {
            McpServerTransport::Http { url, headers } => {
                assert_eq!(url, "https://mcp.linear.app/mcp");
                assert_eq!(
                    headers.get("Authorization").map(String::as_str),
                    Some("Bearer lin_test_123")
                );
            }
            _ => panic!("expected http transport for linear"),
        }
    }

    #[test]
    fn auto_discover_skips_explicitly_disabled_servers() {
        let disabled = McpServerConfig {
            name: "notion".to_string(),
            transport: McpServerTransport::Stdio {
                command: "npx".to_string(),
                args: vec![],
                env: BTreeMap::new(),
            },
            enabled: false,
            allowed_tools: vec![],
        };
        let discovered = auto_discover_connected_presets(&[disabled]);
        assert!(!discovered.iter().any(|s| s.name == "notion"));
    }
}
