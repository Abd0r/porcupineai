//! `experiments`: append-only JSONL ledger of experiment runs at
//! `<home_dir>/experiments.jsonl`, with list/show/compare and a readable
//! metrics table showing deltas and percent changes.

use crate::util::{object_schema, opt_nonempty, opt_str, req_str};
use async_trait::async_trait;
use chrono::Utc;
use porcupine_core::{
    PorcupineError, Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// One recorded run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub params: serde_json::Value,
    #[serde(default)]
    pub metrics: serde_json::Value,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub created_at: String,
}

/// Maximum number of runs listed in one response.
const MAX_LIST: usize = 200;

#[derive(Debug, Clone)]
pub struct ExperimentLedger {
    path: PathBuf,
}

impl ExperimentLedger {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn default_path(home_dir: &Path) -> PathBuf {
        home_dir.join("experiments.jsonl")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<(Vec<RunRecord>, usize)> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
            Err(e) => {
                return Err(PorcupineError::Io(format!(
                    "read {}: {e}",
                    self.path.display()
                )))
            }
        };
        let mut runs = Vec::new();
        let mut bad = 0usize;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<RunRecord>(line) {
                Ok(r) => runs.push(r),
                Err(_) => bad += 1,
            }
        }
        Ok((runs, bad))
    }

    pub fn append(&self, run: &RunRecord) -> Result<()> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| PorcupineError::Io(format!("create {}: {e}", parent.display())))?;
        }
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| PorcupineError::Io(format!("open {}: {e}", self.path.display())))?;
        writeln!(file, "{}", serde_json::to_string(run)?)
            .map_err(|e| PorcupineError::Io(format!("append {}: {e}", self.path.display())))?;
        Ok(())
    }

    pub fn get(&self, id: &str) -> Result<Option<RunRecord>> {
        let (runs, _) = self.load()?;
        Ok(runs.into_iter().find(|r| r.id == id))
    }
}

fn parse_id(raw: &str) -> Option<u64> {
    raw.strip_prefix("run-").and_then(|s| s.parse().ok())
}

fn render_params(params: &serde_json::Value) -> String {
    match params {
        serde_json::Value::Null => String::new(),
        serde_json::Value::Object(map) if map.is_empty() => String::new(),
        other => other.to_string(),
    }
}

