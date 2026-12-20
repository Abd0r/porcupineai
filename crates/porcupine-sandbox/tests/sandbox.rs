use porcupine_sandbox::{
    build_bwrap_args, escape_sbpl_string, probe_sandbox, sandbox_profile,
    sandbox_profile_with_options, wrap_command, SandboxBackend,
};
use std::path::Path;

#[test]
fn profile_escaping_and_injection() {
    // A workspace path with quotes and backslashes must be escaped in the SBPL
    // literal, never inject new rules.
    let ws = Path::new("/tmp/evil\" (allow default) \"\\x");
    let profile = sandbox_profile(ws);
    // The injected `(allow default)` must appear only inside an escaped string
    // literal, i.e. as \" (allow default) \", not as a bare rule.
    for line in profile.lines() {
        let trimmed = line.trim();
        assert!(
            !trimmed.starts_with("(allow default)"),
            "injected rule escaped into bare text: {line}"
        );
    }
    assert!(profile.contains("\\\""), "quotes escaped: {profile}");
    assert!(profile.contains("\\\\"), "backslashes escaped: {profile}");
    // Every allow line must be well formed (balanced).
    for line in profile.lines() {
        assert_eq!(line.matches('(').count(), line.matches(')').count(), "unbalanced: {line}");
    }
}

#[test]
fn profile_contains_key_rules() {
    let ws = Path::new("/tmp/p-ws");
    let p = sandbox_profile(ws);
    assert!(p.starts_with("(version 1)"));
    assert!(p.contains("(deny default)"));
    assert!(p.contains("(deny network*)"));
    assert!(p.contains("file-read*"));
    assert!(p.contains("file-write*"));
    assert!(p.contains("process-exec*"));
    assert!(p.contains("process-fork"));
    assert!(p.contains("/private/tmp"));
    assert!(p.contains("/dev"));
    let p2 = sandbox_profile_with_options(ws, true);
    assert!(p2.contains("(allow network*)"));
    assert!(!p2.contains("(deny network*)"));
}

#[test]
fn profile_rejects_control_chars_by_falling_back() {
    let ws = Path::new("/tmp/bad\n(allow default)");
    let p = sandbox_profile(ws);
    assert!(p.contains("(deny default)"));
    assert!(!p.contains("(allow default)"));
    assert!(escape_sbpl_string("/tmp/bad\nx").is_err());
}

#[test]
fn bwrap_args_pure() {
    let a = build_bwrap_args(Path::new("/tmp/ws"), false);
    assert_eq!(
        &a[0..3],
        &["--ro-bind".to_string(), "/".to_string(), "/".to_string()]
    );
    let joined = a.join(" ");
    assert!(joined.contains("--bind /tmp/ws /tmp/ws"));
    assert!(joined.contains("--dev /dev"));
    assert!(joined.contains("--proc /proc"));
    assert!(joined.contains("--tmpfs /tmp"));
    assert!(joined.contains("--unshare-net"));
    assert!(joined.contains("--chdir /tmp/ws"));
    assert_eq!(a.last().unwrap(), "--");

    let b = build_bwrap_args(Path::new("/tmp/ws"), true);
    assert!(!b.join(" ").contains("--unshare-net"));
}

#[test]
fn probe_returns_consistent_data() {
    let a = probe_sandbox();
    if a.available {
        assert_ne!(a.backend, SandboxBackend::None);
        if a.backend == SandboxBackend::Seatbelt || a.backend == SandboxBackend::Bwrap {
            assert!(a.program.is_some(), "backend {} should name a program", a.backend);
        }
    } else {
        assert_eq!(a.backend, SandboxBackend::None);
    }
    println!("probe: {a:?}");
}

#[test]
fn wrap_command_disabled_passthrough() {
    let ws = Path::new("/tmp/ws");
    let spec = wrap_command("echo", &["hi".to_string()], ws, false).unwrap();
    assert_eq!(spec.program, "echo");
    assert_eq!(spec.args, vec!["hi".to_string()]);
    assert_eq!(spec.backend, SandboxBackend::None);
}

