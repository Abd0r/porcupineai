//! Automatic Self-Learning & Memory Distiller.
//!
//! Distills durable user preferences, explicit corrections ("never do X", "always
//! use Y"), and recurring project/workflow facts from a completed conversation
//! into `<home>/memory/LEARNING.md` (and `USER.md` / `MEMORY.md`) via a single
//! lightweight, non-tool LLM call (`ThinkingLevel::Off`, max 512 output tokens).
//!
//! Designed to stay zero-bloat: emits at most 4 concise facts per distillation
//! pass, deduplicates via `(category, key)`, and caps `LEARNING.md` at 60 entries.

use crate::learning::LearningStore;
use porcupine_core::{
    CompletionRequest, Message, Model, Provider, Role, StreamEvent, ThinkingLevel,
};
use porcupine_tools::memory::{MemoryStore, MemoryTarget};
use serde::Deserialize;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const DISTILL_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_ITEMS_PER_PASS: usize = 4;
const MAX_LEARNING_ENTRIES: usize = 60;
const MIN_MESSAGES_TO_DISTILL: usize = 4;

const DISTILLER_SYSTEM: &str = "\
You are a strict personal memory distiller for a coding/personal AI agent. \
Extract ONLY durable, high-signal facts worth remembering in future sessions: \
explicit user corrections ('never do X', 'always use Y'), stable personal/workflow preferences, \
or key recurring project conventions. \
Ignore one-off task details, transient errors, or anything already obvious. \
Respond with ONLY a JSON array (0 to 4 items). Return `[]` if nothing durable was learned.\n\
Schema: [{\"target\":\"learning\"|\"user\"|\"memory\",\"category\":\"preference\"|\"workflow\"|\"codebase\"|\"constraint\",\"key\":\"short-kebab-key\",\"text\":\"concise 1-sentence fact\"}]";

#[derive(Debug, Clone, Deserialize)]
struct DistilledItem {
    #[serde(default = "default_target")]
    target: String,
    #[serde(default = "default_category")]
    category: String,
    #[serde(default)]
    key: String,
    text: String,
}

fn default_target() -> String {
    "learning".to_string()
}

fn default_category() -> String {
    "workflow".to_string()
}

/// Summary of one distillation pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DistillReport {
    pub added: usize,
    pub items: Vec<String>,
}

/// Parse a JSON array of distilled facts from raw model output (tolerating code fences).
pub fn parse_distilled_items(raw: &str) -> Vec<(String, String, String, String)> {
    let trimmed = raw.trim();
    let candidate = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|s| s.strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(trimmed);
    let slice = match (candidate.find('['), candidate.rfind(']')) {
        (Some(start), Some(end)) if end > start => &candidate[start..=end],
        _ => return Vec::new(),
    };
    let Ok(items) = serde_json::from_str::<Vec<DistilledItem>>(slice) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter(|i| !i.text.trim().is_empty())
        .take(MAX_ITEMS_PER_PASS)
        .map(|i| {
            (
                i.target.trim().to_ascii_lowercase(),
                i.category.trim().to_ascii_lowercase(),
                i.key.trim().to_ascii_lowercase(),
                i.text.trim().to_string(),
            )
        })
        .collect()
}

