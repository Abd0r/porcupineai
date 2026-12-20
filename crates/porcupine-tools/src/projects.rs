//! `projects`: a small persistent index of project directories at
//! `$PORCUPINE_RS_HOME/projects.json`.
//!
//! Each record is `{ name, path, description, added_at }`. Records are
//! de-duplicated by canonical path, and `name` defaults to the directory
//! basename. The index is written atomically (sibling temp file + rename) on
//! every mutation, so a crash can never leave a half-written JSON file.

use crate::util::{atomic_write, object_schema, opt_nonempty, req_str, resolve};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use porcupine_core::{
    PorcupineError, Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// File name of the project index under the state directory.
pub const PROJECTS_FILE: &str = "projects.json";

/// One indexed project directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRecord {
    /// Short display name (defaults to the directory basename).
    pub name: String,
    /// Canonical absolute path of the project directory.
    pub path: String,
    /// Free-form description, usually empty.
    #[serde(default)]
    pub description: String,
    /// RFC3339 timestamp of when the project was added.
    pub added_at: DateTime<Utc>,
}

impl ProjectRecord {
    fn render_line(&self) -> String {
        let mut line = format!("- {} — {}", self.name, self.path);
        if !self.description.trim().is_empty() {
            line.push_str(&format!(" — {}", self.description.trim()));
        }
        line
    }
}

/// JSON-file-backed project index.
#[derive(Debug, Clone)]
pub struct ProjectsStore {
    home_dir: PathBuf,
}

impl ProjectsStore {
    /// Store rooted at `home_dir` (index lives in `<home_dir>/projects.json`).
    pub fn new(home_dir: impl Into<PathBuf>) -> Self {
        Self {
            home_dir: home_dir.into(),
        }
    }

    /// Root directory the store was created with.
    pub fn home_dir(&self) -> &Path {
        &self.home_dir
    }

    /// Path of the JSON index.
    pub fn path(&self) -> PathBuf {
        self.home_dir.join(PROJECTS_FILE)
    }

    /// Load every record. A missing file yields an empty list.
    pub fn load(&self) -> Result<Vec<ProjectRecord>> {
        let path = self.path();
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(PorcupineError::Io(format!("read {}: {e}", path.display()))),
        };
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        let records: Vec<ProjectRecord> = serde_json::from_str(&text)
            .map_err(|e| PorcupineError::Io(format!("parse {}: {e}", path.display())))?;
        Ok(records)
    }

    /// Rewrite the whole index atomically.
    pub fn save_all(&self, records: &[ProjectRecord]) -> Result<()> {
        let path = self.path();
        let json = serde_json::to_string_pretty(records)?;
        atomic_write(&path, format!("{json}\n").as_bytes(), true)
    }

    /// Records in insertion order.
    pub fn list(&self) -> Result<Vec<ProjectRecord>> {
        self.load()
    }

    /// Add (or refresh) a project. De-duplicates by canonical path: an existing
    /// record is updated in place instead of duplicated.
    ///
    /// `name` defaults to the directory basename when omitted.
    pub fn add(
        &self,
        path: impl AsRef<Path>,
        name: Option<&str>,
        description: Option<&str>,
    ) -> Result<AddOutcome> {
        let raw = path.as_ref();
        if raw.as_os_str().is_empty() {
            return Err(PorcupineError::tool_args(
                "projects",
                "`path` is required for add",
            ));
        }
        let canonical = canonicalize(raw);
        let display = canonical.to_string_lossy().to_string();
        let mut records = self.load()?;
        let existing = records.iter().position(|r| r.path == display);

        let derived_name = canonical
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| display.clone());
        let name = name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or(derived_name);
        let description = description.unwrap_or("").trim().to_string();

        match existing {
            Some(idx) => {
                let mut changed = false;
                if records[idx].name != name {
                    records[idx].name = name;
                    changed = true;
                }
                if !description.is_empty() && records[idx].description != description {
                    records[idx].description = description;
                    changed = true;
                }
                if changed {
                    self.save_all(&records)?;
                }
                Ok(AddOutcome {
                    record: records[idx].clone(),
                    created: false,
                    changed,
                })
            }
            None => {
                let record = ProjectRecord {
                    name,
                    path: display,
                    description,
                    added_at: Utc::now(),
                };
                records.push(record.clone());
                self.save_all(&records)?;
                Ok(AddOutcome {
                    record,
                    created: true,
                    changed: true,
                })
            }
        }
    }

    /// Remove a project by name or (canonicalized) path. Returns the removed
    /// record, or `None` when nothing matched.
    pub fn remove(&self, name_or_path: &str) -> Result<Option<ProjectRecord>> {
        let needle = name_or_path.trim();
        if needle.is_empty() {
            return Ok(None);
        }
        let needle_path = canonicalize(Path::new(needle))
            .to_string_lossy()
            .to_string();
        let mut records = self.load()?;
        let idx = records
            .iter()
            .position(|r| r.name.eq_ignore_ascii_case(needle) || r.path == needle_path)
            .or_else(|| {
                records
                    .iter()
                    .position(|r| r.name.eq_ignore_ascii_case(&needle_path))
            });
        let Some(idx) = idx else {
            return Ok(None);
        };
        let removed = records.remove(idx);
        self.save_all(&records)?;
        Ok(Some(removed))
    }

    /// Case-insensitive search over name / path / description.
    ///
    /// Every whitespace-separated term must match (AND semantics); an empty
    /// query returns every record.
    pub fn search(&self, query: &str) -> Result<Vec<ProjectRecord>> {
        let needles: Vec<String> = query
            .split_whitespace()
            .map(|t| t.to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        let records = self.load()?;
        if needles.is_empty() {
            return Ok(records);
        }
        Ok(records
            .into_iter()
            .filter(|r| {
                let haystack = format!(
                    "{}\n{}\n{}",
                    r.name.to_ascii_lowercase(),
                    r.path.to_ascii_lowercase(),
                    r.description.to_ascii_lowercase()
                );
                needles.iter().all(|n| haystack.contains(n.as_str()))
            })
            .collect())
    }
}