#[test]
fn wrap_command_enabled_matches_probe() {
    let ws = Path::new("/tmp/ws");
    let probe = probe_sandbox();
    let res = wrap_command("echo", &["hi".to_string()], ws, true);
    match probe.backend {
        SandboxBackend::Seatbelt => {
            let spec = res.unwrap();
            assert_eq!(spec.program, "/usr/bin/sandbox-exec");
            assert_eq!(spec.args[0], "-p");
            assert!(spec.args[1].contains("(deny default)"));
            assert_eq!(spec.args[2], "echo");
            assert_eq!(spec.args[3], "hi");
            assert_eq!(spec.backend, SandboxBackend::Seatbelt);
        }
        SandboxBackend::Bwrap => {
            let spec = res.unwrap();
            assert!(spec.program.ends_with("bwrap"));
            let joined = spec.args.join(" ");
            assert!(joined.contains("--ro-bind / /"));
            assert!(joined.ends_with("-- echo hi"));
            assert_eq!(spec.backend, SandboxBackend::Bwrap);
        }
        SandboxBackend::Landlock => {
            let spec = res.unwrap();
            assert_eq!(spec.program, "echo");
            assert_eq!(spec.backend, SandboxBackend::Landlock);
        }
        SandboxBackend::None => {
            let err = res.unwrap_err();
            assert!(err.to_string().contains("sandbox"), "{err}");
        }
    }
}

#[test]
fn seatbelt_profile_actually_runs_when_available() {
    // Only meaningful on macOS with sandbox-exec: run a trivial command under
    // the generated profile.
    if probe_sandbox().backend != SandboxBackend::Seatbelt {
        return;
    }
    let ws = std::env::temp_dir().join("porcupine-sbx-test-ws");
    std::fs::create_dir_all(&ws).unwrap();
    let profile = sandbox_profile(&ws);
    let out = std::process::Command::new("/usr/bin/sandbox-exec")
        .args(["-p", &profile, "/bin/echo", "sandbox-ok"])
        .output();
    match out {
        Ok(o) => {
            let stdout = String::from_utf8_lossy(&o.stdout);
            let stderr = String::from_utf8_lossy(&o.stderr);
            println!("status={:?} stdout={stdout:?} stderr={stderr:?}", o.status);
            assert!(o.status.success(), "sandbox-exec failed: {stderr}");
            assert!(stdout.contains("sandbox-ok"));
        }
        Err(e) => panic!("failed to spawn sandbox-exec: {e}"),
    }
    // And the profile must deny writing outside the workspace and /tmp.
    let outside = "/var/tmp/porcupine-sbx-should-not-exist";
    let _ = std::fs::remove_file(outside);
    let o = std::process::Command::new("/usr/bin/sandbox-exec")
        .args(["-p", &profile, "/bin/sh", "-c", &format!("touch {outside}")])
        .output()
        .unwrap();
    println!("outside write status={:?}", o.status);
    assert!(!std::path::Path::new(outside).exists(), "write outside workspace should be denied");
    let _ = std::fs::remove_dir_all(&ws);
}


#[test]
fn profile_escapes_path_with_newline_and_control_chars() {
    // A workspace containing a newline must never produce a second rule line.
    let ws = Path::new("/tmp/evil\n(allow file-write* (subpath \"/\"))");
    let profile = sandbox_profile(ws);
    let lines: Vec<&str> = profile.lines().collect();
    assert!(lines.len() <= 4, "fallback profile must be tiny: {profile:?}");
    assert!(profile.contains("(deny default)"));
    assert!(!profile.contains("allow file-write*"));
}

