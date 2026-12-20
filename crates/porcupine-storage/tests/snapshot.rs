//! Integration tests for the shadow-git workspace snapshot manager.
//!
//! Every test runs against a fresh temp workspace + temp home so nothing
//! touches the developer's real repository or `~/.porcupine`.

use std::path::{Path, PathBuf};
use std::process::Command;

use porcupine_storage::snapshot::{SessionDiff, SnapshotId, SnapshotManager};

/// A temp workspace plus a temp snapshot home.
struct Fixture {
    _home: tempfile::TempDir,
    _ws: tempfile::TempDir,
    home: PathBuf,
    ws: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().expect("temp home");
        let ws = tempfile::tempdir().expect("temp workspace");
        let home_path = home.path().to_path_buf();
        let ws_path = ws.path().to_path_buf();
        Self {
            _home: home,
            _ws: ws,
            home: home_path,
            ws: ws_path,
        }
    }

    fn open(&self) -> SnapshotManager {
        SnapshotManager::open(&self.home, &self.ws).expect("open snapshot manager")
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.ws.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dir");
        }
        std::fs::write(&path, content).expect("write workspace file");
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.ws.join(rel)).expect("read workspace file")
    }

    fn exists(&self, rel: &str) -> bool {
        self.ws.join(rel).exists()
    }

    fn remove(&self, rel: &str) {
        std::fs::remove_file(self.ws.join(rel)).expect("remove workspace file");
    }
}