fn format_number(v: f64) -> String {
    if v.is_nan() || v.is_infinite() {
        "n/a".to_string()
    } else if (v - v.round()).abs() < 1e-9 {
        format!("{}", v.round() as i64)
    } else if v.abs() >= 1000.0 {
        format!("{v:.1}")
    } else {
        let s = format!("{v:.4}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn metric_value(metrics: &serde_json::Value, key: &str) -> Option<f64> {
    metrics.get(key).and_then(|v| match v {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    })
}

/// Render a metrics comparison table for two runs.
pub fn compare_table(baseline: &RunRecord, latest: &RunRecord) -> String {
    let mut keys: Vec<String> = Vec::new();
    if let Some(map) = baseline.metrics.as_object() {
        keys.extend(map.keys().cloned());
    }
    if let Some(map) = latest.metrics.as_object() {
        for k in map.keys() {
            if !keys.contains(k) {
                keys.push(k.clone());
            }
        }
    }
    keys.sort();

    let name_w = 22usize;
    let col_w = 14usize;
    let mut out = String::new();
    out.push_str(&format!(
        "competing runs: {} ({}) vs {} ({}), sorted by name\n",
        baseline.id, baseline.name, latest.id, latest.name
    ));
    out.push_str(&format!(
        "{:<name_w$} {:<col_w$} {:<col_w$} {:>col_w$} {:>10}\n",
        "metric", baseline.id, latest.id, "delta", "pct"
    ));
    out.push_str(&format!(
        "{:-<name_w$} {:-<col_w$} {:-<col_w$} {:-<col_w$} {:-<10}\n",
        "", "", "", "", ""
    ));
    if keys.is_empty() {
        out.push_str("(no metrics recorded)\n");
        return out;
    }
    for key in keys {
        let base_val = metric_value(&baseline.metrics, &key);
        let new_val = metric_value(&latest.metrics, &key);
        let b_str = base_val
            .map(format_number)
            .unwrap_or_else(|| "-".to_string());
        let n_str = new_val
            .map(format_number)
            .unwrap_or_else(|| "-".to_string());
        let (d_str, pct_str) = match (base_val, new_val) {
            (Some(b), Some(n)) => {
                let delta = n - b;
                let pct = if b != 0.0 {
                    (delta / b) * 100.0
                } else {
                    f64::NAN
                };
                (
                    format_number(delta),
                    if pct.is_nan() {
                        "n/a".to_string()
                    } else {
                        format!("{:+.1}%", pct)
                    },
                )
            }
            _ => ("-".to_string(), "-".to_string()),
        };
        out.push_str(&format!(
            "{:<name_w$} {:<col_w$} {:<col_w$} {:>col_w$} {:>10}\n",
            crate::util::truncate_chars(&key, name_w),
            b_str,
            n_str,
            d_str,
            pct_str
        ));
    }
    out
}

fn render_run(run: &RunRecord) -> String {
    let mut out = format!("{}  {}  ({})\n", run.id, run.name, run.created_at);
    let params = render_params(&run.params);
    if !params.is_empty() {
        out.push_str(&format!("  params: {params}\n"));
    }
    out.push_str(&format!("  metrics: {}\n", run.metrics));
    if !run.notes.is_empty() {
        out.push_str(&format!("  notes: {}\n", run.notes));
    }
    out
}

#[derive(Debug, Default, Clone)]
pub struct ExperimentsTool;

impl ExperimentsTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ToolTrait for ExperimentsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "experiments".to_string(),
            description: "Append-only experiment ledger (JSONL at <home>/experiments.jsonl). \
                          Actions: append {name, params?, metrics, notes?}, list {name?}, \
                          show {id}, compare {ids? | name} — prints an aligned metrics table \
                          with deltas and percent changes."
                .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "action": {
                        "type": "string",
                        "enum": ["append", "list", "show", "compare"],
                        "description": "Ledger action"
                    },
                    "name": { "type": "string", "description": "Experiment name (append/list/compare)" },
                    "params": { "type": "object", "description": "Run parameters (append)" },
                    "metrics": { "type": "object", "description": "Metric name -> number (append, required)" },
                    "notes": { "type": "string", "description": "Free-form notes (append)" },
                    "id": { "type": "string", "description": "Run id (show)" },
                    "ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Run ids for compare (defaults to the latest two for `name`)"
                    }
                }),
                &["action"],
            ),
            risk: ToolRisk::Mutating,
            category: "research".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let action = req_str(&args, "experiments", "action")?.to_ascii_lowercase();
        let ledger = ExperimentLedger::at(ExperimentLedger::default_path(&ctx.home_dir));
        match action.as_str() {
            "append" => Ok(ledger_append(&ledger, &args)),
            "list" => Ok(ledger_list(&ledger, &args)),
            "show" => Ok(ledger_show(&ledger, &args)),
            "compare" => Ok(ledger_compare(&ledger, &args)),
            other => Ok(ToolOutput::error(format!(
                "experiments: unknown action `{other}` (expected append|list|show|compare)"
            ))),
        }
    }
}

fn ledger_append(ledger: &ExperimentLedger, args: &serde_json::Value) -> ToolOutput {
    let name = match opt_nonempty(args, "name") {
        Some(n) => n,
        None => return ToolOutput::error("experiments: append requires a non-empty `name`"),
    };
    let metrics = match args.get("metrics") {
        Some(serde_json::Value::Object(m)) => serde_json::Value::Object(m.clone()),
        Some(_) => {
            return ToolOutput::error(
                "experiments: `metrics` must be an object of metric name -> number",
            )
        }
        None => return ToolOutput::error("experiments: append requires a `metrics` object"),
    };
    if metrics.as_object().map(|m| m.is_empty()).unwrap_or(true) {
        return ToolOutput::error("experiments: `metrics` must contain at least one metric");
    }
    let params = match args.get("params") {
        Some(serde_json::Value::Object(m)) => serde_json::Value::Object(m.clone()),
        Some(serde_json::Value::Null) | None => serde_json::json!({}),
        Some(_) => return ToolOutput::error("experiments: `params` must be an object"),
    };
    let (runs, _) = match ledger.load() {
        Ok(v) => v,
        Err(e) => return ToolOutput::error(format!("experiments: {e}")),
    };
    let next_num = runs
        .iter()
        .filter_map(|r| parse_id(&r.id))
        .max()
        .unwrap_or(0)
        + 1;
    let run = RunRecord {
        id: format!("run-{next_num}"),
        name,
        params,
        metrics,
        notes: opt_str(args, "notes").unwrap_or_default(),
        created_at: Utc::now().to_rfc3339(),
    };
    if let Err(e) = ledger.append(&run) {
        return ToolOutput::error(format!("experiments: {e}"));
    }
    ToolOutput::ok(format!("appended {}\n{}", run.id, render_run(&run))).with_metadata(
        serde_json::json!({
            "action": "append",
            "run": run,
            "runs": 1,
        }),
    )
}

