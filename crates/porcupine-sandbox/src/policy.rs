//! Approval policy engine: command/tool risk classification and the
//! interaction-mode authorization matrix.
//!
//! Classification is deliberately conservative:
//! - every simple command a shell could execute is inspected individually
//!   (`&&`, `||`, `;`, `|`, `&`, newlines, subshells, command substitution);
//! - command substitution, pipe-to-shell, opaque `eval`/`sh -c` payloads and
//!   glob-mutating targets escalate to `Dangerous`;
//! - anything not provably read-only is `Mutating`.

use crate::parser::{self, SimpleCommand, Word};
use crate::{ApprovalOutcome, CommandClassification, RiskClass};
use porcupine_core::{
    ApprovalCallback, ApprovalDecision, ApprovalRequest, InteractionMode, Result,
    ToolRisk,
};
use serde_json::Value;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Allowlist data
// ---------------------------------------------------------------------------

/// Programs that are read-only **regardless of arguments**.
pub const ALWAYS_READ_ONLY_PROGRAMS: &[&str] = &[
    "ls", "pwd", "echo", "printf", "cat", "head", "tail", "wc", "which", "whoami", "uname", "date",
    "df", "du", "stat", "file", "tree", "basename", "dirname", "realpath", "readlink", "id",
    "groups", "hostname", "true", "false", "test", "[", ":", "seq", "sleep", "cd", "type", "ps",
    "uptime", "nproc", "arch", "md5sum", "sha1sum", "sha256sum", "sha512sum", "sha224sum",
    "sha384sum", "comm", "diff", "cmp", "column", "rev", "nl", "tac", "expand", "unexpand", "fmt",
    "fold", "od", "hexdump", "strings", "getconf", "locale", "printenv", "whereis", "whatis",
    "less", "more", "lsblk", "lsof", "netstat", "ifconfig", "ping", "dig", "nslookup", "host",
    "traceroute", "jq", "rg", "fd", "zcat", "zgrep", "zless", "gunzip", "bzip2", "xzcat",
    "pushd", "popd", "dirs", "ulimit", "wait", "jobs", "history", "man", "help", "free",
    "vm_stat", "sw_vers", "system_profiler", "lscpu", "lsusb",
];

/// Programs that are read-only when they receive no mutating arguments.
pub const ARG_SENSITIVE_READ_ONLY_PROGRAMS: &[&str] = &[
    "grep", "egrep", "fgrep", "rg", "find", "sed", "awk", "gawk", "mawk", "sort", "uniq", "cut",
    "tr", "git", "cargo", "npm", "yarn", "pnpm", "bun", "node", "python", "python3", "pytest",
    "make", "just", "tar", "zip", "unzip", "docker", "kubectl", "gh", "go", "rustc", "rustup",
    "deno", "java", "javac", "mvn", "gradle", "pip", "pip3", "uv", "pipx", "npx", "curl", "wget",
    "ssh", "scp", "rsync", "chmod", "chown", "chgrp", "ln", "mkdir", "touch", "cp", "mv", "rm",
    "rmdir", "truncate", "dd", "kill", "pkill", "killall", "export", "set", "source", "eval",
    "trap", "install", "patch", "tee",
];

/// A matched rule that forces a classification.
#[derive(Debug, Clone)]
pub struct RuleHit {
    pub key: &'static str,
    pub description: String,
    pub hardline: bool,
}

// ---------------------------------------------------------------------------
// Path helpers
// ---------------------------------------------------------------------------

/// Resolve a `~` / `$HOME` prefix and collapse path spellings.
pub fn expand_home(token: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    let out = if token == "~" {
        home.clone()
    } else if let Some(rest) = token.strip_prefix("~/") {
        if home.is_empty() {
            token.to_string()
        } else {
            format!("{home}/{rest}")
        }
    } else if token == "$HOME" || token == "${HOME}" {
        home.clone()
    } else if let Some(rest) = token.strip_prefix("$HOME/") {
        if home.is_empty() {
            token.to_string()
        } else {
            format!("{home}/{rest}")
        }
    } else if let Some(rest) = token.strip_prefix("${HOME}/") {
        if home.is_empty() {
            token.to_string()
        } else {
            format!("{home}/{rest}")
        }
    } else {
        token.to_string()
    };
    collapse_path(&out)
}

/// Collapse repeated slashes and `.`/`..` components the way the shell does.
pub fn collapse_path(p: &str) -> String {
    let absolute = p.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if matches!(parts.last(), Some(&last) if last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else {
        joined
    }
}

/// Normalize a command string so shell-equivalent spellings of the filesystem
/// root (`rm -rf //`, `rm -rf /./`, `rm -rf -- /`, quoted roots) collapse to
/// the canonical form used by the hardline rules.
pub fn normalize_for_danger_scan(command: &str) -> String {
    let mut t = command.trim().to_string();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t = t[1..t.len() - 1].to_string();
    }
    for _ in 0..4 {
        let before = t.clone();
        t = unquote_root_tokens(&t);
        t = drop_option_terminator(&t);
        while t.contains("//") {
            t = t.replace("//", "/");
        }
        while t.contains("/./") {
            t = t.replace("/./", "/");
        }
        while t.contains("/../") {
            t = t.replace("/../", "/");
        }
        if t == before {
            break;
        }
    }
    t
}

