//! Shadow-git workspace snapshots backing `/undo`, `/redo` and `/diff`.
//!
//! A [`SnapshotManager`] owns an isolated *shadow* git repository per
//! workspace. The shadow repository never touches the user's own `.git`:
//! every `git` invocation is run with `GIT_DIR=<shadow>/git` and
//! `GIT_WORK_TREE=<cwd>`, so the same code works for plain (non-git) folders
//! and leaves `cwd/.git` untouched (and never creates it).
//!
//! ## On-disk layout
//!
//! ```text
//! <home>/snapshots/<sha256(absolute canonical cwd) hex>/
//!     git/         # shadow git dir (objects, refs, info/exclude, ...)
//!     state.json   # undo stack, redo stack, baseline id, labels
//! ```
//!
//! `state.json` is rewritten atomically (temp file + rename) after every
//! mutation, so a fresh process opening the same shadow directory sees the
//! same undo/redo stacks. If `state.json` is missing or corrupt it is rebuilt
//! gracefully: the stacks come back empty, labels are recovered from the git
//! commit subjects, and the next [`SnapshotManager::ensure_baseline`] adopts
//! the oldest commit in the shadow history as the baseline (or captures a
//! fresh one when the shadow repo has no commits at all).
//!
//! ## Ignore rules
//!
//! `<shadow>/git/info/exclude` lists `target/`, `node_modules/` and
//! `.porcupine/` so build output never lands in a snapshot. The workspace's
//! own `.gitignore` files are honoured automatically because git evaluates
//! them relative to the work tree. Files that are ignored are never staged,
//! so an undo/redo restore (`git read-tree --reset -u <snapshot>`) never
//! deletes or rewrites them.
//!
//! ## Undo / redo semantics
//!
//! The undo stack is the snapshot history, oldest first, with
//! `undo_stack.last()` being the state the workspace is currently at; the redo
//! stack holds the states that were undone (newest last).
//!
//! * [`SnapshotManager::ensure_baseline`] captures the workspace as `baseline`
//!   once (when no usable baseline is recorded). The baseline is the anchor for
//!   [`SnapshotManager::session_diff`] and the oldest entry of the undo stack,
//!   so it can be undone *to* but never past.
//! * [`SnapshotManager::capture`] commits the whole work tree and pushes the
//!   new snapshot onto the undo stack, clearing the redo stack.
//! * [`SnapshotManager::undo`] (1) commits the *current* work tree as a redo
//!   point — a new shadow commit of the state being left behind, labelled with
//!   that state's label — and pushes it onto the redo stack; (2) restores the
//!   work tree and the shadow index to `undo_stack[len - 2]` with
//!   `git read-tree --reset -u <target>` (the work-tree half of
//!   `git reset --hard`, which does not move `HEAD`, so the redo point stays
//!   reachable from the shadow branch); (3) pops the undone snapshot from the
//!   undo stack. The undone snapshot stays in the shadow git history.
//! * [`SnapshotManager::redo`] is the mirror: restores the snapshot on top of
//!   the redo stack, pushes that same snapshot onto the undo stack, and pops it
//!   from the redo stack. Because a redo entry is a commit of exactly the state
//!   that was undone, `UndoResult.applied` for a `redo()` names that redo-point
//!   commit rather than the original capture id; use `label` to display it.
//! * Undo/redo are *no-ops* when there is nothing to do: `undo()` with fewer
//!   than two entries on the undo stack (i.e. at the baseline) returns
//!   `UndoResult { applied: None, label: "nothing to undo", files_changed: 0 }`
//!   and `redo()` with an empty redo stack returns the `"nothing to redo"`
//!   variant. Neither is an error and neither touches the work tree.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use chrono::{DateTime, TimeZone, Utc};
use porcupine_core::{PorcupineError, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Identifier of a workspace snapshot: the hex commit sha of the shadow
/// repository commit that holds the workspace state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotId(pub String);

impl SnapshotId {
    /// Borrow the raw commit sha.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The sha shortened for UI display (first 12 hex chars, or the whole id
    /// when it is shorter).
    pub fn short(&self) -> String {
        self.0.chars().take(12).collect()
    }

    /// Wrap a raw sha; convenient for callers that already hold a string.
    pub fn new(sha: impl Into<String>) -> Self {
        Self(sha.into())
    }
}

impl std::fmt::Display for SnapshotId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for SnapshotId {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl From<String> for SnapshotId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl AsRef<str> for SnapshotId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::str::FromStr for SnapshotId {
    type Err = PorcupineError;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(PorcupineError::Storage(
                "snapshot id must not be empty".to_string(),
            ));
        }
        Ok(Self(trimmed.to_string()))
    }
}

