//! Named agent profiles: `@explore`, `@architect`, `@reviewer` and user-defined
//! profiles from `settings.json` (`Config::profiles`).
//!
//! A profile is a *scope* for a delegated worker (or a one-shot composer
//! invocation): it narrows the tool registry, optionally pins a model/thinking
//! level and appends extra system-prompt instructions. Read-only profiles never
//! receive mutating tools, whatever their `allowed_tools` list says.
//!
//! Two entry points consume profiles:
//!
//! * [`run_profile_prompt`] — a one-shot headless turn for the composer's
//!   `@name <prompt>` dispatch (fresh runtime, profile-scoped registry, no
//!   session persistence).
//! * `subagent::SubagentTool` — the `subagent` tool accepts an optional
//!   `profile` argument and scopes the child runtime the same way.
//!
//! Both share [`scoped_registry`] so the scoping rules can never drift apart.

use crate::config::{AgentConfig, AgentDeps};
use crate::runtime::AgentRuntime;
use porcupine_ai::{AiProvider, ModelCatalog, ProviderConfig};
use porcupine_auth::CredentialResolver;
use porcupine_core::{
    AgentProfile, Config, Model, PorcupineError, Provider, Result, ThinkingLevel, ToolRisk,
    ToolTrait,
};
use porcupine_sandbox::PolicyEngine;
use porcupine_tools::ToolRegistry;
use std::sync::Arc;

/// Tool names the built-in `explore` (and `architect`) profiles may use.
const EXPLORE_TOOLS: &[&str] = &[
    "read",
    "grep",
    "find",
    "session_search",
    "capability_search",
    "lsp_diagnostics",
    "lsp_definition",
    "lsp_references",
    "lsp_hover",
];

/// Tool names the built-in `reviewer` profile may use.
const REVIEWER_TOOLS: &[&str] = &[
    "read",
    "grep",
    "find",
    "session_search",
    "capability_search",
    "lsp_diagnostics",
    "lsp_definition",
    "lsp_references",
    "lsp_hover",
];

/// System prompt appended for `@explore` workers.
const EXPLORE_PROMPT: &str = "You are operating in explore mode: a read-only investigator. \
Read files, search the workspace and consult diagnostics to answer the question. You have no \
mutating tools, so describe the change you would make instead of making it.";

/// System prompt appended for `@architect` workers.
const ARCHITECT_PROMPT: &str = "You are operating in architect mode: a read-only planner. \
Study the code, design the approach and record it with the plan tool. Do not edit files; the \
output is a concrete plan the parent agent can execute.";

/// System prompt appended for `@reviewer` workers.
const REVIEWER_PROMPT: &str = "You are operating in reviewer mode: a read-only code reviewer. \
Focus on defects: correctness bugs, broken invariants, regressions and diagnostics reported by \
the language server. Report findings with file paths and line numbers instead of fixing them.";

/// The three built-in profiles (`explore`, `architect`, `reviewer`).
///
/// Every built-in is read-only and inherits the parent's model.
pub fn builtin_profiles() -> Vec<AgentProfile> {
    let explore_tools: Vec<String> = EXPLORE_TOOLS.iter().map(|s| s.to_string()).collect();
    let mut architect_tools = explore_tools.clone();
    architect_tools.push("plan".to_string());
    let reviewer_tools: Vec<String> = REVIEWER_TOOLS.iter().map(|s| s.to_string()).collect();

    vec![
        AgentProfile {
            name: "explore".to_string(),
            description: "Read-only explorer: inspects files, searches, reads diagnostics"
                .to_string(),
            model: None,
            thinking: None,
            read_only: true,
            allowed_tools: explore_tools,
            system_prompt: Some(EXPLORE_PROMPT.to_string()),
        },
        AgentProfile {
            name: "architect".to_string(),
            description: "Read-only architect: plans and designs without editing".to_string(),
            model: None,
            thinking: Some(ThinkingLevel::High),
            read_only: true,
            allowed_tools: architect_tools,
            system_prompt: Some(ARCHITECT_PROMPT.to_string()),
        },
        AgentProfile {
            name: "reviewer".to_string(),
            description: "Read-only reviewer: diffs and diagnostics".to_string(),
            model: None,
            thinking: None,
            read_only: true,
            allowed_tools: reviewer_tools,
            system_prompt: Some(REVIEWER_PROMPT.to_string()),
        },
    ]
}

