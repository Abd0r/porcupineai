//! Native OS-level sandbox for per-command execution.
//!
//! Backends:
//! * macOS: Seatbelt via `/usr/bin/sandbox-exec` (profile in `SBPL`).
//! * Linux: `bwrap` (bubblewrap) if present, else Landlock if the kernel
//!   exposes the Landlock ABI (probed via `/proc/self/syscall`/`/sys` or the
//!   `landlock_create_ruleset` syscall).
//! * Everything else: `None` (fail closed when a sandbox was requested).
//!
//! The Seatbelt profile denies by default, allows reads of system paths, the
//! workspace, `/tmp`, `/private/tmp` and `/dev`, allows writes only inside the
//! workspace and temp dirs, allows process exec/fork, and denies network
//! unless [`sandbox_profile_with_options`] is told otherwise.

use crate::RiskClass;
use porcupine_core::{PorcupineError, Result};
use std::path::Path;

/// Which confinement mechanism a host provides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxBackend {
    Seatbelt,
    Bwrap,
    Landlock,
    None,
}

impl SandboxBackend {
    /// Human-readable name.
    pub fn label(&self) -> &'static str {
        match self {
            SandboxBackend::Seatbelt => "seatbelt",
            SandboxBackend::Bwrap => "bwrap",
            SandboxBackend::Landlock => "landlock",
            SandboxBackend::None => "none",
        }
    }
}

impl std::fmt::Display for SandboxBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Result of probing the host for sandbox support.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxAvailability {
    pub available: bool,
    pub backend: SandboxBackend,
    pub reason: String,
    pub program: Option<String>,
}

/// The command line to execute (optionally wrapped by a sandbox).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub backend: SandboxBackend,
}

/// Path to the macOS Seatbelt launcher.
pub const SEATBELT_PROGRAM: &str = "/usr/bin/sandbox-exec";

/// Locate a program on `PATH` (or return it unchanged when it is already an
/// absolute/relative path that exists).
pub fn find_in_path(program: &str) -> Option<String> {
    if program.contains('/') {
        return if Path::new(program).is_file() {
            Some(program.to_string())
        } else {
            None
        };
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().to_string());
        }
    }
    None
}