/// Result of [`ProjectsStore::add`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddOutcome {
    /// The stored record.
    pub record: ProjectRecord,
    /// True when a new record was inserted (false = refreshed existing).
    pub created: bool,
    /// True when the index on disk was rewritten.
    pub changed: bool,
}

/// Canonicalize when the path exists, otherwise fall back to a lexical
/// absolute path so entries added before the directory is created still
/// de-duplicate.
pub fn canonicalize(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    lexical_normalize(&abs)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The `projects` tool: list / search / add / remove entries of the project
/// index.
#[derive(Debug, Clone, Default)]
pub struct ProjectsTool {
    /// When set, overrides `ToolContext::home_dir`.
    home_dir: Option<PathBuf>,
}

impl ProjectsTool {
    /// Tool that resolves the index from `ctx.home_dir`.
    pub fn new() -> Self {
        Self { home_dir: None }
    }

    /// Tool pinned to a fixed home directory.
    pub fn with_home(home_dir: impl Into<PathBuf>) -> Self {
        Self {
            home_dir: Some(home_dir.into()),
        }
    }

    /// Store used for a given invocation.
    pub fn store(&self, ctx: &ToolContext) -> ProjectsStore {
        match &self.home_dir {
            Some(dir) => ProjectsStore::new(dir.clone()),
            None => ProjectsStore::new(ctx.home_dir.clone()),
        }
    }
}

fn render_list(records: &[ProjectRecord], empty_msg: &str) -> String {
    if records.is_empty() {
        return empty_msg.to_string();
    }
    let mut out = format!("{} project(s):\n", records.len());
    for r in records {
        out.push_str(&r.render_line());
        out.push('\n');
    }
    out.trim_end().to_string()
}

#[async_trait]
impl ToolTrait for ProjectsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "projects".to_string(),
            description: "Maintain the persistent project index at \
$PORCUPINE_RS_HOME/projects.json. Actions: list (all projects), search (query over name, \
path and description), add (path, optional name/description), remove (name or path). \
Entries are de-duplicated by canonical path; name defaults to the directory basename."
                .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "action": {
                        "type": "string",
                        "enum": ["list", "search", "add", "remove"],
                        "description": "Projects action to perform"
                    },
                    "path": { "type": "string", "description": "Project directory (add); relative paths resolve against cwd" },
                    "name": { "type": "string", "description": "Display name (add) or name/path to drop (remove)" },
                    "description": { "type": "string", "description": "Optional description (add)" },
                    "query": { "type": "string", "description": "Search query (search)" }
                }),
                &["action"],
            ),
            risk: ToolRisk::Mutating,
            category: "projects".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let action = req_str(&args, "projects", "action")?.to_ascii_lowercase();
        let store = self.store(ctx);
        match action.as_str() {
            "list" | "ls" => {
                let records = store.list()?;
                let text = render_list(
                    &records,
                    "No projects indexed yet. Use action=add with `path`.",
                );
                Ok(ToolOutput::ok(text).with_metadata(serde_json::json!({
                    "count": records.len(),
                    "projects": records,
                })))
            }
            "search" | "find" => {
                let query = opt_nonempty(&args, "query")
                    .or_else(|| opt_nonempty(&args, "name"))
                    .unwrap_or_default();
                let records = store.search(&query)?;
                let text = render_list(&records, &format!("No project matches `{query}`."));
                Ok(ToolOutput::ok(text).with_metadata(serde_json::json!({
                    "query": query,
                    "count": records.len(),
                    "projects": records,
                })))
            }
            "add" | "register" => {
                let raw_path = opt_nonempty(&args, "path")
                    .or_else(|| opt_nonempty(&args, "name"))
                    .ok_or_else(|| PorcupineError::tool_args("projects", "add requires `path`"))?;
                let path = resolve(ctx, &raw_path);
                let name = opt_nonempty(&args, "name");
                let description = opt_nonempty(&args, "description");
                let outcome = store.add(&path, name.as_deref(), description.as_deref())?;
                let verb = if outcome.created {
                    "added"
                } else if outcome.changed {
                    "updated"
                } else {
                    "already indexed"
                };
                let text = format!(
                    "{verb}: {}\n(index: {})",
                    outcome.record.render_line(),
                    store.path().display()
                );
                Ok(ToolOutput::ok(text).with_metadata(serde_json::json!({
                    "created": outcome.created,
                    "changed": outcome.changed,
                    "project": outcome.record,
                })))
            }
            "remove" | "rm" | "delete" => {
                let target = opt_nonempty(&args, "name")
                    .or_else(|| opt_nonempty(&args, "path"))
                    .or_else(|| opt_nonempty(&args, "id"))
                    .ok_or_else(|| {
                        PorcupineError::tool_args("projects", "remove requires `name` or `path`")
                    })?;
                // Try the raw target first, then the cwd-resolved path.
                let mut removed = store.remove(&target)?;
                if removed.is_none() {
                    let resolved = resolve(ctx, &target);
                    removed = store.remove(&resolved.to_string_lossy())?;
                }
                match removed {
                    Some(record) => {
                        Ok(ToolOutput::ok(format!("removed: {}", record.render_line()))
                            .with_metadata(serde_json::json!({ "removed": record })))
                    }
                    None => Ok(ToolOutput::error(format!(
                        "projects: no project named or located at `{target}`"
                    ))),
                }
            }
            other => Err(PorcupineError::tool_args(
                "projects",
                format!("unknown action `{other}`: expected list, search, add or remove"),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::test_cwd;

    fn ctx_for(dir: &Path) -> ToolContext {
        test_cwd(dir).with_home_dir(dir)
    }

    #[test]
    fn add_dedups_by_canonical_path_and_derives_name() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ProjectsStore::new(tmp.path());
        let project = tmp.path().join("my-app");
        std::fs::create_dir_all(&project).unwrap();

        let first = store.add(&project, None, None).unwrap();
        assert!(first.created);
        assert_eq!(first.record.name, "my-app");
        assert!(first.record.path.ends_with("my-app"));

        // Same directory via a `./` suffix and a trailing dot → same record.
        let again = store.add(project.join("."), None, None).unwrap();
        assert!(!again.created);
        assert!(!again.changed);
        assert_eq!(store.list().unwrap().len(), 1);

        // Renaming / describing updates in place.
        let updated = store
            .add(&project, Some("My App"), Some("rust cli"))
            .unwrap();
        assert!(!updated.created);
        assert!(updated.changed);
        let records = store.list().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].name, "My App");
        assert_eq!(records[0].description, "rust cli");
        assert!(tmp.path().join("projects.json").exists());
    }

    #[test]
    fn remove_and_search_work_on_name_path_and_description() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ProjectsStore::new(tmp.path());
        let a = tmp.path().join("alpha");
        let b = tmp.path().join("beta");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        store.add(&a, None, Some("first service")).unwrap();
        store.add(&b, Some("Beta Project"), None).unwrap();

        assert_eq!(store.search("beta").unwrap().len(), 1);
        assert_eq!(store.search("service").unwrap()[0].name, "alpha");
        assert_eq!(store.search("SERVICE beta").unwrap().len(), 0);
        assert_eq!(store.search("").unwrap().len(), 2);

        // Remove by name.
        let removed = store.remove("Beta Project").unwrap().unwrap();
        assert_eq!(removed.name, "Beta Project");
        assert!(store.remove("Beta Project").unwrap().is_none());

        // Remove by path.
        let removed = store.remove(a.to_string_lossy().as_ref()).unwrap().unwrap();
        assert_eq!(removed.name, "alpha");
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn missing_or_corrupt_index_is_handled() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ProjectsStore::new(tmp.path());
        assert!(store.list().unwrap().is_empty());

        std::fs::write(tmp.path().join("projects.json"), "not json").unwrap();
        let err = store.list().unwrap_err();
        assert!(err.to_string().contains("parse"), "{err}");
    }

    #[tokio::test]
    async fn tool_add_list_search_remove_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let tool = ProjectsTool::new();
        let ctx = ctx_for(home.path());
        let project = tmp.path().join("workspace-a");
        std::fs::create_dir_all(&project).unwrap();

        let added = tool
            .execute(
                serde_json::json!({
                    "action": "add",
                    "path": project.to_string_lossy(),
                    "description": "demo repo"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!added.is_error, "{}", added.content);
        assert!(added.content.contains("added:"), "{}", added.content);
        assert!(home.path().join("projects.json").exists());

        let list = tool
            .execute(serde_json::json!({"action": "list"}), &ctx)
            .await
            .unwrap();
        assert!(list.content.contains("workspace-a"), "{}", list.content);

        let search = tool
            .execute(
                serde_json::json!({"action": "search", "query": "demo"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(search.content.contains("workspace-a"), "{}", search.content);

        let missing = tool
            .execute(
                serde_json::json!({"action": "search", "query": "zzz-nothing"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            missing.content.contains("No project matches"),
            "{}",
            missing.content
        );

        let removed = tool
            .execute(
                serde_json::json!({"action": "remove", "name": "workspace-a"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!removed.is_error, "{}", removed.content);
        assert!(removed.content.contains("removed:"), "{}", removed.content);

        let gone = tool
            .execute(serde_json::json!({"action": "list"}), &ctx)
            .await
            .unwrap();
        assert!(
            gone.content.contains("No projects indexed"),
            "{}",
            gone.content
        );

        let nope = tool
            .execute(
                serde_json::json!({"action": "remove", "name": "workspace-a"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(nope.is_error);
    }

    #[tokio::test]
    async fn relative_path_resolves_against_cwd_and_errors_are_reported() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("sub")).unwrap();
        let tool = ProjectsTool::new();
        let ctx = ctx_for(tmp.path());

        let added = tool
            .execute(
                serde_json::json!({"action": "add", "path": "sub", "name": "sub-project"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!added.is_error, "{}", added.content);
        let store = ProjectsStore::new(tmp.path());
        let records = store.list().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].name, "sub-project");
        assert!(records[0].path.ends_with("sub"), "{}", records[0].path);

        let err = tool
            .execute(serde_json::json!({"action": "add"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("path"), "{err}");

        let err = tool
            .execute(serde_json::json!({"action": "nope"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown action"), "{err}");

        let err = tool
            .execute(serde_json::json!({"action": "remove"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("remove requires"), "{err}");
    }

    #[test]
    fn definition_shape_is_registrable() {
        let def = ProjectsTool::new().definition();
        assert_eq!(def.name, "projects");
        assert_eq!(def.parameters["required"], serde_json::json!(["action"]));
        let actions = def.parameters["properties"]["action"]["enum"]
            .as_array()
            .unwrap();
        assert_eq!(actions.len(), 4);
        assert!(actions.contains(&serde_json::json!("list")));
    }

    #[test]
    fn index_survives_a_reload_from_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("persisted");
        std::fs::create_dir_all(&project).unwrap();
        {
            let store = ProjectsStore::new(tmp.path());
            store
                .add(&project, Some("persisted"), Some("survives"))
                .unwrap();
        }
        let reopened = ProjectsStore::new(tmp.path());
        let records = reopened.list().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].name, "persisted");
        assert_eq!(records[0].description, "survives");
        assert!(records[0].added_at <= Utc::now());
    }
}