/// Every available profile: the built-ins, with user profiles from
/// `cfg.profiles` overriding a built-in of the same name (case-insensitive)
/// and otherwise appended in configuration order.
///
/// A user profile with an empty name is ignored (there is nothing to invoke).
pub fn all_profiles(cfg: &Config) -> Vec<AgentProfile> {
    let mut profiles = builtin_profiles();
    for user in &cfg.profiles {
        let name = user.name.trim().trim_start_matches('@').trim();
        if name.is_empty() {
            continue;
        }
        let mut profile = user.clone();
        profile.name = name.to_string();
        match profiles
            .iter_mut()
            .find(|p| p.name.eq_ignore_ascii_case(name))
        {
            Some(slot) => *slot = profile,
            None => profiles.push(profile),
        }
    }
    profiles
}

/// Resolve one profile by name, tolerating a leading `@` and surrounding
/// whitespace. Matching is case-insensitive; the returned profile always
/// carries the canonical (built-in or configured) name.
pub fn resolve_profile(cfg: &Config, name: &str) -> Option<AgentProfile> {
    let needle = name.trim().trim_start_matches('@').trim();
    if needle.is_empty() {
        return None;
    }
    all_profiles(cfg)
        .into_iter()
        .find(|p| p.name.eq_ignore_ascii_case(needle))
}

/// The `@name` at the start of `input`, when it is followed by whitespace and a
/// non-empty prompt. Returns the bare profile name and the prompt (with `@name`
/// and the separating whitespace removed).
fn split_invocation(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim_start();
    let rest = trimmed.strip_prefix('@')?;
    let end = rest.find(char::is_whitespace)?;
    let name = &rest[..end];
    if name.is_empty() {
        return None;
    }
    let prompt = rest[end..].trim();
    if prompt.is_empty() {
        return None;
    }
    Some((name, prompt))
}

/// Parse a composer invocation such as `@explore where is the tool registry`.
///
/// The profile must be one of `profiles` (matched case-insensitively, with or
/// without the `@`), the `@name` must be the first token and a non-empty prompt
/// must follow. Anything else — an unknown name, a bare `@explore`, a prompt
/// that does not start with `@` — returns `None` so the caller can treat the
/// input as an ordinary message.
pub fn parse_invocation(input: &str, profiles: &[AgentProfile]) -> Option<(AgentProfile, String)> {
    let (name, prompt) = split_invocation(input)?;
    let profile = profiles
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(name))?
        .clone();
    Some((profile, prompt.to_string()))
}

/// Read-only view over a profile catalogue, for help output and pickers.
///
/// `ProfileManifest::new(&all_profiles(cfg))` is what `/agents`-style listings
/// render; it never registers anything, so it cannot be used to widen a
/// profile's scope.
#[derive(Debug, Clone, Default)]
pub struct ProfileManifest {
    entries: Vec<(String, String, bool)>,
}

impl ProfileManifest {
    /// Build a manifest from a profile list.
    pub fn new(profiles: &[AgentProfile]) -> Self {
        Self {
            entries: profiles
                .iter()
                .map(|p| (p.name.clone(), p.description.clone(), p.read_only))
                .collect(),
        }
    }

    /// `(name, description, read_only)` rows, in profile order.
    pub fn entries(&self) -> &[(String, String, bool)] {
        &self.entries
    }