/// Probe the host for an available sandbox backend.
///
/// On macOS the `sandbox-exec` binary must both exist *and* actually apply a
/// trivial profile (some hosts refuse with `sandbox_apply: Operation not
/// permitted`). Never panics; all failures are reported through the returned
/// struct.
pub fn probe_sandbox() -> SandboxAvailability {
    #[cfg(target_os = "macos")]
    {
        if !Path::new(SEATBELT_PROGRAM).is_file() {
            return SandboxAvailability {
                available: false,
                backend: SandboxBackend::None,
                reason: "/usr/bin/sandbox-exec is not present on this macOS host".to_string(),
                program: None,
            };
        }
        // The binary can be present yet refuse to apply *any* profile
        // (`sandbox_apply: Operation not permitted` on some hosts/containers).
        // Probe with a trivial profile so callers fail closed instead of
        // silently running unconfined.
        match seatbelt_applies() {
            Ok(()) => SandboxAvailability {
                available: true,
                backend: SandboxBackend::Seatbelt,
                reason: "macOS Seatbelt via /usr/bin/sandbox-exec".to_string(),
                program: Some(SEATBELT_PROGRAM.to_string()),
            },
            Err(reason) => SandboxAvailability {
                available: false,
                backend: SandboxBackend::None,
                reason: format!(
                    "/usr/bin/sandbox-exec is present but cannot apply a profile on this host: {reason}"
                ),
                program: None,
            },
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(bwrap) = find_in_path("bwrap") {
            return SandboxAvailability {
                available: true,
                backend: SandboxBackend::Bwrap,
                reason: format!("bubblewrap found at {bwrap}"),
                program: Some(bwrap),
            };
        }
        if landlock_supported() {
            return SandboxAvailability {
                available: false,
                backend: SandboxBackend::None,
                reason: "Linux Landlock LSM detected, but in-process Landlock enforcement is not yet wired; install `bwrap` for Linux sandboxing".to_string(),
                program: None,
            };
        }
        SandboxAvailability {
            available: false,
            backend: SandboxBackend::None,
            reason: "neither bwrap nor Landlock is available on this host".to_string(),
            program: None,
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        SandboxAvailability {
            available: false,
            backend: SandboxBackend::None,
            reason: format!(
                "no native sandbox backend is implemented for {}",
                std::env::consts::OS
            ),
            program: None,
        }
    }
}

/// Try to apply a trivial Seatbelt profile; `Ok(())` when the host allows it.
#[cfg(target_os = "macos")]
fn seatbelt_applies() -> std::result::Result<(), String> {
    use std::process::{Command, Stdio};
    let out = Command::new(SEATBELT_PROGRAM)
        .args(["-p", "(version 1) (allow default)", "/usr/bin/true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("failed to spawn {SEATBELT_PROGRAM}: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        Err(format!("exit {:?}: {}", out.status.code(), stderr.trim()))
    }
}

/// Probe whether the Linux Landlock LSM is available.
///
/// Two independent signals are consulted, either of which is sufficient:
/// 1. `/sys/kernel/security/lsm` lists `landlock` (the LSM is enabled).
/// 2. The `landlock_create_ruleset` syscall with `LANDLOCK_CREATE_RULESET_VERSION`
///    returns a positive ABI version.
#[cfg(target_os = "linux")]
pub fn landlock_supported() -> bool {
    if std::fs::read_to_string("/sys/kernel/security/lsm")
        .is_ok_and(|lsms| lsms.split(',').any(|l| l.trim() == "landlock"))
    {
        return true;
    }
    landlock_abi_version().is_some()
}

/// Query the Landlock ABI version using the version probe syscall, or `None`
/// when the kernel does not support Landlock.
#[cfg(target_os = "linux")]
pub fn landlock_abi_version() -> Option<u32> {
    // `landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)`.
    const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
    const LANDLOCK_CREATE_RULESET_VERSION: libc::c_uint = 1 << 0;
    let ret = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if ret > 0 {
        Some(ret as u32)
    } else {
        None
    }
}

/// Non-Linux stub so cross-platform code can reference the symbol.
#[cfg(not(target_os = "linux"))]
pub fn landlock_supported() -> bool {
    false
}

/// Non-Linux stub for ABI version queries.
#[cfg(not(target_os = "linux"))]
pub fn landlock_abi_version() -> Option<u32> {
    None
}

/// Escape a path for embedding in an SBPL string literal.
///
/// Returns an error for control characters (`\0`, `\r`, `\n`) because they
/// cannot be represented safely in a profile and would allow profile
/// injection across rule boundaries.
pub fn escape_sbpl_string(value: &str) -> Result<String> {
    if value.contains('\0') || value.contains('\r') || value.contains('\n') {
        return Err(PorcupineError::Sandbox(
            "sandbox path contains a control character and cannot be embedded in a Seatbelt profile"
                .to_string(),
        ));
    }
    Ok(value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Canonicalize the workspace path when possible (resolves symlinks, e.g.
/// `/tmp` -> `/private/tmp` on macOS), otherwise use the path as given.
fn canonical_or_raw(workspace: &Path) -> String {
    match std::fs::canonicalize(workspace) {
        Ok(p) => p.to_string_lossy().to_string(),
        Err(_) => workspace.to_string_lossy().to_string(),
    }
}

/// Paths that are readable inside the sandbox (system runtime + workspace).
const SYSTEM_READ_PATHS: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/System",
    "/Library",
    "/etc",
    "/lib",
    "/lib64",
    "/opt",
    "/private",
    "/var",
    "/dev",
    "/tmp",
    "/private/tmp",
    "/private/var",
    "/Applications",
];

/// Build the default Seatbelt profile for a workspace (network denied).
pub fn sandbox_profile(workspace: &Path) -> String {
    sandbox_profile_with_options(workspace, false)
}

/// Build the Seatbelt (SBPL, version 1) profile for a workspace.
///
/// Rules, in order:
/// 1. `(deny default)`
/// 2. allow reads of system paths, the workspace, `/tmp`, `/private/tmp`, `/dev`
/// 3. allow writes only within the workspace and temp dirs (plus `/dev/null`)
/// 4. allow process-exec, process-fork, sysctl-read, mach-lookup (needed by
///    every ordinary shell)
/// 5. network denied unless `allow_network` is true
///
/// The workspace path is escaped for embedding in an SBPL string literal, and
/// control characters are rejected (returns the `(deny default)` profile with
/// an error comment in that case — the caller should surface the error from
/// [`wrap_command`]).
pub fn sandbox_profile_with_options(workspace: &Path, allow_network: bool) -> String {
    let ws = canonical_or_raw(workspace);
    let escaped = match escape_sbpl_string(&ws) {
        Ok(s) => s,
        Err(_) => return invalid_profile(),
    };

    let mut lines: Vec<String> = Vec::new();
    lines.push("(version 1)".to_string());
    lines.push("(deny default)".to_string());

    // Reads: root literal (required by macOS dyld) + system paths + workspace + temp dirs + /dev.
    let mut read_entries: Vec<String> = vec!["(literal \"/\")".to_string()];
    for p in SYSTEM_READ_PATHS {
        read_entries.push(format!("(subpath \"{p}\")"));
    }
    read_entries.push(format!("(subpath \"{escaped}\")"));
    // The workspace itself must be readable even if it is a file.
    read_entries.push(format!("(literal \"{escaped}\")"));
    lines.push(format!("(allow file-read* {})", read_entries.join(" ")));

    // Writes: workspace + temp dirs + the null device.
    let write_entries = [
        format!("(subpath \"{escaped}\")"),
        "(subpath \"/tmp\")".to_string(),
        "(subpath \"/private/tmp\")".to_string(),
        "(literal \"/dev/null\")".to_string(),
        "(literal \"/dev/tty\")".to_string(),
    ];
    lines.push(format!("(allow file-write* {})", write_entries.join(" ")));

    // Allow metadata stat on parent directories (required by macOS dyld to resolve binaries).
    lines.push("(allow file-read-metadata)".to_string());
    // Process execution and the mach/sysctl lookups every shell needs.
    lines.push("(allow process-exec*)".to_string());
    lines.push("(allow process-fork)".to_string());
    lines.push("(allow process-info* (target self))".to_string());
    lines.push("(allow sysctl-read)".to_string());
    lines.push("(allow mach-lookup)".to_string());
    lines.push("(allow signal (target self))".to_string());

    if allow_network {
        lines.push("(allow network*)".to_string());
    } else {
        lines.push("(deny network*)".to_string());
    }

    lines.join("\n")
}

/// The most restrictive profile; used as a fallback when the workspace path
/// cannot be escaped safely.
fn invalid_profile() -> String {
    "(version 1)\n(deny default)".to_string()
}

/// Build the bwrap argument vector (without the trailing program/args).
///
/// Pure and platform-independent so it can be tested anywhere.
///
/// Layout:
/// `--ro-bind / /` (read-only root), then a writable bind for the workspace,
/// `--dev /dev`, `--proc /proc`, `--tmpfs /tmp`, `--chdir <workspace>`,
/// optionally `--unshare-net`, then `--` and the program.
pub fn build_bwrap_args(workspace: &Path, allow_network: bool) -> Vec<String> {
    let ws = canonical_or_raw(workspace);
    let mut args: Vec<String> = vec![
        "--ro-bind".into(),
        "/".into(),
        "/".into(),
        "--bind".into(),
        ws.clone(),
        ws.clone(),
        "--dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
        "--tmpfs".into(),
        "/tmp".into(),
        "--die-with-parent".into(),
        "--chdir".into(),
        ws,
    ];
    if !allow_network {
        args.push("--unshare-net".into());
    }
    args.push("--".into());
    args
}

/// Wrap `program`/`args` for sandboxed execution.
///
/// * `enabled == false`: passthrough (`CommandSpec { program, args, backend: None }`).
/// * `enabled == true` and a backend is available: returns the wrapped spec.
/// * `enabled == true` and no backend is available: **fails closed** with
///   [`PorcupineError::Sandbox`].
pub fn wrap_command(
    program: &str,
    args: &[String],
    workspace: &Path,
    enabled: bool,
) -> Result<CommandSpec> {
    if !enabled {
        return Ok(CommandSpec {
            program: program.to_string(),
            args: args.to_vec(),
            backend: SandboxBackend::None,
        });
    }

    let availability = probe_sandbox();
    if !availability.available {
        return Err(PorcupineError::Sandbox(format!(
            "sandbox requested but no sandbox backend is available: {}",
            availability.reason
        )));
    }

    match availability.backend {
        SandboxBackend::Seatbelt => {
            let profile = sandbox_profile(workspace);
            if profile == invalid_profile() {
                return Err(PorcupineError::Sandbox(
                    "workspace path cannot be embedded safely in a Seatbelt profile".to_string(),
                ));
            }
            let program_path = availability
                .program
                .unwrap_or_else(|| SEATBELT_PROGRAM.to_string());
            let mut wrapped_args = vec!["-p".to_string(), profile, program.to_string()];
            wrapped_args.extend(args.iter().cloned());
            Ok(CommandSpec {
                program: program_path,
                args: wrapped_args,
                backend: SandboxBackend::Seatbelt,
            })
        }
        SandboxBackend::Bwrap => {
            let bwrap = availability
                .program
                .unwrap_or_else(|| "bwrap".to_string());
            let mut wrapped_args = build_bwrap_args(workspace, false);
            wrapped_args.push(program.to_string());
            wrapped_args.extend(args.iter().cloned());
            Ok(CommandSpec {
                program: bwrap,
                args: wrapped_args,
                backend: SandboxBackend::Bwrap,
            })
        }
        SandboxBackend::Landlock => Err(PorcupineError::Sandbox(
            "Linux Landlock enforcement is not yet wired; install `bwrap` or disable sandbox"
                .to_string(),
        )),
        SandboxBackend::None => Err(PorcupineError::Sandbox(
            "sandbox requested but no sandbox backend is available".to_string(),
        )),
    }
}

/// Convenience wrapper: risk → is sandbox required? (Dangerous operations are
/// more valuable to confine.)
pub fn sandbox_recommended_for(risk: RiskClass) -> bool {
    matches!(risk, RiskClass::Mutating | RiskClass::Dangerous)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_never_panics() {
        let a = probe_sandbox();
        let _ = format!("{}", a.backend);
        assert!(!a.reason.is_empty());
        if a.available {
            assert_ne!(a.backend, SandboxBackend::None);
        } else {
            assert_eq!(a.backend, SandboxBackend::None);
        }
    }

    #[test]
    fn escape_rejects_control_chars() {
        assert!(escape_sbpl_string("ok/path").is_ok());
        assert!(escape_sbpl_string("bad\npath").is_err());
        assert!(escape_sbpl_string("bad\0path").is_err());
        assert_eq!(escape_sbpl_string("a\"b").unwrap(), "a\\\"b");
        assert_eq!(escape_sbpl_string("a\\b").unwrap(), "a\\\\b");
    }

    #[test]
    fn seatbelt_profile_has_deny_default_and_workspace() {
        let ws = Path::new("/tmp/porcupine-ws-test");
        let profile = sandbox_profile(ws);
        assert!(profile.contains("(deny default)"));
        assert!(profile.contains("(deny network*)"));
        assert!(profile.contains("/tmp/porcupine-ws-test"));
        assert!(profile.contains("file-write*"));
        assert!(profile.contains("process-exec*"));
    }

    #[test]
    fn bwrap_args_layout() {
        let args = build_bwrap_args(Path::new("/tmp/ws"), false);
        assert_eq!(args[0], "--ro-bind");
        assert!(args.contains(&"--bind".to_string()));
        assert!(args.contains(&"--unshare-net".to_string()));
        assert_eq!(args.last().map(|s| s.as_str()), Some("--"));
    }
}
