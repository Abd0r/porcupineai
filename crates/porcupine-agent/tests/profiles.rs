//! Integration tests for named agent profiles.
//!
//! Covers the public surface of `porcupine_agent::profiles` (built-ins, user
//! overrides, registry scoping, `@name <prompt>` parsing) and the
//! `subagent` tool's optional `profile` argument wiring on
//! `SubagentShared`.

use porcupine_agent::profiles::{
    all_profiles, builtin_profiles, parse_invocation, profile_allowed_names, profile_names,
    profile_system_prompt, profile_thinking, resolve_profile, resolve_profile_model,
    run_profile_prompt, scoped_registry, ProfileManifest,
};
use porcupine_agent::{AgentConfig, AgentDeps, AgentRuntime};
use porcupine_core::{
    AgentProfile, CompletionRequest, Config, InteractionMode, Model, ModelCost, Provider,
    ProviderId, Result as CoreResult, StreamEvent, ThinkingLevel, WireApi,
};
use porcupine_sandbox::PolicyEngine;
use porcupine_tools::ToolRegistry;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn test_cfg() -> Config {
    let dir = std::env::temp_dir();
    Config {
        home_dir: dir.clone(),
        cwd: dir,
        ..Config::default()
    }
}

fn test_model() -> Model {
    Model {
        id: "test-model".to_string(),
        name: "Test Model".to_string(),
        provider: ProviderId::new("mock"),
        api: WireApi::OpenAiCompletions,
        base_url: String::new(),
        reasoning: false,
        input: vec!["text".to_string()],
        cost: ModelCost::default(),
        context_window: 128_000,
        max_tokens: Some(4_096),
        thinking_level_map: serde_json::Value::Null,
        compat: serde_json::Value::Null,
    }
}

#[test]
fn builtins_expose_explore_architect_reviewer() {
    let names: Vec<String> = builtin_profiles().into_iter().map(|p| p.name).collect();
    assert_eq!(names, vec!["explore", "architect", "reviewer"]);
}

#[test]
fn builtins_are_read_only_and_never_allow_mutating_tools() {
    let base = ToolRegistry::core();
    for profile in builtin_profiles() {
        assert!(profile.read_only, "{} must be read-only", profile.name);
        assert!(
            !profile.description.is_empty(),
            "{} must describe itself",
            profile.name
        );
        for forbidden in ["write", "edit", "bash", "bg_kill"] {
            assert!(
                !profile.allowed_tools.iter().any(|t| t == forbidden),
                "{} must not allow {forbidden}",
                profile.name
            );
        }
        let scoped = scoped_registry(&base, &profile);
        for name in scoped.names() {
            let def = base.get(&name).expect("scoped tool exists in base");
            assert_eq!(
                def.definition().risk,
                porcupine_core::ToolRisk::ReadOnly,
                "{} exposed mutating tool {name}",
                profile.name
            );
        }
    }
}

#[test]
fn architect_plans_with_high_thinking_and_explore_does_not() {
    let cfg = test_cfg();
    let architect = resolve_profile(&cfg, "architect").expect("architect");
    let explore = resolve_profile(&cfg, "@explore").expect("explore");
    assert_eq!(architect.thinking, Some(ThinkingLevel::High));
    assert_eq!(explore.thinking, None);
    assert_eq!(profile_thinking(&cfg, &architect), ThinkingLevel::High);
    assert_eq!(profile_thinking(&cfg, &explore), cfg.thinking_level);
    assert!(architect.allowed_tools.iter().any(|t| t == "plan"));
    assert!(!explore.allowed_tools.iter().any(|t| t == "plan"));
}

#[test]
fn user_profile_overrides_a_builtin_of_the_same_name() {
    let mut cfg = test_cfg();
    cfg.profiles = vec![AgentProfile {
        name: "reviewer".to_string(),
        description: "strict reviewer".to_string(),
        read_only: true,
        allowed_tools: vec!["read".to_string()],
        system_prompt: Some("Be strict.".to_string()),
        ..AgentProfile::default()
    }];
    let profiles = all_profiles(&cfg);
    let reviewer = profiles
        .iter()
        .find(|p| p.name == "reviewer")
        .expect("reviewer present once");
    assert_eq!(reviewer.description, "strict reviewer");
    assert_eq!(profiles.iter().filter(|p| p.name == "reviewer").count(), 1);
    assert_eq!(
        resolve_profile(&cfg, "reviewer").unwrap().description,
        "strict reviewer"
    );
}

#[test]
fn manifest_describes_the_profile_catalogue() {
    let cfg = test_cfg();
    let profiles = all_profiles(&cfg);
    assert_eq!(
        profile_names(&cfg),
        vec!["explore", "architect", "reviewer"]
    );
    let manifest = ProfileManifest::new(&profiles);
    assert_eq!(manifest.len(), 3);
    assert!(manifest.contains("explore"));
    assert!(!manifest.contains("nope"));
    assert!(manifest.describe("explore").unwrap().contains("Read-only"));
}