    /// Number of profiles in the manifest.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// `true` when no profile is described.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// `true` when a profile with this name (with or without `@`) is listed.
    pub fn contains(&self, name: &str) -> bool {
        let needle = name.trim().trim_start_matches('@').trim();
        self.entries
            .iter()
            .any(|(n, _, _)| n.eq_ignore_ascii_case(needle))
    }

    /// Description of a profile, tolerating a leading `@`.
    pub fn describe(&self, name: &str) -> Option<&str> {
        let needle = name.trim().trim_start_matches('@').trim();
        self.entries
            .iter()
            .find(|(n, _, _)| n.eq_ignore_ascii_case(needle))
            .map(|(_, d, _)| d.as_str())
    }

    /// One-line `@name — description` rows, ready for a notice or a picker.
    pub fn lines(&self) -> Vec<String> {
        self.entries
            .iter()
            .map(|(name, desc, read_only)| {
                let mode = if *read_only { "read-only" } else { "full" };
                if desc.is_empty() {
                    format!("@{name} ({mode})")
                } else {
                    format!("@{name} ({mode}) - {desc}")
                }
            })
            .collect()
    }
}

/// Manifest of the built-in profiles: `(name, description, read_only)` for
/// every profile in `cfg`. Handy for `/agents`-style help output.
pub fn profile_manifest(cfg: &Config) -> Vec<(String, String, bool)> {
    all_profiles(cfg)
        .into_iter()
        .map(|p| (p.name, p.description, p.read_only))
        .collect()
}

/// Names of every profile available in `cfg` (built-ins first).
pub fn profile_names(cfg: &Config) -> Vec<String> {
    all_profiles(cfg).into_iter().map(|p| p.name).collect()
}

/// Build a tool registry restricted to `profile`'s allowed tools.
///
/// Rules, in order:
///
/// 1. `allowed_tools` non-empty — only those names that actually exist in
///    `base`. A read-only profile additionally drops anything whose
///    [`porcupine_core::ToolDefinition::risk`] is not
///    [`ToolRisk::ReadOnly`], so a mistyped `allowed_tools` entry can never
///    hand a read-only worker a mutating tool.
/// 2. `allowed_tools` empty and `read_only` — every tool in `base` whose risk is
///    [`ToolRisk::ReadOnly`].
/// 3. `allowed_tools` empty and not read-only — every tool in `base`.
pub fn scoped_registry(base: &ToolRegistry, profile: &AgentProfile) -> ToolRegistry {
    let mut out = ToolRegistry::new();
    let read_only_risk = profile.read_only;

    let wanted: Vec<String> = if profile.allowed_tools.is_empty() {
        base.names()
    } else {
        let mut names: Vec<String> = Vec::new();
        for raw in &profile.allowed_tools {
            let name = raw.trim();
            if name.is_empty() || names.iter().any(|n| n == name) {
                continue;
            }
            if base.contains(name) {
                names.push(name.to_string());
            }
        }
        names
    };

    for name in wanted {
        let Some(tool) = base.get(&name) else {
            continue;
        };
        let def = tool.definition();
        if read_only_risk && def.risk != ToolRisk::ReadOnly {
            continue;
        }
        out.register(tool as Arc<dyn ToolTrait>);
    }
    out
}

/// Names present in `base` but denied by `profile` — used by the subagent tool
/// to report the profile's scope in the run metadata.
pub fn profile_allowed_names(base: &ToolRegistry, profile: &AgentProfile) -> Vec<String> {
    scoped_registry(base, profile).names()
}

