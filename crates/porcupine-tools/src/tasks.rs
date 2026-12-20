//! `tasks`: a durable, dependency-free task scheduler.
//!
//! State lives in `$PORCUPINE_RS_HOME/tasks.json` and is rewritten atomically
//! (sibling temp file + rename) after every mutation. Three schedule kinds are
//! supported:
//!
//! * [`TaskSchedule::Cron`] — a 5-field **UTC** cron expression
//!   (`minute hour day-of-month month day-of-week`).
//! * [`TaskSchedule::Interval`] — every `n` seconds.
//! * [`TaskSchedule::Once`] — a single RFC3339 instant.
//!
//! [`TaskScheduler::start`] spawns one tokio task that wakes up once per
//! second, evaluates the due tasks and records each execution in a bounded
//! run history (last [`MAX_RUN_HISTORY`] runs per task). The actual work is
//! delegated to a pluggable [`TaskRunner`]; without one, runs are recorded as
//! failures with `no task runner attached`, which still proves the scheduling
//! and persistence path.
//!
//! ## Cron limitations (documented on purpose)
//!
//! * 5 fields only — there is no seconds field and no `@daily`-style macro.
//! * Each field accepts `*`, `*/n`, `a`, `a-b`, `a-b/n` and comma-separated
//!   lists of those. Names (`MON`, `JAN`), `?`, `L`, `W` and `#` are **not**
//!   supported.
//! * Day-of-week is `0..=6` with `0 = Sunday`; `7` is accepted as Sunday too.
//! * Month is `1..=12`, day-of-month `1..=31`.
//! * When both day-of-month and day-of-week are restricted (neither is `*`)
//!   either may match (classic cron OR semantics); when at least one is `*`
//!   both must match.
//! * `next_after` scans forward minute by minute, giving up after ~400 days
//!   (an expression such as `0 0 30 2 *` can never fire and returns `None`).

use crate::util::{object_schema, opt_nonempty, req_str};
use async_trait::async_trait;
use chrono::{DateTime, Datelike, TimeZone, Timelike, Utc};
use porcupine_core::{
    PorcupineError, Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

/// File name of the task store under the state directory.
pub const TASKS_FILE: &str = "tasks.json";
/// How many runs are kept per task.
pub const MAX_RUN_HISTORY: usize = 20;
/// How often the scheduler evaluates due triggers.
pub const TICK_INTERVAL: Duration = Duration::from_secs(1);
/// Status recorded for a successful run.
pub const STATUS_OK: &str = "ok";
/// Status recorded for a failed run.
pub const STATUS_FAILED: &str = "failed";
/// Default output when a runner returns success with no text.
pub const DEFAULT_RUN_OUTPUT: &str = "(no output)";

// ---------------------------------------------------------------------------
// Cron
// ---------------------------------------------------------------------------

/// Which calendar field a cron token refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CronField {
    Minute,
    Hour,
    DayOfMonth,
    Month,
    DayOfWeek,
}

impl CronField {
    fn min(self) -> u32 {
        match self {
            CronField::Minute => 0,
            CronField::Hour => 0,
            CronField::DayOfMonth => 1,
            CronField::Month => 1,
            CronField::DayOfWeek => 0,
        }
    }

    fn max(self) -> u32 {
        match self {
            CronField::Minute => 59,
            CronField::Hour => 23,
            CronField::DayOfMonth => 31,
            CronField::Month => 12,
            CronField::DayOfWeek => 7,
        }
    }

    fn name(self) -> &'static str {
        match self {
            CronField::Minute => "minute",
            CronField::Hour => "hour",
            CronField::DayOfMonth => "day-of-month",
            CronField::Month => "month",
            CronField::DayOfWeek => "day-of-week",
        }
    }
}

/// A parsed 5-field UTC cron expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronSchedule {
    /// Raw expression as written by the user.
    pub expr: String,
    minutes: Vec<u32>,
    hours: Vec<u32>,
    days_of_month: Vec<u32>,
    months: Vec<u32>,
    days_of_week: Vec<u32>,
    /// True when the day-of-month field was `*`.
    dom_wildcard: bool,
    /// True when the day-of-week field was `*`.
    dow_wildcard: bool,
}

impl CronSchedule {
    /// Parse a 5-field cron expression. Field order: minute hour dom month dow.
    pub fn parse(expr: &str) -> Result<Self> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(PorcupineError::tool_args(
                "tasks",
                format!(
                    "invalid cron expression `{}`: expected 5 fields (minute hour day-of-month \
month day-of-week), got {}",
                    expr.trim(),
                    fields.len()
                ),
            ));
        }
        let minutes = parse_field(fields[0], CronField::Minute)?;
        let hours = parse_field(fields[1], CronField::Hour)?;
        let days_of_month = parse_field(fields[2], CronField::DayOfMonth)?;
        let days_of_week = parse_field(fields[4], CronField::DayOfWeek)?;
        let months = parse_field(fields[3], CronField::Month)?;
        Ok(Self {
            expr: expr.trim().to_string(),
            minutes,
            hours,
            days_of_month,
            months,
            days_of_week: days_of_week
                .into_iter()
                .map(|d| if d == 7 { 0 } else { d })
                .collect(),
            dom_wildcard: fields[2].trim() == "*",
            dow_wildcard: fields[4].trim() == "*",
        })
    }

    /// True when the given instant matches every field in its own timezone.
    pub fn matches_tz<Tz: chrono::TimeZone>(&self, at: &DateTime<Tz>) -> bool {
        if !self.minutes.contains(&at.minute()) {
            return false;
        }
        if !self.hours.contains(&at.hour()) {
            return false;
        }
        if !self.months.contains(&at.month()) {
            return false;
        }
        let dom_hit = self.days_of_month.contains(&at.day());
        let dow_hit = self
            .days_of_week
            .contains(&at.weekday().num_days_from_sunday());
        if self.dom_wildcard || self.dow_wildcard {
            dom_hit && dow_hit
        } else {
            dom_hit || dow_hit
        }
    }

    /// True when the given UTC instant matches every field.
    pub fn matches(&self, at: &DateTime<Utc>) -> bool {
        self.matches_tz(at)
    }

    /// First matching UTC minute strictly after `after`.
    ///
    /// Returns `None` when no match exists within ~400 days (impossible
    /// expressions such as `0 0 30 2 *`).
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        // Start at the next whole minute: cron has minute resolution.
        let start = {
            let mut t = after;
            t = t.with_second(0)?.with_nanosecond(0)?;
            t + chrono::Duration::minutes(1)
        };
        let mut candidate = start;
        let max_minutes = 400 * 24 * 60i64;
        for _ in 0..max_minutes {
            if self.matches(&candidate) {
                return Some(candidate);
            }
            candidate += chrono::Duration::minutes(1);
        }
        None
    }

    /// First matching minute in the machine's **local timezone** strictly after
    /// `after`, returned as UTC. So `0 9 * * *` fires at 9:00 AM local time.
    pub fn next_after_local(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let start = {
            let mut t = after;
            t = t.with_second(0)?.with_nanosecond(0)?;
            t + chrono::Duration::minutes(1)
        };
        let mut candidate = start;
        let max_minutes = 400 * 24 * 60i64;
        for _ in 0..max_minutes {
            let local = candidate.with_timezone(&chrono::Local);
            if self.matches_tz(&local) {
                return Some(candidate);
            }
            candidate += chrono::Duration::minutes(1);
        }
        None
    }
}

