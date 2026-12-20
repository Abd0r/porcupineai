//! Stateful `plan` tool. Holds the live [`PlanRecord`] behind an
//! `Arc<RwLock<Option<PlanRecord>>>` so the registry (and the agent runtime)
//! can snapshot or restore it.

use crate::util::{object_schema, opt_nonempty, req_str};
use async_trait::async_trait;
use porcupine_core::{
    PlanRecord, PlanStep, PlanStepStatus, Result, ToolContext, ToolDefinition, ToolOutput,
    ToolRisk, ToolTrait,
};
use std::sync::{Arc, RwLock};

/// Shared mutable plan state.
type PlanSlot = Arc<RwLock<Option<PlanRecord>>>;

#[derive(Debug, Clone)]
pub struct PlanTool {
    slot: PlanSlot,
}

impl Default for PlanTool {
    fn default() -> Self {
        Self::new()
    }
}

impl PlanTool {
    pub fn new() -> Self {
        Self {
            slot: Arc::new(RwLock::new(None)),
        }
    }

    pub fn with_plan(plan: Option<PlanRecord>) -> Self {
        Self {
            slot: Arc::new(RwLock::new(plan)),
        }
    }

    /// Snapshot the current plan.
    pub fn plan_snapshot(&self) -> Option<PlanRecord> {
        self.slot.read().ok().and_then(|g| g.clone())
    }

    /// Replace the plan (used by `ToolRegistry::set_plan`).
    pub fn set_plan(&self, plan: Option<PlanRecord>) {
        if let Ok(mut g) = self.slot.write() {
            *g = plan;
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Option<PlanRecord>> {
        self.slot.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Option<PlanRecord>> {
        self.slot.write().unwrap_or_else(|e| e.into_inner())
    }
}

fn status_output(plan: Option<PlanRecord>) -> ToolOutput {
    match plan {
        Some(p) => {
            let meta = serde_json::json!({ "plan": p, "changed": false });
            ToolOutput::ok(p.render_text())
                .with_metadata(meta)
                .with_plan(p)
        }
        None => ToolOutput::ok("No active plan. Use action=create with goal and steps.")
            .with_metadata(
                serde_json::json!({ "plan": serde_json::Value::Null, "changed": false }),
            ),
    }
}

fn changed_output(plan: PlanRecord) -> ToolOutput {
    let text = plan.render_text();
    let meta = serde_json::json!({ "plan": plan, "changed": true });
    ToolOutput::ok(text).with_metadata(meta).with_plan(plan)
}

fn invalid_step_error(plan: &PlanRecord, step: &str) -> ToolOutput {
    let ids: Vec<String> = plan.steps.iter().map(|s| s.id.clone()).collect();
    ToolOutput::error(format!(
        "plan: unknown step `{step}`; valid step ids are [{}]",
        ids.join(", ")
    ))
}

/// Normalize an `evidence` field that may be a string or array of strings.
pub fn normalize_list(value: Option<&serde_json::Value>) -> Vec<String> {
    match value {
        Some(serde_json::Value::String(s)) => s
            .split('\n')
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|v| match v {
                serde_json::Value::String(s) => Some(s.trim().to_string()),
                serde_json::Value::Null => None,
                other => Some(other.to_string()),
            })
            .filter(|l| !l.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn set_note(step: &mut PlanStep, note: Option<String>) {
    if let Some(n) = note {
        let n = n.trim().to_string();
        if !n.is_empty() {
            step.note = Some(n);
        }
    }
}

#[async_trait]
impl ToolTrait for PlanTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "plan".to_string(),
            description:
                "Maintain a structured, verifiable plan. Actions: create, status, start, \
                          verify, complete, revise, fail, block, cancel, skip. A step must be \
                          `verifying` (after `verify` with evidence) before `complete` is accepted."
                    .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "action": {
                        "type": "string",
                        "enum": ["create", "status", "start", "verify", "complete", "revise", "fail", "block", "cancel", "skip"],
                        "description": "Plan action to perform"
                    },
                    "goal": { "type": "string", "description": "Plan goal (required for create)" },
                    "objective": { "type": "string", "description": "Longer objective/scope (optional for create)" },
                    "steps": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Step texts for create (array of strings; a single newline-separated string is also accepted)"
                    },
                    "step": { "type": "string", "description": "Step id for start/verify/complete/revise/fail/block/cancel/skip" },
                    "evidence": {
                        "oneOf": [
                            { "type": "string" },
                            { "type": "array", "items": { "type": "string" } }
                        ],
                        "description": "Evidence for verify/complete (non-empty string or array)"
                    },
                    "text": { "type": "string", "description": "New step text for revise" },
                    "add_steps": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Additional steps to append during revise"
                    },
                    "remove_steps": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Step ids to remove during revise (non-terminal steps only)"
                    },
                    "note": { "type": "string", "description": "Reason/note for fail/block/cancel/skip/revise" }
                }),
                &["action"],
            ),
            risk: ToolRisk::Mutating,
            category: "plan".to_string(),
        }
    }

    fn plan_snapshot(&self) -> Option<PlanRecord> {
        self.plan_snapshot()
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let _ = ctx;
        let action = req_str(&args, "plan", "action")?.to_ascii_lowercase();
        match action.as_str() {
            "create" => Ok(self.create(&args)),
            "status" => Ok(status_output(self.plan_snapshot())),
            _ => {
                if self.read().is_none() {
                    return Ok(ToolOutput::error(
                        "plan: no active plan; call action=create first",
                    ));
                }
                Ok(self.mutate(&action, &args))
            }
        }
    }
}