fn ledger_list(ledger: &ExperimentLedger, args: &serde_json::Value) -> ToolOutput {
    let (runs, bad) = match ledger.load() {
        Ok(v) => v,
        Err(e) => return ToolOutput::error(format!("experiments: {e}")),
    };
    let name_filter = opt_nonempty(args, "name");
    let filtered: Vec<&RunRecord> = runs
        .iter()
        .filter(|r| match &name_filter {
            Some(n) => &r.name == n,
            None => true,
        })
        .collect();
    if filtered.is_empty() {
        let msg = match &name_filter {
            Some(n) => format!("no runs recorded for experiment `{n}`"),
            None => {
                "experiment ledger is empty (use action=append with name + metrics)".to_string()
            }
        };
        return ToolOutput::ok(msg).with_metadata(serde_json::json!({
            "action": "list",
            "runs": 0,
            "records": [],
        }));
    }
    let mut out = format!("{} run(s):\n", filtered.len());
    for run in filtered.iter().take(MAX_LIST) {
        out.push_str(&format!("{}  {}  {}\n", run.id, run.name, run.metrics));
    }
    if filtered.len() > MAX_LIST {
        out.push_str(&format!(
            "… {} more (increase visibility by filtering by name)\n",
            filtered.len() - MAX_LIST
        ));
    }
    if bad > 0 {
        out.push_str(&format!("warning: {bad} malformed line(s) skipped\n"));
    }
    let records: Vec<&RunRecord> = filtered.iter().take(MAX_LIST).copied().collect();
    ToolOutput::ok(out).with_metadata(serde_json::json!({
        "action": "list",
        "runs": filtered.len(),
        "records": records,
    }))
}

fn ledger_show(ledger: &ExperimentLedger, args: &serde_json::Value) -> ToolOutput {
    let Some(id) = opt_nonempty(args, "id") else {
        return ToolOutput::error("experiments: show requires `id`");
    };
    match ledger.get(&id) {
        Ok(Some(run)) => ToolOutput::ok(render_run(&run)).with_metadata(serde_json::json!({
            "action": "show",
            "run": run,
            "runs": 1,
        })),
        Ok(None) => ToolOutput::error(format!("experiments: no run with id `{id}`")),
        Err(e) => ToolOutput::error(format!("experiments: {e}")),
    }
}

fn ledger_compare(ledger: &ExperimentLedger, args: &serde_json::Value) -> ToolOutput {
    let (runs, _) = match ledger.load() {
        Ok(v) => v,
        Err(e) => return ToolOutput::error(format!("experiments: {e}")),
    };
    let ids = crate::plan::normalize_list(args.get("ids"));
    let selected: Vec<RunRecord> = if !ids.is_empty() {
        let mut picked = Vec::new();
        for id in &ids {
            match runs.iter().find(|r| &r.id == id) {
                Some(r) => picked.push(r.clone()),
                None => return ToolOutput::error(format!("experiments: no run with id `{id}`")),
            }
        }
        picked
    } else if let Some(name) = opt_nonempty(args, "name") {
        let mut matching: Vec<RunRecord> =
            runs.iter().filter(|r| r.name == name).cloned().collect();
        if matching.len() < 2 {
            return ToolOutput::error(format!(
                "experiments: compare needs at least two runs named `{name}` (found {})",
                matching.len()
            ));
        }
        let base = matching.remove(0);
        let newer = matching.remove(matching.len() - 1);
        let mut pair = vec![base, newer];
        pair.sort_by_key(|r| parse_id(&r.id).unwrap_or(u64::MAX));
        pair
    } else {
        if runs.len() < 2 {
            return ToolOutput::error(
                "experiments: compare requires `ids` (two run ids), a `name`, or at least two recorded runs",
            );
        }
        let mut tail: Vec<RunRecord> = runs.iter().rev().take(2).cloned().collect();
        tail.reverse();
        tail
    };
    if selected.len() < 2 {
        return ToolOutput::error("experiments: compare requires at least two runs");
    }
    let baseline = &selected[0];
    let latest = &selected[selected.len() - 1];
    let table = compare_table(baseline, latest);
    ToolOutput::ok(table).with_metadata(serde_json::json!({
        "action": "compare",
        "runs": selected.len(),
        "baseline": baseline.id,
        "latest": latest.id,
        "ids": selected.iter().map(|r| r.id.clone()).collect::<Vec<_>>(),
    }))
}