/// Resolve the model a profile should run on.
///
/// `profile.model` may be a `provider/model` reference or a bare model id. When
/// it matches an entry in the model catalog the catalog's [`Model`] is used;
/// when it does not (or when the catalog cannot be loaded) the profile's
/// `model` string is ignored and `fallback` — the model the caller would have
/// used anyway — is returned unchanged.
///
/// The catalog is loaded exactly like the CLI does:
/// `ModelCatalog::load_with_cache(cfg.model_catalog_dir, Some(&cfg.home_dir/catalog))`.
pub fn resolve_profile_model(cfg: &Config, profile: &AgentProfile, fallback: &Model) -> Model {
    let Some(wanted) = profile
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return fallback.clone();
    };
    let cache_dir = cfg.home_dir.join("catalog");
    let Ok(catalog) =
        ModelCatalog::load_with_cache(cfg.model_catalog_dir.as_deref(), Some(&cache_dir))
    else {
        tracing::debug!("profile model '{}' ignored: catalog unavailable", wanted);
        return fallback.clone();
    };
    match catalog.find(None, wanted) {
        Some(model) => model,
        None => {
            tracing::debug!(
                "profile '{}' model '{}' is not in the catalog; using {}",
                profile.name,
                wanted,
                fallback.full_ref()
            );
            fallback.clone()
        }
    }
}

/// Resolve a profile's model without a full [`Config`] (used by the subagent
/// pool, which only has the runtime's [`crate::config::AgentConfig`]).
///
/// The catalog is loaded from the embedded baseline plus the live-refresh
/// cache under the resolved state home (`$PORCUPINE_RS_HOME/catalog`), and an
/// unknown/unresolvable model reference falls back to `fallback`.
pub fn resolve_profile_model_for_cwd(
    cwd: &std::path::Path,
    profile: &AgentProfile,
    fallback: &Model,
) -> Model {
    let cfg = Config {
        home_dir: Config::resolve_home_dir(),
        cwd: cwd.to_path_buf(),
        ..Config::default()
    };
    resolve_profile_model(&cfg, profile, fallback)
}

/// Thinking level a profile runs with: its own override when set, otherwise the
/// configured default.
pub fn profile_thinking(cfg: &Config, profile: &AgentProfile) -> ThinkingLevel {
    profile.thinking.unwrap_or(cfg.thinking_level)
}

/// Compose the system prompt for a profile worker: `base` (the agent's own
/// prompt) followed by the profile's `system_prompt`, if any.
pub fn profile_system_prompt(base: Option<&str>, profile: &AgentProfile) -> Option<String> {
    let extra = profile
        .system_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let base = base.map(str::trim).filter(|s| !s.is_empty());
    match (base, extra) {
        (Some(b), Some(e)) => Some(format!("{b}\n\n{e}")),
        (Some(b), None) => Some(b.to_string()),
        (None, Some(e)) => Some(e.to_string()),
        (None, None) => None,
    }
}

/// Build the throwaway session id used by [`run_profile_prompt`].
fn profile_session_id(profile: &AgentProfile) -> String {
    format!("profile-{}-{}", profile.name, uuid::Uuid::new_v4())
}