impl PlanTool {
    fn create(&self, args: &serde_json::Value) -> ToolOutput {
        let goal = match opt_nonempty(args, "goal") {
            Some(g) => g,
            None => return ToolOutput::error("plan: create requires a non-empty `goal`"),
        };
        let objective = opt_nonempty(args, "objective").unwrap_or_default();
        let steps = normalize_list(args.get("steps"));
        if steps.is_empty() {
            return ToolOutput::error("plan: create requires at least one step in `steps`");
        }
        let plan = PlanRecord::new(goal, objective, &steps);
        let mut guard = self.write();
        *guard = Some(plan.clone());
        changed_output(plan)
    }

    fn mutate(&self, action: &str, args: &serde_json::Value) -> ToolOutput {
        let mut guard = self.write();
        let Some(plan) = guard.as_mut() else {
            return ToolOutput::error("plan: no active plan; call action=create first");
        };
        let step_arg = opt_nonempty(args, "step");
        let note = opt_nonempty(args, "note");

        match action {
            "start" => {
                let target_id = match step_arg {
                    Some(id) => {
                        if plan.step(&id).is_none() {
                            return invalid_step_error(plan, &id);
                        }
                        id
                    }
                    None => match plan
                        .steps
                        .iter()
                        .find(|s| s.status == PlanStepStatus::Pending)
                    {
                        Some(s) => s.id.clone(),
                        None => {
                            return ToolOutput::error(
                                "plan: no Pending step to start; specify `step` explicitly",
                            )
                        }
                    },
                };
                {
                    let step = plan.step_mut(&target_id).expect("checked above");
                    step.status = PlanStepStatus::Active;
                    set_note(step, note);
                }
                plan.touch();
                changed_output(plan.clone())
            }
            "verify" => {
                let Some(id) = step_arg else {
                    return ToolOutput::error("plan: verify requires `step`");
                };
                if plan.step(&id).is_none() {
                    return invalid_step_error(plan, &id);
                }
                let evidence = normalize_list(args.get("evidence"));
                if evidence.is_empty() {
                    return ToolOutput::error(
                        "plan: verify requires non-empty `evidence` (string or array of strings)",
                    );
                }
                {
                    let step = plan.step_mut(&id).expect("checked above");
                    step.evidence = evidence;
                    step.status = PlanStepStatus::Verifying;
                    set_note(step, note);
                }
                plan.touch();
                changed_output(plan.clone())
            }
            "complete" => {
                let Some(id) = step_arg else {
                    return ToolOutput::error("plan: complete requires `step`");
                };
                let Some(step) = plan.step(&id) else {
                    return invalid_step_error(plan, &id);
                };
                if step.status != PlanStepStatus::Verifying {
                    return ToolOutput::error(format!(
                        "plan: verify before complete — step `{id}` is `{}`, not `verifying`",
                        step.status.label()
                    ));
                }
                let evidence = normalize_list(args.get("evidence"));
                if !evidence.is_empty() {
                    if let Some(step) = plan.step_mut(&id) {
                        step.evidence = evidence;
                    }
                }
                {
                    let step = plan.step_mut(&id).expect("checked above");
                    step.status = PlanStepStatus::Done;
                    set_note(step, note);
                }
                plan.touch();
                changed_output(plan.clone())
            }
            "fail" => {
                let Some(id) = step_arg else {
                    return ToolOutput::error("plan: fail requires `step`");
                };
                if plan.step(&id).is_none() {
                    return invalid_step_error(plan, &id);
                }
                {
                    let step = plan.step_mut(&id).expect("checked above");
                    step.status = PlanStepStatus::Failed;
                    set_note(step, note);
                }
                plan.touch();
                changed_output(plan.clone())
            }
            "block" => {
                let Some(id) = step_arg else {
                    return ToolOutput::error("plan: block requires `step`");
                };
                if plan.step(&id).is_none() {
                    return invalid_step_error(plan, &id);
                }
                let Some(reason) = note else {
                    return ToolOutput::error("plan: block requires a `note` reason");
                };
                {
                    let step = plan.step_mut(&id).expect("checked above");
                    step.status = PlanStepStatus::Blocked;
                    step.note = Some(reason);
                }
                plan.touch();
                changed_output(plan.clone())
            }
            "skip" => {
                let Some(id) = step_arg else {
                    return ToolOutput::error("plan: skip requires `step`");
                };
                if plan.step(&id).is_none() {
                    return invalid_step_error(plan, &id);
                }
                {
                    let step = plan.step_mut(&id).expect("checked above");
                    step.status = PlanStepStatus::Skipped;
                    set_note(step, note);
                }
                plan.touch();
                changed_output(plan.clone())
            }
            "cancel" => match step_arg {
                Some(id) => {
                    if plan.step(&id).is_none() {
                        return invalid_step_error(plan, &id);
                    }
                    {
                        let step = plan.step_mut(&id).expect("checked above");
                        step.status = PlanStepStatus::Cancelled;
                        set_note(step, note);
                    }
                    plan.touch();
                    changed_output(plan.clone())
                }
                None => {
                    let mut count = 0usize;
                    for step in plan.steps.iter_mut() {
                        if !step.status.is_terminal() {
                            step.status = PlanStepStatus::Cancelled;
                            if let Some(n) = note.clone() {
                                step.note = Some(n);
                            }
                            count += 1;
                        }
                    }
                    if count == 0 {
                        return ToolOutput::error("plan: no non-terminal steps to cancel");
                    }
                    plan.touch();
                    changed_output(plan.clone())
                }
            },
            "revise" => self.revise(plan, args),
            other => ToolOutput::error(format!("plan: unknown action `{other}`")),
        }
    }