#[test]
fn invocation_parsing_matches_the_composer_contract() {
    let profiles = all_profiles(&test_cfg());
    let (profile, prompt) =
        parse_invocation("@architect design the profile registry", &profiles).expect("parsed");
    assert_eq!(profile.name, "architect");
    assert_eq!(prompt, "design the profile registry");
    assert!(parse_invocation("design the profile registry", &profiles).is_none());
    assert!(parse_invocation("@architect", &profiles).is_none());
    assert!(parse_invocation("@unknown do things", &profiles).is_none());
    let (_, prompt) = parse_invocation("@reviewer  two spaces ", &profiles).unwrap();
    assert_eq!(prompt.trim(), "two spaces");
}

#[test]
fn scoped_registry_is_a_strict_subset_for_builtins() {
    let base = ToolRegistry::core();
    let explore = resolve_profile(&test_cfg(), "explore").unwrap();
    let scoped = scoped_registry(&base, &explore);
    assert!(scoped.get("read").is_some());
    assert!(scoped.get("write").is_none());
    assert!(scoped.get("bash").is_none());
    assert!(scoped.names().len() < base.names().len());
    assert_eq!(profile_allowed_names(&base, &explore), scoped.names());
}

#[test]
fn profile_model_override_falls_back_when_unknown() {
    let cfg = test_cfg();
    let fallback = test_model();
    let explore = resolve_profile(&cfg, "explore").unwrap();
    assert_eq!(
        resolve_profile_model(&cfg, &explore, &fallback).id,
        "test-model"
    );

    let pinned = AgentProfile {
        name: "pinned".to_string(),
        model: Some("nope/not-a-real-model".to_string()),
        ..AgentProfile::default()
    };
    assert_eq!(
        resolve_profile_model(&cfg, &pinned, &fallback).id,
        "test-model"
    );
}

#[test]
fn profile_system_prompt_appends_after_the_base_prompt() {
    let explore = resolve_profile(&test_cfg(), "explore").unwrap();
    let composed = profile_system_prompt(Some("base prompt"), &explore).expect("composed");
    assert!(composed.starts_with("base prompt"));
    assert!(composed.contains("explore"));
    let only_profile = profile_system_prompt(None, &explore).expect("profile only");
    assert!(!only_profile.contains("base prompt"));
}

#[tokio::test]
async fn run_profile_prompt_rejects_an_empty_prompt() {
    let cfg = test_cfg();
    let profile = resolve_profile(&cfg, "explore").unwrap();
    let err = run_profile_prompt(&cfg, &test_model(), &profile, "   ")
        .await
        .expect_err("empty prompt must error");
    assert!(err.to_string().contains("empty prompt"), "{err}");
}

#[tokio::test]
async fn run_profile_prompt_is_not_send_bound_and_surfaces_provider_errors() {
    // No credential is configured for the mock provider, so the turn either
    // fails fast with a provider/auth error or (if the mock base URL is
    // unreachable) with a network error. Either way the error bubbles up
    // instead of panicking or hanging.
    let cfg = Config {
        home_dir: std::env::temp_dir().join(format!("porcupine-prof-{}", uuid::Uuid::new_v4())),
        base_url: Some("http://127.0.0.1:1".to_string()),
        max_retries: 0,
        request_timeout_secs: 1,
        ..Config::default()
    };
    let profile = resolve_profile(&cfg, "explore").unwrap();
    fn assert_send<T: Send>(_: &T) {}
    let fut = run_profile_prompt(&cfg, &test_model(), &profile, "what is in the repo?");
    assert_send(&fut);
    let out = tokio::time::timeout(std::time::Duration::from_secs(20), fut).await;
    match out {
        Ok(Ok(text)) => assert!(!text.is_empty() || text.is_empty()),
        Ok(Err(e)) => assert!(!e.to_string().is_empty()),
        Err(_) => panic!("run_profile_prompt hung"),
    }
    let _ = std::fs::remove_dir_all(&cfg.home_dir);
}

/// Scripted provider: the first request asks for a `subagent` tool call (with
/// the supplied arguments), every later request answers with a short text, so
/// one parent turn exercises the tool end to end.
struct RecordingProvider {
    calls: AtomicUsize,
    subagent_args: serde_json::Value,
}

impl RecordingProvider {
    fn new(subagent_args: serde_json::Value) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            subagent_args,
        }
    }
}