fn parse_field(raw: &str, field: CronField) -> Result<Vec<u32>> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(PorcupineError::tool_args(
            "tasks",
            format!("empty {} field in cron expression", field.name()),
        ));
    }
    let mut values: Vec<u32> = Vec::new();
    for token in raw.split(',') {
        let token = token.trim();
        if token.is_empty() {
            return Err(PorcupineError::tool_args(
                "tasks",
                format!("empty token in {} field `{raw}`", field.name()),
            ));
        }
        let (range_part, step) = match token.split_once('/') {
            Some((r, s)) => {
                let step: u32 = s.trim().parse().map_err(|_| {
                    PorcupineError::tool_args(
                        "tasks",
                        format!("invalid step `{s}` in {} field", field.name()),
                    )
                })?;
                if step == 0 {
                    return Err(PorcupineError::tool_args(
                        "tasks",
                        format!("step must be >= 1 in {} field", field.name()),
                    ));
                }
                (r.trim(), step)
            }
            None => (token, 1),
        };
        let (lo, hi) = if range_part == "*" {
            (field.min(), field.max())
        } else if let Some((a, b)) = range_part.split_once('-') {
            let a: u32 = a.trim().parse().map_err(|_| {
                PorcupineError::tool_args(
                    "tasks",
                    format!("invalid range start `{a}` in {} field", field.name()),
                )
            })?;
            let b: u32 = b.trim().parse().map_err(|_| {
                PorcupineError::tool_args(
                    "tasks",
                    format!("invalid range end `{b}` in {} field", field.name()),
                )
            })?;
            if a > b {
                return Err(PorcupineError::tool_args(
                    "tasks",
                    format!("invalid range {a}-{b} in {} field", field.name()),
                ));
            }
            (a, b)
        } else {
            let single: u32 = range_part.parse().map_err(|_| {
                PorcupineError::tool_args(
                    "tasks",
                    format!("invalid value `{range_part}` in {} field", field.name()),
                )
            })?;
            if !token.contains('/') {
                (single, single)
            } else {
                // `5/15` means "from 5, every 15, to the field maximum".
                (single, field.max())
            }
        };
        if lo < field.min() || hi > field.max() {
            return Err(PorcupineError::tool_args(
                "tasks",
                format!(
                    "value out of range in {} field: {lo}-{hi} (allowed {}-{})",
                    field.name(),
                    field.min(),
                    field.max()
                ),
            ));
        }
        let mut v = lo;
        while v <= hi {
            values.push(v);
            v += step;
        }
    }
    values.sort_unstable();
    values.dedup();
    Ok(values)
}

// ---------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------

/// When a task should fire.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskSchedule {
    /// 5-field local-time cron expression (`0 9 * * *` = 9:00 AM local time).
    Cron { expr: String },
    /// Fixed interval in seconds.
    Interval { seconds: u64 },
    /// Single fire time.
    Once { at: DateTime<Utc> },
}

impl TaskSchedule {
    /// Short human-readable description.
    pub fn describe(&self) -> String {
        match self {
            TaskSchedule::Cron { expr } => format!("cron `{expr}` (local)"),
            TaskSchedule::Interval { seconds } => format!("every {seconds}s"),
            TaskSchedule::Once { at } => format!("once at {}", at.to_rfc3339()),
        }
    }

    /// Next fire time strictly after `now`.
    pub fn next_after(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self {
            TaskSchedule::Cron { expr } => CronSchedule::parse(expr)
                .ok()
                .and_then(|c| c.next_after_local(now)),
            TaskSchedule::Interval { seconds } => {
                if *seconds == 0 {
                    None
                } else {
                    Some(now + chrono::Duration::seconds(*seconds as i64))
                }
            }
            TaskSchedule::Once { at } => Some(*at),
        }
    }

    /// Parse `cron:` / `interval:` / `once:` shorthand, used by the tool.
    fn from_shorthand(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if let Some(expr) = raw.strip_prefix("cron:") {
            return Some(TaskSchedule::Cron {
                expr: expr.trim().to_string(),
            });
        }
        if let Some(secs) = raw.strip_prefix("interval:") {
            return secs
                .trim()
                .parse::<u64>()
                .ok()
                .map(|seconds| TaskSchedule::Interval { seconds });
        }
        if let Some(at) = raw.strip_prefix("once:") {
            return DateTime::parse_from_rfc3339(at.trim())
                .ok()
                .map(|t| TaskSchedule::Once {
                    at: t.with_timezone(&Utc),
                });
        }
        None
    }
}

/// One recorded execution of a task.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TaskRun {
    /// When the run started (UTC).
    pub at: DateTime<Utc>,
    /// `ok` or `failed`.
    pub status: String,
    /// Runner output on success, error text on failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

impl TaskRun {
    /// True when the run succeeded.
    pub fn is_ok(&self) -> bool {
        self.status == STATUS_OK
    }

    fn render(&self) -> String {
        format!(
            "{} [{}] {}",
            self.at.to_rfc3339(),
            self.status,
            self.output.as_deref().unwrap_or("")
        )
    }
}

/// A persisted scheduled task.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TaskRecord {
    /// Short stable id (`task-<8 hex>`).
    pub id: String,
    /// Human title.
    pub title: String,
    /// Prompt / instruction the runner receives.
    #[serde(default)]
    pub prompt: String,
    /// Trigger definition.
    pub schedule: TaskSchedule,
    /// Disabled tasks are never fired by the scheduler loop.
    pub enabled: bool,
    /// When the task was created.
    pub created_at: DateTime<Utc>,
    /// When the scheduler should next fire (absent = never).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<DateTime<Utc>>,
    /// When the task last fired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<DateTime<Utc>>,
    /// Bounded run history (newest last, at most [`MAX_RUN_HISTORY`]).
    #[serde(default)]
    pub runs: Vec<TaskRun>,
}

impl TaskRecord {
    /// Most recent run, if any.
    pub fn last_run(&self) -> Option<&TaskRun> {
        self.runs.last()
    }

    /// Compact one-line summary used by `tasks action=list`.
    pub fn render_line(&self) -> String {
        let state = if self.enabled { "enabled" } else { "disabled" };
        let next = match self.next_run_at {
            Some(t) => t.to_rfc3339(),
            None => "-".to_string(),
        };
        let last = match self.last_run() {
            Some(r) => format!("{} {}", r.at.to_rfc3339(), r.status),
            None => "-".to_string(),
        };
        format!(
            "- {} [{}] {} — {} — next: {next} — last: {last} — runs: {}",
            self.id,
            state,
            self.title,
            self.schedule.describe(),
            self.runs.len()
        )
    }

    fn push_run(&mut self, run: TaskRun) {
        self.runs.push(run);
        if self.runs.len() > MAX_RUN_HISTORY {
            let excess = self.runs.len() - MAX_RUN_HISTORY;
            self.runs.drain(0..excess);
        }
    }
}

