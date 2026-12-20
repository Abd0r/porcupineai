use async_trait::async_trait;
use porcupine_core::{
    ApprovalCallback, ApprovalDecision, ApprovalRequest, InteractionMode, ToolRisk,
};
use porcupine_sandbox::{ApprovalOutcome, PolicyEngine, RiskClass};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct FixedCb {
    decision: ApprovalDecision,
    calls: AtomicUsize,
}

#[async_trait]
impl ApprovalCallback for FixedCb {
    async fn request_approval(&self, _request: ApprovalRequest) -> ApprovalDecision {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.decision
    }
}

fn cb(decision: ApprovalDecision) -> Arc<FixedCb> {
    Arc::new(FixedCb {
        decision,
        calls: AtomicUsize::new(0),
    })
}

fn dyn_cb(c: &Arc<FixedCb>) -> Arc<dyn ApprovalCallback> {
    c.clone() as Arc<dyn ApprovalCallback>
}

fn req(tool: &str, kind: &str, command: Option<&str>, risk: Option<ToolRisk>) -> ApprovalRequest {
    ApprovalRequest {
        tool: tool.into(),
        summary: format!("{tool} summary"),
        command: command.map(|c| c.into()),
        reasons: vec![],
        risk,
        kind: kind.into(),
    }
}

fn as_dyn(c: &Arc<FixedCb>) -> Arc<dyn ApprovalCallback> {
    dyn_cb(c)
}

#[tokio::test]
async fn ask_mode_matrix() {
    let p = PolicyEngine::new(InteractionMode::Ask);
    assert_eq!(p.mode(), InteractionMode::Ask);
    assert!(!p.requires_approval(RiskClass::ReadOnly));
    assert!(p.requires_approval(RiskClass::Mutating));
    assert!(p.requires_approval(RiskClass::Dangerous));

    // read-only bash still requires confirmation in ASK mode ("Ask confirms every bash command")
    let r = req("bash", "bash", Some("ls -la"), Some(ToolRisk::ReadOnly));
    assert!(p.authorize(&r, None).await.unwrap().is_denied());
    let c_ro = cb(ApprovalDecision::Approve);
    assert_eq!(p.authorize(&r, Some(&as_dyn(&c_ro))).await.unwrap(), ApprovalOutcome::Allowed);
    assert_eq!(c_ro.calls.load(Ordering::SeqCst), 1);
    // read-only non-bash tool (e.g. write with readonly risk) stays allowed
    let r_w = req("read", "read", None, Some(ToolRisk::ReadOnly));
    assert_eq!(p.authorize(&r_w, None).await.unwrap(), ApprovalOutcome::Allowed);

    // mutating requires callback
    let r = req("bash", "bash", Some("touch x"), Some(ToolRisk::Mutating));
    assert!(p.authorize(&r, None).await.unwrap().is_denied());
    let c = cb(ApprovalDecision::Approve);
    let mut r2 = r.clone();
    r2.risk = Some(ToolRisk::Mutating);
    assert_eq!(p.authorize(&r2, Some(&as_dyn(&c))).await.unwrap(), ApprovalOutcome::Allowed);
    assert_eq!(c.calls.load(Ordering::SeqCst), 1);
    let c2 = cb(ApprovalDecision::Deny);
    assert!(p.authorize(&r, Some(&as_dyn(&c2))).await.unwrap().is_denied());

    // dangerous requires callback, approval allowed
    let r = req("bash", "bash", Some("rm -rf dist"), Some(ToolRisk::Dangerous));
    assert!(p.authorize(&r, None).await.unwrap().is_denied());
    let c = cb(ApprovalDecision::ApproveAlways);
    assert_eq!(p.authorize(&r, Some(&as_dyn(&c))).await.unwrap(), ApprovalOutcome::Allowed);
}

#[tokio::test]
async fn normal_mode_matrix() {
    let p = PolicyEngine::new(InteractionMode::Normal);
    assert!(!p.requires_approval(RiskClass::ReadOnly));
    assert!(!p.requires_approval(RiskClass::Mutating));
    assert!(p.requires_approval(RiskClass::Dangerous));

    // ReadOnly allowed
    let r = req("bash", "bash", Some("ls"), Some(ToolRisk::ReadOnly));
    assert_eq!(p.authorize(&r, None).await.unwrap(), ApprovalOutcome::Allowed);

    // Mutating bash requires approval in Normal
    let r = req("bash", "bash", Some("touch x"), Some(ToolRisk::Mutating));
    assert!(p.authorize(&r, None).await.unwrap().is_denied());
    let c = cb(ApprovalDecision::Approve);
    assert_eq!(p.authorize(&r, Some(&as_dyn(&c))).await.unwrap(), ApprovalOutcome::Allowed);

    // Mutating write/edit allowed without approval
    let r = req("write", "write", None, Some(ToolRisk::Mutating));
    assert_eq!(p.authorize(&r, None).await.unwrap(), ApprovalOutcome::Allowed);
    let r = req("edit", "edit", None, Some(ToolRisk::Mutating));
    assert_eq!(p.authorize(&r, None).await.unwrap(), ApprovalOutcome::Allowed);

    // Dangerous requires approval
    let r = req("bash", "bash", Some("rm -rf dist"), Some(ToolRisk::Dangerous));
    assert!(p.authorize(&r, None).await.unwrap().is_denied());
    let c = cb(ApprovalDecision::Approve);
    assert_eq!(p.authorize(&r, Some(&as_dyn(&c))).await.unwrap(), ApprovalOutcome::Allowed);
    let c2 = cb(ApprovalDecision::Deny);
    assert!(p.authorize(&r, Some(&as_dyn(&c2))).await.unwrap().is_denied());
}

