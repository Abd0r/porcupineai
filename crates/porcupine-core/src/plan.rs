use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStepStatus {
    Pending,
    Active,
    Verifying,
    Done,
    Failed,
    Blocked,
    Cancelled,
    Skipped,
}

impl PlanStepStatus {
    /// Single-cell glyph used by the cockpit HUD and tool output.
    pub fn glyph(&self) -> &'static str {
        match self {
            PlanStepStatus::Pending => "○",
            PlanStepStatus::Active => "▸",
            PlanStepStatus::Verifying => "◐",
            PlanStepStatus::Done => "✓",
            PlanStepStatus::Failed => "✗",
            PlanStepStatus::Blocked => "■",
            PlanStepStatus::Cancelled => "–",
            PlanStepStatus::Skipped => "–",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            PlanStepStatus::Pending => "pending",
            PlanStepStatus::Active => "active",
            PlanStepStatus::Verifying => "verifying",
            PlanStepStatus::Done => "done",
            PlanStepStatus::Failed => "failed",
            PlanStepStatus::Blocked => "blocked",
            PlanStepStatus::Cancelled => "cancelled",
            PlanStepStatus::Skipped => "skipped",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pending" => Some(PlanStepStatus::Pending),
            "active" | "in_progress" | "in-progress" | "started" => Some(PlanStepStatus::Active),
            "verifying" | "verify" => Some(PlanStepStatus::Verifying),
            "done" | "complete" | "completed" => Some(PlanStepStatus::Done),
            "failed" | "fail" => Some(PlanStepStatus::Failed),
            "blocked" | "block" => Some(PlanStepStatus::Blocked),
            "cancelled" | "canceled" | "cancel" => Some(PlanStepStatus::Cancelled),
            "skipped" | "skip" => Some(PlanStepStatus::Skipped),
            _ => None,
        }
    }

    /// Terminal states no longer need work.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            PlanStepStatus::Done
                | PlanStepStatus::Failed
                | PlanStepStatus::Cancelled
                | PlanStepStatus::Skipped
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanStep {
    pub id: String,
    pub text: String,
    #[serde(default = "default_pending")]
    pub status: PlanStepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default)]
    pub evidence: Vec<String>,
}

fn default_pending() -> PlanStepStatus {
    PlanStepStatus::Pending
}

impl PlanStep {
    pub fn new(id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            text: text.into(),
            status: PlanStepStatus::Pending,
            note: None,
            evidence: Vec::new(),
        }
    }
}

/// Persisted plan state. The TUI renders this record live.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanRecord {
    #[serde(default)]
    pub id: String,
    pub goal: String,
    #[serde(default)]
    pub objective: String,
    #[serde(default)]
    pub steps: Vec<PlanStep>,
    #[serde(default = "default_pending")]
    pub status: PlanStepStatus,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
    #[serde(default = "Utc::now")]
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub revision: u64,
}

impl PlanRecord {
    /// Create a new plan with sequential string ids `1..=n`.
    pub fn new(
        goal: impl Into<String>,
        objective: impl Into<String>,
        step_texts: &[String],
    ) -> Self {
        let now = Utc::now();
        let steps = step_texts
            .iter()
            .enumerate()
            .map(|(i, t)| PlanStep::new((i + 1).to_string(), t.trim().to_string()))
            .collect();
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            goal: goal.into(),
            objective: objective.into(),
            steps,
            status: PlanStepStatus::Pending,
            created_at: now,
            updated_at: now,
            revision: 1,
        }
    }

    /// Count of steps in `Done`.
    pub fn done_count(&self) -> usize {
        self.steps
            .iter()
            .filter(|s| s.status == PlanStepStatus::Done)
            .count()
    }

    /// Count of steps in any terminal state.
    pub fn terminal_count(&self) -> usize {
        self.steps.iter().filter(|s| s.status.is_terminal()).count()
    }

    pub fn total(&self) -> usize {
        self.steps.len()
    }

    /// `(done, total)` for the HUD right-aligned counter.
    pub fn progress(&self) -> (usize, usize) {
        (self.done_count(), self.steps.len())
    }

    pub fn active_step(&self) -> Option<&PlanStep> {
        self.steps
            .iter()
            .find(|s| s.status == PlanStepStatus::Active)
    }

    pub fn step(&self, id: &str) -> Option<&PlanStep> {
        self.steps.iter().find(|s| s.id == id)
    }

    pub fn step_mut(&mut self, id: &str) -> Option<&mut PlanStep> {
        self.steps.iter_mut().find(|s| s.id == id)
    }

    pub fn all_terminal(&self) -> bool {
        !self.steps.is_empty() && self.steps.iter().all(|s| s.status.is_terminal())
    }

    /// Recompute overall status from step states.
    pub fn recompute_status(&mut self) {
        if self.steps.is_empty() {
            self.status = PlanStepStatus::Pending;
            return;
        }
        if self
            .steps
            .iter()
            .any(|s| s.status == PlanStepStatus::Active)
        {
            self.status = PlanStepStatus::Active;
        } else if self
            .steps
            .iter()
            .any(|s| s.status == PlanStepStatus::Verifying)
        {
            self.status = PlanStepStatus::Verifying;
        } else if self
            .steps
            .iter()
            .any(|s| s.status == PlanStepStatus::Failed)
        {
            self.status = PlanStepStatus::Failed;
        } else if self
            .steps
            .iter()
            .any(|s| s.status == PlanStepStatus::Blocked)
        {
            self.status = PlanStepStatus::Blocked;
        } else if self.steps.iter().all(|s| s.status == PlanStepStatus::Done) {
            self.status = PlanStepStatus::Done;
        } else if self.steps.iter().all(|s| s.status.is_terminal()) {
            self.status = PlanStepStatus::Cancelled;
        } else {
            self.status = PlanStepStatus::Pending;
        }
    }

    /// Bump revision and timestamp after a mutation.
    pub fn touch(&mut self) {
        self.revision = self.revision.saturating_add(1);
        self.updated_at = Utc::now();
        self.recompute_status();
    }

    /// Compact human/LLM-readable status text.
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        let pct = if self.total() == 0 {
            0
        } else {
            self.done_count() * 100 / self.total()
        };
        out.push_str(&format!(
            "PLAN [{}] {} ({}%) - {}/{}\n",
            self.status.label(),
            self.goal,
            pct,
            self.done_count(),
            self.total()
        ));
        if !self.objective.is_empty() {
            out.push_str(&format!("objective: {}\n", self.objective));
        }
        for step in &self.steps {
            out.push_str(&format!(
                "{} [{}] {}",
                step.status.glyph(),
                step.id,
                step.text
            ));
            if let Some(note) = &step.note {
                if !note.is_empty() {
                    out.push_str(&format!(" ({note})"));
                }
            }
            if !step.evidence.is_empty() {
                out.push_str(&format!(" evidence: {}", step.evidence.join("; ")));
            }
            out.push('\n');
        }
        out
    }
}