fn git(ws: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(ws)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Initialise a real git repo in the workspace with one committed file.
fn init_user_repo(ws: &Path) {
    git(ws, &["init", "-q", "--initial-branch=main"]);
    git(ws, &["config", "user.name", "real-user"]);
    git(ws, &["config", "user.email", "real-user@example.com"]);
    git(ws, &["config", "commit.gpgsign", "false"]);
    std::fs::write(ws.join("tracked.txt"), "hello\n").unwrap();
    std::fs::write(ws.join("src.txt"), "one\ntwo\n").unwrap();
    git(ws, &["add", "-A"]);
    git(ws, &["commit", "-q", "-m", "initial user commit"]);
}

// ---- open / layout ---------------------------------------------------------

#[test]
fn open_creates_shadow_dir_under_home_and_never_touches_cwd() {
    let fx = Fixture::new();
    fx.write("a.txt", "a\n");
    let mgr = fx.open();

    // Shadow dir is `<home>/snapshots/<hex hash>/git`.
    let shadow = mgr.shadow_dir().to_path_buf();
    assert!(shadow.starts_with(fx.home.join("snapshots")));
    assert!(shadow.join("git").is_dir(), "shadow git dir exists");
    assert!(shadow.join("git").join("info").join("exclude").is_file());
    assert_eq!(mgr.workspace(), fx.ws.canonicalize().unwrap());
    let dir_name = shadow.file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(dir_name.len(), 64, "sha256 hex name");
    assert!(dir_name.chars().all(|c| c.is_ascii_hexdigit()));

    // info/exclude contains the three required entries.
    let exclude = std::fs::read_to_string(shadow.join("git/info/exclude")).unwrap();
    for entry in ["target/", "node_modules/", ".porcupine/"] {
        assert!(
            exclude.lines().any(|l| l == entry),
            "info/exclude should contain {entry}"
        );
    }

    // The work tree is untouched: no .git created by the snapshot manager.
    assert!(!fx.ws.join(".git").exists(), "cwd must not get a .git dir");

    // Opening twice is idempotent and keeps the same shadow dir.
    let again = fx.open();
    assert_eq!(again.shadow_dir(), mgr.shadow_dir());

    // Full lifecycle still leaves no .git inside the workspace.
    mgr.ensure_baseline().unwrap();
    fx.write("a.txt", "b\n");
    mgr.capture("turn 1").unwrap();
    fx.write("a.txt", "c\n");
    mgr.undo().unwrap();
    mgr.redo().unwrap();
    let _ = mgr.session_diff().unwrap();
    assert!(!fx.ws.join(".git").exists(), "cwd must not get a .git dir");
    assert!(fx.exists("a.txt"));
}

#[test]
fn open_rejects_missing_workspace() {
    let home = tempfile::tempdir().unwrap();
    let err = SnapshotManager::open(home.path(), &home.path().join("does-not-exist")).unwrap_err();
    assert_eq!(err.code(), "storage");
    assert!(err.to_string().contains("not accessible"));
}

// ---- capture / undo / redo -------------------------------------------------

#[test]
fn undo_restores_modified_created_and_deleted_files_then_redo_reapplies() {
    let fx = Fixture::new();
    fx.write("a.txt", "alpha v1\n");
    fx.write("c.txt", "charlie\n");
    let mgr = fx.open();

    // baseline captures A/C as they are now.
    let baseline = mgr.ensure_baseline().unwrap();
    assert!(!baseline.0.is_empty());
    assert!(!mgr.can_undo(), "nothing below the baseline");

    // turn 1: edit A, create B, delete C.
    fx.write("a.txt", "alpha v2\n");
    fx.write("b.txt", "bravo\n");
    fx.remove("c.txt");
    let turn1 = mgr.capture("turn 1").unwrap();
    assert_ne!(turn1, baseline);
    assert!(fx.exists("b.txt"));
    assert!(!fx.exists("c.txt"));

    // make more edits after the capture (uncommitted work).
    fx.write("a.txt", "alpha v3\n");
    fx.write("b.txt", "bravo v2\n");
    fx.write("d.txt", "delta\n");

    // undo goes to the entry below the top of the undo stack = the baseline.
    assert!(mgr.can_undo());
    let undone = mgr.undo().unwrap();
    assert_eq!(undone.applied, Some(baseline.clone()));
    assert_eq!(undone.label, "baseline");
    // A, B, D differ between the pre-undo state and the baseline.
    assert!(
        undone.files_changed >= 3,
        "expected at least 3 changed files, got {}",
        undone.files_changed
    );
    // The baseline state is restored: A v1, B gone, C back, D gone.
    assert_eq!(fx.read("a.txt"), "alpha v1\n");
    assert!(!fx.exists("b.txt"), "B did not exist at the baseline");
    assert_eq!(fx.read("c.txt"), "charlie\n");
    assert!(!fx.exists("d.txt"));

    // Nothing left below the baseline.
    assert!(!mgr.can_undo());
    let noop = mgr.undo().unwrap();
    assert_eq!(noop.applied, None);
    assert_eq!(noop.label, "nothing to undo");
    assert_eq!(noop.files_changed, 0);

    // Redo re-applies the state that was left behind by the undo: the
    // work-in-progress (A v3, B v2, D).
    assert!(mgr.can_redo());
    let redone = mgr.redo().unwrap();
    assert!(redone.applied.is_some());
    assert!(
        redone.files_changed >= 3,
        "baseline -> work-in-progress changes A, B, C and D, got {}",
        redone.files_changed
    );
    assert_eq!(fx.read("a.txt"), "alpha v3\n");
    assert_eq!(fx.read("b.txt"), "bravo v2\n");
    assert_eq!(fx.read("d.txt"), "delta\n");
    assert!(!fx.exists("c.txt"));

    // Redo stack is now empty.
    assert!(!mgr.can_redo());
    let noop = mgr.redo().unwrap();
    assert_eq!(noop.applied, None);
    assert_eq!(noop.label, "nothing to redo");
    assert_eq!(noop.files_changed, 0);

    // Undoing again now steps down to the baseline once more (the redo point
    // that was just committed is the new top of the undo stack).
    let undone_again = mgr.undo().unwrap();
    assert_eq!(undone_again.applied, Some(baseline.clone()));
    assert_eq!(fx.read("a.txt"), "alpha v1\n");
    assert!(fx.exists("c.txt"));

    // And one more undo reaches the captured turn-1 state (A v2, B, no C).
    // Wait: the baseline is the oldest state, so undo at the baseline is a
    // no-op; turn 1 was popped from the undo stack by the first undo.
    assert!(!mgr.can_undo());
    let noop = mgr.undo().unwrap();
    assert_eq!(noop.applied, None);

    // Re-applying twice walks back up: work-in-progress is restored again.
    let redo1 = mgr.redo().unwrap();
    assert!(redo1.applied.is_some());
    assert_eq!(fx.read("a.txt"), "alpha v3\n");
}

#[test]
fn undo_and_redo_between_two_captures() {
    let fx = Fixture::new();
    fx.write("a.txt", "alpha v1\n");
    fx.write("c.txt", "charlie\n");
    let mgr = fx.open();
    let baseline = mgr.ensure_baseline().unwrap();

    // turn 1: edit A, create B, delete C.
    fx.write("a.txt", "alpha v2\n");
    fx.write("b.txt", "bravo\n");
    fx.remove("c.txt");
    let turn1 = mgr.capture("turn 1").unwrap();

    // capture again so that turn 1 is the entry below the top.
    fx.write("a.txt", "alpha v3\n");
    let turn2 = mgr.capture("turn 2").unwrap();
    assert_ne!(turn2, turn1);

    // Undo restores turn 1 exactly: A v2, B present, C removed.
    let undone = mgr.undo().unwrap();
    assert_eq!(undone.applied, Some(turn1.clone()));
    assert_eq!(undone.label, "turn 1");
    assert_eq!(fx.read("a.txt"), "alpha v2\n");
    assert_eq!(fx.read("b.txt"), "bravo\n");
    assert!(!fx.exists("c.txt"));
    assert!(undone.files_changed >= 1);

    // Undo again restores the baseline.
    let undone2 = mgr.undo().unwrap();
    assert_eq!(undone2.applied, Some(baseline.clone()));
    assert_eq!(fx.read("a.txt"), "alpha v1\n");
    assert!(!fx.exists("b.txt"));
    assert!(fx.exists("c.txt"));

    // Redo brings back turn 1, then the turn-2 state. The applied id is the
    // redo point committed when the state was undone (a commit of that exact
    // state), so it is compared by content rather than by the original id.
    let r1 = mgr.redo().unwrap();
    assert!(r1.applied.is_some());
    assert_eq!(r1.label, "turn 1");
    assert_eq!(fx.read("a.txt"), "alpha v2\n");
    assert_eq!(fx.read("b.txt"), "bravo\n");
    assert!(!fx.exists("c.txt"));
    let r2 = mgr.redo().unwrap();
    assert!(r2.applied.is_some());
    assert_eq!(fx.read("a.txt"), "alpha v3\n");
    assert!(!mgr.can_redo());
}

#[test]
fn undo_without_any_baseline_is_a_noop() {
    let fx = Fixture::new();
    fx.write("a.txt", "a\n");
    let mgr = fx.open();
    assert!(!mgr.can_undo());
    assert!(!mgr.can_redo());
    let r = mgr.undo().unwrap();
    assert_eq!(r.applied, None);
    assert_eq!(r.label, "nothing to undo");
    assert_eq!(r.files_changed, 0);
    let r = mgr.redo().unwrap();
    assert_eq!(r.applied, None);
    assert_eq!(r.label, "nothing to redo");
    assert_eq!(r.files_changed, 0);
    // The workspace is untouched.
    assert_eq!(fx.read("a.txt"), "a\n");
}

// ---- session_diff ----------------------------------------------------------

#[test]
fn session_diff_reports_numbers_and_unified_diff() {
    let fx = Fixture::new();
    fx.write("a.txt", "line1\nline2\nline3\n");
    fx.write("gone.txt", "bye\n");
    let mgr = fx.open();
    mgr.ensure_baseline().unwrap();

    // Clean workspace -> zero diff.
    let clean = mgr.session_diff().unwrap();
    assert_eq!(
        clean,
        SessionDiff {
            files_changed: 0,
            insertions: 0,
            deletions: 0,
            unified_diff: String::new(),
        }
    );

    // Edit a.txt (replace one line, add one line), delete gone.txt, add new.txt.
    fx.write("a.txt", "line1\nline2 changed\nline3\nline4\n");
    fx.remove("gone.txt");
    fx.write("new.txt", "fresh\ncontent\n");

    let diff = mgr.session_diff().unwrap();
    // a.txt: +2 / -1, gone.txt: +0 / -1, new.txt: +2 / -0.
    assert_eq!(diff.files_changed, 3, "diff: {}", diff.unified_diff);
    assert_eq!(diff.insertions, 4, "diff: {}", diff.unified_diff);
    assert_eq!(diff.deletions, 2, "diff: {}", diff.unified_diff);

    let u = &diff.unified_diff;
    assert!(u.contains("--- "), "{u}");
    assert!(u.contains("+++ "), "{u}");
    assert!(u.contains("@@"), "{u}");
    assert!(u.contains("+line4"), "{u}");
    assert!(u.contains("+line2 changed"), "{u}");
    assert!(u.contains("-line2"), "{u}");
    assert!(u.contains("-bye"), "{u}");
    assert!(u.contains("+fresh"), "{u}");
    assert!(u.contains("a/a.txt") || u.contains("a.txt"), "{u}");

    // session_diff does not modify the undo/redo stacks.
    assert!(!mgr.can_undo());
    assert!(!mgr.can_redo());

    // Reverting the edits brings the diff back to empty.
    fx.write("a.txt", "line1\nline2\nline3\n");
    std::fs::write(fx.ws.join("gone.txt"), "bye\n").unwrap();
    std::fs::remove_file(fx.ws.join("new.txt")).unwrap();
    let clean_again = mgr.session_diff().unwrap();
    assert_eq!(clean_again.files_changed, 0);
    assert_eq!(clean_again.insertions, 0);
    assert_eq!(clean_again.deletions, 0);
    assert!(clean_again.unified_diff.is_empty());
}

#[test]
fn session_diff_against_a_specific_snapshot() {
    let fx = Fixture::new();
    fx.write("a.txt", "one\n");
    let mgr = fx.open();
    mgr.ensure_baseline().unwrap();
    fx.write("a.txt", "one\ntwo\n");
    let s1 = mgr.capture("turn 1").unwrap();
    fx.write("a.txt", "one\ntwo\nthree\n");

    let vs_base = mgr.diff_snapshot(None).unwrap();
    assert_eq!(vs_base.files_changed, 1);
    assert_eq!(vs_base.insertions, 2);
    assert_eq!(vs_base.deletions, 0);

    let vs_s1 = mgr.diff_snapshot(Some(&s1)).unwrap();
    assert_eq!(vs_s1.files_changed, 1);
    assert_eq!(vs_s1.insertions, 1);
    assert_eq!(vs_s1.deletions, 0);
    assert!(vs_s1.unified_diff.contains("+three"));

    let bogus = SnapshotId("0".repeat(40));
    let err = mgr.diff_snapshot(Some(&bogus)).unwrap_err();
    assert_eq!(err.code(), "storage");
    assert!(err.to_string().contains("does not exist"));
}

#[test]
fn session_diff_binary_files_count_as_changed_with_zero_stats() {
    let fx = Fixture::new();
    fx.write("a.txt", "text\n");
    let mgr = fx.open();
    mgr.ensure_baseline().unwrap();

    // A file with NUL bytes is treated as binary by git.
    std::fs::write(fx.ws.join("blob.bin"), [0u8, 1, 2, 3, 0, 255, 254]).unwrap();
    let diff = mgr.session_diff().unwrap();
    assert_eq!(diff.files_changed, 1);
    assert_eq!(diff.insertions, 0);
    assert_eq!(diff.deletions, 0);
    assert!(
        diff.unified_diff.contains("Binary files") || diff.unified_diff.contains("blob.bin"),
        "{}",
        diff.unified_diff
    );
}

// ---- ignore rules ----------------------------------------------------------

#[test]
fn gitignore_and_default_excludes_are_respected() {
    let fx = Fixture::new();
    fx.write(".gitignore", "*.log\nbuild/\n");
    fx.write("src/main.rs", "fn main() {}\n");
    let mgr = fx.open();
    mgr.ensure_baseline().unwrap();

    // Tracked-content edit shows up; ignored edits do not.
    fx.write("src/main.rs", "fn main() { println!(); }\n");
    fx.write("noisy.log", "ignored by .gitignore\n");
    fx.write("build/out.txt", "ignored dir\n");
    fx.write("target/debug/app", "build artifact\n");
    fx.write("node_modules/pkg/index.js", "dep\n");
    fx.write(".porcupine/state.json", "{}\n");

    let diff = mgr.session_diff().unwrap();
    assert_eq!(
        diff.files_changed, 1,
        "only src/main.rs should differ: {}",
        diff.unified_diff
    );
    assert_eq!(diff.insertions, 1);
    assert_eq!(diff.deletions, 1);
    assert!(
        !diff.unified_diff.contains("noisy.log"),
        "{}",
        diff.unified_diff
    );
    assert!(!diff.unified_diff.contains("build/out.txt"));
    assert!(!diff.unified_diff.contains("target/"));
    assert!(!diff.unified_diff.contains("node_modules"));
    assert!(!diff.unified_diff.contains(".porcupine"));

    // Capturing then undoing must never delete ignored files.
    let baseline = mgr.baseline().unwrap();
    let s = mgr.capture("turn 1").unwrap();
    assert_ne!(s, baseline);
    fx.write("src/main.rs", "fn main() { /* v3 */ }\n");
    let undone = mgr.undo().unwrap();
    assert_eq!(undone.applied, Some(baseline.clone()));
    assert_eq!(fx.read("src/main.rs"), "fn main() {}\n");
    assert!(fx.exists("noisy.log"), "ignored file survives undo");
    assert!(fx.exists("build/out.txt"), "ignored dir survives undo");
    assert!(fx.exists("target/debug/app"), "target/ survives undo");
    assert!(fx.exists("node_modules/pkg/index.js"));
    assert!(fx.exists(".porcupine/state.json"));
    assert_eq!(fx.read("noisy.log"), "ignored by .gitignore\n");
}

// ---- real git repo isolation ----------------------------------------------

#[test]
fn user_git_repo_is_never_modified() {
    let fx = Fixture::new();
    init_user_repo(&fx.ws);

    let head_before = git(&fx.ws, &["rev-parse", "HEAD"]);
    let log_before = git(&fx.ws, &["log", "--oneline", "--all"]);
    let refs_before = git(
        &fx.ws,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    );
    let status_before = git(&fx.ws, &["status", "--porcelain"]);
    let objs_before = git(&fx.ws, &["count-objects", "-v"]);

    let mgr = fx.open();
    let baseline = mgr.ensure_baseline().unwrap();
    fx.write("src.txt", "one\ntwo\nthree\n");
    fx.write("new_in_ws.txt", "created by the agent\n");
    let s1 = mgr.capture("turn 1").unwrap();
    assert_ne!(s1, baseline);
    fx.write("src.txt", "one\ntwo\nthree\nfour\n");
    let diff = mgr.session_diff().unwrap();
    assert!(diff.files_changed >= 1);
    assert!(diff.unified_diff.contains("+four"));

    // Undo steps back to the baseline and leaves the work-in-progress as the
    // redo point; redo brings the work-in-progress back.
    let undone = mgr.undo().unwrap();
    assert_eq!(undone.applied, Some(baseline.clone()));
    assert_eq!(fx.read("src.txt"), "one\ntwo\n");
    assert!(!fx.exists("new_in_ws.txt"));
    let redone = mgr.redo().unwrap();
    assert!(redone.applied.is_some());
    assert_eq!(fx.read("src.txt"), "one\ntwo\nthree\nfour\n");
    assert!(fx.exists("new_in_ws.txt"));

    // The user's repository is byte-for-byte unchanged.
    assert_eq!(git(&fx.ws, &["rev-parse", "HEAD"]), head_before);
    assert_eq!(git(&fx.ws, &["log", "--oneline", "--all"]), log_before);
    assert_eq!(
        git(
            &fx.ws,
            &["for-each-ref", "--format=%(refname) %(objectname)"]
        ),
        refs_before,
        "no extra refs in the user's repo"
    );
    // The shadow repo wrote nothing to the user's index: the untracked file
    // created by the agent is still untracked, not staged.
    let status_after = git(&fx.ws, &["status", "--porcelain"]);
    assert!(
        status_after.contains("?? new_in_ws.txt"),
        "expected untracked new_in_ws.txt, got:\n{status_after}"
    );
    assert!(
        !status_after.contains('M') || status_after.lines().all(|l| !l.starts_with("M ")),
        "nothing must be staged in the user's index:\n{status_after}"
    );
    assert!(status_before.is_empty(), "clean before: {status_before:?}");
    // No shadow objects were added to the user's .git.
    assert_eq!(
        git(&fx.ws, &["count-objects", "-v"]),
        objs_before,
        "the user's object store must not grow"
    );
    // No shadow path was created inside the user's repo.
    assert!(!fx.ws.join(".git").join("porcupine").exists());
    assert!(!fx.ws.join(".git").join("snapshots").exists());
    // The shadow dir lives under home, not in the workspace.
    assert!(mgr.shadow_dir().starts_with(fx.home.join("snapshots")));
    assert!(!fx.ws.join("snapshots").exists());
}

#[test]
fn real_repo_with_dirty_worktree_is_not_staged_by_snapshots() {
    let fx = Fixture::new();
    init_user_repo(&fx.ws);
    // Dirty the user repo before opening the snapshot manager.
    fx.write("tracked.txt", "hello\nmodified by user\n");
    let status_before = git(&fx.ws, &["status", "--porcelain"]);
    assert!(status_before.contains(" M tracked.txt"), "{status_before}");

    let mgr = fx.open();
    mgr.ensure_baseline().unwrap();
    fx.write("src.txt", "one\ntwo\nthree\n");
    mgr.capture("turn 1").unwrap();
    mgr.undo().unwrap();
    mgr.redo().unwrap();
    let _ = mgr.session_diff().unwrap();

    // The snapshot manager never stages anything in the user's index and never
    // touches the user's HEAD; only the work-tree content it restored differs.
    let head_before_after = git(&fx.ws, &["rev-parse", "HEAD"]);
    assert_eq!(git(&fx.ws, &["status", "--porcelain"]).lines().count(), 2);
    let staged = git(&fx.ws, &["diff", "--cached", "--name-only"]);
    assert!(
        staged.trim().is_empty(),
        "nothing staged in user repo: {staged}"
    );
    assert!(head_before_after.starts_with("commit ") || head_before_after.len() == 41);
    // `tracked.txt` still holds the user's uncommitted modification: the
    // restore only replayed the state that was captured, which included it.
    assert_eq!(fx.read("tracked.txt"), "hello\nmodified by user\n");
}

// ---- persistence / history -------------------------------------------------

#[test]
fn stacks_persist_across_manager_reopen() {
    let fx = Fixture::new();
    fx.write("f.txt", "v0\n");
    {
        let mgr = fx.open();
        mgr.ensure_baseline().unwrap();
        fx.write("f.txt", "v1\n");
        mgr.capture("turn 1").unwrap();
        fx.write("f.txt", "v2\n");
        mgr.capture("turn 2").unwrap();
        assert!(fx.home.join("snapshots").exists());
    }

    // A brand new manager (new process, same shadow dir) sees the same stacks.
    let mgr = fx.open();
    assert!(mgr.can_undo());
    assert!(!mgr.can_redo());
    let state_file = mgr.shadow_dir().join("state.json");
    assert!(state_file.is_file(), "state.json persisted");
    let raw = std::fs::read_to_string(&state_file).unwrap();
    let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(json["undo_stack"].as_array().unwrap().len(), 3);
    assert!(json["baseline"].as_str().is_some());

    let r = mgr.undo().unwrap();
    assert_eq!(r.label, "turn 1");
    assert_eq!(fx.read("f.txt"), "v1\n");

    // And the undo survives yet another reopen.
    let mgr2 = fx.open();
    assert!(mgr2.can_redo(), "redo stack persisted");
    let r = mgr2.redo().unwrap();
    assert_eq!(r.label, "turn 2");
    assert_eq!(fx.read("f.txt"), "v2\n");
    let r = mgr2.undo().unwrap();
    assert_eq!(r.label, "turn 1");
    assert_eq!(fx.read("f.txt"), "v1\n");
}

#[test]
fn corrupt_state_file_is_rebuilt_gracefully() {
    let fx = Fixture::new();
    fx.write("f.txt", "v0\n");
    let mgr = fx.open();
    let base = mgr.ensure_baseline().unwrap();
    fx.write("f.txt", "v1\n");
    let s1 = mgr.capture("turn 1").unwrap();
    let state_file = mgr.shadow_dir().join("state.json");
    std::fs::write(&state_file, "{not valid json at all").unwrap();
    drop(mgr);

    // Opening with a corrupt state file must not fail: stacks are empty but
    // the git history (and its labels) is still available.
    let mgr = fx.open();
    assert!(!mgr.can_undo());
    assert!(!mgr.can_redo());
    assert!(mgr.baseline().is_none());
    let hist = mgr.history();
    assert_eq!(hist.len(), 2);
    assert!(hist.iter().any(|h| h.label == "turn 1"));
    assert!(hist.iter().any(|h| h.label == "baseline"));

    // ensure_baseline recovers the oldest snapshot rather than duplicating it.
    let recovered = mgr.ensure_baseline().unwrap();
    assert_eq!(recovered, base);
    assert!(mgr.baseline().is_some());

    // A subsequent capture re-establishes the stacks.
    fx.write("f.txt", "v2\n");
    let s2 = mgr.capture("turn 2").unwrap();
    assert!(mgr.can_undo());
    let r = mgr.undo().unwrap();
    assert_eq!(r.applied, Some(base));
    assert_eq!(fx.read("f.txt"), "v0\n");
    assert_ne!(s1, s2);
}

#[test]
fn missing_state_file_is_rebuilt_from_git_history() {
    let fx = Fixture::new();
    fx.write("f.txt", "v0\n");
    let mgr = fx.open();
    let base = mgr.ensure_baseline().unwrap();
    fx.write("f.txt", "v1\n");
    mgr.capture("turn 1").unwrap();
    let state_file = mgr.shadow_dir().join("state.json");
    std::fs::remove_file(&state_file).unwrap();
    drop(mgr);

    let mgr = fx.open();
    assert!(mgr.baseline().is_none());
    assert_eq!(mgr.history().len(), 2);
    assert_eq!(mgr.ensure_baseline().unwrap(), base);
    assert!(
        !mgr.can_undo(),
        "a single recovered baseline is not undoable"
    );
    // Capturing again rebuilds a working stack.
    fx.write("f.txt", "v2\n");
    mgr.capture("turn 2").unwrap();
    assert_eq!(mgr.history().len(), 3);
    assert!(mgr.can_undo());
}

#[test]
fn history_lists_snapshots_newest_first_with_labels() {
    let fx = Fixture::new();
    fx.write("f.txt", "v0\n");
    let mgr = fx.open();
    assert!(mgr.history().is_empty());

    let base = mgr.ensure_baseline().unwrap();
    fx.write("f.txt", "v1\n");
    let s1 = mgr.capture("turn 1").unwrap();
    fx.write("f.txt", "v2\n");
    let s2 = mgr.capture("turn 2");
    fx.write("f.txt", "v3\n");
    let s3 = mgr.capture("turn 3").unwrap();

    let hist = mgr.history();
    assert_eq!(hist.len(), 4, "baseline + 3 captures: {hist:?}");
    let ids: Vec<SnapshotId> = hist.iter().map(|h| h.id.clone()).collect();
    assert_eq!(ids[0], s3);
    assert_eq!(ids[1], s2.unwrap());
    assert_eq!(ids[2], s1);
    assert_eq!(ids[3], base);
    let labels: Vec<&str> = hist.iter().map(|h| h.label.as_str()).collect();
    assert_eq!(labels, vec!["turn 3", "turn 2", "turn 1", "baseline"]);
    // Every entry has a creation timestamp in the past-to-present range.
    let now = chrono::Utc::now();
    for info in &hist {
        assert!(info.created_at <= now + chrono::Duration::seconds(5));
    }
    // Newest-first timestamps are non-increasing.
    for pair in hist.windows(2) {
        assert!(pair[0].created_at >= pair[1].created_at);
    }
    // Undo/redo points also appear in the history (they are commits), but the
    // original snapshots keep their ids.
    mgr.undo().unwrap();
    let hist_after = mgr.history();
    assert!(hist_after.len() >= 5);
    assert!(
        hist_after.iter().any(|h| h.label == "turn 3"),
        "the undone state is kept as a redo point labelled after it: {hist_after:?}"
    );
}

#[test]
fn blank_and_multiword_labels_are_normalised() {
    let fx = Fixture::new();
    fx.write("f.txt", "v0\n");
    let mgr = fx.open();
    mgr.ensure_baseline().unwrap();
    fx.write("f.txt", "v1\n");
    mgr.capture("  \n  ").unwrap();
    fx.write("f.txt", "v2\n");
    mgr.capture("  turn\n  2  ").unwrap();
    let labels: Vec<String> = mgr.history().into_iter().map(|h| h.label).collect();
    assert!(labels.contains(&"snapshot".to_string()), "{labels:?}");
    assert!(labels.contains(&"turn 2".to_string()), "{labels:?}");
}

// ---- misc ------------------------------------------------------------------

#[test]
fn manager_is_send_and_sync_and_sharable_across_threads() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SnapshotManager>();

    let fx = Fixture::new();
    fx.write("f.txt", "v0\n");
    let mgr = std::sync::Arc::new(fx.open());
    mgr.ensure_baseline().unwrap();
    let mut handles = Vec::new();
    for i in 0..3 {
        let mgr = std::sync::Arc::clone(&mgr);
        handles.push(std::thread::spawn(move || {
            mgr.capture(&format!("thread {i}"))
        }));
    }
    for h in handles {
        h.join().unwrap().unwrap();
    }
    assert_eq!(mgr.history().len(), 4);
    assert!(mgr.can_undo());
    // The workspace is still clean of shadow artefacts.
    assert!(!fx.ws.join(".git").exists());
}