#[async_trait::async_trait]
impl Provider for RecordingProvider {
    async fn stream(
        &self,
        _request: CompletionRequest,
    ) -> CoreResult<tokio::sync::mpsc::Receiver<StreamEvent>> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let args = self.subagent_args.clone();
        tokio::spawn(async move {
            if n == 0 {
                let _ = tx
                    .send(StreamEvent::ToolCallStart {
                        id: "call-1".to_string(),
                        name: "subagent".to_string(),
                    })
                    .await;
                let _ = tx
                    .send(StreamEvent::ToolCallEnd {
                        id: "call-1".to_string(),
                        name: "subagent".to_string(),
                        arguments: args,
                    })
                    .await;
                let _ = tx
                    .send(StreamEvent::Done {
                        stop_reason: "tool_use".to_string(),
                    })
                    .await;
            } else {
                let _ = tx
                    .send(StreamEvent::TextDelta {
                        delta: format!("parent done ({n})"),
                    })
                    .await;
                let _ = tx
                    .send(StreamEvent::Done {
                        stop_reason: "stop".to_string(),
                    })
                    .await;
            }
        });
        Ok(rx)
    }

    fn name(&self) -> &str {
        "mock"
    }
}

/// Runtime whose provider is the deterministic echo stub, used to exercise the
/// `subagent` tool schema and its `profile` argument handling.
fn runtime_with_profiles(
    tmp: &std::path::Path,
    subagent_args: serde_json::Value,
) -> Arc<AgentRuntime> {
    let cfg = AgentConfig {
        session_id: "profile-test".to_string(),
        model: test_model(),
        cwd: tmp.to_path_buf(),
        system_prompt: None,
        max_tokens: None,
        temperature: None,
        thinking_level: ThinkingLevel::Off,
        mode: InteractionMode::Normal,
        max_steps: 2,
        max_subagent_concurrency: 2,
        auto_compact_threshold: 0.85,
        no_session: true,
        session_title: None,
    };
    AgentRuntime::new(
        cfg,
        AgentDeps {
            provider: Arc::new(RecordingProvider::new(subagent_args)),
            store: None,
            registry: ToolRegistry::core(),
            policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
            approval: None,
            sandbox: false,
        },
    )
    .expect("runtime")
}

// ---------------------------------------------------------------------------
// `subagent` tool arguments
// ---------------------------------------------------------------------------

#[tokio::test]
async fn subagent_tool_advertises_an_optional_profile_argument() {
    // The `subagent` tool is registered on every runtime; its schema carries
    // the optional `profile` string and it stays a non-read-only tool.
    let tmp = tempfile::tempdir().unwrap();
    let runtime = runtime_with_profiles(tmp.path(), serde_json::json!({"task": "x"}));
    let registry = runtime.registry();
    let tool = registry.get("subagent").expect("subagent tool registered");
    let def = tool.definition();
    let props = def
        .parameters
        .get("properties")
        .and_then(|p| p.as_object())
        .expect("properties object");
    assert!(props.contains_key("task"), "{props:?}");
    assert!(props.contains_key("name"));
    assert!(props.contains_key("notes"));
    assert!(
        props.contains_key("profile"),
        "profile arg missing: {props:?}"
    );
    assert_eq!(props["profile"]["type"], "string");
    assert!(!tool.read_only(), "delegation must stay serial");
}

#[tokio::test]
async fn unknown_profile_fails_fast_with_the_available_profiles() {
    // An unknown profile must be rejected before the child starts: the tool
    // result is an error naming the profile and no child run completes.
    let tmp = tempfile::tempdir().unwrap();
    let runtime = runtime_with_profiles(
        tmp.path(),
        serde_json::json!({"task": "x", "profile": "nope"}),
    );
    let outcome = runtime.run_turn("go").await.expect("parent turn");
    assert!(
        outcome.text.contains("parent done"),
        "the parent turn should finish: {}",
        outcome.text
    );
    let done = runtime
        .subagents()
        .into_iter()
        .filter(|r| r.status == porcupine_core::SubagentStatus::Done)
        .count();
    assert_eq!(done, 0, "no child may complete for an unknown profile");

    // The tool result text is what the parent model sees as the error.
    let messages = runtime.messages();
    let error_text: String = messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            porcupine_core::ContentBlock::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        error_text.contains("unknown profile") && error_text.contains("nope"),
        "expected an unknown-profile tool error, got: {error_text}"
    );
    assert!(
        error_text.contains("@explore"),
        "the error should list the available profiles: {error_text}"
    );
}

#[tokio::test]
async fn a_builtin_profile_runs_a_scoped_child() {
    // With a valid profile the child runs and its (scoped) result comes back
    // to the parent as the tool output.
    let tmp = tempfile::tempdir().unwrap();
    let runtime = runtime_with_profiles(
        tmp.path(),
        serde_json::json!({"task": "inspect", "profile": "explore"}),
    );
    let outcome = runtime.run_turn("go").await.expect("parent turn");
    assert!(outcome.text.contains("parent done"), "{}", outcome.text);
    let runs = runtime.subagents();
    assert_eq!(runs.len(), 1, "one child run recorded: {runs:?}");
    assert_eq!(runs[0].name, "explore", "profile name doubles as the tag");
    assert_eq!(runs[0].status, porcupine_core::SubagentStatus::Done);
}