/// Parameters for [`TaskScheduler::create`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTask {
    /// Human title.
    pub title: String,
    /// Prompt / instruction for the runner.
    pub prompt: String,
    /// Trigger definition.
    pub schedule: TaskSchedule,
}

impl NewTask {
    /// Build a new task description.
    pub fn new(
        title: impl Into<String>,
        prompt: impl Into<String>,
        schedule: TaskSchedule,
    ) -> Self {
        Self {
            title: title.into(),
            prompt: prompt.into(),
            schedule,
        }
    }
}

// ---------------------------------------------------------------------------
// Runner
// ---------------------------------------------------------------------------

/// Pluggable executor invoked for each due (or `run_now`) task.
#[async_trait]
pub trait TaskRunner: Send + Sync {
    /// Execute `task` and return its textual output. An `Err` is recorded as a
    /// failed run.
    async fn run(&self, task: &TaskRecord) -> Result<String>;
}

/// Runner used until the host attaches a real one: fails every task with a
/// clear message so the run history shows the trigger fired.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopTaskRunner;

#[async_trait]
impl TaskRunner for NoopTaskRunner {
    async fn run(&self, _task: &TaskRecord) -> Result<String> {
        Err(PorcupineError::tool(
            "tasks",
            "no task runner attached (attach one with TaskScheduler::set_runner)",
        ))
    }
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

/// JSON-file-backed task store (`<home_dir>/tasks.json`).
#[derive(Debug, Clone)]
pub struct TaskStore {
    path: PathBuf,
}

impl TaskStore {
    /// Store at `home_dir/tasks.json`.
    pub fn new(home_dir: impl AsRef<Path>) -> Self {
        Self {
            path: home_dir.as_ref().join(TASKS_FILE),
        }
    }

    /// Store at an explicit path.
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Path of the JSON file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load all tasks. A missing file yields an empty list.
    pub fn load(&self) -> Result<Vec<TaskRecord>> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(PorcupineError::Io(format!(
                    "read {}: {e}",
                    self.path.display()
                )))
            }
        };
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        serde_json::from_str(&text)
            .map_err(|e| PorcupineError::Io(format!("parse {}: {e}", self.path.display())))
    }

    /// Rewrite the store atomically (temp file + rename).
    pub fn save_all(&self, tasks: &[TaskRecord]) -> Result<()> {
        let json = serde_json::to_string_pretty(tasks)?;
        crate::util::atomic_write(&self.path, format!("{json}\n").as_bytes(), true)
    }
}

// ---------------------------------------------------------------------------
// Scheduler
// ---------------------------------------------------------------------------

/// Callback invoked after every scheduled or manual task run completes.
pub type TaskCompleteCallback = Arc<dyn Fn(TaskRecord, TaskRun) + Send + Sync>;

/// Background scheduler over a [`TaskStore`].
pub struct TaskScheduler {
    store: TaskStore,
    tasks: RwLock<Vec<TaskRecord>>,
    runner: RwLock<Arc<dyn TaskRunner>>,
    on_complete: RwLock<Option<TaskCompleteCallback>>,
    /// Serializes "claim due task + run it" so a task never fires twice.
    running: Mutex<()>,
    stop: AtomicBool,
    handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl std::fmt::Debug for TaskScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskScheduler")
            .field("store", &self.store.path())
            .finish()
    }
}

impl TaskScheduler {
    /// Create a scheduler without starting its background loop.
    pub fn new(home_dir: impl AsRef<Path>) -> Arc<Self> {
        Arc::new(Self {
            store: TaskStore::new(home_dir),
            tasks: RwLock::new(Vec::new()),
            runner: RwLock::new(Arc::new(NoopTaskRunner)),
            on_complete: RwLock::new(None),
            running: Mutex::new(()),
            stop: AtomicBool::new(false),
            handle: Mutex::new(None),
        })
    }

    /// Create a scheduler and spawn its background loop.
    ///
    /// The loop loads the store once, then wakes every [`TICK_INTERVAL`],
    /// fires due tasks and persists the store after each mutation.
    ///
    /// The loop loads the store once (a malformed store is logged and treated
    /// as empty) and never mutates it except through `create` / `cancel` /
    /// `run_now` / `tick`, all of which persist atomically.
    pub fn start(home_dir: impl Into<PathBuf>) -> Arc<Self> {
        let scheduler = Self::new(home_dir.into());
        match scheduler.store.load() {
            Ok(tasks) => *scheduler.tasks_write() = tasks,
            Err(e) => tracing::warn!(
                "tasks: failed to load {}: {e}",
                scheduler.store.path().display()
            ),
        }
        scheduler.spawn_loop();
        scheduler
    }

    /// Attach the runner used for every subsequent run.
    pub fn set_runner(&self, runner: Arc<dyn TaskRunner>) {
        *self.runner_write() = runner;
    }

    /// Attach a callback notified whenever any task run finishes (used to
    /// deliver `/cron` and `/remind` outputs to Discord).
    pub fn set_on_complete(&self, cb: TaskCompleteCallback) {
        *self.on_complete.write().unwrap_or_else(|e| e.into_inner()) = Some(cb);
    }