#[tokio::test]
async fn auto_mode_matrix() {
    let p = PolicyEngine::new(InteractionMode::Auto);
    assert!(!p.requires_approval(RiskClass::ReadOnly));
    assert!(!p.requires_approval(RiskClass::Mutating));
    assert!(p.requires_approval(RiskClass::Dangerous));

    // ReadOnly allowed outright
    let r = req("bash", "bash", Some("ls"), Some(ToolRisk::ReadOnly));
    assert_eq!(p.authorize(&r, None).await.unwrap(), ApprovalOutcome::Allowed);

    // Routine Mutating allowed auto
    let r = req("bash", "bash", Some("touch x"), Some(ToolRisk::Mutating));
    assert_eq!(p.authorize(&r, None).await.unwrap(), ApprovalOutcome::AllowedAuto);
    let r = req("write", "write", None, Some(ToolRisk::Mutating));
    assert_eq!(p.authorize(&r, None).await.unwrap(), ApprovalOutcome::AllowedAuto);

    // Dangerous without callback -> fail closed
    let r = req("bash", "bash", Some("rm -rf dist"), Some(ToolRisk::Dangerous));
    let out = p.authorize(&r, None).await.unwrap();
    assert!(out.is_denied(), "auto dangerous without callback must deny: {out:?}");
    // Dangerous with approval callback -> allowed
    let c = cb(ApprovalDecision::Approve);
    assert_eq!(p.authorize(&r, Some(&as_dyn(&c))).await.unwrap(), ApprovalOutcome::Allowed);
    // Dangerous with deny -> denied
    let c2 = cb(ApprovalDecision::Deny);
    assert!(p.authorize(&r, Some(&as_dyn(&c2))).await.unwrap().is_denied());
}

#[tokio::test]
async fn hardline_denied_everywhere_with_approval() {
    let approve = cb(ApprovalDecision::ApproveAlways);
    for mode in [InteractionMode::Ask, InteractionMode::Normal, InteractionMode::Auto] {
        let p = PolicyEngine::new(mode);
        for cmd in ["rm -rf /", "rm -rf ~", "rm -rf /*", ":(){ :|:& };:", "dd if=/dev/zero of=/dev/sda", "reboot"] {
            let r = req("bash", "bash", Some(cmd), None);
            let out = p.authorize(&r, Some(&as_dyn(&approve))).await.unwrap();
            assert!(out.is_denied(), "{mode:?} {cmd} must be denied, got {out:?}");
            assert!(out.denial_reason().unwrap().contains("hardline"), "{out:?}");
        }
    }
}

#[tokio::test]
async fn classification_drives_authorize_without_explicit_risk() {
    let p = PolicyEngine::new(InteractionMode::Auto);
    let r = req("bash", "bash", Some("rm -rf /"), None);
    assert!(p.authorize(&r, None).await.unwrap().is_denied());

    let r = req("bash", "bash", Some("ls"), None);
    assert_eq!(p.authorize(&r, None).await.unwrap(), ApprovalOutcome::Allowed);

    let r = req("bash", "bash", Some("cargo test"), None);
    assert_eq!(p.authorize(&r, None).await.unwrap(), ApprovalOutcome::AllowedAuto);
}

#[tokio::test]
async fn no_callback_never_calls() {
    let c = cb(ApprovalDecision::Approve);
    let p = PolicyEngine::new(InteractionMode::Auto);
    let r = req("bash", "bash", Some("ls"), Some(ToolRisk::ReadOnly));
    let _ = p.authorize(&r, Some(&as_dyn(&c))).await.unwrap();
    assert_eq!(c.calls.load(Ordering::SeqCst), 0);
}


#[test]
fn requires_approval_matrix_all_modes() {
    use porcupine_sandbox::PolicyEngine;
    let ask = PolicyEngine::new(InteractionMode::Ask);
    assert!(!ask.requires_approval(RiskClass::ReadOnly));
    assert!(ask.requires_approval(RiskClass::Mutating));
    assert!(ask.requires_approval(RiskClass::Dangerous));

    let normal = PolicyEngine::new(InteractionMode::Normal);
    assert!(!normal.requires_approval(RiskClass::ReadOnly));
    assert!(!normal.requires_approval(RiskClass::Mutating));
    assert!(normal.requires_approval(RiskClass::Dangerous));

    let auto = PolicyEngine::new(InteractionMode::Auto);
    assert!(!auto.requires_approval(RiskClass::ReadOnly));
    assert!(!auto.requires_approval(RiskClass::Mutating));
    assert!(auto.requires_approval(RiskClass::Dangerous));
}

