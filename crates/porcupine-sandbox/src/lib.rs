//! `porcupine-sandbox` — approval policy engine and OS-level command sandbox.
//!
//! Two independent concerns live here:
//!
//! 1. **Policy** ([`PolicyEngine`]): classify a shell command or tool call as
//!    `ReadOnly` / `Mutating` / `Dangerous`, and authorize it according to the
//!    interaction mode (`Ask` / `Normal` / `Auto`) and an optional approval
//!    callback. Hardline destructive commands are denied in every mode, even
//!    when a callback approves them.
//!
//! 2. **Sandbox** ([`sandbox`]): probe the host for a native confinement
//!    backend (macOS Seatbelt via `sandbox-exec`, Linux `bwrap` or Landlock),
//!    build the profile/argument vector, and wrap a command for sandboxed
//!    execution. When a sandbox is requested but unavailable, wrapping fails
//!    closed with [`porcupine_core::PorcupineError::Sandbox`].
//!
//! ```
//! use porcupine_sandbox::{PolicyEngine, RiskClass};
//! let c = PolicyEngine::classify_command("git status");
//! assert_eq!(c.risk, RiskClass::ReadOnly);
//! assert!(c.read_only);
//!
//! let c = PolicyEngine::classify_command("rm -rf /");
//! assert_eq!(c.risk, RiskClass::Dangerous);
//! assert!(c.dangerous);
//! assert!(c.hardline);
//! ```

pub mod parser;
pub mod policy;
pub mod sandbox;
pub mod types;

pub use policy::{
    classify_command, classify_tool, is_bash_kind, is_write_kind, normalize_for_danger_scan,
    risk_from_tool, PolicyEngine, ALWAYS_READ_ONLY_PROGRAMS, ARG_SENSITIVE_READ_ONLY_PROGRAMS,
    KIND_BASH, KIND_EDIT, KIND_WRITE,
};
pub use sandbox::{
    build_bwrap_args, escape_sbpl_string, find_in_path, landlock_abi_version, landlock_supported,
    probe_sandbox, sandbox_profile, sandbox_profile_with_options, sandbox_recommended_for,
    wrap_command, CommandSpec, SandboxAvailability, SandboxBackend, SEATBELT_PROGRAM,
};
pub use types::{ApprovalOutcome, CommandClassification, RiskClass};

/// Crate version reported by the sandbox layer.
pub const SANDBOX_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Package name for diagnostics.
pub const SANDBOX_CRATE: &str = env!("CARGO_PKG_NAME");

/// Truthy summary of whether a sandbox can be used on this host.
pub fn sandbox_available() -> bool {
    sandbox::probe_sandbox().available
}