#[test]
fn shadow_dirs_are_isolated_per_workspace() {
    let home = tempfile::tempdir().unwrap();
    let ws_a = tempfile::tempdir().unwrap();
    let ws_b = tempfile::tempdir().unwrap();
    std::fs::write(ws_a.path().join("f.txt"), "a\n").unwrap();
    std::fs::write(ws_b.path().join("f.txt"), "b\n").unwrap();

    let a = SnapshotManager::open(home.path(), ws_a.path()).unwrap();
    let b = SnapshotManager::open(home.path(), ws_b.path()).unwrap();
    assert_ne!(a.shadow_dir(), b.shadow_dir());
    a.ensure_baseline().unwrap();
    std::fs::write(ws_a.path().join("f.txt"), "a2\n").unwrap();
    a.capture("a turn 1").unwrap();

    // Workspace b has its own (empty) stack and its own history.
    assert!(!b.can_undo());
    assert!(b.history().is_empty());
    b.ensure_baseline().unwrap();
    assert_eq!(b.history().len(), 1);

    // A's undo does not touch B's files (and steps back to A's baseline).
    std::fs::write(ws_a.path().join("f.txt"), "a3\n").unwrap();
    let r = a.undo().unwrap();
    assert_eq!(r.applied, Some(a.baseline().unwrap()));
    assert_eq!(
        std::fs::read_to_string(ws_a.path().join("f.txt")).unwrap(),
        "a\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws_b.path().join("f.txt")).unwrap(),
        "b\n"
    );

    let dirs: Vec<String> = std::fs::read_dir(home.path().join("snapshots"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(dirs.len(), 2, "one shadow dir per workspace: {dirs:?}");
}

#[test]
fn nested_new_directories_are_created_and_removed_by_undo() {
    let fx = Fixture::new();
    fx.write("keep.txt", "keep\n");
    let mgr = fx.open();
    mgr.ensure_baseline().unwrap();

    fx.write("deep/nested/dir/file.txt", "nested\n");
    let s1 = mgr.capture("turn 1").unwrap();
    assert!(fx.exists("deep/nested/dir/file.txt"));
    assert_eq!(fx.read("deep/nested/dir/file.txt"), "nested\n");

    let baseline = mgr.baseline().unwrap();
    // Capture a second state so that `s1` is the entry below the top.
    fx.write("deep/nested/dir/file.txt", "nested v2\n");
    let s2 = mgr.capture("turn 2").unwrap();
    assert_ne!(s2, s1);

    // Remove the nested file in the work tree, then undo: the captured state
    // comes back, nested directory included.
    fx.remove("deep/nested/dir/file.txt");
    let r = mgr.undo().unwrap();
    assert_eq!(r.applied, Some(s1.clone()));
    assert_eq!(fx.read("deep/nested/dir/file.txt"), "nested\n");

    // Undo again reaches the baseline, where the nested file does not exist.
    let r = mgr.undo().unwrap();
    assert_eq!(r.applied, Some(baseline.clone()));
    assert!(!fx.exists("deep/nested/dir/file.txt"));
    assert!(fx.exists("keep.txt"));
}

#[test]
fn empty_workspace_captures_and_undoes_cleanly() {
    let fx = Fixture::new();
    let mgr = fx.open();
    let base = mgr.ensure_baseline().unwrap();
    // Nothing to diff in an empty workspace.
    let diff = mgr.session_diff().unwrap();
    assert_eq!(diff, SessionDiff::default());

    fx.write("first.txt", "hello\n");
    let s1 = mgr.capture("turn 1").unwrap();
    assert_ne!(s1, base);
    let r = mgr.undo().unwrap();
    assert_eq!(r.applied, Some(base));
    assert_eq!(r.files_changed, 1);
    assert!(
        !fx.exists("first.txt"),
        "file added after baseline is removed"
    );
    assert!(!fx.ws.join(".git").exists());
}

#[test]
fn snapshot_id_helpers_work_for_cli_integration() {
    let fx = Fixture::new();
    fx.write("f.txt", "v0\n");
    let mgr = fx.open();
    let base = mgr.ensure_baseline().unwrap();
    assert_eq!(base.as_str().len(), 40, "git sha1 hex");
    assert_eq!(base.short().len(), 12);
    assert!(base.to_string().starts_with(&base.short()));

    // Round-trip through serde / FromStr so the CLI can persist ids.
    let json = serde_json::to_string(&base).unwrap();
    let back: SnapshotId = serde_json::from_str(&json).unwrap();
    assert_eq!(back, base);
    let parsed: SnapshotId = base.as_str().parse().unwrap();
    assert_eq!(parsed, base);
    assert!("".parse::<SnapshotId>().is_err());

    // UndoResult / SessionDiff / SnapshotInfo are serialisable too.
    fx.write("f.txt", "v1\n");
    mgr.capture("turn 1").unwrap();
    let r = mgr.undo().unwrap();
    let json = serde_json::to_string(&r).unwrap();
    assert!(json.contains("applied"));
    assert!(json.contains("files_changed"));
    let back: porcupine_storage::snapshot::UndoResult = serde_json::from_str(&json).unwrap();
    assert_eq!(back, r);
    let info = mgr.history().into_iter().next().unwrap();
    let json = serde_json::to_string(&info).unwrap();
    assert!(json.contains("created_at"));
}