/// Outcome of [`SnapshotManager::undo`] / [`SnapshotManager::redo`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoResult {
    /// The snapshot that is now applied, or `None` when there was nothing to
    /// undo/redo (the operation is a no-op in that case).
    pub applied: Option<SnapshotId>,
    /// Human readable label of the applied snapshot (or `"nothing to undo"` /
    /// `"nothing to redo"` for a no-op).
    pub label: String,
    /// Number of tracked files that differ between the state before the
    /// operation and the restored snapshot.
    pub files_changed: usize,
}

/// One entry of [`SnapshotManager::history`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotInfo {
    pub id: SnapshotId,
    pub label: String,
    pub created_at: DateTime<Utc>,
}

/// Whole-workspace diff between the session baseline and the current work
/// tree (see [`SnapshotManager::session_diff`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SessionDiff {
    /// Number of files that differ (binary files count as one changed file
    /// with zero insertions and deletions).
    pub files_changed: usize,
    pub insertions: usize,
    pub deletions: usize,
    /// Unified diff (3 lines of context) produced by `git diff`, or the empty
    /// string when the work tree matches the baseline.
    pub unified_diff: String,
}

/// Shadow-git snapshot manager for one workspace directory.
///
/// `SnapshotManager` is `Send + Sync`: the stack state is guarded by a
/// [`Mutex`] so it can be shared behind an `Arc` by the agent runtime, the TUI
/// and the CLI.
pub struct SnapshotManager {
    home_dir: PathBuf,
    workspace: PathBuf,
    shadow: PathBuf,
    git_dir: PathBuf,
    state_path: PathBuf,
    state: Mutex<State>,
}

/// Contents of `<shadow>/state.json`.
///
/// A snapshot id is the sha of an immutable shadow-repo commit, so an id names
/// a workspace *state* and can be restored any number of times.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct State {
    /// Undo stack, oldest first: snapshots that were captured (or left behind
    /// by a `redo`) and can still be undone back to. `undo_stack[0]` is the
    /// baseline in a normal session; `undo_stack.last()` is the state the
    /// workspace is currently at.
    undo_stack: Vec<SnapshotId>,
    /// Redo stack, oldest first: states that were undone and can be re-applied.
    /// `redo_stack.last()` is what `redo()` restores next.
    redo_stack: Vec<SnapshotId>,
    /// The session baseline (the oldest snapshot captured for this shadow
    /// repo); anchor for [`SnapshotManager::session_diff`].
    baseline: Option<SnapshotId>,
    /// Labels keyed by snapshot id; also lets a corrupt/missing state file be
    /// rebuilt with meaningful labels from git history.
    labels: HashMap<String, String>,
}

impl State {
    /// Label for a snapshot, falling back to its short sha.
    fn label_of(&self, id: &SnapshotId) -> String {
        self.labels
            .get(&id.0)
            .cloned()
            .unwrap_or_else(|| id.short())
    }

    /// Record a label for a snapshot id.
    fn set_label(&mut self, id: &SnapshotId, label: impl Into<String>) {
        self.labels.insert(id.0.clone(), label.into());
    }
}

/// Entries written to `<shadow>/git/info/exclude`.
const EXCLUDE_ENTRIES: [&str; 3] = ["target/", "node_modules/", ".porcupine/"];

/// Max characters of git stderr kept in an error message.
const STDERR_LIMIT: usize = 2000;

impl SnapshotManager {
    /// Open (creating and initialising the shadow repository if needed) the
    /// snapshot manager for `cwd` under `home_dir`.
    ///
    /// The shadow directory is `<home_dir>/snapshots/<sha256(canonical cwd)>/`.
    /// Nothing is written inside `cwd`; a `.git` directory is never created
    /// there.
    pub fn open(home_dir: &Path, cwd: &Path) -> Result<Self> {
        let canonical_cwd = cwd.canonicalize().map_err(|e| {
            PorcupineError::Storage(format!(
                "snapshot workspace {} is not accessible: {e}",
                cwd.display()
            ))
        })?;
        if !canonical_cwd.is_dir() {
            return Err(PorcupineError::Storage(format!(
                "snapshot workspace {} is not a directory",
                canonical_cwd.display()
            )));
        }
        let absolute_home = absolutize(home_dir)?;
        let hash = workspace_hash(&canonical_cwd);
        let shadow = absolute_home.join("snapshots").join(hash);
        let git_dir = shadow.join("git");
        let state_path = shadow.join("state.json");

        std::fs::create_dir_all(&git_dir).map_err(|e| {
            PorcupineError::Storage(format!(
                "cannot create shadow snapshot dir {}: {e}",
                git_dir.display()
            ))
        })?;

        let mgr = Self {
            home_dir: absolute_home,
            workspace: canonical_cwd,
            shadow,
            git_dir,
            state_path,
            state: Mutex::new(State::default()),
        };

        mgr.ensure_repo()?;
        let state = mgr.load_state()?;
        *mgr.state.lock().unwrap_or_else(|e| e.into_inner()) = state;
        Ok(mgr)
    }