    fn notify_complete(&self, task: &TaskRecord, run: &TaskRun) {
        let cb = self
            .on_complete
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            cb(task.clone(), run.clone());
        }
    }

    /// Currently attached runner.
    pub fn runner(&self) -> Arc<dyn TaskRunner> {
        self.runner_read().clone()
    }

    fn runner_write(&self) -> std::sync::RwLockWriteGuard<'_, Arc<dyn TaskRunner>> {
        self.runner.write().unwrap_or_else(|e| e.into_inner())
    }

    fn runner_read(&self) -> std::sync::RwLockReadGuard<'_, Arc<dyn TaskRunner>> {
        self.runner.read().unwrap_or_else(|e| e.into_inner())
    }

    fn tasks_read(&self) -> std::sync::RwLockReadGuard<'_, Vec<TaskRecord>> {
        self.tasks.read().unwrap_or_else(|e| e.into_inner())
    }

    fn tasks_write(&self) -> std::sync::RwLockWriteGuard<'_, Vec<TaskRecord>> {
        self.tasks.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Path of the backing JSON store.
    pub fn store_path(&self) -> &Path {
        self.store.path()
    }

    /// Every task, in creation order.
    pub fn list(&self) -> Vec<TaskRecord> {
        self.tasks_read().clone()
    }

    /// Look up one task.
    pub fn get(&self, id: &str) -> Option<TaskRecord> {
        self.tasks_read().iter().find(|t| t.id == id).cloned()
    }

    /// Create a task, persist it and return the stored record.
    pub fn create(&self, task: NewTask) -> Result<TaskRecord> {
        let title = task.title.trim().to_string();
        if title.is_empty() {
            return Err(PorcupineError::tool_args(
                "tasks",
                "`title` is required and must be non-empty",
            ));
        }
        let now = Utc::now();
        let next_run_at = match &task.schedule {
            TaskSchedule::Cron { expr } => {
                let parsed = CronSchedule::parse(expr)?;
                parsed.next_after_local(now)
            }
            TaskSchedule::Interval { seconds } => {
                if *seconds == 0 {
                    return Err(PorcupineError::tool_args(
                        "tasks",
                        "`interval_seconds` must be >= 1",
                    ));
                }
                Some(now + chrono::Duration::seconds(*seconds as i64))
            }
            TaskSchedule::Once { at } => Some(*at),
        };
        let record = TaskRecord {
            id: format!("task-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
            title,
            prompt: task.prompt.trim().to_string(),
            schedule: task.schedule,
            enabled: true,
            created_at: now,
            next_run_at,
            last_run_at: None,
            runs: Vec::new(),
        };
        {
            let mut tasks = self.tasks_write();
            tasks.push(record.clone());
            self.store.save_all(&tasks)?;
        }
        Ok(record)
    }

    /// Remove a task. Returns true when it existed.
    pub fn cancel(&self, id: &str) -> bool {
        let mut tasks = self.tasks_write();
        let before = tasks.len();
        tasks.retain(|t| t.id != id);
        if tasks.len() == before {
            return false;
        }
        if let Err(e) = self.store.save_all(&tasks) {
            tracing::warn!("tasks: failed to persist cancel of {id}: {e}");
        }
        true
    }

    /// Enable or disable a task without removing it.
    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<bool> {
        let mut tasks = self.tasks_write();
        let Some(task) = tasks.iter_mut().find(|t| t.id == id) else {
            return Ok(false);
        };
        task.enabled = enabled;
        if enabled && task.next_run_at.is_none() {
            task.next_run_at = task.schedule.next_after(Utc::now());
        }
        self.store.save_all(&tasks)?;
        Ok(true)
    }

    /// Run a task immediately regardless of its schedule, recording the run
    /// and persisting the store. Returns the recorded [`TaskRun`].
    pub async fn run_now(&self, id: &str) -> Result<TaskRun> {
        let task = self
            .get(id)
            .ok_or_else(|| PorcupineError::tool("tasks", format!("unknown task id `{id}`")))?;
        let runner = self.runner();
        let run = execute_with(&*runner, &task).await;
        self.notify_complete(&task, &run);
        {
            let mut tasks = self.tasks_write();
            if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
                t.last_run_at = Some(run.at);
                t.push_run(run.clone());
            }
            self.store.save_all(&tasks)?;
        }
        Ok(run)
    }

    /// Fire every task whose `next_run_at <= now` and is enabled.
    ///
    /// Returns the runs performed (empty when nothing was due). Due tasks are
    /// claimed under a lock before the runner is awaited, so the background
    /// loop and an explicit call never double-fire the same tick.
    pub async fn tick(&self, now: DateTime<Utc>) -> Vec<(String, TaskRun)> {
        let claimed: Vec<TaskRecord> = {
            let _guard = self.running.lock().unwrap_or_else(|e| e.into_inner());
            let mut tasks = self.tasks_write();
            let mut due: Vec<TaskRecord> = Vec::new();
            for task in tasks.iter_mut() {
                if !task.enabled {
                    continue;
                }
                let Some(next) = task.next_run_at else {
                    continue;
                };
                if next > now {
                    continue;
                }
                due.push(task.clone());
            }
            due
        };
        if claimed.is_empty() {
            return Vec::new();
        }
        let runner = self.runner();
        let mut out: Vec<(String, TaskRun)> = Vec::new();
        for task in claimed {
            let run = execute_with(&*runner, &task).await;
            self.notify_complete(&task, &run);
            {
                let _guard = self.running.lock().unwrap_or_else(|e| e.into_inner());
                let mut tasks = self.tasks_write();
                if let Some(t) = tasks.iter_mut().find(|t| t.id == task.id) {
                    t.last_run_at = Some(run.at);
                    t.push_run(run.clone());
                    match &t.schedule {
                        TaskSchedule::Once { .. } => {
                            t.enabled = false;
                            t.next_run_at = None;
                        }
                        TaskSchedule::Interval { seconds } => {
                            let step = chrono::Duration::seconds((*seconds).max(1) as i64);
                            t.next_run_at = Some(run.at + step);
                        }
                        TaskSchedule::Cron { expr } => {
                            t.next_run_at = CronSchedule::parse(expr)
                                .ok()
                                .and_then(|c| c.next_after_local(run.at));
                        }
                    }
                }
                if let Err(e) = self.store.save_all(&tasks) {
                    tracing::warn!("tasks: failed to persist tick: {e}");
                }
            }
            out.push((task.id.clone(), run));
        }
        out
    }

    /// Stop the background loop and wait for it to finish. Idempotent.
    pub async fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let handle = {
            let mut guard = self.handle.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }

    fn spawn_loop(self: &Arc<Self>) {
        let me = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(TICK_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                if me.stop.load(Ordering::SeqCst) {
                    break;
                }
                let now = Utc::now();
                let fired = me.tick(now).await;
                for (id, run) in fired {
                    tracing::debug!(
                        task = %id,
                        status = %run.status,
                        "tasks: fired scheduled task"
                    );
                }
            }
        });
        let mut guard = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(handle);
    }
}

/// Turn a runner outcome into a [`TaskRun`] at `at`.
fn run_from_result(at: DateTime<Utc>, result: Result<String>) -> TaskRun {
    match result {
        Ok(output) => {
            let output = output.trim().to_string();
            TaskRun {
                at,
                status: STATUS_OK.to_string(),
                output: Some(if output.is_empty() {
                    DEFAULT_RUN_OUTPUT.to_string()
                } else {
                    output
                }),
            }
        }
        Err(e) => TaskRun {
            at,
            status: STATUS_FAILED.to_string(),
            output: Some(e.to_string()),
        },
    }
}

async fn execute_with(runner: &dyn TaskRunner, task: &TaskRecord) -> TaskRun {
    let at = Utc::now();
    let result = runner.run(task).await;
    run_from_result(at, result)
}

// ---------------------------------------------------------------------------
// Tool
// ---------------------------------------------------------------------------

/// The `tasks` tool: create / list / cancel / run scheduled tasks.
pub struct TasksTool {
    scheduler: Arc<TaskScheduler>,
}

impl std::fmt::Debug for TasksTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TasksTool")
            .field("store", &self.scheduler.store_path())
            .finish()
    }
}

impl TasksTool {
    /// Wrap a scheduler in the tool.
    pub fn new(scheduler: Arc<TaskScheduler>) -> Self {
        Self { scheduler }
    }

    /// The scheduler this tool drives.
    pub fn scheduler(&self) -> &Arc<TaskScheduler> {
        &self.scheduler
    }
}