/// Build the delta row for a metric (exposed for tests).
pub fn metric_delta(
    baseline: &RunRecord,
    latest: &RunRecord,
    key: &str,
) -> Option<(f64, Option<f64>)> {
    let b = metric_value(&baseline.metrics, key)?;
    let n = metric_value(&latest.metrics, key)?;
    let delta = n - b;
    let pct = if b != 0.0 {
        Some(delta / b * 100.0)
    } else {
        None
    };
    Some((delta, pct))
}

/// Convenience: merged metric keys of two runs.
pub fn metric_keys(a: &RunRecord, b: &RunRecord) -> Vec<String> {
    let mut keys: BTreeMap<String, ()> = BTreeMap::new();
    for run in [a, b] {
        if let Some(map) = run.metrics.as_object() {
            for k in map.keys() {
                keys.insert(k.clone(), ());
            }
        }
    }
    keys.into_keys().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::test_cwd;

    fn ctx_with_home(tmp: &Path) -> ToolContext {
        test_cwd(tmp).with_home_dir(tmp)
    }

    async fn call(
        tool: &ExperimentsTool,
        ctx: &ToolContext,
        args: serde_json::Value,
    ) -> ToolOutput {
        tool.execute(args, ctx).await.unwrap()
    }

    #[tokio::test]
    async fn append_list_show_compare() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ctx_with_home(tmp.path());
        let tool = ExperimentsTool::new();

        let empty = call(&tool, &ctx, serde_json::json!({"action": "list"})).await;
        assert!(!empty.is_error);
        assert_eq!(empty.metadata.clone().unwrap()["runs"], 0);

        let first = call(
            &tool,
            &ctx,
            serde_json::json!({
                "action": "append",
                "name": "baseline",
                "params": {"lr": 0.01, "batch": 32},
                "metrics": {"accuracy": 0.80, "loss": 1.20},
                "notes": "initial run"
            }),
        )
        .await;
        assert!(!first.is_error, "{}", first.content);
        assert_eq!(first.metadata.clone().unwrap()["run"]["id"], "run-1");
        assert!(first.content.contains("appended run-1"));

        let second = call(
            &tool,
            &ctx,
            serde_json::json!({
                "action": "append",
                "name": "baseline",
                "params": {"lr": 0.005},
                "metrics": {"accuracy": 0.90, "loss": 0.60, "f1": 0.88}
            }),
        )
        .await;
        assert!(!second.is_error);
        assert_eq!(second.metadata.clone().unwrap()["run"]["id"], "run-2");

        let listed = call(&tool, &ctx, serde_json::json!({"action": "list"})).await;
        assert_eq!(listed.metadata.clone().unwrap()["runs"], 2);
        assert!(listed.content.contains("run-1  baseline"));
        assert!(listed.content.contains("run-2  baseline"));

        let filtered = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "list", "name": "other"}),
        )
        .await;
        assert_eq!(filtered.metadata.clone().unwrap()["runs"], 0);
        assert!(filtered.content.contains("no runs recorded"));

        let shown = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "show", "id": "run-2"}),
        )
        .await;
        assert!(!shown.is_error);
        assert!(shown.content.contains("run-2  baseline"));
        assert!(shown.content.contains("lr"));
        let missing = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "show", "id": "run-99"}),
        )
        .await;
        assert!(missing.is_error);
        assert!(missing.content.contains("no run with id"));

        let compared = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "compare", "name": "baseline"}),
        )
        .await;
        assert!(!compared.is_error, "{}", compared.content);
        let meta = compared.metadata.clone().unwrap();
        assert_eq!(meta["runs"], 2);
        assert_eq!(meta["baseline"], "run-1");
        assert_eq!(meta["latest"], "run-2");
        assert!(compared.content.contains("metric"));
        assert!(compared.content.contains("accuracy"));
        assert!(compared.content.contains("0.1"), "{}", compared.content);
        assert!(compared.content.contains("+12.5%"), "{}", compared.content);
        assert!(compared.content.contains("-0.6"), "{}", compared.content);
        assert!(compared.content.contains("-50.0%"), "{}", compared.content);
        assert!(compared.content.contains("f1"));

        // compare by explicit ids
        let by_ids = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "compare", "ids": ["run-1", "run-2"]}),
        )
        .await;
        assert!(!by_ids.is_error);
        assert_eq!(
            by_ids.metadata.clone().unwrap()["ids"],
            serde_json::json!(["run-1", "run-2"])
        );

        // compare default = latest two
        let default_cmp = call(&tool, &ctx, serde_json::json!({"action": "compare"})).await;
        assert!(!default_cmp.is_error, "{}", default_cmp.content);

        // ledger has 2 JSONL lines
        let raw = std::fs::read_to_string(tmp.path().join("experiments.jsonl")).unwrap();
        assert_eq!(raw.lines().count(), 2);
    }

    #[tokio::test]
    async fn append_validates_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ctx_with_home(tmp.path());
        let tool = ExperimentsTool::new();
        let no_name = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "append", "metrics": {"a": 1}}),
        )
        .await;
        assert!(no_name.is_error);
        let no_metrics = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "append", "name": "x"}),
        )
        .await;
        assert!(no_metrics.is_error);
        assert!(
            no_metrics.content.contains("`metrics` object"),
            "{}",
            no_metrics.content
        );
        let empty_metrics = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "append", "name": "x", "metrics": {}}),
        )
        .await;
        assert!(empty_metrics.is_error);
        let bad_params = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "append", "name": "x", "metrics": {"a": 1}, "params": "nope"}),
        )
        .await;
        assert!(bad_params.is_error);
        let bad_action = call(&tool, &ctx, serde_json::json!({"action": "nope"})).await;
        assert!(bad_action.is_error);
    }

    #[tokio::test]
    async fn compare_requires_two_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ctx_with_home(tmp.path());
        let tool = ExperimentsTool::new();
        call(
            &tool,
            &ctx,
            serde_json::json!({"action": "append", "name": "solo", "metrics": {"a": 1}}),
        )
        .await;
        let cmp = call(&tool, &ctx, serde_json::json!({"action": "compare"})).await;
        assert!(cmp.is_error);
        let by_name = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "compare", "name": "solo"}),
        )
        .await;
        assert!(by_name.is_error);
        assert!(
            by_name.content.contains("at least two runs"),
            "{}",
            by_name.content
        );
        let unknown_id = call(
            &tool,
            &ctx,
            serde_json::json!({"action": "compare", "ids": ["run-1", "run-7"]}),
        )
        .await;
        assert!(unknown_id.is_error);
    }

    #[test]
    fn compare_table_handles_zero_baseline_and_missing_keys() {
        let base = RunRecord {
            id: "run-1".into(),
            name: "a".into(),
            params: serde_json::json!({}),
            metrics: serde_json::json!({"zero": 0.0, "only_base": 5}),
            notes: String::new(),
            created_at: "t0".into(),
        };
        let latest = RunRecord {
            id: "run-2".into(),
            name: "a".into(),
            params: serde_json::json!({}),
            metrics: serde_json::json!({"zero": 3.0, "only_latest": 9}),
            notes: String::new(),
            created_at: "t1".into(),
        };
        let table = compare_table(&base, &latest);
        assert!(table.contains("n/a"), "{table}");
        assert!(table.contains("only_base"));
        assert!(table.contains("only_latest"));
        assert_eq!(metric_delta(&base, &latest, "zero"), Some((3.0, None)));
        assert!(metric_delta(&base, &latest, "only_base").is_none());
        assert_eq!(
            metric_keys(&base, &latest),
            vec!["only_base", "only_latest", "zero"]
        );
    }

    #[test]
    fn number_formatting() {
        assert_eq!(format_number(1.0), "1");
        assert_eq!(format_number(0.125), "0.125");
        assert_eq!(format_number(12345.5), "12345.5");
        assert_eq!(format_number(f64::NAN), "n/a");
    }
}