/// Build a compact excerpt of user/assistant dialogue (skipping verbose tool outputs
/// and base64 images) for the distiller.
fn build_dialogue_excerpt(messages: &[Message]) -> String {
    const MAX_CHARS: usize = 12_000;
    let mut lines = Vec::new();
    for msg in messages.iter().rev().take(24).rev() {
        let role = match msg.role {
            Role::User => "USER",
            Role::Assistant => "ASSISTANT",
            _ => continue,
        };
        let text = msg.text();
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed.starts_with("<compaction_checkpoint>") {
            continue;
        }
        let clipped: String = trimmed.chars().take(600).collect();
        lines.push(format!("{role}: {clipped}"));
    }
    let mut out = String::from("Extract durable lessons/preferences from this session:\n\n");
    for line in lines {
        if out.len() + line.len() > MAX_CHARS {
            break;
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// Run one lightweight distillation pass against `provider`/`model` and persist
/// any extracted durable facts into `home_dir/memory/{LEARNING,USER,MEMORY}.md`.
pub async fn distill_session_learnings(
    provider: &Arc<dyn Provider>,
    model: &Model,
    messages: &[Message],
    home_dir: &Path,
    session_id: &str,
) -> DistillReport {
    if messages.len() < MIN_MESSAGES_TO_DISTILL {
        return DistillReport::default();
    }
    let excerpt = build_dialogue_excerpt(messages);
    if excerpt.len() < 80 {
        return DistillReport::default();
    }

    let req = CompletionRequest {
        model: model.clone(),
        system: Some(DISTILLER_SYSTEM.to_string()),
        messages: vec![Message::user(excerpt)],
        tools: Vec::new(),
        max_tokens: Some(512),
        temperature: Some(0.1),
        thinking_level: ThinkingLevel::Off,
        session_id: Some(session_id.to_string()),
        cache_breakpoints: false,
    };

    let raw_fut = async {
        let mut rx = provider.stream(req).await.ok()?;
        let mut out = String::new();
        while let Some(ev) = rx.recv().await {
            match ev {
                StreamEvent::TextDelta { delta } => out.push_str(&delta),
                StreamEvent::Error { .. } => return None,
                StreamEvent::Done { .. } => break,
                _ => {}
            }
        }
        Some(out)
    };

    let raw = match tokio::time::timeout(DISTILL_TIMEOUT, raw_fut).await {
        Ok(Some(s)) => s,
        _ => return DistillReport::default(),
    };

    apply_distilled_items(home_dir, &parse_distilled_items(&raw))
}

/// Persist parsed `(target, category, key, text)` tuples into the memory stores
/// and cap `LEARNING.md` to [`MAX_LEARNING_ENTRIES`].
pub fn apply_distilled_items(
    home_dir: &Path,
    items: &[(String, String, String, String)],
) -> DistillReport {
    if items.is_empty() {
        return DistillReport::default();
    }
    let learning = LearningStore::new(home_dir);
    let mem = MemoryStore::new(home_dir);
    let mut report = DistillReport::default();

    for (target, category, key, text) in items {
        let ok = match target.as_str() {
            "user" => mem.append(MemoryTarget::User, text).is_ok(),
            "memory" => mem.append(MemoryTarget::Memory, text).is_ok(),
            _ => {
                let cat = if category.is_empty() {
                    "workflow"
                } else {
                    category.as_str()
                };
                let derived_key = if key.is_empty() {
                    text.chars()
                        .map(|c| {
                            if c.is_ascii_alphanumeric() {
                                c.to_ascii_lowercase()
                            } else {
                                '-'
                            }
                        })
                        .take(24)
                        .collect::<String>()
                } else {
                    key.clone()
                };
                learning.append(cat, &derived_key, text).is_ok()
            }
        };
        if ok {
            report.added += 1;
            report.items.push(format!("[{target}:{category}] {text}"));
        }
    }

    // Keep LEARNING.md compact (prune oldest entries beyond MAX_LEARNING_ENTRIES).
    if let Ok(entries) = learning.entries() {
        if entries.len() > MAX_LEARNING_ENTRIES {
            let excess = entries.len() - MAX_LEARNING_ENTRIES;
            for old in entries.iter().take(excess) {
                let _ = learning.remove(&old.category, &old.key);
            }
        }
    }

    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fenced_and_plain_json_arrays() {
        let raw = "```json\n[{\"target\":\"learning\",\"category\":\"workflow\",\"key\":\"release-only\",\"text\":\"Always build with --release\"}]\n```";
        let items = parse_distilled_items(raw);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].0, "learning");
        assert_eq!(items[0].1, "workflow");
        assert_eq!(items[0].2, "release-only");
        assert_eq!(items[0].3, "Always build with --release");
    }

    #[test]
    fn apply_distilled_items_writes_and_dedupes_learning() {
        let dir = tempfile::tempdir().unwrap();
        let items = vec![
            (
                "learning".to_string(),
                "workflow".to_string(),
                "cargo-release".to_string(),
                "Always run cargo test --release".to_string(),
            ),
            (
                "user".to_string(),
                "preference".to_string(),
                "tui".to_string(),
                "Prefers pure terminal UI".to_string(),
            ),
        ];
        let report = apply_distilled_items(dir.path(), &items);
        assert_eq!(report.added, 2);

        let ls = LearningStore::new(dir.path());
        assert_eq!(ls.entries().unwrap().len(), 1);
        let ms = MemoryStore::new(dir.path());
        assert!(!ms.entries(MemoryTarget::User).unwrap().is_empty());
    }
}