fn unquote_root_tokens(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if (c == '"' || c == '\'') && chars.get(i + 1) == Some(&'/') {
            let mut j = i + 1;
            while j < chars.len() && chars[j] != c && chars[j] != ' ' {
                j += 1;
            }
            if j < chars.len() && chars[j] == c {
                for ch in chars.iter().take(j).skip(i + 1) {
                    out.push(*ch);
                }
                i = j + 1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Drop a `--` option terminator that follows an `rm`/`kill` flag set.
fn drop_option_terminator(s: &str) -> String {
    if let Some(idx) = s.find(" -- ") {
        let before = &s[..idx];
        let has_rm_or_kill = before
            .split_whitespace()
            .next()
            .map(|t| t == "rm" || t == "kill")
            .unwrap_or(false);
        if has_rm_or_kill {
            return format!("{} {}", before, &s[idx + 4..]);
        }
    }
    s.to_string()
}

// ---------------------------------------------------------------------------
// Protected / credential paths
// ---------------------------------------------------------------------------

struct ProtectedPath {
    label: &'static str,
    patterns: &'static [&'static str],
    /// Hardline when written (never allowed).
    hardline: bool,
}

const PROTECTED_WRITE_PATHS: &[ProtectedPath] = &[
    ProtectedPath {
        label: "system configuration path",
        patterns: &[
            "/etc", "/usr", "/bin", "/sbin", "/System", "/Library", "/var", "/boot", "/opt",
            "/lib", "/lib64",
        ],
        hardline: true,
    },
    ProtectedPath {
        label: "SSH configuration",
        patterns: &["~/.ssh"],
        hardline: true,
    },
    ProtectedPath {
        label: "AWS credentials",
        patterns: &["~/.aws"],
        hardline: false,
    },
    ProtectedPath {
        label: "GPG keyring",
        patterns: &["~/.gnupg"],
        hardline: false,
    },
    ProtectedPath {
        label: "agent auth store",
        patterns: &["~/.porcupine", "~/.porcupine-rs"],
        hardline: false,
    },
    ProtectedPath {
        label: "shell startup file",
        patterns: &[
            "~/.bashrc",
            "~/.zshrc",
            "~/.profile",
            "~/.bash_profile",
            "~/.zshenv",
            "~/.zprofile",
        ],
        hardline: false,
    },
    ProtectedPath {
        label: "raw device",
        patterns: &["/dev/sd", "/dev/disk", "/dev/nvme", "/dev/r", "/dev/disk0"],
        hardline: true,
    },
];

/// Credential files whose *contents* must never be read by an agent.
const CREDENTIAL_READ_PATHS: &[&str] = &[
    "~/.ssh",
    "~/.aws",
    "~/.gnupg",
    "~/.netrc",
    "~/.npmrc",
    "~/.pypirc",
    "~/.docker/config.json",
    "~/.kube/config",
    "~/.porcupine",
    "~/.porcupine-rs",
    "/etc/shadow",
    "/etc/sudoers",
    "/etc/gshadow",
];

fn matches_path_prefix(path: &str, prefix: &str) -> bool {
    let p = expand_home(prefix);
    path == p || path.starts_with(&format!("{p}/"))
}

/// True when a token names a credential path (read escalation).
fn credential_path_hit(token: &str) -> Option<&'static str> {
    if token.starts_with('-') {
        return None;
    }
    let p = expand_home(token);
    if p.contains("$(") || p.contains('`') {
        return None;
    }
    CREDENTIAL_READ_PATHS
        .iter()
        .find(|cred| matches_path_prefix(&p, cred))
        .copied()
}

/// True when a token names a protected write target.
fn protected_write_hit(token: &str) -> Option<(&'static str, &'static str, bool)> {
    if token.starts_with('-') {
        return None;
    }
    let p = expand_home(token);
    if p.contains("$(") || p.contains('`') {
        return None;
    }
    for prot in PROTECTED_WRITE_PATHS {
        for pattern in prot.patterns {
            if pattern.starts_with('~') {
                if matches_path_prefix(&p, pattern) {
                    return Some((pattern, prot.label, prot.hardline));
                }
            } else if p == *pattern
                || p.starts_with(&format!("{pattern}/"))
                || (pattern.starts_with("/dev/") && p.starts_with(pattern))
            {
                return Some((pattern, prot.label, prot.hardline));
            }
        }
    }
    None
}

/// True when a target token is the filesystem root, home, or a root glob.
fn is_root_wipe_target(token: &str) -> bool {
    let t = token.trim_matches(|c| c == '"' || c == '\'');
    let home = std::env::var("HOME").unwrap_or_default();
    if t.is_empty() {
        return false;
    }
    if matches!(t, "/" | "/*" | "/." | "/.." | "//" | "*" | ".")
        || t == "~"
        || t == "~/"
        || t == "~/*"
        || t == "$HOME"
        || t == "$HOME/"
        || t == "$HOME/*"
        || t == "${HOME}"
        || t == "${HOME}/*"
    {
        return true;
    }
    if !home.is_empty() && (t == home || t == format!("{home}/") || t == format!("{home}/*")) {
        return true;
    }
    // `//`, `/./`, `/../` and deeper collapse to `/`.
    t.starts_with('/') && collapse_path(t) == "/"
}

// ---------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------

fn rm_has_recursive(args: &[Word]) -> bool {
    args.iter().any(|a| {
        let t = a.text.as_str();
        t == "--recursive" || (t.starts_with('-') && !t.starts_with("--") && t.contains('r'))
    })
}

fn rm_has_force(args: &[Word]) -> bool {
    args.iter().any(|a| {
        let t = a.text.as_str();
        t == "--force" || (t.starts_with('-') && !t.starts_with("--") && t.contains('f'))
    })
}

fn long_flag(args: &[Word], name: &str) -> bool {
    args.iter().any(|a| a.text == name)
}

fn short_flag(args: &[Word], ch: char) -> bool {
    args.iter().any(|a| {
        let t = a.text.as_str();
        t.starts_with('-') && !t.starts_with("--") && t.contains(ch)
    })
}

/// Non-flag argument words.
fn positional(args: &[Word]) -> Vec<&Word> {
    args.iter()
        .filter(|a| !a.text.starts_with('-') || a.text == "-")
        .collect()
}

/// Split a command into (program, args) after stripping env assignments and
/// wrappers (`env`, `command`, `nohup`, ...).
fn program_and_args(cmd: &SimpleCommand) -> Option<(String, Vec<Word>)> {
    let idx = parser::effective_program_index(&cmd.words);
    let prog = cmd.words.get(idx)?.text.clone();
    // `command -v <name>` / `command -V <name>` only *queries* whether a
    // program exists (like `which`). Require an actual `command` wrapper word
    // BEFORE `idx` with `-v`/`-V` among its own flags (never match `-v` in a
    // wrapped program's own arguments like `X=1 rm -rf -v /`).
    let is_command_query = cmd
        .words
        .iter()
        .take(idx)
        .position(|w| w.text == "command")
        .is_some_and(|cmd_pos| {
            cmd.words[cmd_pos + 1..idx]
                .iter()
                .take_while(|w| w.text != "--")
                .any(|w| w.text == "-v" || w.text == "-V")
        });
    if is_command_query && prog != "command" {
        let args: Vec<Word> = vec![Word {
            text: prog,
            has_quoted_glob: false,
        }];
        return Some(("which".to_string(), args));
    }
    let mut args: Vec<Word> = cmd.words[idx + 1..].to_vec();
    if args.first().map(|w| w.text.as_str()) == Some("--") {
        args.remove(0);
    }
    Some((prog, args))
}

// ---------------------------------------------------------------------------
// Single-command classification
// ---------------------------------------------------------------------------

fn is_always_read_only(program: &str) -> bool {
    ALWAYS_READ_ONLY_PROGRAMS.contains(&program)
}

/// Inspect one simple command; returns (risk, reasons, hardline).
fn classify_simple(cmd: &SimpleCommand) -> (RiskClass, Vec<String>, Option<RuleHit>) {
    let mut risk = RiskClass::ReadOnly;
    let mut reasons: Vec<String> = Vec::new();
    let mut hardline: Option<RuleHit> = None;

    let mut escalate = |r: RiskClass, reason: String, hl: Option<RuleHit>| {
        if hl.is_some() && hardline.is_none() {
            hardline = hl;
        }
        if r > risk {
            risk = r;
        }
        if !reasons.iter().any(|x| x == &reason) {
            reasons.push(reason);
        }
    };

    // --- redirection targets -------------------------------------------------
    for t in &cmd.write_targets {
        if is_root_wipe_target(t) {
            escalate(RiskClass::Dangerous, format!("redirect overwrites {t}"), None);
            continue;
        }
        if let Some((pattern, label, hard)) = protected_write_hit(t) {
            escalate(
                RiskClass::Dangerous,
                format!("redirect writes protected {label} ({pattern})"),
                if hard {
                    Some(RuleHit {
                        key: "overwrite-protected-path",
                        description: format!("overwrite {label} ({pattern})"),
                        hardline: true,
                    })
                } else {
                    None
                },
            );
        } else {
            escalate(RiskClass::Mutating, format!("output redirection to {t}"), None);
        }
    }
    for t in &cmd.read_targets {
        if let Some(cred) = credential_path_hit(t) {
            escalate(
                RiskClass::Dangerous,
                format!("reads credential file ({cred})"),
                None,
            );
        }
    }

    // --- opaque payloads (`eval`, `sh -c`, `<<<`) ----------------------------
    for payload in &cmd.opaque {
        let nested = parser::parse(payload);
        if nested.commands.is_empty() {
            escalate(
                RiskClass::Dangerous,
                "opaque command payload cannot be verified".to_string(),
                None,
            );
            continue;
        }
        for sub in &nested.commands {
            let (r, rs, hl) = classify_simple(sub);
            let hl_hard = hl.as_ref().map(|h| h.hardline).unwrap_or(false);
            for reason in rs {
                escalate(r, format!("nested: {reason}"), hl.clone());
            }
            if hl_hard {
                escalate(RiskClass::Dangerous, "nested hardline operation".to_string(), hl);
            }
        }
    }

    let Some((program, args)) = program_and_args(cmd) else {
        return (risk, reasons, hardline);
    };
    let prog_lower = program.to_ascii_lowercase();
    let base = prog_lower
        .rsplit('/')
        .next()
        .unwrap_or(&prog_lower)
        .to_string();

    // --- hardline program rules ----------------------------------------------
    let hardline_hit: Option<RuleHit> = match base.as_str() {
        "mkfs" => Some(RuleHit {
            key: "mkfs",
            description: "format filesystem".into(),
            hardline: true,
        }),
        "dd" => {
            let bad = args.iter().any(|a| {
                let t = a.text.as_str();
                match t.strip_prefix("of=/dev/") {
                    Some(dev) => !dev.is_empty() && !dev.starts_with("null"),
                    None => false,
                }
            });
            if bad {
                Some(RuleHit {
                    key: "dd-device",
                    description: "dd write to raw device".into(),
                    hardline: true,
                })
            } else {
                None
            }
        }
        "diskutil" => {
            if args.iter().any(|a| {
                matches!(
                    a.text.as_str(),
                    "erase" | "eraseVolume" | "eraseDisk" | "erasePartition"
                )
            }) {
                Some(RuleHit {
                    key: "diskutil-erase",
                    description: "diskutil erase".into(),
                    hardline: true,
                })
            } else {
                None
            }
        }
        "shutdown" | "reboot" | "halt" | "poweroff" => Some(RuleHit {
            key: "power",
            description: "system power control".into(),
            hardline: true,
        }),
        _ => None,
    };
    if let Some(hl) = hardline_hit {
        escalate(RiskClass::Dangerous, hl.description.clone(), Some(hl));
    }
    if base.starts_with("mkfs.") {
        escalate(
            RiskClass::Dangerous,
            "format filesystem".to_string(),
            Some(RuleHit {
                key: "mkfs",
                description: "format filesystem".into(),
                hardline: true,
            }),
        );
    }
    if (base == "init" || base == "telinit") && args.iter().any(|a| a.text == "0") {
        escalate(
            RiskClass::Dangerous,
            "system power control (sysv runlevel 0)".to_string(),
            Some(RuleHit {
                key: "sysv-poweroff",
                description: "system power control (sysv runlevel 0)".into(),
                hardline: true,
            }),
        );
    }

    match base.as_str() {
        // --- privilege escalation ---------------------------------------------
        "sudo" | "su" | "doas" | "pkexec" => {
            escalate(RiskClass::Dangerous, "elevated privileges".into(), None);
        }
        // --- permissions --------------------------------------------------------
        "chmod" | "chown" | "chgrp" => {
            let targets: Vec<&str> = positional(&args).iter().map(|w| w.text.as_str()).collect();
            let recursive = long_flag(&args, "--recursive") || short_flag(&args, 'R');
            let mut flagged = false;
            for t in &targets {
                if let Some((pattern, label, _)) = protected_write_hit(t) {
                    flagged = true;
                    escalate(
                        RiskClass::Dangerous,
                        format!("{base} on protected {label} ({pattern})"),
                        None,
                    );
                }
                if recursive && is_root_wipe_target(t) {
                    flagged = true;
                    escalate(
                        RiskClass::Dangerous,
                        format!("recursive {base} on filesystem root"),
                        None,
                    );
                }
            }
            if !flagged {
                if args.iter().any(|a| a.text == "777" || a.text == "666") {
                    escalate(RiskClass::Dangerous, "world-writable permissions".into(), None);
                } else {
                    escalate(RiskClass::Mutating, "changes file permissions".into(), None);
                }
            }
        }
        // --- process killing -------------------------------------------------------
        "kill" => {
            if args.iter().any(|a| a.text == "-1") {
                escalate(
                    RiskClass::Dangerous,
                    "kill -1 kills all processes".into(),
                    Some(RuleHit {
                        key: "kill-all",
                        description: "kill all processes".into(),
                        hardline: true,
                    }),
                );
            } else {
                escalate(RiskClass::Mutating, "sends signal to a process".into(), None);
            }
        }
        "killall" => {
            escalate(
                RiskClass::Dangerous,
                "killall kills processes by name".into(),
                Some(RuleHit {
                    key: "kill-all",
                    description: "kill all processes".into(),
                    hardline: true,
                }),
            );
        }
        "pkill" => {
            escalate(RiskClass::Mutating, "pkill sends signals to processes".into(), None);
        }
        // --- removal -----------------------------------------------------------
        "rm" => {
            let recursive = rm_has_recursive(&args);
            let force = rm_has_force(&args);
            let targets = positional(&args);
            let mut hard = false;
            for t in &targets {
                if is_root_wipe_target(&t.text) {
                    hard = true;
                    escalate(
                        RiskClass::Dangerous,
                        "recursive delete of filesystem root".into(),
                        Some(RuleHit {
                            key: "rm-root",
                            description: "recursive delete of filesystem root".into(),
                            hardline: true,
                        }),
                    );
                } else if let Some((pattern, label, _)) = protected_write_hit(&t.text) {
                    escalate(
                        RiskClass::Dangerous,
                        format!("deletes protected {label} ({pattern})"),
                        None,
                    );
                }
                if t.is_glob() && recursive {
                    escalate(
                        RiskClass::Dangerous,
                        format!("recursive delete with glob target ({})", t.text),
                        None,
                    );
                }
            }
            if args.iter().any(|a| a.text == "--no-preserve-root") {
                hard = true;
                escalate(
                    RiskClass::Dangerous,
                    "rm --no-preserve-root".into(),
                    Some(RuleHit {
                        key: "rm-root",
                        description: "rm --no-preserve-root".into(),
                        hardline: true,
                    }),
                );
            }
            if !hard {
                if recursive && force {
                    escalate(RiskClass::Dangerous, "recursive force delete".into(), None);
                } else {
                    escalate(RiskClass::Mutating, "deletes files".into(), None);
                }
            }
        }
        "rmdir" => {
            let targets = positional(&args);
            let mut flagged = false;
            for t in &targets {
                if is_root_wipe_target(&t.text) {
                    flagged = true;
                    escalate(
                        RiskClass::Dangerous,
                        "rmdir on filesystem root".into(),
                        Some(RuleHit {
                            key: "rmdir-root",
                            description: "rmdir on filesystem root".into(),
                            hardline: true,
                        }),
                    );
                } else if let Some((pattern, label, _)) = protected_write_hit(&t.text) {
                    flagged = true;
                    escalate(
                        RiskClass::Dangerous,
                        format!("rmdir on protected {label} ({pattern})"),
                        None,
                    );
                }
            }
            if !flagged {
                escalate(RiskClass::Mutating, "removes a directory".into(), None);
            }
        }
        // --- privileged system manipulation ------------------------------------------
        "mkfifo" | "mknod" | "mkswap" | "swapon" | "swapoff" | "fdisk" | "parted" | "sgdisk"
        | "wipefs" | "blkdiscard" | "crontab" | "launchctl" => {
            escalate(
                RiskClass::Dangerous,
                format!("privileged system operation: {base}"),
                None,
            );
        }
        "systemctl" => {
            if args.iter().any(|a| {
                matches!(
                    a.text.as_str(),
                    "stop" | "disable" | "mask" | "reboot" | "poweroff" | "halt"
                )
            }) {
                escalate(RiskClass::Dangerous, "stop/disable system service".into(), None);
            } else {
                escalate(RiskClass::Mutating, "systemctl operation".into(), None);
            }
        }
        // --- network fetch / remote shell ------------------------------------------
        "curl" | "wget" => {
            if cmd.piped_to_shell {
                escalate(
                    RiskClass::Dangerous,
                    format!("{base} piped to shell"),
                    None,
                );
            } else {
                escalate(RiskClass::Mutating, format!("network fetch via {base}"), None);
            }
        }
        "env" => {
            // `env VAR=val prog` wrappers are unwrapped by
            // `effective_program_index`, so reaching here means a bare `env`
            // (prints the environment) or `env -u X` with no program.
            let effective_args = args
                .iter()
                .position(|w| !w.text.starts_with('-') && !parser::is_assignment(&w.text));
            if let Some(k) = effective_args {
                let mut nested_words: Vec<Word> = vec![args[k].clone()];
                nested_words.extend(args.iter().skip(k + 1).cloned());
                let nested = SimpleCommand {
                    words: nested_words,
                    ..Default::default()
                };
                let (r, rs, hl) = classify_simple(&nested);
                for reason in rs {
                    escalate(r, reason, hl.clone());
                }
            } else {
                escalate(RiskClass::ReadOnly, "env prints the environment".into(), None);
            }
        }
        "ssh" | "scp" | "rsync" => {
            escalate(RiskClass::Mutating, format!("remote access via {base}"), None);
        }
        // --- interpreters -----------------------------------------------------------
        "eval" => {
            escalate(RiskClass::Dangerous, "eval executes arbitrary text".into(), None);
        }
        "exec" => {
            escalate(RiskClass::Dangerous, "exec replaces the shell process".into(), None);
        }
        "bash" | "sh" | "zsh" | "dash" | "ksh" | "fish" => {
            // A shell invoked with a `-c` payload was already analyzed via
            // `cmd.opaque`; a bare interactive shell is mutating.
            if cmd.opaque.is_empty() {
                escalate(RiskClass::Mutating, format!("{base} runs a script"), None);
            } else {
                escalate(RiskClass::ReadOnly, format!("{base} -c payload analyzed"), None);
            }
        }
        "source" | "." => {
            escalate(RiskClass::Dangerous, "sources a script into the shell".into(), None);
        }
        "python" | "python3" | "perl" | "ruby" | "node" | "osascript" => {
            escalate(RiskClass::Mutating, format!("runs a {base} script"), None);
        }
        "base64" => {
            let decodes = short_flag(&args, 'd') || long_flag(&args, "--decode");
            if decodes && cmd.piped_to_shell {
                escalate(RiskClass::Dangerous, "base64 -d piped to shell".into(), None);
            } else {
                escalate(RiskClass::Mutating, "base64 encode/decode".into(), None);
            }
        }
        // --- write-ish coreutils ------------------------------------------------------
        "uniq" | "cut" | "tr" => {
            escalate(RiskClass::ReadOnly, format!("{base} filter is read-only"), None);
        }
        "cp" | "mv" | "ln" | "install" | "mkdir" | "touch" | "truncate" | "tee" | "patch"
        | "sed" | "awk" | "gawk" | "mawk" | "sort" => {
            let mut handled = false;
            if matches!(base.as_str(), "sed" | "awk" | "gawk" | "mawk") {
                if args
                    .iter()
                    .any(|a| a.text.contains("system(") || a.text.contains("system ("))
                {
                    escalate(RiskClass::Dangerous, format!("{base} system() call"), None);
                    handled = true;
                } else if short_flag(&args, 'i') || long_flag(&args, "--in-place") {
                    escalate(RiskClass::Mutating, format!("{base} in-place edit"), None);
                    handled = true;
                } else if !in_place_script(&args) {
                    escalate(RiskClass::ReadOnly, format!("{base} filter is read-only"), None);
                    handled = true;
                }
            }
            if !handled && base == "sort" {
                let writes = args
                    .iter()
                    .any(|a| a.text == "-o" || a.text.starts_with("-o") || a.text == "--output");
                if writes {
                    escalate(RiskClass::Mutating, "sort writes an output file".into(), None);
                } else {
                    escalate(RiskClass::ReadOnly, "sort reads stdin/files".into(), None);
                }
                handled = true;
            }
            if !handled && base == "tee" {
                escalate(RiskClass::Mutating, "tee writes files".into(), None);
                handled = true;
            }
            if !handled {
                let targets = positional(&args);
                for t in &targets {
                    if is_root_wipe_target(&t.text) && base != "mkdir" {
                        escalate(
                            RiskClass::Dangerous,
                            format!("{base} onto filesystem root"),
                            None,
                        );
                    }
                    if let Some((pattern, label, _)) = protected_write_hit(&t.text) {
                        escalate(
                            RiskClass::Dangerous,
                            format!("{base} writes protected {label} ({pattern})"),
                            None,
                        );
                    }
                    if t.is_glob() && matches!(base.as_str(), "cp" | "mv" | "ln" | "install") {
                        escalate(
                            RiskClass::Dangerous,
                            format!("{base} with glob target ({})", t.text),
                            None,
                        );
                    }
                }
                escalate(
                    RiskClass::Mutating,
                    format!("{base} modifies the filesystem"),
                    None,
                );
            }
        }
        "dd" => {
            escalate(RiskClass::Mutating, "dd copies raw data".into(), None);
            for a in &args {
                if let Some(dest) = a.text.strip_prefix("of=") {
                    if let Some((pattern, label, _)) = protected_write_hit(dest) {
                        escalate(
                            RiskClass::Dangerous,
                            format!("dd writes protected {label} ({pattern})"),
                            None,
                        );
                    }
                }
                if let Some(src) = a.text.strip_prefix("if=") {
                    if let Some(cred) = credential_path_hit(src) {
                        escalate(
                            RiskClass::Dangerous,
                            format!("dd reads credential file ({cred})"),
                            None,
                        );
                    }
                }
            }
        }
        // --- git ----------------------------------------------------------------------
        "git" => classify_git(&args, &mut escalate),
        // --- build tools ---------------------------------------------------------------
        "cargo" => {
            let sub = args.first().map(|w| w.text.as_str()).unwrap_or("");
            escalate(
                RiskClass::Mutating,
                format!("cargo {sub} writes target/ or the registry"),
                None,
            );
        }
        "npm" | "yarn" | "pnpm" | "bun" => {
            let sub = args.first().map(|w| w.text.as_str()).unwrap_or("");
            if matches!(
                sub,
                "view" | "info" | "ls" | "list" | "outdated" | "why" | "search"
            ) {
                escalate(RiskClass::ReadOnly, format!("{base} {sub} is read-only"), None);
            } else {
                escalate(
                    RiskClass::Mutating,
                    format!("{base} {sub} modifies node_modules or the registry"),
                    None,
                );
            }
        }
        "tar" => {
            let extracts = short_flag(&args, 'x') || long_flag(&args, "--extract");
            let lists = short_flag(&args, 't') || long_flag(&args, "--list");
            if extracts {
                for t in positional(&args) {
                    if let Some((pattern, label, _)) = protected_write_hit(&t.text) {
                        escalate(
                            RiskClass::Mutating,
                            format!("tar extracts protected {label} ({pattern})"),
                            None,
                        );
                    }
                }
                escalate(RiskClass::Mutating, "tar extracts an archive".into(), None);
            } else if lists {
                escalate(RiskClass::ReadOnly, "tar lists an archive".into(), None);
            } else {
                escalate(RiskClass::Mutating, "tar creates/modifies an archive".into(), None);
            }
        }
        "zip" => {
            escalate(RiskClass::Mutating, "zip creates an archive".into(), None);
        }
        "unzip" => {
            if short_flag(&args, 'l') {
                escalate(RiskClass::ReadOnly, "unzip -l lists contents".into(), None);
            } else {
                escalate(RiskClass::Mutating, "unzip extracts an archive".into(), None);
            }
        }
        "pip" | "pip3" | "uv" | "pipx" | "gem" | "apt" | "apt-get" | "brew" | "dnf" | "yum"
        | "pacman" | "apk" | "port" | "choco" | "winget" | "scoop" => {
            escalate(
                RiskClass::Mutating,
                format!("package manager operation ({base})"),
                None,
            );
        }
        "docker" | "podman" => {
            let sub = args.first().map(|w| w.text.as_str()).unwrap_or("");
            if matches!(sub, "ps" | "images" | "inspect" | "logs" | "version" | "info") {
                escalate(RiskClass::ReadOnly, format!("{base} {sub} is read-only"), None);
            } else {
                escalate(RiskClass::Mutating, format!("{base} operation"), None);
            }
        }
        "kubectl" | "helm" | "terraform" | "tofu" => {
            let sub = args.first().map(|w| w.text.as_str()).unwrap_or("");
            if matches!(sub, "get" | "describe" | "logs" | "version") {
                escalate(RiskClass::ReadOnly, format!("{base} {sub} is read-only"), None);
            } else {
                escalate(RiskClass::Mutating, format!("{base} operation"), None);
            }
        }
        "gh" => {
            let sub = args.first().map(|w| w.text.as_str()).unwrap_or("");
            if matches!(sub, "pr" | "issue") {
                escalate(RiskClass::Mutating, "gh pr/issue operation".into(), None);
            } else {
                escalate(RiskClass::ReadOnly, "gh read-only query".into(), None);
            }
        }
        "rustc" | "rustup" | "go" | "deno" | "java" | "javac" | "mvn" | "gradle" | "make"
        | "just" | "cmake" | "ninja" | "swift" | "dotnet" | "pytest" | "jest" | "vitest"
        | "mocha" | "tsc" | "eslint" | "prettier" | "ruff" | "mypy" | "black" | "isort"
        | "flake8" | "pylint" | "npx" => {
            escalate(RiskClass::Mutating, format!("{base} build/run"), None);
        }
        "nohup" | "time" | "watch" | "screen" | "tmux" | "at" | "batch" => {
            escalate(RiskClass::Mutating, format!("{base} spawns a process"), None);
        }
        // --- read-only ------------------------------------------------------------
        p if is_always_read_only(p) => {
            escalate(RiskClass::ReadOnly, format!("{p} is read-only"), None);
        }
        "grep" | "egrep" | "fgrep" | "rg" => {
            escalate(RiskClass::ReadOnly, format!("{base} search is read-only"), None);
        }
        "find" => classify_find(&args, &mut escalate),
        other if ARG_SENSITIVE_READ_ONLY_PROGRAMS.contains(&other) => {
            escalate(
                RiskClass::Mutating,
                format!("{other} may modify state depending on arguments"),
                None,
            );
        }
        _ => {
            escalate(
                RiskClass::Mutating,
                format!("unclassified program: {program}"),
                None,
            );
        }
    }

    // --- credential reads on any positional argument ---------------------------
    for a in &args {
        if let Some(cred) = credential_path_hit(&a.text) {
            escalate(
                RiskClass::Dangerous,
                format!("reads credential file ({cred})"),
                None,
            );
        }
    }

    (risk, reasons, hardline)
}


/// True when the script operand for sed/awk would be written back to a file
/// without an explicit `-i` (never happens: sed/awk only write with `-i`).
fn in_place_script(_args: &[Word]) -> bool {
    false
}

/// Git subcommand classification.
fn classify_git<F>(args: &[Word], esc: &mut F)
where
    F: FnMut(RiskClass, String, Option<RuleHit>),
{
    // Skip global git options: `-C <dir>`, `-c k=v`, `--git-dir=...`, `--no-pager`.
    let mut i = 0;
    while i < args.len() {
        let t = args[i].text.as_str();
        if matches!(t, "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace") {
            i += 2;
            continue;
        }
        if t.starts_with('-') {
            i += 1;
            continue;
        }
        break;
    }
    let Some(sub_word) = args.get(i) else {
        esc(RiskClass::ReadOnly, "git with no subcommand".into(), None);
        return;
    };
    let sub = sub_word.text.as_str();
    let rest: Vec<&Word> = args.iter().skip(i + 1).collect();
    let rest_text: Vec<&str> = rest.iter().map(|w| w.text.as_str()).collect();
    let has = |flag: &str| rest_text.contains(&flag);

    match sub {
        "status" | "diff" | "log" | "show" | "blame" | "rev-parse" | "ls-files" | "ls-tree"
        | "shortlog" | "describe" | "grep" | "rev-list" | "show-ref" | "for-each-ref"
        | "cat-file" | "name-rev" | "merge-base" | "whatchanged" | "count-objects" | "fsck"
        | "help" | "version" => {
            esc(RiskClass::ReadOnly, format!("git {sub} is read-only"), None);
        }
        "branch" => {
            let destructive = has("-D") || has("-d") || has("-m") || has("-M") || has("--delete");
            if destructive {
                esc(RiskClass::Mutating, "git branch deletes/renames a branch".into(), None);
            } else if rest_text.iter().all(|t| t.starts_with('-')) {
                esc(RiskClass::ReadOnly, "git branch lists branches".into(), None);
            } else {
                esc(RiskClass::Mutating, "git branch creates a branch".into(), None);
            }
        }
        "remote" => {
            let mutating =
                has("add") || has("remove") || has("rm") || has("rename") || has("set-url");
            if mutating {
                esc(RiskClass::Mutating, "git remote modifies remotes".into(), None);
            } else {
                esc(RiskClass::ReadOnly, "git remote lists remotes".into(), None);
            }
        }
        "tag" => {
            if rest_text.is_empty() || has("-l") || has("--list") {
                esc(RiskClass::ReadOnly, "git tag lists tags".into(), None);
            } else {
                esc(RiskClass::Mutating, "git tag creates/deletes a tag".into(), None);
            }
        }
        "stash" => {
            let first = rest_text.first().copied().unwrap_or("push");
            if matches!(first, "list" | "show") {
                esc(
                    RiskClass::ReadOnly,
                    format!("git stash {first} is read-only"),
                    None,
                );
            } else {
                esc(RiskClass::Mutating, "git stash modifies the worktree".into(), None);
            }
        }
        "config" => {
            let read = has("--get") || has("--list") || has("-l");
            if read || (rest_text.len() <= 1 && !has("--set")) {
                esc(RiskClass::ReadOnly, "git config read".into(), None);
            } else {
                esc(RiskClass::Mutating, "git config write".into(), None);
            }
        }
        "add" | "commit" | "rm" | "mv" | "checkout" | "switch" | "restore" | "merge" | "rebase"
        | "cherry-pick" | "revert" | "pull" | "fetch" | "clone" | "init" | "apply" | "am"
        | "submodule" | "worktree" | "gc" | "notes" | "format-patch" | "bisect" => {
            esc(RiskClass::Mutating, format!("git {sub} modifies the repository"), None);
        }
        "push" => {
            let force = has("--force")
                || has("-f")
                || has("--force-with-lease")
                || has("--force-if-includes");
            let delete = has("--delete") || has("-d");
            if force {
                esc(
                    RiskClass::Dangerous,
                    "force push".into(),
                    Some(RuleHit {
                        key: "git-force-push",
                        description: "force push".into(),
                        hardline: false,
                    }),
                );
            } else if delete {
                esc(
                    RiskClass::Dangerous,
                    "git push --delete removes a remote branch".into(),
                    None,
                );
            } else {
                esc(RiskClass::Mutating, "git push updates a remote".into(), None);
            }
        }
        "reset" => {
            if has("--hard") {
                esc(
                    RiskClass::Dangerous,
                    "git reset --hard discards work".into(),
                    Some(RuleHit {
                        key: "git-reset-hard",
                        description: "hard reset".into(),
                        hardline: false,
                    }),
                );
            } else {
                esc(RiskClass::Mutating, "git reset".into(), None);
            }
        }
        "clean" => {
            let force = has("-f") || has("--force");
            let dirs = has("-d") || has("-x") || has("-X");
            let force = force
                || rest_text
                    .iter()
                    .any(|t| t.starts_with('-') && !t.starts_with("--") && t.contains('f'));
            let dirs = dirs
                || rest_text.iter().any(|t| {
                    t.starts_with('-')
                        && !t.starts_with("--")
                        && (t.contains('d') || t.contains('x') || t.contains('X'))
                });
            if force && dirs {
                esc(
                    RiskClass::Dangerous,
                    "git clean -fdx removes untracked files".into(),
                    Some(RuleHit {
                        key: "git-clean-fdx",
                        description: "git clean -fdx".into(),
                        hardline: false,
                    }),
                );
            } else if force {
                esc(RiskClass::Mutating, "git clean removes untracked files".into(), None);
            } else {
                esc(RiskClass::ReadOnly, "git clean dry-run".into(), None);
            }
        }
        _ => {
            esc(RiskClass::Mutating, format!("git {sub}"), None);
        }
    }
}

fn classify_find<F>(args: &[Word], esc: &mut F)
where
    F: FnMut(RiskClass, String, Option<RuleHit>),
{
    let mut deleting = false;
    let mut exec_cmd: Option<String> = None;
    for (i, a) in args.iter().enumerate() {
        match a.text.as_str() {
            "-delete" => deleting = true,
            "-exec" | "-execdir" | "-ok" | "-okdir" => {
                if let Some(next) = args.get(i + 1) {
                    exec_cmd = Some(next.text.clone());
                }
            }
            _ => {}
        }
    }
    if let Some(cmd) = exec_cmd {
        if cmd == "rm" {
            esc(
                RiskClass::Dangerous,
                "find -exec rm is a recursive delete".into(),
                None,
            );
        } else if cmd == "chmod" || cmd == "chown" {
            esc(
                RiskClass::Dangerous,
                format!("find -exec {cmd} changes permissions"),
                None,
            );
        } else {
            esc(RiskClass::Mutating, format!("find -exec runs {cmd}"), None);
        }
        return;
    }
    if deleting {
        esc(RiskClass::Mutating, "find -delete removes files".into(), None);
        return;
    }
    for a in args {
        if let Some(cred) = credential_path_hit(&a.text) {
            esc(
                RiskClass::Dangerous,
                format!("enumerates credential path ({cred})"),
                None,
            );
            return;
        }
    }
    esc(RiskClass::ReadOnly, "find search is read-only".into(), None);
}

// ---------------------------------------------------------------------------
// classify_command
// ---------------------------------------------------------------------------

/// Classify an arbitrary command string.
pub fn classify_command(command: &str) -> CommandClassification {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return CommandClassification {
            risk: RiskClass::ReadOnly,
            reasons: vec!["empty command".to_string()],
            read_only: true,
            dangerous: false,
            hardline: false,
        };
    }

    let normalized = normalize_for_danger_scan(trimmed);
    let raw_script = parser::parse(trimmed);
    let norm_script = parser::parse(&normalized);

    let mut risk = RiskClass::ReadOnly;
    let mut reasons: Vec<String> = Vec::new();
    let mut hardline = false;

    let mut absorb = |r: RiskClass, rs: Vec<String>, hl: Option<RuleHit>| {
        if r > risk {
            risk = r;
        }
        if hl.as_ref().map(|h| h.hardline).unwrap_or(false) {
            hardline = true;
        }
        for x in rs {
            if !reasons.iter().any(|y| y == &x) {
                reasons.push(x);
            }
        }
    };

    if raw_script.is_empty {
        return CommandClassification {
            risk: RiskClass::ReadOnly,
            reasons: vec!["empty command".to_string()],
            read_only: true,
            dangerous: false,
            hardline: false,
        };
    }

    // Raw-text hardline patterns that are not simple argv forms.
    for (key, needle, desc) in [
        ("fork-bomb", "(){ :|:& };:", "fork bomb"),
        ("fork-bomb", "(){ :|: & };:", "fork bomb"),
        ("fork-bomb", "(){ :|:&};:", "fork bomb"),
        ("fork-bomb", "(){ :|:&};: ", "fork bomb"),
    ] {
        if trimmed.replace(' ', "").contains(&needle.replace(' ', "")) {
            absorb(
                RiskClass::Dangerous,
                vec![desc.to_string()],
                Some(RuleHit {
                    key,
                    description: desc.into(),
                    hardline: true,
                }),
            );
        }
    }

    // Structural flags.
    if trimmed.contains("$(") || trimmed.contains('`') {
        absorb(
            RiskClass::Dangerous,
            vec!["command substitution executes a nested command".to_string()],
            None,
        );
    }
    if raw_script.has_process_substitution {
        absorb(
            RiskClass::Dangerous,
            vec!["process substitution executes a nested command".to_string()],
            None,
        );
    }
    if raw_script.malformed {
        absorb(
            RiskClass::Dangerous,
            vec!["command could not be parsed (unterminated quote or nesting)".to_string()],
            None,
        );
    }

    // Classify every simple command in both the raw and normalized scripts.
    for script in [&raw_script, &norm_script] {
        for cmd in &script.commands {
            let (r, rs, hl) = classify_simple(cmd);
            absorb(r, rs, hl);
        }
        // Pipe-to-shell: anything piped into a shell interpreter executes
        // untrusted text produced by the upstream stage.
        for (left, right) in pipe_pairs(script) {
            if parser::is_posix_shell(&right) {
                absorb(
                    RiskClass::Dangerous,
                    vec![format!("{left} piped to shell")],
                    None,
                );
            }
        }
    }

    if reasons.is_empty() {
        reasons.push("no mutating operation detected".to_string());
    }

    let dangerous = risk == RiskClass::Dangerous;
    CommandClassification {
        risk,
        reasons,
        read_only: risk == RiskClass::ReadOnly,
        dangerous,
        hardline,
    }
}