#[tokio::test]
async fn normal_mode_write_vs_bash_vs_edit() {
    let p = PolicyEngine::new(InteractionMode::Normal);
    // Mutating write/edit allowed without approval.
    for (tool, kind) in [("write", "write"), ("edit", "edit"), ("write_file", "write_file")] {
        let r = req(tool, kind, None, Some(ToolRisk::Mutating));
        assert_eq!(p.authorize(&r, None).await.unwrap(), ApprovalOutcome::Allowed, "{tool}");
    }
    // Mutating bash requires approval.
    for kind in ["bash", "shell", "terminal", "run_command"] {
        let r = req("bash", kind, Some("touch x"), Some(ToolRisk::Mutating));
        assert!(p.authorize(&r, None).await.unwrap().is_denied(), "{kind}");
        let c = cb(ApprovalDecision::Approve);
        assert_eq!(p.authorize(&r, Some(&as_dyn(&c))).await.unwrap(), ApprovalOutcome::Allowed, "{kind}");
    }
    // Risk inferred from the command when omitted: `touch x` is mutating bash.
    let r = req("bash", "bash", Some("touch x"), None);
    assert!(p.authorize(&r, None).await.unwrap().is_denied());
    // `ls` bash is read-only -> allowed.
    let r = req("bash", "bash", Some("ls"), None);
    assert_eq!(p.authorize(&r, None).await.unwrap(), ApprovalOutcome::Allowed);
}

#[tokio::test]
async fn ask_mode_requires_callback_for_mutating_write_too() {
    let p = PolicyEngine::new(InteractionMode::Ask);
    let r = req("write", "write", None, Some(ToolRisk::Mutating));
    assert!(p.authorize(&r, None).await.unwrap().is_denied());
    let c = cb(ApprovalDecision::Approve);
    assert_eq!(p.authorize(&r, Some(&as_dyn(&c))).await.unwrap(), ApprovalOutcome::Allowed);
}

#[tokio::test]
async fn auto_mode_bash_readonly_and_routine_mutating() {
    let p = PolicyEngine::new(InteractionMode::Auto);
    let r = req("bash", "bash", Some("ls -la"), None);
    assert_eq!(p.authorize(&r, None).await.unwrap(), ApprovalOutcome::Allowed);
    let r = req("bash", "bash", Some("cargo build"), None);
    assert_eq!(p.authorize(&r, None).await.unwrap(), ApprovalOutcome::AllowedAuto);
    let r = req("bash", "bash", Some("git status"), None);
    assert_eq!(p.authorize(&r, None).await.unwrap(), ApprovalOutcome::Allowed);
}

#[tokio::test]
async fn approve_always_variants() {
    for decision in [ApprovalDecision::Approve, ApprovalDecision::ApproveAlways] {
        let p = PolicyEngine::new(InteractionMode::Ask);
        let r = req("bash", "bash", Some("touch x"), Some(ToolRisk::Mutating));
        let c = cb(decision);
        assert_eq!(p.authorize(&r, Some(&as_dyn(&c))).await.unwrap(), ApprovalOutcome::Allowed);
        assert_eq!(c.calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn denial_reason_mentions_tool() {
    let p = PolicyEngine::new(InteractionMode::Normal);
    let r = req("bash", "bash", Some("rm -rf dist"), None);
    let c = cb(ApprovalDecision::Deny);
    let out = p.authorize(&r, Some(&as_dyn(&c))).await.unwrap();
    let reason = out.denial_reason().unwrap();
    assert!(reason.contains("denied by approval callback"), "{reason}");
    assert!(reason.contains("bash summary"), "{reason}");
}

#[test]
fn approval_outcome_helpers() {
    assert!(ApprovalOutcome::Allowed.is_allowed());
    assert!(ApprovalOutcome::AllowedAuto.is_allowed());
    assert!(!ApprovalOutcome::Allowed.is_denied());
    let d = ApprovalOutcome::Denied("x".into());
    assert!(d.is_denied());
    assert_eq!(d.denial_reason(), Some("x"));
    assert!(!d.is_allowed());
}

#[test]
fn risk_class_helpers() {
    assert!(RiskClass::ReadOnly.is_read_only());
    assert!(!RiskClass::Mutating.is_read_only());
    assert!(RiskClass::Dangerous.is_dangerous());
    assert_eq!(RiskClass::Mutating.label(), "mutating");
    assert_eq!(format!("{}", RiskClass::Dangerous), "dangerous");
    assert!(RiskClass::ReadOnly < RiskClass::Mutating);
    assert!(RiskClass::Mutating < RiskClass::Dangerous);
}