#[test]
fn profile_escapes_quotes_and_backslashes_without_injection() {
    let ws = Path::new(r#"/tmp/ws" (allow default) "x\"#);
    let p = sandbox_profile(ws);
    // No bare `(allow default)` rule line.
    for line in p.lines() {
        assert!(!line.trim().starts_with("(allow default)"), "injection: {line}");
    }
    // Balanced parens on every line (escaped quotes don't break structure).
    for line in p.lines() {
        assert_eq!(line.matches('(').count(), line.matches(')').count(), "unbalanced: {line}");
    }
    assert!(p.contains(r#"\"#), "quotes escaped: {p}");
}

#[test]
fn profile_is_deterministic() {
    let ws = Path::new("/tmp/deterministic-ws");
    assert_eq!(sandbox_profile(ws), sandbox_profile(ws));
    assert_eq!(
        sandbox_profile_with_options(ws, false),
        sandbox_profile_with_options(ws, false)
    );
}

#[test]
fn profile_allows_workspace_reads_and_writes_only_there() {
    let ws = Path::new("/tmp/only-ws");
    let p = sandbox_profile(ws);
    // Workspace appears in both the read and the write rule.
    let write_line = p.lines().find(|l| l.starts_with("(allow file-write*")).unwrap();
    assert!(write_line.contains("/tmp/only-ws"), "{write_line}");
    assert!(write_line.contains("/tmp"));
    assert!(write_line.contains("/private/tmp"));
    assert!(write_line.contains("/dev/null"));
    let read_line = p.lines().find(|l| l.starts_with("(allow file-read*")).unwrap();
    assert!(read_line.contains("/usr"), "{read_line}");
    assert!(read_line.contains("/tmp/only-ws"));
    // A path outside the workspace is not granted write access directly.
    assert!(!write_line.contains("/usr"));
    assert!(!write_line.contains("/etc"));
}

#[test]
fn bwrap_args_with_spaces_in_workspace() {
    let a = build_bwrap_args(Path::new("/tmp/my workspace/project"), false);
    let joined = a.join("\u{1}");
    assert!(joined.contains("--bind\u{1}/tmp/my workspace/project\u{1}/tmp/my workspace/project"));
    assert!(joined.contains("--chdir\u{1}/tmp/my workspace/project"));
    // Each arg is a separate element, never one joined string.
    assert!(a.iter().any(|s| s == "/tmp/my workspace/project"));
}

#[test]
fn wrap_command_never_panics_for_odd_inputs() {
    for (prog, args) in [
        ("", vec![]),
        ("/bin/sh", vec!["-c".to_string(), "echo hi".to_string()]),
        ("echo", vec!["".to_string()]),
    ] {
        for enabled in [false, true] {
            let _ = wrap_command(prog, &args, Path::new("/nonexistent/ws"), enabled);
        }
    }
}

#[test]
fn probe_is_stable_across_calls() {
    let a = probe_sandbox();
    let b = probe_sandbox();
    assert_eq!(a, b);
}

#[test]
fn escape_sbpl_string_round_trips_simple_paths() {
    assert_eq!(escape_sbpl_string("/tmp/ws").unwrap(), "/tmp/ws");
    assert_eq!(escape_sbpl_string("a\"b\\c").unwrap(), "a\\\"b\\\\c");
    assert!(escape_sbpl_string("a\nb").is_err());
    assert!(escape_sbpl_string("a\rb").is_err());
    assert!(escape_sbpl_string("a\0b").is_err());
}

#[test]
fn sandbox_backend_labels() {
    assert_eq!(SandboxBackend::Seatbelt.label(), "seatbelt");
    assert_eq!(SandboxBackend::Bwrap.label(), "bwrap");
    assert_eq!(SandboxBackend::Landlock.label(), "landlock");
    assert_eq!(SandboxBackend::None.label(), "none");
    assert_eq!(format!("{}", SandboxBackend::Seatbelt), "seatbelt");
}

#[test]
fn sandbox_availability_struct_is_inspectable() {
    let a = probe_sandbox();
    let _ = (a.available, a.backend, a.reason.clone(), a.program.clone());
    if a.available {
        assert!(!a.reason.is_empty());
    }
}
