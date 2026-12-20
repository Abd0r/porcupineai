//! Core value types shared by the policy engine and the sandbox module.

use serde::{Deserialize, Serialize};

/// Risk classification for a command or tool invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskClass {
    /// Provably read-only; safe to run without approval.
    ReadOnly,
    /// Writes files, spawns builds, or otherwise changes state.
    Mutating,
    /// Destructive, privileged, or otherwise hazardous.
    Dangerous,
}

impl RiskClass {
    pub fn label(&self) -> &'static str {
        match self {
            RiskClass::ReadOnly => "read-only",
            RiskClass::Mutating => "mutating",
            RiskClass::Dangerous => "dangerous",
        }
    }

    /// True for `ReadOnly`.
    pub fn is_read_only(&self) -> bool {
        matches!(self, RiskClass::ReadOnly)
    }

    /// True for `Dangerous`.
    pub fn is_dangerous(&self) -> bool {
        matches!(self, RiskClass::Dangerous)
    }
}

impl std::fmt::Display for RiskClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Classification result for a command string or tool call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandClassification {
    pub risk: RiskClass,
    pub reasons: Vec<String>,
    pub read_only: bool,
    pub dangerous: bool,
    /// True when the command is on the hardline list: never allowed in any
    /// mode, even with an approving callback.
    #[serde(default)]
    pub hardline: bool,
}

impl CommandClassification {
    /// Convenience: an empty read-only classification.
    pub fn read_only(reason: impl Into<String>) -> Self {
        Self {
            risk: RiskClass::ReadOnly,
            reasons: vec![reason.into()],
            read_only: true,
            dangerous: false,
            hardline: false,
        }
    }

    /// Convenience: a mutating classification.
    pub fn mutating(reason: impl Into<String>) -> Self {
        Self {
            risk: RiskClass::Mutating,
            reasons: vec![reason.into()],
            read_only: false,
            dangerous: false,
            hardline: false,
        }
    }

    /// Convenience: a dangerous (non-hardline) classification.
    pub fn dangerous(reason: impl Into<String>) -> Self {
        Self {
            risk: RiskClass::Dangerous,
            reasons: vec![reason.into()],
            read_only: false,
            dangerous: true,
            hardline: false,
        }
    }
}

/// Outcome of an authorization decision.
#[derive(Debug, Clone, PartialEq)]
pub enum ApprovalOutcome {
    /// Allowed without needing a callback round-trip.
    Allowed,
    /// Allowed automatically by the Auto-mode routine mutating path.
    AllowedAuto,
    /// Denied, with a human-readable reason.
    Denied(String),
}

impl ApprovalOutcome {
    /// True for either allowed variant.
    pub fn is_allowed(&self) -> bool {
        matches!(self, ApprovalOutcome::Allowed | ApprovalOutcome::AllowedAuto)
    }

    /// True for `Denied`.
    pub fn is_denied(&self) -> bool {
        matches!(self, ApprovalOutcome::Denied(_))
    }

    /// The denial reason, if denied.
    pub fn denial_reason(&self) -> Option<&str> {
        match self {
            ApprovalOutcome::Denied(r) => Some(r.as_str()),
            _ => None,
        }
    }
}