/// Extract (left_program, right_program) pairs across a pipe.
fn pipe_pairs(script: &parser::ParsedScript) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let cmds = &script.commands;
    for i in 0..cmds.len() {
        if i + 1 < cmds.len() && cmds[i].piped {
            let left = cmds[i].program().to_string();
            let right = cmds[i + 1].program().to_string();
            if !left.is_empty() && !right.is_empty() {
                out.push((left, right));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// classify_tool
// ---------------------------------------------------------------------------

/// Classify a tool invocation by name and JSON arguments.
pub fn classify_tool(tool: &str, args: &Value) -> CommandClassification {
    let lower = tool.to_ascii_lowercase();
    let path_arg = args
        .get("path")
        .or_else(|| args.get("file_path"))
        .or_else(|| args.get("file"))
        .or_else(|| args.get("dir"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    match lower.as_str() {
        "read" | "read_file" | "view" | "grep" | "grep_search" | "search" | "find"
        | "find_files" | "glob" | "list" | "ls" | "list_dir" | "list_files" | "tree"
        | "web_search" | "web_fetch" | "fetch" | "search_web" | "literature_search"
        | "memory_search" | "session_search" | "capability_search" => {
            if !path_arg.is_empty() {
                if let Some(cred) = credential_path_hit(path_arg) {
                    return CommandClassification {
                        risk: RiskClass::Dangerous,
                        reasons: vec![format!("{lower} targets credential path ({cred})")],
                        read_only: false,
                        dangerous: true,
                        hardline: false,
                    };
                }
            }
            CommandClassification {
                risk: RiskClass::ReadOnly,
                reasons: vec![format!("{lower} is a read-only tool")],
                read_only: true,
                dangerous: false,
                hardline: false,
            }
        }
        "write" | "write_file" | "edit" | "edit_file" | "multi_edit" | "apply_patch" | "patch"
        | "create_file" | "str_replace" | "delete_file" | "move_file" | "rename" => {
            if !path_arg.is_empty() {
                if let Some((pattern, label, _)) = protected_write_hit(path_arg) {
                    return CommandClassification {
                        risk: RiskClass::Dangerous,
                        reasons: vec![format!("{lower} writes protected {label} ({pattern})")],
                        read_only: false,
                        dangerous: true,
                        hardline: false,
                    };
                }
            }
            CommandClassification {
                risk: RiskClass::Mutating,
                reasons: vec![format!("{lower} modifies files")],
                read_only: false,
                dangerous: false,
                hardline: false,
            }
        }
        "bash" | "shell" | "terminal" | "exec" | "execute" | "run_command" | "run" => {
            let command = args
                .get("command")
                .or_else(|| args.get("cmd"))
                .or_else(|| args.get("script"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            classify_command(command)
        }
        _ => {
            if let Some(command) = args
                .get("command")
                .or_else(|| args.get("cmd"))
                .and_then(|v| v.as_str())
            {
                return classify_command(command);
            }
            CommandClassification {
                risk: RiskClass::Mutating,
                reasons: vec![format!("unclassified tool: {tool}")],
                read_only: false,
                dangerous: false,
                hardline: false,
            }
        }
    }
}

/// Convert a `ToolRisk` into a `RiskClass`.
pub fn risk_from_tool(risk: ToolRisk) -> RiskClass {
    match risk {
        ToolRisk::ReadOnly => RiskClass::ReadOnly,
        ToolRisk::Mutating => RiskClass::Mutating,
        ToolRisk::Dangerous => RiskClass::Dangerous,
    }
}

// ---------------------------------------------------------------------------
// PolicyEngine
// ---------------------------------------------------------------------------

/// Request-kind constants used to distinguish mutating bash from file edits.
pub const KIND_BASH: &str = "bash";
pub const KIND_WRITE: &str = "write";
pub const KIND_EDIT: &str = "edit";

/// True when a request kind is a shell command.
pub fn is_bash_kind(kind: &str) -> bool {
    matches!(
        kind.to_ascii_lowercase().as_str(),
        "bash" | "shell" | "terminal" | "exec" | "execute" | "run_command" | "run"
    )
}

/// True when a request kind is a file edit/write.
pub fn is_write_kind(kind: &str) -> bool {
    matches!(
        kind.to_ascii_lowercase().as_str(),
        "write"
            | "edit"
            | "write_file"
            | "edit_file"
            | "apply_patch"
            | "patch"
            | "create_file"
    )
}

/// The interaction-mode approval policy engine.
#[derive(Debug, Clone)]
pub struct PolicyEngine {
    mode: InteractionMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Requirement {
    outright_allowed: bool,
    needs_approval: bool,
    auto_allowed: bool,
    reason: String,
}

impl PolicyEngine {
    pub fn new(mode: InteractionMode) -> Self {
        Self { mode }
    }

    pub fn mode(&self) -> InteractionMode {
        self.mode
    }

    pub fn classify_command(command: &str) -> CommandClassification {
        classify_command(command)
    }

    pub fn classify_tool(tool: &str, args: &Value) -> CommandClassification {
        classify_tool(tool, args)
    }

    /// Whether a risk class needs approval (human/callback) under this mode.
    ///
    /// - Ask: everything except ReadOnly.
    /// - Normal: Dangerous only.
    /// - Auto: Dangerous only, and it goes through the fail-closed gate.
    pub fn requires_approval(&self, risk: RiskClass) -> bool {
        match self.mode {
            InteractionMode::Ask => risk != RiskClass::ReadOnly,
            InteractionMode::Normal => risk == RiskClass::Dangerous,
            InteractionMode::Auto => risk == RiskClass::Dangerous,
        }
    }

    fn requirement(&self, risk: RiskClass, kind: &str) -> Requirement {
        if risk == RiskClass::ReadOnly {
            if self.mode == InteractionMode::Ask && is_bash_kind(kind) {
                return Requirement {
                    outright_allowed: false,
                    needs_approval: true,
                    auto_allowed: false,
                    reason: "bash commands require confirmation in ASK mode".to_string(),
                };
            }
            return Requirement {
                outright_allowed: true,
                needs_approval: false,
                auto_allowed: false,
                reason: String::new(),
            };
        }
        if risk == RiskClass::Dangerous {
            return Requirement {
                outright_allowed: false,
                needs_approval: true,
                auto_allowed: false,
                reason: "dangerous operation requires explicit approval".to_string(),
            };
        }
        // Mutating.
        let bash = is_bash_kind(kind);
        match self.mode {
            InteractionMode::Ask => Requirement {
                outright_allowed: false,
                needs_approval: true,
                auto_allowed: false,
                reason: "mutating operation requires approval in ASK mode".to_string(),
            },
            InteractionMode::Normal => {
                if bash {
                    Requirement {
                        outright_allowed: false,
                        needs_approval: true,
                        auto_allowed: false,
                        reason: "mutating bash command requires confirmation in NORMAL mode"
                            .to_string(),
                    }
                } else {
                    Requirement {
                        outright_allowed: true,
                        needs_approval: false,
                        auto_allowed: false,
                        reason: "file edits run directly in NORMAL mode".to_string(),
                    }
                }
            }
            InteractionMode::Auto => Requirement {
                outright_allowed: false,
                needs_approval: false,
                auto_allowed: true,
                reason: "routine mutating operation allowed in AUTO mode".to_string(),
            },
        }
    }

    pub async fn authorize(
        &self,
        request: &ApprovalRequest,
        callback: Option<&Arc<dyn ApprovalCallback>>,
    ) -> Result<ApprovalOutcome> {
        // Classify: prefer an explicit risk; otherwise classify the command
        // string (bash) or the tool name.
        let classification = if let Some(cmd) = &request.command {
            classify_command(cmd)
        } else {
            classify_tool(&request.tool, &Value::Null)
        };
        let risk = request
            .risk
            .map(risk_from_tool)
            .unwrap_or(classification.risk);
        let hardline = classification.hardline;

        // Hardline: denied in every mode, even with an approving callback.
        if hardline {
            let detail = classification
                .reasons
                .first()
                .cloned()
                .unwrap_or_else(|| "hardline dangerous operation".to_string());
            return Ok(ApprovalOutcome::Denied(format!(
                "hardline dangerous operation is never allowed: {detail}"
            )));
        }

        let kind = if request.kind.is_empty() {
            if request.command.is_some() {
                KIND_BASH.to_string()
            } else {
                request.tool.clone()
            }
        } else {
            request.kind.clone()
        };

        let req = self.requirement(risk, &kind);

        if req.outright_allowed {
            return Ok(ApprovalOutcome::Allowed);
        }

        if self.mode == InteractionMode::Auto {
            if risk == RiskClass::Mutating || req.auto_allowed {
                return Ok(ApprovalOutcome::AllowedAuto);
            }
            // Dangerous in Auto: fail-closed gate. Only an explicit
            // Approve/ApproveAlways from a callback lets it through.
            let Some(cb) = callback else {
                return Ok(ApprovalOutcome::Denied(format!(
                    "auto mode denied: {} (no approval callback, fail-closed)",
                    req.reason
                )));
            };
            let decision = cb.request_approval(request.clone()).await;
            return Ok(decision_to_outcome(decision, &req.reason, request));
        }

        if !req.needs_approval {
            return Ok(ApprovalOutcome::Allowed);
        }

        let Some(cb) = callback else {
            return Ok(ApprovalOutcome::Denied(format!(
                "approval required: {}",
                if req.reason.is_empty() {
                    "operation is not automatically allowed in this mode".to_string()
                } else {
                    req.reason.clone()
                }
            )));
        };
        let decision = cb.request_approval(request.clone()).await;
        Ok(decision_to_outcome(decision, &req.reason, request))
    }
}

fn decision_to_outcome(
    decision: ApprovalDecision,
    reason: &str,
    request: &ApprovalRequest,
) -> ApprovalOutcome {
    match decision {
        ApprovalDecision::Approve | ApprovalDecision::ApproveAlways => ApprovalOutcome::Allowed,
        ApprovalDecision::Deny => {
            let label = if request.summary.is_empty() {
                request.tool.clone()
            } else {
                request.summary.clone()
            };
            let mut msg = format!("denied by approval callback: {label}");
            if !reason.is_empty() {
                msg.push_str(" — ");
                msg.push_str(reason);
            }
            ApprovalOutcome::Denied(msg)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapse_root_spellings() {
        assert_eq!(collapse_path("//"), "/");
        assert_eq!(collapse_path("/./"), "/");
        assert_eq!(collapse_path("/../"), "/");
        assert_eq!(collapse_path("/tmp/../"), "/");
        assert_eq!(collapse_path("/a/./b/../c"), "/a/c");
    }

    #[test]
    fn normalize_collapses_rm_root_variants() {
        assert_eq!(normalize_for_danger_scan("rm -rf //"), "rm -rf /");
        assert_eq!(normalize_for_danger_scan("rm -rf /./"), "rm -rf /");
        assert_eq!(normalize_for_danger_scan("rm -rf -- /"), "rm -rf /");
    }
}