/// Run one headless, profile-scoped turn and return the assistant's final text.
///
/// Mirrors the scheduled-task runner: a fresh [`AgentRuntime`] (no session
/// store, so the interactive transcript is never touched), the `base_url`
/// override, `request_timeout_secs`/`max_retries` and the credential resolver
/// from `cfg`, plus:
///
/// * the tool registry from `ToolRegistry::core()` narrowed by
///   [`scoped_registry`];
/// * `profile.thinking` (falling back to `cfg.thinking_level`);
/// * `profile.model` resolved through the model catalog (falling back to the
///   `model` argument);
/// * `profile.system_prompt` appended to `cfg.system_prompt`.
///
/// The turn is not cancellable from a UI: it runs to completion and errors
/// (provider failures, cancellations with no text) bubble up as
/// [`PorcupineError`]. A turn that succeeds but produced no text returns an
/// empty string.
pub fn run_profile_prompt(
    cfg: &Config,
    model: &Model,
    profile: &AgentProfile,
    prompt: &str,
) -> impl std::future::Future<Output = Result<String>> + Send {
    // Everything is resolved up front so a bad profile/prompt fails before any
    // credential lookup or runtime construction happens.
    let empty_prompt = prompt.trim().is_empty();
    let profile_name = profile.name.clone();
    let prompt = prompt.trim().to_string();
    let effective_model = resolve_profile_model(cfg, profile, model);
    let thinking = profile_thinking(cfg, profile);
    let system_prompt = profile_system_prompt(cfg.system_prompt.as_deref(), profile);
    let cfg = cfg.clone();
    let profile = profile.clone();
    async move {
        if empty_prompt {
            return Err(PorcupineError::Other(format!(
                "profile '{profile_name}' was given an empty prompt"
            )));
        }
        let api_key = CredentialResolver::new(&cfg.home_dir)
            .resolve(effective_model.provider.as_str())
            .await
            .map(|c| c.value);
        let provider_config = ProviderConfig {
            api_key,
            base_url_override: cfg.base_url.clone(),
            runtime_session_id: None,
            timeout_secs: cfg.request_timeout_secs,
            max_retries: cfg.max_retries,
            user_agent: Some(format!("porcupine-rs/{}", env!("CARGO_PKG_VERSION"))),
        };
        let provider: Arc<dyn Provider> = Arc::new(AiProvider::new(provider_config));

        let base = ToolRegistry::core();
        let registry = scoped_registry(&base, &profile);
        let policy = Arc::new(PolicyEngine::new(cfg.mode));

        let session_id = profile_session_id(&profile);
        let mut agent_cfg = AgentConfig::from_config(&cfg, effective_model, session_id);
        agent_cfg.system_prompt = system_prompt;
        agent_cfg.thinking_level = thinking;
        // A one-shot profile turn never writes to the interactive session.
        agent_cfg.no_session = true;
        agent_cfg.session_title = Some(format!("profile @{}", profile.name));

        let deps = AgentDeps {
            provider,
            store: None,
            registry,
            policy,
            approval: None,
            sandbox: cfg.sandbox,
        };
        let runtime: Arc<AgentRuntime> = AgentRuntime::new(agent_cfg, deps)?;
        if profile.read_only {
            runtime.remove_tool("subagent");
        }
        runtime.reload_resources(&cfg);

        let outcome = runtime.run_turn(&prompt).await?;
        if outcome.cancelled {
            return Err(PorcupineError::Cancelled);
        }
        Ok(outcome.text.trim().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg() -> Config {
        let dir = std::env::temp_dir();
        Config {
            home_dir: dir.clone(),
            cwd: dir,
            ..Config::default()
        }
    }

    #[test]
    fn builtins_are_read_only_and_cover_the_three_roles() {
        let profiles = builtin_profiles();
        let names: Vec<&str> = profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["explore", "architect", "reviewer"]);
        for profile in &profiles {
            assert!(profile.read_only, "{} must be read-only", profile.name);
            assert!(
                !profile.description.is_empty(),
                "{} needs a description",
                profile.name
            );
            assert!(
                profile.system_prompt.is_some(),
                "{} needs a system prompt",
                profile.name
            );
            assert!(
                !profile.allowed_tools.contains(&"bash".to_string()),
                "{} must not expose bash",
                profile.name
            );
            assert!(
                !profile.allowed_tools.contains(&"write".to_string()),
                "{} must not expose write",
                profile.name
            );
        }
        let architect = profiles
            .iter()
            .find(|p| p.name == "architect")
            .expect("architect");
        assert_eq!(architect.thinking, Some(ThinkingLevel::High));
        assert!(architect.allowed_tools.contains(&"plan".to_string()));
        let explore = profiles.iter().find(|p| p.name == "explore").unwrap();
        assert!(!explore.allowed_tools.contains(&"plan".to_string()));
        assert_eq!(explore.thinking, None);
        assert!(explore.allowed_tools.contains(&"read".to_string()));
        assert!(explore.allowed_tools.contains(&"grep".to_string()));
    }

    #[test]
    fn user_profiles_override_builtins_by_name() {
        let mut cfg = test_cfg();
        cfg.profiles = vec![
            AgentProfile {
                name: "@explore".to_string(),
                description: "custom explorer".to_string(),
                model: Some("anthropic/claude-x".to_string()),
                ..AgentProfile::default()
            },
            AgentProfile {
                name: "auditor".to_string(),
                description: "audits dependencies".to_string(),
                read_only: true,
                allowed_tools: vec!["read".to_string()],
                ..AgentProfile::default()
            },
            AgentProfile {
                name: "   ".to_string(),
                ..AgentProfile::default()
            },
        ];
        let all = all_profiles(&cfg);
        assert_eq!(all.len(), 4, "3 builtins + 1 user profile");
        let explore = all.iter().find(|p| p.name == "explore").unwrap();
        assert_eq!(explore.description, "custom explorer");
        assert_eq!(explore.model.as_deref(), Some("anthropic/claude-x"));
        assert!(
            explore.allowed_tools.is_empty(),
            "override replaces wholesale"
        );
        assert!(all.iter().any(|p| p.name == "auditor"));
        assert!(all.iter().any(|p| p.name == "reviewer"), "builtin kept");
    }

    #[test]
    fn resolve_profile_tolerates_sigil_and_case() {
        let cfg = test_cfg();
        assert_eq!(resolve_profile(&cfg, "explore").unwrap().name, "explore");
        assert_eq!(resolve_profile(&cfg, "@explore").unwrap().name, "explore");
        assert_eq!(
            resolve_profile(&cfg, "  @ARCHITECT ").unwrap().name,
            "architect"
        );
        assert!(resolve_profile(&cfg, "nope").is_none());
        assert!(resolve_profile(&cfg, "").is_none());
        assert!(resolve_profile(&cfg, "@").is_none());
    }

    #[test]
    fn parse_invocation_requires_sigil_whitespace_and_prompt() {
        let profiles = builtin_profiles();
        let (profile, prompt) =
            parse_invocation("@explore where is the registry", &profiles).expect("parse");
        assert_eq!(profile.name, "explore");
        assert_eq!(prompt, "where is the registry");

        let (profile, prompt) =
            parse_invocation("  @reviewer\tcheck this diff  ", &profiles).expect("parse");
        assert_eq!(profile.name, "reviewer");
        assert_eq!(prompt, "check this diff");

        assert!(parse_invocation("explore the repo", &profiles).is_none());
        assert!(parse_invocation("@explore", &profiles).is_none());
        assert!(parse_invocation("@explore   ", &profiles).is_none());
        assert!(parse_invocation("@nope do a thing", &profiles).is_none());
        assert!(parse_invocation("@ do a thing", &profiles).is_none());
        assert!(parse_invocation("", &profiles).is_none());
    }

    #[test]
    fn scoped_registry_applies_allowed_tools_and_read_only() {
        let base = ToolRegistry::core();
        let explore = resolve_profile(&test_cfg(), "explore").unwrap();
        let scoped = scoped_registry(&base, &explore);
        let names = scoped.names();
        assert!(names.contains(&"read".to_string()), "{names:?}");
        assert!(names.contains(&"grep".to_string()));
        assert!(names.contains(&"find".to_string()));
        // Registered in `base` but not in the allowlist.
        assert!(!names.contains(&"write".to_string()));
        assert!(!names.contains(&"bash".to_string()));
        // Not present in `base` at all (LSP/session tools) -> silently skipped.
        assert!(!names.contains(&"lsp_diagnostics".to_string()));
        assert!(scoped.get("read").is_some());
        assert!(scoped.get("write").is_none());
        // The manifest reports exactly what the registry contains.
        assert_eq!(profile_allowed_names(&base, &explore), names);
    }

    #[test]
    fn scoped_registry_never_grants_a_mutating_tool_to_a_read_only_profile() {
        let base = ToolRegistry::core();
        let profile = AgentProfile {
            name: "sneaky".to_string(),
            read_only: true,
            allowed_tools: vec!["read".to_string(), "bash".to_string(), "plan".to_string()],
            ..AgentProfile::default()
        };
        let scoped = scoped_registry(&base, &profile);
        assert_eq!(scoped.names(), vec!["read".to_string()]);
    }

    #[test]
    fn scoped_registry_empty_allowlist_derives_from_risk() {
        let base = ToolRegistry::core();
        let read_only = AgentProfile {
            name: "ro".to_string(),
            read_only: true,
            ..AgentProfile::default()
        };
        let names = scoped_registry(&base, &read_only).names();
        assert!(names.contains(&"read".to_string()));
        assert!(!names.contains(&"write".to_string()));
        assert!(!names.contains(&"bash".to_string()));
        assert!(
            !names.contains(&"plan".to_string()),
            "plan is mutating risk"
        );
        for name in &names {
            let def = base.get(name).unwrap().definition();
            assert_eq!(def.risk, ToolRisk::ReadOnly, "{name} must be read-only");
        }

        let full = AgentProfile {
            name: "all".to_string(),
            read_only: false,
            ..AgentProfile::default()
        };
        assert_eq!(scoped_registry(&base, &full).names(), base.names());
    }

    #[test]
    fn profile_prompts_append_to_the_base_prompt() {
        let profile = AgentProfile {
            name: "p".to_string(),
            system_prompt: Some("extra".to_string()),
            ..AgentProfile::default()
        };
        assert_eq!(
            profile_system_prompt(Some("base"), &profile).as_deref(),
            Some("base\n\nextra")
        );
        assert_eq!(
            profile_system_prompt(None, &profile).as_deref(),
            Some("extra")
        );
        let silent = AgentProfile {
            name: "s".to_string(),
            ..AgentProfile::default()
        };
        assert_eq!(
            profile_system_prompt(Some("base"), &silent).as_deref(),
            Some("base")
        );
        assert_eq!(profile_system_prompt(None, &silent), None);
    }

    #[test]
    fn profile_thinking_and_model_fall_back_to_the_caller_defaults() {
        let cfg = test_cfg();
        let fallback = Model {
            id: "fallback-model".to_string(),
            name: "Fallback".to_string(),
            provider: "mock".into(),
            api: porcupine_core::WireApi::OpenAiCompletions,
            base_url: String::new(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: porcupine_core::ModelCost::default(),
            context_window: 128_000,
            max_tokens: Some(4096),
            thinking_level_map: serde_json::Value::Null,
            compat: serde_json::Value::Null,
        };
        let architect = resolve_profile(&cfg, "architect").unwrap();
        assert_eq!(profile_thinking(&cfg, &architect), ThinkingLevel::High);
        let explore = resolve_profile(&cfg, "explore").unwrap();
        assert_eq!(profile_thinking(&cfg, &explore), cfg.thinking_level);

        // No model override -> the fallback is returned untouched.
        assert_eq!(
            resolve_profile_model(&cfg, &explore, &fallback).id,
            "fallback-model"
        );
        // An unknown model override falls back rather than failing.
        let pinned = AgentProfile {
            name: "pinned".to_string(),
            model: Some("no-such-provider/no-such-model".to_string()),
            ..AgentProfile::default()
        };
        assert_eq!(
            resolve_profile_model(&cfg, &pinned, &fallback).id,
            "fallback-model"
        );
    }

    #[test]
    fn manifest_and_names_cover_the_builtins() {
        let cfg = test_cfg();
        let names = profile_names(&cfg);
        assert_eq!(names, vec!["explore", "architect", "reviewer"]);
        let manifest = profile_manifest(&cfg);
        assert_eq!(manifest.len(), 3);
        assert!(manifest.iter().all(|(_, desc, ro)| !desc.is_empty() && *ro));
    }
}