    /// The shadow directory for this workspace
    /// (`<home>/snapshots/<sha256(cwd)>/`).
    pub fn shadow_dir(&self) -> &Path {
        &self.shadow
    }

    /// The (canonicalised) workspace directory that is being snapshotted.
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// The home directory the shadow snapshots live under.
    pub fn home_dir(&self) -> &Path {
        &self.home_dir
    }

    /// Snapshot the current workspace state: `git add -A` + commit (always,
    /// even when nothing changed, via `--allow-empty`). The new snapshot is
    /// pushed onto the undo stack and the redo stack is cleared.
    ///
    /// The returned id is the sha of the new shadow commit. `undo()` restores
    /// the entry directly below the top of the undo stack, i.e. the snapshot
    /// captured before this one.
    pub fn capture(&self, label: &str) -> Result<SnapshotId> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let label = normalise_label(label, "snapshot");
        let id = self.commit_worktree(&label, "snapshot")?;
        state.set_label(&id, label);
        state.undo_stack.push(id.clone());
        state.redo_stack.clear();
        if state.baseline.is_none() {
            state.baseline = Some(id.clone());
        }
        self.persist(&state)?;
        Ok(id)
    }

    /// Ensure a session baseline exists: capture the current state as
    /// `"baseline"` when no baseline is recorded yet, otherwise return the
    /// baseline captured earlier.
    ///
    /// The baseline is the oldest entry of the undo stack and the anchor of
    /// [`Self::session_diff`]. If the recorded baseline commit is gone, the
    /// oldest surviving undo-stack entry is adopted instead of duplicating
    /// one; only when neither exists is a fresh `"baseline"` commit created.
    pub fn ensure_baseline(&self) -> Result<SnapshotId> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = state.baseline.clone() {
            if self.commit_exists(&existing.0) {
                return Ok(existing);
            }
        }
        // No usable baseline recorded (missing or corrupt state file): the
        // oldest commit in the shadow history is the original baseline.
        if let Some(oldest) = self.oldest_commit() {
            state.baseline = Some(oldest.clone());
            state.undo_stack.push(oldest.clone());
            state.redo_stack.clear();
            self.persist(&state)?;
            return Ok(oldest);
        }
        let id = self.commit_worktree("baseline", "baseline")?;
        state.set_label(&id, "baseline");
        state.baseline = Some(id.clone());
        state.undo_stack.push(id.clone());
        state.redo_stack.clear();
        self.persist(&state)?;
        Ok(id)
    }

    /// True when there is a snapshot below the current one to restore.
    pub fn can_undo(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.undo_stack.len() >= 2
    }

    /// True when a previously undone state can be re-applied.
    pub fn can_redo(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        !state.redo_stack.is_empty()
    }

    /// Restore the workspace to the previous snapshot.
    ///
    /// The undo stack is the snapshot history, oldest first, with
    /// `undo_stack.last()` being the state the workspace is currently at. Undo:
    ///
    /// 1. commits the *current* work tree as a redo point (`"redo of <label>"`
    ///    of the current snapshot) and pushes it onto the redo stack, so the
    ///    mirror `redo()` can bring exactly this state back;
    /// 2. restores the work tree + shadow index to the entry directly below the
    ///    top of the undo stack (`git read-tree --reset -u <target>`);
    /// 3. pops the undone snapshot from the undo stack.
    ///
    /// `UndoResult.applied` is the snapshot now in effect and `files_changed`
    /// counts the files that differed before the restore. The undone snapshot
    /// stays in the shadow git history; it is only removed from the stacks.
    ///
    /// When there is nothing to undo (empty stack, or only the baseline
    /// remains) this is a no-op returning
    /// `UndoResult { applied: None, label: "nothing to undo", files_changed: 0 }`
    /// and neither stack nor the work tree is touched.
    pub fn undo(&self) -> Result<UndoResult> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.undo_stack.len() < 2 {
            return Ok(noop_result("nothing to undo"));
        }
        let top_label = state.label_of(&state.undo_stack[state.undo_stack.len() - 1]);
        let target = state.undo_stack[state.undo_stack.len() - 2].clone();
        if !self.commit_exists(&target.0) {
            return Ok(noop_result("nothing to undo"));
        }
        // The redo point captures the state we are leaving behind; it is
        // labelled after that state so `redo()` reports a meaningful label.
        let redo_point = self.commit_worktree(&top_label, "redo of")?;
        state.set_label(&redo_point, top_label);
        let files_changed = self.reset_hard(&target.0)?;

        state.redo_stack.push(redo_point);
        state.undo_stack.pop();
        let label = state.label_of(&target);
        self.persist(&state)?;
        Ok(UndoResult {
            applied: Some(target),
            label,
            files_changed,
        })
    }

    /// Re-apply the most recently undone state: the mirror of [`Self::undo`].
    ///
    /// 1. restores the work tree + shadow index to the snapshot on top of the
    ///    redo stack (`git read-tree --reset -u <target>`);
    /// 2. pushes that same snapshot onto the undo stack (it is the state the
    ///    workspace is now at, so a later `undo()` restores the state below it);
    /// 3. pops it from the redo stack.
    ///
    /// With an empty redo stack this is a no-op returning
    /// `UndoResult { applied: None, label: "nothing to redo", files_changed: 0 }`.
    pub fn redo(&self) -> Result<UndoResult> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(target) = state.redo_stack.last().cloned() else {
            return Ok(noop_result("nothing to redo"));
        };
        if !self.commit_exists(&target.0) {
            return Ok(noop_result("nothing to redo"));
        }
        // Preserve any uncommitted edits made after `undo()` on top of `undo_stack`
        // so `redo()` never silently destroys user work. If the worktree is clean
        // relative to `undo_stack.last()`, keep the existing snapshot ID intact.
        let is_dirty = match state.undo_stack.last() {
            Some(last) if self.commit_exists(&last.0) => {
                let _ = self.run_git(&["add", "-A"]);
                self.run_git_allow_failure(&["diff", "--cached", "--numstat", &last.0, "--"])
                    .map(|out| !out.trim().is_empty())
                    .unwrap_or(false)
            }
            _ => false,
        };
        if is_dirty {
            let before_label = state
                .undo_stack
                .last()
                .map(|id| state.label_of(id))
                .unwrap_or_else(|| "before redo".to_string());
            if let Ok(saved) = self.commit_worktree(&before_label, "before redo") {
                state.set_label(&saved, before_label);
                if let Some(last) = state.undo_stack.last_mut() {
                    *last = saved;
                }
            }
        }
        let files_changed = self.reset_hard(&target.0)?;

        state.redo_stack.pop();
        state.undo_stack.push(target.clone());
        let label = state.label_of(&target);
        self.persist(&state)?;
        Ok(UndoResult {
            applied: Some(target),
            label,
            files_changed,
        })
    }

    /// Restore the workspace directly to a specific snapshot `target` (used by
    /// `/rewind <turn>`). Captures the current work tree onto the redo stack
    /// first so even a multi-turn rewind can be undone via `/redo`.
    pub fn restore_to(&self, target: &SnapshotId) -> Result<UndoResult> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !self.commit_exists(&target.0) {
            return Ok(noop_result("snapshot not found"));
        }
        let current_label = state
            .undo_stack
            .last()
            .map(|id| state.label_of(id))
            .unwrap_or_else(|| "before rewind".to_string());
        let redo_point = self.commit_worktree(&current_label, "rewind from")?;
        state.set_label(&redo_point, current_label);
        let files_changed = self.reset_hard(&target.0)?;

        state.redo_stack.push(redo_point);
        if let Some(pos) = state.undo_stack.iter().rposition(|id| id == target) {
            state.undo_stack.truncate(pos + 1);
        } else {
            state.undo_stack.push(target.clone());
        }
        let label = state.label_of(target);
        self.persist(&state)?;
        Ok(UndoResult {
            applied: Some(target.clone()),
            label,
            files_changed,
        })
    }

    /// Unified diff (3 lines of context) of the whole workspace between the
    /// session baseline and the current working tree.
    ///
    /// The work tree is staged in the shadow index first so that untracked
    /// (but not ignored) files show up; nothing is committed and the undo/redo
    /// stacks are not modified. Numeric stats come from `--numstat`; binary
    /// files count as one changed file with 0 insertions and 0 deletions.
    ///
    /// When no baseline exists yet, the baseline is captured on demand.
    pub fn session_diff(&self) -> Result<SessionDiff> {
        self.diff_against(None)
    }

    /// Diff the session baseline against `snapshot` (or against the current
    /// work tree when `snapshot` is `None`), with the same semantics and
    /// output shape as [`Self::session_diff`].
    ///
    /// The work tree is staged into the shadow index before the diff so the
    /// current state is always visible; nothing is committed and the undo/redo
    /// stacks are untouched.
    pub fn diff_snapshot(&self, snapshot: Option<&SnapshotId>) -> Result<SessionDiff> {
        self.diff_against(snapshot)
    }

    /// All snapshots known to this shadow repository, newest first (by commit
    /// time, ties broken by `git rev-list` order). Labels come from
    /// `state.json` when present, otherwise from the commit subject.
    pub fn history(&self) -> Vec<SnapshotInfo> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(out) = self.run_git(&["log", "--format=%H%x09%ct%x09%s"]) else {
            return Vec::new();
        };
        let mut infos = Vec::new();
        for line in out.lines() {
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                continue;
            }
            let mut parts = line.splitn(3, '\t');
            let sha = parts.next().unwrap_or_default().trim();
            let ts = parts
                .next()
                .unwrap_or_default()
                .trim()
                .parse::<i64>()
                .unwrap_or(0);
            let subject = parts.next().unwrap_or_default();
            if sha.is_empty() {
                continue;
            }
            let label = state
                .labels
                .get(sha)
                .cloned()
                .unwrap_or_else(|| strip_label_prefix(subject).to_string());
            infos.push(SnapshotInfo {
                id: SnapshotId(sha.to_string()),
                label,
                created_at: Utc
                    .timestamp_opt(ts, 0)
                    .single()
                    .unwrap_or_else(|| Utc.timestamp_opt(0, 0).unwrap()),
            });
        }
        // Newest first: stable sort keeps git's rev-list order for equal
        // timestamps (same-second captures).
        infos.sort_by_key(|i| std::cmp::Reverse(i.created_at));
        infos
    }

    /// The newest snapshot captured for this workspace (top of the undo
    /// stack), if any. This is an upper bound on what the workspace can be
    /// undone/redone to, not a statement about the current work tree.
    pub fn current(&self) -> Option<SnapshotId> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.undo_stack.last().cloned()
    }

    /// The session baseline id, if one has been captured.
    pub fn baseline(&self) -> Option<SnapshotId> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.baseline.clone()
    }

    /// Number of snapshots that can be undone (excludes the baseline anchor).
    pub fn undo_depth(&self) -> usize {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.undo_stack.len().saturating_sub(1)
    }

    /// Number of snapshots that can be redone.
    pub fn redo_depth(&self) -> usize {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.redo_stack.len()
    }

    // ---- internals --------------------------------------------------------

    fn diff_against(&self, snapshot: Option<&SnapshotId>) -> Result<SessionDiff> {
        let baseline = match self.baseline() {
            Some(b) => b,
            None => self.ensure_baseline()?,
        };
        // Hold `self.state` mutex while staging/diffing the shadow index so
        // concurrent `capture()`/`undo()`/`redo()` never collide on `index.lock`.
        let _guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let target = snapshot.unwrap_or(&baseline);
        if !self.commit_exists(&target.0) {
            return Err(PorcupineError::Storage(format!(
                "snapshot {} does not exist in the shadow repository",
                target
            )));
        }
        // Stage the work tree in the shadow index so untracked files are seen.
        self.run_git(&["add", "-A"])?;

        let numstat = self.run_git_allow_failure(&["diff", "--numstat", "-z", &target.0, "--"])?;
        let (files_changed, insertions, deletions) = parse_numstat(&numstat);

        let diff = self.run_git_allow_failure(&[
            "diff",
            "--no-color",
            "--no-ext-diff",
            "-U3",
            &target.0,
            "--",
        ])?;

        Ok(SessionDiff {
            files_changed,
            insertions,
            deletions,
            unified_diff: diff,
        })
    }

    /// Initialise the shadow git dir (idempotent) and write `info/exclude`.
    fn ensure_repo(&self) -> Result<()> {
        // Fast path: if this shadow repo was already initialized & configured,
        // skip spawning 7 synchronous `git init` / `git config` subprocesses.
        let stamp_path = self.git_dir.join(".porcupine-configured");
        if self.git_dir.join("HEAD").is_file() && stamp_path.is_file() {
            return Ok(());
        }
        self.run_git(&["init", "-q", "--initial-branch=main"])?;
        // Local identity so commits never depend on (or mutate) the user's
        // git configuration.
        self.run_git(&["config", "user.name", "porcupine"])?;
        self.run_git(&["config", "user.email", "porcupine@local"])?;
        self.run_git(&["config", "commit.gpgsign", "false"])?;
        self.run_git(&["config", "gc.auto", "0"])?;
        self.run_git(&["config", "core.logAllRefUpdates", "false"])?;
        self.run_git(&["config", "core.autocrlf", "false"])?;

        let exclude_path = self.git_dir.join("info").join("exclude");
        if let Some(parent) = exclude_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                PorcupineError::Storage(format!("cannot create {}: {e}", parent.display()))
            })?;
        }
        let mut wanted: Vec<&str> = EXCLUDE_ENTRIES.to_vec();
        // Keep anything the user already had in info/exclude.
        let existing = std::fs::read_to_string(&exclude_path).unwrap_or_default();
        for line in existing.lines() {
            let line = line.trim();
            if !line.is_empty() && !wanted.contains(&line) {
                wanted.push(line);
            }
        }
        let mut body = wanted.join("\n");
        body.push('\n');
        std::fs::write(&exclude_path, body).map_err(|e| {
            PorcupineError::Storage(format!("cannot write {}: {e}", exclude_path.display()))
        })?;
        let _ = std::fs::write(&stamp_path, b"1");
        Ok(())
    }

    /// Load `state.json`, rebuilding an empty state when it is missing or
    /// corrupt (labels are recovered from git history).
    fn load_state(&self) -> Result<State> {
        let raw = match std::fs::read_to_string(&self.state_path) {
            Ok(raw) => raw,
            Err(_) => return Ok(State::default()),
        };
        match serde_json::from_str::<State>(&raw) {
            Ok(state) => Ok(state),
            Err(_) => {
                // Corrupt: start from an empty state but keep labels we can
                // recover from the git history so `history()` stays useful.
                let mut state = State::default();
                if let Ok(out) = self.run_git(&["log", "--format=%H%x09%s"]) {
                    for line in out.lines() {
                        let mut parts = line.splitn(2, '\t');
                        let sha = parts.next().unwrap_or_default().trim();
                        let subject = parts.next().unwrap_or_default();
                        if sha.is_empty() {
                            continue;
                        }
                        state
                            .labels
                            .insert(sha.to_string(), strip_label_prefix(subject).to_string());
                    }
                }
                Ok(state)
            }
        }
    }

    /// Write `state.json` atomically (temp file + rename in the shadow dir).
    fn persist(&self, state: &State) -> Result<()> {
        let json = serde_json::to_vec_pretty(state)?;
        let tmp = self
            .shadow
            .join(format!(".state.json.tmp.{}", std::process::id()));
        std::fs::write(&tmp, &json)
            .map_err(|e| PorcupineError::Storage(format!("cannot write {}: {e}", tmp.display())))?;
        std::fs::rename(&tmp, &self.state_path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            PorcupineError::Storage(format!(
                "cannot persist snapshot state {}: {e}",
                self.state_path.display()
            ))
        })?;
        Ok(())
    }

    /// `git add -A` + commit the work tree, returning the new commit sha.
    fn commit_worktree(&self, label: &str, kind: &str) -> Result<SnapshotId> {
        self.run_git(&["add", "-A"])?;
        let message = format!("{kind}: {}", normalise_label(label, kind));
        self.run_git(&[
            "commit",
            "-q",
            "--allow-empty",
            "--no-verify",
            "--no-gpg-sign",
            "-m",
            &message,
        ])?;
        let sha = self.run_git(&["rev-parse", "HEAD"])?.trim().to_string();
        if sha.is_empty() {
            return Err(PorcupineError::Storage(
                "shadow git commit produced no HEAD sha".to_string(),
            ));
        }
        Ok(SnapshotId(sha))
    }

    /// Restore the work tree and the shadow index to `target`, returning the
    /// number of files that differed beforehand.
    ///
    /// This is `git reset --hard <target>` *without* moving `HEAD`: the shadow
    /// branch keeps pointing at the newest commit so that the redo point
    /// committed just before the restore stays reachable (and therefore in
    /// [`Self::history`] and available for a later `redo()`). Moving HEAD
    /// would detach it onto `target`, and the following commit would orphan
    /// the redo point.
    fn reset_hard(&self, target: &str) -> Result<usize> {
        // Stage first so untracked (non-ignored) files are part of the
        // comparison and of the "before" state.
        self.run_git(&["add", "-A"])?;
        let changed = self.run_git_allow_failure(&["diff", "--name-only", "-z", target, "--"])?;
        let files_changed = changed.split('\0').filter(|s| !s.trim().is_empty()).count();
        self.run_git(&["read-tree", "--reset", "-u", target])?;
        Ok(files_changed)
    }

    /// The oldest commit reachable from the shadow branch, if the shadow repo
    /// has any commits at all.
    fn oldest_commit(&self) -> Option<SnapshotId> {
        let out = self
            .run_git_allow_failure(&["rev-list", "--max-parents=0", "HEAD"])
            .ok()?;
        // `rev-list` can report several roots (it will not for our linear
        // history); the last one is the oldest.
        out.split_whitespace()
            .last()
            .map(|sha| SnapshotId(sha.to_string()))
            .filter(|id| self.commit_exists(&id.0))
    }

    fn commit_exists(&self, sha: &str) -> bool {
        if sha.is_empty() {
            return false;
        }
        self.run_git_allow_failure(&["cat-file", "-e", &format!("{sha}^{{commit}}")])
            .is_ok()
    }

    /// Run a git command in the shadow repo, failing with stderr on error.
    fn run_git(&self, args: &[&str]) -> Result<String> {
        let output = self.git_command(args).output().map_err(|e| {
            PorcupineError::Storage(format!("failed to spawn `git {}`: {e}", args.join(" ")))
        })?;
        if !output.status.success() {
            let stderr = truncate(&String::from_utf8_lossy(&output.stderr));
            let stdout = truncate(&String::from_utf8_lossy(&output.stdout));
            let detail = if stderr.trim().is_empty() {
                stdout
            } else {
                stderr
            };
            return Err(PorcupineError::Storage(format!(
                "git {} failed ({}): {}",
                args.join(" "),
                status_text(output.status.code()),
                detail
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Like [`Self::run_git`] but tolerates a non-zero exit code: returns
    /// stdout anyway (used for `diff`, which exits 1 on differences only when
    /// `--exit-code` is passed). A failure that produced no stdout at all is
    /// still surfaced when the command looks fatal (spawn errors and
    /// "fatal:" on stderr).
    fn run_git_allow_failure(&self, args: &[&str]) -> Result<String> {
        let output = self.git_command(args).output().map_err(|e| {
            PorcupineError::Storage(format!("failed to spawn `git {}`: {e}", args.join(" ")))
        })?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout_empty = stdout.trim().is_empty();
            if stdout_empty && stderr.contains("fatal") {
                return Err(PorcupineError::Storage(format!(
                    "git {} failed ({}): {}",
                    args.join(" "),
                    status_text(output.status.code()),
                    truncate(&stderr)
                )));
            }
        }
        Ok(stdout)
    }

    fn git_command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.workspace);
        for (key, value) in self.git_env() {
            cmd.env(key, value);
        }
        cmd.args([
            "-c",
            "user.name=porcupine",
            "-c",
            "user.email=porcupine@local",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.excludesfile=",
            "-c",
            "core.hooksPath=/dev/null",
        ]);
        cmd.args(args);
        cmd
    }

    /// Environment that pins git to the shadow repo + workspace work tree and
    /// neutralises anything that could pull in the user's real repository or
    /// configuration.
    fn git_env(&self) -> Vec<(String, String)> {
        let git_dir = self.git_dir.to_string_lossy().into_owned();
        let work_tree = self.workspace.to_string_lossy().into_owned();
        vec![
            ("GIT_DIR".to_string(), git_dir.clone()),
            ("GIT_WORK_TREE".to_string(), work_tree),
            ("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string()),
            ("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()),
            ("GIT_ASKPASS".to_string(), "true".to_string()),
            ("GIT_OPTIONAL_LOCKS".to_string(), "0".to_string()),
            // Never discover a repository upwards from the workspace.
            ("GIT_CEILING_DIRECTORIES".to_string(), git_dir),
            ("LC_ALL".to_string(), "C".to_string()),
        ]
    }
}

impl std::fmt::Debug for SnapshotManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("SnapshotManager")
            .field("workspace", &self.workspace)
            .field("shadow", &self.shadow)
            .field("undo_stack", &state.undo_stack)
            .field("redo_stack", &state.redo_stack)
            .field("baseline", &state.baseline)
            .finish()
    }
}

/// Hex sha256 of the canonical workspace path (the shadow directory name).
fn workspace_hash(canonical_cwd: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(canonical_cwd.to_string_lossy().as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Make `path` absolute without requiring it to exist yet.
fn absolutize(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let cwd = std::env::current_dir().map_err(|e| {
        PorcupineError::Storage(format!(
            "cannot resolve current dir for {}: {e}",
            path.display()
        ))
    })?;
    Ok(cwd.join(path))
}

fn noop_result(label: &str) -> UndoResult {
    UndoResult {
        applied: None,
        label: label.to_string(),
        files_changed: 0,
    }
}

/// Single-line, non-empty label with whitespace collapsed.
fn normalise_label(label: &str, fallback: &str) -> String {
    let collapsed: Vec<&str> = label.split_whitespace().collect();
    if collapsed.is_empty() {
        fallback.to_string()
    } else {
        collapsed.join(" ")
    }
}

/// Strip the `snapshot: ` / `baseline: ` / `redo point: ` prefix that
/// [`SnapshotManager::commit_worktree`] puts in front of the label.
fn strip_label_prefix(subject: &str) -> &str {
    for prefix in ["snapshot: ", "baseline: ", "redo point: ", "redo of: "] {
        if let Some(rest) = subject.strip_prefix(prefix) {
            return rest.trim();
        }
    }
    subject.trim()
}

/// Parse `git diff --numstat -z` output. Each record is
/// `<added>\t<deleted>\t<path>\0`; binary files report `-\t-\t<path>\0`.
fn parse_numstat(out: &str) -> (usize, usize, usize) {
    let mut files_changed = 0usize;
    let mut insertions = 0usize;
    let mut deletions = 0usize;
    for record in out.split('\0') {
        if record.trim().is_empty() {
            continue;
        }
        let mut parts = record.splitn(3, '\t');
        let Some(added) = parts.next() else { continue };
        let Some(deleted) = parts.next() else {
            continue;
        };
        // A record without a path (e.g. a stray fragment) is ignored.
        if parts.next().is_none() {
            continue;
        }
        files_changed += 1;
        insertions += added.trim().parse::<usize>().unwrap_or(0);
        deletions += deleted.trim().parse::<usize>().unwrap_or(0);
    }
    (files_changed, insertions, deletions)
}

fn truncate(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= STDERR_LIMIT {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(STDERR_LIMIT).collect();
    out.push_str("...(truncated)");
    out
}

fn status_text(code: Option<i32>) -> String {
    match code {
        Some(code) => format!("exit code {code}"),
        None => "terminated by signal".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_id_display_and_parsing() {
        let id = SnapshotId("abcdef0123456789".to_string());
        assert_eq!(id.to_string(), "abcdef0123456789");
        assert_eq!(id.as_str(), "abcdef0123456789");
        assert_eq!(id.short(), "abcdef012345");

        let parsed: SnapshotId = "  abc123  ".parse().unwrap();
        assert_eq!(parsed.0, "abc123");
        assert!("".parse::<SnapshotId>().is_err());
        assert_eq!("x".parse::<SnapshotId>().unwrap(), SnapshotId::new("x"));
        assert_eq!(SnapshotId::from("y"), SnapshotId("y".to_string()));
    }

    #[test]
    fn numstat_parses_text_and_binary_records() {
        let out = "12\t3\tsrc/a.rs\x001\t0\tsrc/new.rs\x00-\t-\tassets/logo.png\x00";
        assert_eq!(parse_numstat(out), (3, 13, 3));
        assert_eq!(parse_numstat(""), (0, 0, 0));
        assert_eq!(parse_numstat("\x00\x00"), (0, 0, 0));
        // Records with a binary pair still count as a changed file.
        assert_eq!(parse_numstat("-\t-\tb.bin\x00"), (1, 0, 0));
    }

    #[test]
    fn labels_are_normalised_and_prefixes_stripped() {
        assert_eq!(normalise_label("  turn\n  1 ", "snapshot"), "turn 1");
        assert_eq!(normalise_label("   ", "snapshot"), "snapshot");
        assert_eq!(strip_label_prefix("snapshot: turn 1"), "turn 1");
        assert_eq!(strip_label_prefix("baseline: baseline"), "baseline");
        assert_eq!(
            strip_label_prefix("redo point: redo of turn 1"),
            "redo of turn 1"
        );
        assert_eq!(strip_label_prefix("plain subject"), "plain subject");
    }

    #[test]
    fn workspace_hash_is_stable_and_hex() {
        let a = workspace_hash(Path::new("/tmp/ws-one"));
        let b = workspace_hash(Path::new("/tmp/ws-one"));
        let c = workspace_hash(Path::new("/tmp/ws-two"));
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|ch| ch.is_ascii_hexdigit()));
    }

    #[test]
    fn truncate_bounds_long_stderr() {
        let long = "x".repeat(STDERR_LIMIT + 50);
        let t = truncate(&long);
        assert!(t.ends_with("...(truncated)"));
        assert!(t.chars().count() < long.chars().count());
        assert_eq!(truncate("  hi  "), "hi");
    }

    #[test]
    fn snapshot_manager_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SnapshotManager>();
    }

    #[test]
    fn state_roundtrips_through_json() {
        let state = State {
            undo_stack: vec![SnapshotId("a".into()), SnapshotId("b".into())],
            redo_stack: vec![SnapshotId("c".into())],
            baseline: Some(SnapshotId("a".into())),
            labels: HashMap::from([("a".to_string(), "baseline".to_string())]),
        };
        let json = serde_json::to_string(&state).unwrap();
        let back: State = serde_json::from_str(&json).unwrap();
        assert_eq!(back.undo_stack, state.undo_stack);
        assert_eq!(back.redo_stack, state.redo_stack);
        assert_eq!(back.baseline, state.baseline);
        assert_eq!(back.labels, state.labels);
    }
}