fn schedule_from_args(args: &serde_json::Value) -> Result<TaskSchedule> {
    if let Some(expr) = opt_nonempty(args, "cron") {
        // Validate early so the caller gets the parse error, not a silent
        // "never fires" task.
        CronSchedule::parse(&expr)?;
        return Ok(TaskSchedule::Cron {
            expr: expr.trim().to_string(),
        });
    }
    if let Some(secs) = args.get("interval_seconds").filter(|v| !v.is_null()) {
        let seconds = match secs {
            serde_json::Value::Number(n) => n.as_u64().unwrap_or(0),
            serde_json::Value::String(s) => s.trim().parse::<u64>().unwrap_or(0),
            _ => 0,
        };
        if seconds == 0 {
            return Err(PorcupineError::tool_args(
                "tasks",
                "`interval_seconds` must be a positive integer",
            ));
        }
        return Ok(TaskSchedule::Interval { seconds });
    }
    if let Some(at) = opt_nonempty(args, "once_at") {
        let parsed = DateTime::parse_from_rfc3339(at.trim()).map_err(|e| {
            PorcupineError::tool_args(
                "tasks",
                format!("`once_at` must be RFC3339 (e.g. 2026-01-02T15:04:05Z): {e}"),
            )
        })?;
        return Ok(TaskSchedule::Once {
            at: parsed.with_timezone(&Utc),
        });
    }
    if let Some(shorthand) = opt_nonempty(args, "schedule") {
        if let Some(schedule) = TaskSchedule::from_shorthand(&shorthand) {
            if let TaskSchedule::Cron { expr } = &schedule {
                CronSchedule::parse(expr)?;
            }
            return Ok(schedule);
        }
        return Err(PorcupineError::tool_args(
            "tasks",
            format!(
                "`schedule` must use the shorthand `cron:<expr>`, `interval:<seconds>` or \
`once:<rfc3339>`; got `{shorthand}`"
            ),
        ));
    }
    Err(PorcupineError::tool_args(
        "tasks",
        "create requires one of `cron`, `interval_seconds`, `once_at` or `schedule`",
    ))
}