    fn revise(&self, plan: &mut PlanRecord, args: &serde_json::Value) -> ToolOutput {
        let step_arg = opt_nonempty(args, "step");
        let new_text = opt_nonempty(args, "text");
        let add_steps = normalize_list(args.get("add_steps"));
        let remove_steps = normalize_list(args.get("remove_steps"));
        let note = opt_nonempty(args, "note");

        if new_text.is_none() && add_steps.is_empty() && remove_steps.is_empty() && note.is_none() {
            return ToolOutput::error(
                "plan: revise requires at least one of `text`, `add_steps`, `remove_steps`, `note`",
            );
        }
        if new_text.is_some() && step_arg.is_none() {
            return ToolOutput::error("plan: revise with `text` requires `step`");
        }
        if let Some(id) = &step_arg {
            if plan.step(id).is_none() {
                return invalid_step_error(plan, id);
            }
        }
        // Validate removals before mutating anything.
        for id in &remove_steps {
            match plan.step(id) {
                None => return invalid_step_error(plan, id),
                Some(s) if s.status.is_terminal() => {
                    return ToolOutput::error(format!(
                        "plan: cannot remove terminal step `{id}` (status {})",
                        s.status.label()
                    ))
                }
                _ => {}
            }
        }
        if let Some(id) = &step_arg {
            if remove_steps.contains(id) && new_text.is_some() {
                return ToolOutput::error(format!(
                    "plan: step `{id}` is both edited and removed in the same revise"
                ));
            }
        }
        if !remove_steps.is_empty() && !add_steps.is_empty() {
            // Allow combined add+remove as long as they are disjoint.
        }

        if let Some(id) = &step_arg {
            if let Some(text) = &new_text {
                if let Some(step) = plan.step_mut(id) {
                    step.text = text.clone();
                }
            }
            if let Some(n) = &note {
                if let Some(step) = plan.step_mut(id) {
                    step.note = Some(n.clone());
                }
            }
        } else if let Some(n) = &note {
            if add_steps.is_empty() && remove_steps.is_empty() && new_text.is_none() {
                // Nothing structural to change; record nothing and drop the note.
                let _ = n;
            }
        }
        if !remove_steps.is_empty() {
            plan.steps.retain(|s| !remove_steps.contains(&s.id));
        }
        // Assign fresh ids: continue from the highest numeric id, else new uuid.
        let next_numeric = plan
            .steps
            .iter()
            .filter_map(|s| s.id.parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        let mut next = next_numeric;
        for text in &add_steps {
            next += 1;
            let candidate = next.to_string();
            if plan.step(&candidate).is_some() {
                let id = uuid::Uuid::new_v4().to_string();
                plan.steps.push(PlanStep::new(id, text.clone()));
            } else {
                plan.steps.push(PlanStep::new(candidate, text.clone()));
            }
        }
        if plan.steps.is_empty() {
            return ToolOutput::error("plan: revise would leave the plan with no steps");
        }
        plan.touch();
        changed_output(plan.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::test_cwd;

    fn ctx() -> ToolContext {
        test_cwd(std::path::Path::new("."))
    }

    async fn call(tool: &PlanTool, args: serde_json::Value) -> ToolOutput {
        tool.execute(args, &ctx()).await.unwrap()
    }

    #[tokio::test]
    async fn create_and_status_and_snapshot() {
        let tool = PlanTool::new();
        let before = call(&tool, serde_json::json!({"action": "status"})).await;
        assert!(!before.is_error);
        assert!(before.content.contains("No active plan"));
        assert!(tool.plan_snapshot().is_none());

        let created = call(
            &tool,
            serde_json::json!({"action": "create", "goal": "ship it", "objective": "get it out", "steps": ["a", "b", "c"]}),
        )
        .await;
        assert!(!created.is_error, "{}", created.content);
        let plan = created.plan.clone().unwrap();
        assert_eq!(plan.goal, "ship it");
        assert_eq!(plan.steps.len(), 3);
        assert_eq!(plan.steps[0].id, "1");
        let meta = created.metadata.unwrap();
        assert_eq!(meta["changed"], true);
        assert_eq!(meta["plan"]["goal"], "ship it");
        assert!(tool.plan_snapshot().is_some());
    }

    #[tokio::test]
    async fn create_requires_goal_and_steps() {
        let tool = PlanTool::new();
        let no_goal = call(
            &tool,
            serde_json::json!({"action": "create", "steps": ["a"]}),
        )
        .await;
        assert!(no_goal.is_error);
        let no_steps = call(&tool, serde_json::json!({"action": "create", "goal": "g"})).await;
        assert!(no_steps.is_error);
        let str_steps = call(
            &tool,
            serde_json::json!({"action": "create", "goal": "g", "steps": "one\ntwo"}),
        )
        .await;
        assert!(!str_steps.is_error, "{}", str_steps.content);
        assert_eq!(str_steps.plan.unwrap().steps.len(), 2);
    }

    #[tokio::test]
    async fn no_plan_errors_for_mutations() {
        let tool = PlanTool::new();
        for action in [
            "start", "verify", "complete", "fail", "block", "cancel", "skip", "revise",
        ] {
            let out = call(&tool, serde_json::json!({"action": action, "step": "1"})).await;
            assert!(out.is_error, "action {action} should error without a plan");
            assert!(out.content.contains("no active plan"), "{}", out.content);
        }
    }

    #[tokio::test]
    async fn full_lifecycle_verify_gate() {
        let tool = PlanTool::new();
        call(
            &tool,
            serde_json::json!({"action": "create", "goal": "g", "steps": ["first", "second"]}),
        )
        .await;

        // start default: first pending step
        let started = call(&tool, serde_json::json!({"action": "start"})).await;
        assert!(!started.is_error, "{}", started.content);
        assert_eq!(
            started.metadata.unwrap()["plan"]["steps"][0]["status"],
            "active"
        );

        // complete before verify must fail
        let premature = call(
            &tool,
            serde_json::json!({"action": "complete", "step": "1"}),
        )
        .await;
        assert!(premature.is_error);
        assert!(
            premature.content.contains("verify before complete"),
            "{}",
            premature.content
        );

        // verify requires evidence
        let no_ev = call(&tool, serde_json::json!({"action": "verify", "step": "1"})).await;
        assert!(no_ev.is_error);
        assert!(no_ev.content.contains("evidence"), "{}", no_ev.content);

        let verified = call(
            &tool,
            serde_json::json!({"action": "verify", "step": "1", "evidence": ["cargo test passed", "cargo clippy clean"]}),
        )
        .await;
        assert!(!verified.is_error, "{}", verified.content);
        let plan = verified.plan.clone().unwrap();
        assert_eq!(plan.steps[0].status, PlanStepStatus::Verifying);
        assert_eq!(plan.steps[0].evidence.len(), 2);

        let completed = call(
            &tool,
            serde_json::json!({"action": "complete", "step": "1"}),
        )
        .await;
        assert!(!completed.is_error, "{}", completed.content);
        let plan = completed.plan.unwrap();
        assert_eq!(plan.steps[0].status, PlanStepStatus::Done);
        assert_eq!(plan.done_count(), 1);

        // invalid step lists valid ids
        let bad = call(&tool, serde_json::json!({"action": "start", "step": "99"})).await;
        assert!(bad.is_error);
        assert!(
            bad.content.contains("valid step ids are [1, 2]"),
            "{}",
            bad.content
        );

        // status returns plan but no change
        let status = call(&tool, serde_json::json!({"action": "status"})).await;
        assert!(!status.is_error);
        assert_eq!(status.metadata.unwrap()["changed"], false);
        assert!(status.plan.is_some());
    }

    #[tokio::test]
    async fn fail_block_skip_cancel_paths() {
        let tool = PlanTool::new();
        call(
            &tool,
            serde_json::json!({"action": "create", "goal": "g", "steps": ["a", "b", "c", "d"]}),
        )
        .await;
        let failed = call(
            &tool,
            serde_json::json!({"action": "fail", "step": "1", "note": "boom"}),
        )
        .await;
        assert!(!failed.is_error);
        assert_eq!(failed.plan.unwrap().steps[0].status, PlanStepStatus::Failed);

        let no_reason = call(&tool, serde_json::json!({"action": "block", "step": "2"})).await;
        assert!(no_reason.is_error);
        assert!(no_reason.content.contains("`note` reason"));
        let blocked = call(
            &tool,
            serde_json::json!({"action": "block", "step": "2", "note": "waiting on api key"}),
        )
        .await;
        assert!(!blocked.is_error);
        let p = blocked.plan.unwrap();
        assert_eq!(p.steps[1].status, PlanStepStatus::Blocked);
        assert_eq!(p.steps[1].note.as_deref(), Some("waiting on api key"));

        let skipped = call(
            &tool,
            serde_json::json!({"action": "skip", "step": "3", "note": "not needed"}),
        )
        .await;
        assert!(!skipped.is_error);
        assert_eq!(
            skipped.plan.unwrap().steps[2].status,
            PlanStepStatus::Skipped
        );

        // cancel all non-terminal (step 4 is pending; 1 failed is terminal)
        let cancelled = call(&tool, serde_json::json!({"action": "cancel"})).await;
        assert!(!cancelled.is_error, "{}", cancelled.content);
        let plan = cancelled.plan.unwrap();
        assert_eq!(plan.steps[3].status, PlanStepStatus::Cancelled);
        assert_eq!(
            plan.steps[0].status,
            PlanStepStatus::Failed,
            "terminal untouched"
        );
        assert!(plan.all_terminal());

        // nothing left to cancel
        let again = call(&tool, serde_json::json!({"action": "cancel"})).await;
        assert!(again.is_error);
        assert!(again.content.contains("no non-terminal steps"));
    }

    #[tokio::test]
    async fn revise_edits_adds_removes_and_rejects_terminal_removal() {
        let tool = PlanTool::new();
        call(
            &tool,
            serde_json::json!({"action": "create", "goal": "g", "steps": ["a", "b", "c"]}),
        )
        .await;
        let revised = call(
            &tool,
            serde_json::json!({"action": "revise", "step": "2", "text": "b updated", "note": "clarified"}),
        )
        .await;
        assert!(!revised.is_error, "{}", revised.content);
        let plan = revised.plan.clone().unwrap();
        assert_eq!(plan.steps[1].text, "b updated");
        assert_eq!(plan.steps[1].note.as_deref(), Some("clarified"));

        let added = call(
            &tool,
            serde_json::json!({"action": "revise", "add_steps": ["d", "e"]}),
        )
        .await;
        assert!(!added.is_error, "{}", added.content);
        let plan = added.plan.unwrap();
        assert_eq!(plan.steps.len(), 5);
        assert_eq!(plan.steps[3].id, "4");
        assert_eq!(plan.steps[4].id, "5");

        // complete step 1 then try to remove it
        call(
            &tool,
            serde_json::json!({"action": "verify", "step": "1", "evidence": "ok"}),
        )
        .await;
        call(
            &tool,
            serde_json::json!({"action": "complete", "step": "1"}),
        )
        .await;
        let bad = call(
            &tool,
            serde_json::json!({"action": "revise", "remove_steps": ["1"]}),
        )
        .await;
        assert!(bad.is_error);
        assert!(
            bad.content.contains("cannot remove terminal step"),
            "{}",
            bad.content
        );

        let removed = call(
            &tool,
            serde_json::json!({"action": "revise", "remove_steps": ["3"]}),
        )
        .await;
        assert!(!removed.is_error, "{}", removed.content);
        let plan = removed.plan.unwrap();
        assert!(plan.step("3").is_none());
        assert_eq!(plan.steps.len(), 4);

        let empty = call(&tool, serde_json::json!({"action": "revise"})).await;
        assert!(empty.is_error);
        let no_step = call(&tool, serde_json::json!({"action": "revise", "text": "x"})).await;
        assert!(no_step.is_error);
    }

    #[tokio::test]
    async fn with_plan_and_set_plan_restore_state() {
        let plan = PlanRecord::new("restored", "obj", &["x".to_string()]);
        let tool = PlanTool::with_plan(Some(plan.clone()));
        assert_eq!(tool.plan_snapshot().unwrap().goal, "restored");
        tool.set_plan(None);
        assert!(tool.plan_snapshot().is_none());
        tool.set_plan(Some(plan));
        let out = call(&tool, serde_json::json!({"action": "status"})).await;
        assert!(out.content.contains("restored"));
    }

    #[tokio::test]
    async fn revision_increments_on_each_change() {
        let tool = PlanTool::new();
        let created = call(
            &tool,
            serde_json::json!({"action": "create", "goal": "g", "steps": ["a"]}),
        )
        .await;
        assert_eq!(created.plan.unwrap().revision, 1);
        let started = call(&tool, serde_json::json!({"action": "start"})).await;
        assert_eq!(started.plan.unwrap().revision, 2);
    }
}