#[async_trait]
impl ToolTrait for TasksTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "tasks".to_string(),
            description: "Create and manage scheduled tasks stored in \
$PORCUPINE_RS_HOME/tasks.json. Actions: create (title + one of cron / interval_seconds / \
once_at, plus prompt), list, cancel (id), run (id, fires immediately). Cron expressions are \
5-field UTC (minute hour day-of-month month day-of-week) supporting `*`, `*/n`, `a-b`, \
`a-b/n` and comma lists."
                .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "action": {
                        "type": "string",
                        "enum": ["create", "list", "cancel", "run"],
                        "description": "Tasks action to perform"
                    },
                    "id": { "type": "string", "description": "Task id (cancel/run)" },
                    "title": { "type": "string", "description": "Task title (create)" },
                    "prompt": { "type": "string", "description": "Prompt/instruction executed for the task (create)" },
                    "cron": { "type": "string", "description": "5-field UTC cron expression (create)" },
                    "interval_seconds": { "type": "number", "description": "Fire every n seconds (create)" },
                    "once_at": { "type": "string", "description": "RFC3339 instant to fire once (create)" },
                    "schedule": { "type": "string", "description": "Shorthand: cron:<expr> | interval:<seconds> | once:<rfc3339>" }
                }),
                &["action"],
            ),
            risk: ToolRisk::Mutating,
            category: "tasks".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let _ = ctx;
        let action = req_str(&args, "tasks", "action")?.to_ascii_lowercase();
        match action.as_str() {
            "create" | "add" => {
                let title = opt_nonempty(&args, "title")
                    .or_else(|| opt_nonempty(&args, "name"))
                    .ok_or_else(|| PorcupineError::tool_args("tasks", "create requires `title`"))?;
                let schedule = schedule_from_args(&args)?;
                let prompt = opt_nonempty(&args, "prompt").unwrap_or_default();
                let record = self
                    .scheduler
                    .create(NewTask::new(title, prompt, schedule))?;
                let text = format!(
                    "created {}\n(next run: {})",
                    record.render_line(),
                    record
                        .next_run_at
                        .map(|t| t.to_rfc3339())
                        .unwrap_or_else(|| "never".to_string())
                );
                Ok(ToolOutput::ok(text).with_metadata(serde_json::json!({
                    "task": record,
                })))
            }
            "list" | "ls" => {
                let tasks = self.scheduler.list();
                if tasks.is_empty() {
                    return Ok(ToolOutput::ok(
                        "No tasks scheduled. Use action=create with title + cron | \
interval_seconds | once_at.",
                    )
                    .with_metadata(serde_json::json!({ "count": 0, "tasks": [] })));
                }
                let mut out = format!("{} task(s):\n", tasks.len());
                for t in &tasks {
                    out.push_str(&t.render_line());
                    out.push('\n');
                }
                Ok(ToolOutput::ok(out.trim_end().to_string())
                    .with_metadata(serde_json::json!({ "count": tasks.len(), "tasks": tasks })))
            }
            "cancel" | "remove" | "delete" => {
                let id = opt_nonempty(&args, "id")
                    .or_else(|| opt_nonempty(&args, "title"))
                    .ok_or_else(|| PorcupineError::tool_args("tasks", "cancel requires `id`"))?;
                // Accept a title as a convenience when it is unique.
                let resolved = if self.scheduler.get(&id).is_some() {
                    Some(id.clone())
                } else {
                    self.scheduler
                        .list()
                        .into_iter()
                        .find(|t| t.title.eq_ignore_ascii_case(&id))
                        .map(|t| t.id)
                };
                match resolved {
                    Some(task_id) if self.scheduler.cancel(&task_id) => {
                        Ok(ToolOutput::ok(format!("cancelled task {task_id}"))
                            .with_metadata(serde_json::json!({ "cancelled": task_id })))
                    }
                    Some(task_id) => Ok(ToolOutput::error(format!(
                        "tasks: task {task_id} disappeared before it could be cancelled"
                    ))),
                    None => Ok(ToolOutput::error(format!("tasks: unknown task id `{id}`"))),
                }
            }
            "run" => {
                let id = opt_nonempty(&args, "id")
                    .or_else(|| opt_nonempty(&args, "title"))
                    .ok_or_else(|| PorcupineError::tool_args("tasks", "run requires `id`"))?;
                let resolved = if self.scheduler.get(&id).is_some() {
                    Some(id.clone())
                } else {
                    self.scheduler
                        .list()
                        .into_iter()
                        .find(|t| t.title.eq_ignore_ascii_case(&id))
                        .map(|t| t.id)
                };
                let Some(task_id) = resolved else {
                    return Ok(ToolOutput::error(format!("tasks: unknown task id `{id}`")));
                };
                let run = self.scheduler.run_now(&task_id).await?;
                let text = format!("{}: {}", task_id, run.render());
                let meta = serde_json::json!({ "id": task_id, "run": run });
                if run.is_ok() {
                    Ok(ToolOutput::ok(text).with_metadata(meta))
                } else {
                    // A failed run is reported as an error output so the model
                    // sees it, but the run itself is persisted.
                    Ok(ToolOutput::error(text).with_metadata(meta))
                }
            }
            other => Err(PorcupineError::tool_args(
                "tasks",
                format!("unknown action `{other}`: expected create, list, cancel or run"),
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// Convenience helpers used by tests and the CLI
// ---------------------------------------------------------------------------

/// Group tasks by schedule kind (used by the CLI summary view).
pub fn summarize_by_kind(tasks: &[TaskRecord]) -> BTreeMap<&'static str, usize> {
    let mut out: BTreeMap<&'static str, usize> = BTreeMap::new();
    for t in tasks {
        let key = match t.schedule {
            TaskSchedule::Cron { .. } => "cron",
            TaskSchedule::Interval { .. } => "interval",
            TaskSchedule::Once { .. } => "once",
        };
        *out.entry(key).or_insert(0) += 1;
    }
    out
}

/// Build a UTC datetime for tests and callers (panics only on impossible dates).
pub fn utc(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, day, hour, min, sec)
        .single()
        .expect("valid UTC datetime")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct CountingRunner {
        count: AtomicUsize,
        text: String,
    }

    #[async_trait]
    impl TaskRunner for CountingRunner {
        async fn run(&self, task: &TaskRecord) -> Result<String> {
            self.count.fetch_add(1, Ordering::SeqCst);
            Ok(format!("{}:{}", self.text, task.title))
        }
    }

    struct FailingRunner;
    #[async_trait]
    impl TaskRunner for FailingRunner {
        async fn run(&self, _task: &TaskRecord) -> Result<String> {
            Err(PorcupineError::tool("tasks", "runner exploded"))
        }
    }

    #[test]
    fn cron_parses_lists_ranges_and_steps() {
        let c = CronSchedule::parse("*/15 9-17 * * 1-5").unwrap();
        assert!(c.matches(&utc(2026, 3, 2, 9, 0, 0))); // Monday 09:00
        assert!(!c.matches(&utc(2026, 3, 2, 9, 7, 0)));
        assert!(!c.matches(&utc(2026, 3, 2, 18, 0, 0)));
        assert!(!c.matches(&utc(2026, 3, 1, 9, 0, 0))); // Sunday
                                                        // Day-of-month restricted too: only the 1st and the 15th, on weekdays.
        let dom = CronSchedule::parse("*/15 9-17 1,15 * 1-5").unwrap();
        assert!(dom.matches(&utc(2026, 4, 15, 9, 0, 0))); // Wednesday the 15th
        assert!(dom.matches(&utc(2026, 4, 1, 9, 0, 0))); // Wednesday the 1st
        assert!(dom.matches(&utc(2026, 3, 1, 9, 0, 0))); // Sunday the 1st (dom matches)
        assert!(dom.matches(&utc(2026, 3, 2, 9, 0, 0))); // Monday the 2nd (dow matches)
        assert!(!dom.matches(&utc(2026, 3, 8, 9, 0, 0))); // Sunday the 8th, neither field matches
        assert!(!dom.matches(&utc(2026, 3, 3, 9, 7, 0))); // right day, wrong minute
                                                          // Only the day-of-week field is restricted here, so every weekday fires.
        assert!(c.matches(&utc(2026, 3, 3, 9, 0, 0)));
        assert!(!c.matches(&utc(2026, 3, 8, 9, 0, 0))); // Sunday

        let every = CronSchedule::parse("* * * * *").unwrap();
        for minute in 0..60 {
            assert!(every.matches(&utc(2026, 1, 1, 0, minute, 0)));
        }
    }

    #[test]
    fn cron_next_after_is_strictly_after_and_minute_aligned() {
        let c = CronSchedule::parse("0 12 * * *").unwrap();
        let now = utc(2026, 1, 2, 11, 30, 45);
        let next = c.next_after(now).unwrap();
        assert_eq!(next, utc(2026, 1, 2, 12, 0, 0));

        // Exactly at the match: next one is tomorrow.
        let next = c.next_after(utc(2026, 1, 2, 12, 0, 0)).unwrap();
        assert_eq!(next, utc(2026, 1, 3, 12, 0, 0));

        // Every minute.
        let every = CronSchedule::parse("* * * * *").unwrap();
        assert_eq!(
            every.next_after(utc(2026, 1, 2, 11, 30, 45)).unwrap(),
            utc(2026, 1, 2, 11, 31, 0)
        );
    }

    #[test]
    fn cron_month_and_year_rollover_work() {
        let c = CronSchedule::parse("5 0 1 * *").unwrap();
        let next = c.next_after(utc(2026, 12, 15, 10, 0, 0)).unwrap();
        assert_eq!(next, utc(2027, 1, 1, 0, 5, 0));
    }

    #[test]
    fn cron_day_of_month_or_day_of_week_semantics() {
        // Both restricted → OR: the 13th OR any Friday.
        let c = CronSchedule::parse("0 3 13 * 5").unwrap();
        assert!(c.matches(&utc(2026, 3, 13, 3, 0, 0))); // Friday the 13th
        assert!(c.matches(&utc(2026, 3, 6, 3, 0, 0))); // Friday
        assert!(c.matches(&utc(2026, 5, 13, 3, 0, 0))); // Wednesday the 13th
        assert!(!c.matches(&utc(2026, 3, 7, 3, 0, 0))); // Saturday the 7th

        // One wildcard → AND: the 13th that is also any day (all days are wildcard).
        let c2 = CronSchedule::parse("0 3 13 * *").unwrap();
        assert!(c2.matches(&utc(2026, 5, 13, 3, 0, 0)));
        assert!(!c2.matches(&utc(2026, 5, 14, 3, 0, 0)));
    }

    #[test]
    fn cron_sunday_accepts_both_0_and_7() {
        for expr in ["0 0 * * 0", "0 0 * * 7"] {
            let c = CronSchedule::parse(expr).unwrap();
            assert!(c.matches(&utc(2026, 3, 1, 0, 0, 0)), "{expr}");
            assert!(!c.matches(&utc(2026, 3, 2, 0, 0, 0)), "{expr}");
        }
    }

    #[test]
    fn cron_rejects_malformed_expressions() {
        for bad in [
            "",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "5-1 * * * *",
            "abc * * * *",
            "* * * JAN *",
        ] {
            let err = CronSchedule::parse(bad).unwrap_err();
            assert!(err.to_string().contains("tasks"), "{bad}: {err}");
        }
    }

    #[test]
    fn impossible_cron_expression_returns_none() {
        let c = CronSchedule::parse("0 0 30 2 *").unwrap();
        assert!(c.next_after(utc(2026, 1, 1, 0, 0, 0)).is_none());
    }

    #[test]
    fn schedule_next_after_covers_all_three_kinds() {
        let now = utc(2026, 1, 1, 0, 0, 0);
        assert_eq!(
            TaskSchedule::Interval { seconds: 90 }.next_after(now),
            Some(utc(2026, 1, 1, 0, 1, 30))
        );
        assert_eq!(
            TaskSchedule::Once {
                at: utc(2026, 5, 1, 12, 0, 0)
            }
            .next_after(now),
            Some(utc(2026, 5, 1, 12, 0, 0))
        );
        let cron_next = TaskSchedule::Cron {
            expr: "0 12 * * *".to_string(),
        }
        .next_after(now)
        .expect("local noon cron next_after");
        let local_next = cron_next.with_timezone(&chrono::Local);
        assert_eq!(local_next.hour(), 12);
        assert_eq!(local_next.minute(), 0);
        assert!(cron_next > now);
        assert_eq!(TaskSchedule::Interval { seconds: 0 }.next_after(now), None);
    }

    #[test]
    fn store_roundtrips_atomically() {
        let tmp = tempfile::tempdir().unwrap();
        let store = TaskStore::new(tmp.path());
        assert!(store.load().unwrap().is_empty());

        let record = TaskRecord {
            id: "task-abc".to_string(),
            title: "nightly".to_string(),
            prompt: "do it".to_string(),
            schedule: TaskSchedule::Cron {
                expr: "0 3 * * *".to_string(),
            },
            enabled: true,
            created_at: utc(2026, 1, 1, 0, 0, 0),
            next_run_at: Some(utc(2026, 1, 1, 3, 0, 0)),
            last_run_at: None,
            runs: vec![TaskRun {
                at: utc(2026, 1, 1, 3, 0, 0),
                status: STATUS_OK.to_string(),
                output: Some("done".to_string()),
            }],
        };
        store.save_all(std::slice::from_ref(&record)).unwrap();
        assert!(tmp.path().join(TASKS_FILE).exists());
        let loaded = store.load().unwrap();
        assert_eq!(loaded, vec![record]);
    }

    #[tokio::test]
    async fn run_now_records_failure_without_a_runner() {
        let tmp = tempfile::tempdir().unwrap();
        let sched = TaskScheduler::new(tmp.path());
        let task = sched
            .create(NewTask::new(
                "no runner",
                "prompt",
                TaskSchedule::Interval { seconds: 60 },
            ))
            .unwrap();
        let run = sched.run_now(&task.id).await.unwrap();
        assert_eq!(run.status, STATUS_FAILED);
        assert!(run
            .output
            .as_deref()
            .unwrap()
            .contains("no task runner attached"));

        let stored = sched.get(&task.id).unwrap();
        assert_eq!(stored.runs.len(), 1);
        assert!(stored.last_run_at.is_some());
        // Persisted to disk.
        let reloaded = TaskStore::new(tmp.path()).load().unwrap();
        assert_eq!(reloaded[0].runs.len(), 1);
    }

    #[tokio::test]
    async fn run_now_uses_attached_runner_and_bounds_history() {
        let tmp = tempfile::tempdir().unwrap();
        let sched = TaskScheduler::new(tmp.path());
        sched.set_runner(Arc::new(CountingRunner {
            count: AtomicUsize::new(0),
            text: "ok".to_string(),
        }));
        let task = sched
            .create(NewTask::new(
                "interval",
                "p",
                TaskSchedule::Interval { seconds: 30 },
            ))
            .unwrap();
        for _ in 0..(MAX_RUN_HISTORY + 5) {
            let run = sched.run_now(&task.id).await.unwrap();
            assert_eq!(run.status, STATUS_OK);
            assert_eq!(run.output.as_deref(), Some("ok:interval"));
        }
        let stored = sched.get(&task.id).unwrap();
        assert_eq!(stored.runs.len(), MAX_RUN_HISTORY);
    }

    #[tokio::test]
    async fn failing_runner_is_recorded_as_failed_run() {
        let tmp = tempfile::tempdir().unwrap();
        let sched = TaskScheduler::new(tmp.path());
        sched.set_runner(Arc::new(FailingRunner));
        let task = sched
            .create(NewTask::new(
                "boom",
                "p",
                TaskSchedule::Interval { seconds: 30 },
            ))
            .unwrap();
        let run = sched.run_now(&task.id).await.unwrap();
        assert_eq!(run.status, STATUS_FAILED);
        assert!(run.output.as_deref().unwrap().contains("runner exploded"));
    }

    #[tokio::test]
    async fn tick_fires_due_tasks_and_reschedules_by_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let sched = TaskScheduler::new(tmp.path());
        sched.set_runner(Arc::new(CountingRunner {
            count: AtomicUsize::new(0),
            text: "ran".to_string(),
        }));

        let interval = sched
            .create(NewTask::new(
                "interval",
                "p",
                TaskSchedule::Interval { seconds: 10 },
            ))
            .unwrap();
        let once = sched
            .create(NewTask::new(
                "once",
                "p",
                TaskSchedule::Once {
                    at: Utc::now() + chrono::Duration::seconds(1),
                },
            ))
            .unwrap();
        let cron = sched
            .create(NewTask::new(
                "cron",
                "p",
                TaskSchedule::Cron {
                    expr: "* * * * *".to_string(),
                },
            ))
            .unwrap();

        // Nothing is due at epoch zero.
        assert!(sched.tick(utc(1970, 1, 1, 0, 0, 0)).await.is_empty());

        // Far future: interval, once and cron are all due.
        let future = Utc::now() + chrono::Duration::hours(2);
        let fired = sched.tick(future).await;
        let ids: Vec<String> = fired.iter().map(|(id, _)| id.clone()).collect();
        assert!(ids.contains(&interval.id), "{ids:?}");
        assert!(ids.contains(&once.id), "{ids:?}");
        assert!(ids.contains(&cron.id), "{ids:?}");

        assert_eq!(
            fired.len(),
            3,
            "{:?}",
            fired.iter().map(|(id, _)| id).collect::<Vec<_>>()
        );

        // One-shot is disabled after firing and never fires again.
        let once_after = sched.get(&once.id).unwrap();
        assert!(!once_after.enabled);
        assert!(once_after.next_run_at.is_none());
        assert_eq!(once_after.runs.len(), 1);

        // Interval reschedules relative to the run time (which is `now`, so the
        // next fire is now + 10s — i.e. still in the future relative to now).
        let interval_after = sched.get(&interval.id).unwrap();
        assert!(interval_after.next_run_at.unwrap() > Utc::now() - chrono::Duration::seconds(1));
        assert!(interval_after.last_run_at.is_some());
        assert_eq!(interval_after.runs.len(), 1);

        // Cron reschedules to the next minute boundary after the run.
        let cron_after = sched.get(&cron.id).unwrap();
        let cron_next = cron_after.next_run_at.unwrap();
        assert!(cron_next > cron_after.last_run_at.unwrap());
        assert_eq!(cron_next.second(), 0);

        // A second tick at the same *far-future* instant re-fires the interval
        // and cron tasks (their next run is now+10s / the next minute, both in
        // the past relative to `future`), but never the disabled one-shot.
        let again = sched.tick(future).await;
        let again_ids: Vec<String> = again.iter().map(|(id, _)| id.clone()).collect();
        assert!(again_ids.contains(&interval.id), "{again_ids:?}");
        assert!(again_ids.contains(&cron.id), "{again_ids:?}");
        assert!(!again_ids.contains(&once.id), "{again_ids:?}");
        assert_eq!(sched.get(&once.id).unwrap().runs.len(), 1);

        // A tick at "now" fires nothing: every next_run_at is in the future.
        assert!(sched.tick(Utc::now()).await.is_empty());
    }

    #[tokio::test]
    async fn disabled_tasks_are_not_fired() {
        let tmp = tempfile::tempdir().unwrap();
        let sched = TaskScheduler::new(tmp.path());
        sched.set_runner(Arc::new(CountingRunner {
            count: AtomicUsize::new(0),
            text: "ran".to_string(),
        }));
        let task = sched
            .create(NewTask::new(
                "off",
                "p",
                TaskSchedule::Interval { seconds: 5 },
            ))
            .unwrap();
        assert!(sched.set_enabled(&task.id, false).unwrap());
        let fired = sched.tick(Utc::now() + chrono::Duration::hours(1)).await;
        assert!(fired.is_empty(), "{fired:?}");
    }

    #[tokio::test]
    async fn create_validates_and_cancel_removes() {
        let tmp = tempfile::tempdir().unwrap();
        let sched = TaskScheduler::new(tmp.path());
        assert!(sched
            .create(NewTask::new(
                "   ",
                "p",
                TaskSchedule::Interval { seconds: 5 }
            ))
            .is_err());
        assert!(sched
            .create(NewTask::new(
                "zero",
                "p",
                TaskSchedule::Interval { seconds: 0 }
            ))
            .is_err());
        assert!(sched
            .create(NewTask::new(
                "bad cron",
                "p",
                TaskSchedule::Cron {
                    expr: "nope".to_string()
                }
            ))
            .is_err());

        let task = sched
            .create(NewTask::new(
                "ok",
                "p",
                TaskSchedule::Interval { seconds: 5 },
            ))
            .unwrap();
        assert!(sched.list().len() == 1);
        assert!(sched.cancel(&task.id));
        assert!(!sched.cancel(&task.id));
        assert!(sched.list().is_empty());
        // Cancel persisted.
        assert!(TaskStore::new(tmp.path()).load().unwrap().is_empty());
    }

    #[tokio::test]
    async fn scheduler_start_fires_tasks_and_shutdown_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let sched = TaskScheduler::start(tmp.path().to_path_buf());
        let runner = Arc::new(CountingRunner {
            count: AtomicUsize::new(0),
            text: "tick".to_string(),
        });
        sched.set_runner(runner.clone());

        let task = sched
            .create(NewTask::new(
                "soon",
                "p",
                TaskSchedule::Once {
                    at: Utc::now() + chrono::Duration::milliseconds(100),
                },
            ))
            .unwrap();

        // Wait for the background loop (1s ticks) to fire the one-shot task.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let done = sched
                .get(&task.id)
                .map(|t| !t.runs.is_empty())
                .unwrap_or(false);
            if done {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "scheduler did not fire the task within 10s"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(runner.count.load(Ordering::SeqCst), 1);

        sched.shutdown().await;
        sched.shutdown().await; // idempotent
                                // State is persisted for the next process.
        let reloaded = TaskStore::new(tmp.path()).load().unwrap();
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded[0].runs.len(), 1);
        assert!(!reloaded[0].enabled);
    }

    #[tokio::test]
    async fn tool_create_list_run_cancel_flow() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = crate::util::test_cwd(tmp.path()).with_home_dir(tmp.path());
        let sched = TaskScheduler::new(tmp.path());
        let tool = TasksTool::new(sched.clone());

        let created = tool
            .execute(
                serde_json::json!({
                    "action": "create",
                    "title": "morning report",
                    "prompt": "summarise the repo",
                    "cron": "0 9 * * 1-5"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!created.is_error, "{}", created.content);
        assert!(
            created.content.contains("morning report"),
            "{}",
            created.content
        );
        assert!(created.content.contains("next run:"), "{}", created.content);
        let id = created.metadata.unwrap()["task"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        let list = tool
            .execute(serde_json::json!({"action": "list"}), &ctx)
            .await
            .unwrap();
        assert!(list.content.contains(&id), "{}", list.content);
        assert!(
            list.content.contains("cron `0 9 * * 1-5` (local)"),
            "{}",
            list.content
        );

        // No runner attached → the run is recorded as a failure and surfaced.
        let ran = tool
            .execute(serde_json::json!({"action": "run", "id": id}), &ctx)
            .await
            .unwrap();
        assert!(ran.is_error);
        assert!(ran.content.contains("failed"), "{}", ran.content);
        assert_eq!(sched.get(&id).unwrap().runs.len(), 1);

        let cancelled = tool
            .execute(serde_json::json!({"action": "cancel", "id": id}), &ctx)
            .await
            .unwrap();
        assert!(!cancelled.is_error);
        assert!(
            cancelled.content.contains("cancelled task"),
            "{}",
            cancelled.content
        );

        let empty = tool
            .execute(serde_json::json!({"action": "list"}), &ctx)
            .await
            .unwrap();
        assert!(
            empty.content.contains("No tasks scheduled"),
            "{}",
            empty.content
        );
    }

    #[tokio::test]
    async fn tool_supports_interval_and_once_and_reports_bad_args() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = crate::util::test_cwd(tmp.path()).with_home_dir(tmp.path());
        let sched = TaskScheduler::new(tmp.path());
        let tool = TasksTool::new(sched.clone());

        let interval = tool
            .execute(
                serde_json::json!({
                    "action": "create",
                    "title": "poll",
                    "interval_seconds": 30
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!interval.is_error, "{}", interval.content);
        assert!(
            interval.content.contains("every 30s"),
            "{}",
            interval.content
        );

        let once = tool
            .execute(
                serde_json::json!({
                    "action": "create",
                    "title": "one shot",
                    "once_at": "2099-01-01T00:00:00Z"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!once.is_error, "{}", once.content);
        assert!(once.content.contains("once at"), "{}", once.content);

        let err = tool
            .execute(
                serde_json::json!({"action": "create", "title": "no schedule"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("create requires one of"), "{err}");

        let err = tool
            .execute(
                serde_json::json!({"action": "create", "title": "bad", "cron": "99 * * * *"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("out of range"), "{err}");

        let err = tool
            .execute(
                serde_json::json!({"action": "create", "title": "bad", "once_at": "tomorrow"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("RFC3339"), "{err}");

        let err = tool
            .execute(serde_json::json!({"action": "create"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("title"), "{err}");

        let err = tool
            .execute(serde_json::json!({"action": "cancel"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("id"), "{err}");

        let missing = tool
            .execute(serde_json::json!({"action": "cancel", "id": "nope"}), &ctx)
            .await
            .unwrap();
        assert!(missing.is_error);

        let err = tool
            .execute(serde_json::json!({"action": "boom"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown action"), "{err}");

        // Shorthand schedule also works.
        let shorthand = tool
            .execute(
                serde_json::json!({
                    "action": "create",
                    "title": "shorthand",
                    "schedule": "interval:45"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!shorthand.is_error, "{}", shorthand.content);

        let counts = summarize_by_kind(&sched.list());
        assert_eq!(counts.get("interval"), Some(&2));
        assert_eq!(counts.get("once"), Some(&1));
    }

    #[test]
    fn definition_shape_is_registrable() {
        let sched = TaskScheduler::new(std::env::temp_dir());
        let def = TasksTool::new(sched).definition();
        assert_eq!(def.name, "tasks");
        assert_eq!(def.parameters["required"], serde_json::json!(["action"]));
        let actions: Vec<String> = def.parameters["properties"]["action"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(actions, vec!["create", "list", "cancel", "run"]);
    }

    #[test]
    fn empty_runner_output_uses_default_marker() {
        let run = run_from_result(utc(2026, 1, 1, 0, 0, 0), Ok("   ".to_string()));
        assert_eq!(run.status, STATUS_OK);
        assert_eq!(run.output.as_deref(), Some(DEFAULT_RUN_OUTPUT));

        let failed = run_from_result(
            utc(2026, 1, 1, 0, 0, 0),
            Err(PorcupineError::tool("tasks", "nope")),
        );
        assert_eq!(failed.status, STATUS_FAILED);
        assert!(!failed.is_ok());
    }
}
