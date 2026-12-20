//! `visualize`: generate standalone dark-themed HTML/SVG visualizations
//! (2D charts, Mermaid diagrams, raw SVG/HTML, and 1D Crank-Nicolson quantum
//! wavepacket simulations) saved under `<cwd>/.porcupine/visuals/`.

use crate::util::{atomic_write, object_schema, opt_bool, opt_str, req_str, resolve_path};
use async_trait::async_trait;
use porcupine_core::{Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait};
use serde_json::{json, Value};
use std::path::PathBuf;

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn slugify(s: &str) -> String {
    let slug: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "visual".to_string()
    } else {
        trimmed.chars().take(40).collect()
    }
}

fn wrap_html(title: &str, body: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>{t}</title>
<style>
  body {{ margin: 0; padding: 28px; background: #0b0d12; color: #e6ebf5; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; }}
  .card {{ max-width: 960px; margin: 0 auto; background: #121621; border: 1px solid #242b3d; border-radius: 12px; padding: 24px; }}
  h1 {{ margin: 0 0 16px; font-size: 18px; font-weight: 600; color: #f4f7ff; }}
  svg {{ width: 100%; height: auto; display: block; }}
  pre {{ background: #0b0d12; padding: 14px; border-radius: 8px; overflow-x: auto; }}
</style>
</head>
<body>
<div class="card">
<h1>{t}</h1>
{body}
</div>
</body>
</html>
"#,
        t = escape_html(title)
    )
}

fn render_chart_svg(chart_type: &str, points: &[(f64, f64, Option<String>)]) -> String {
    if points.is_empty() {
        return "<p>No data points.</p>".to_string();
    }
    let w = 800.0_f64;
    let h = 420.0_f64;
    let pad = 52.0_f64;
    let (mut min_x, mut max_x) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut min_y, mut max_y) = (f64::INFINITY, f64::NEG_INFINITY);
    for (x, y, _) in points {
        min_x = min_x.min(*x);
        max_x = max_x.max(*x);
        min_y = min_y.min(*y);
        max_y = max_y.max(*y);
    }
    if (max_x - min_x).abs() < 1e-12 {
        min_x -= 1.0;
        max_x += 1.0;
    }
    if (max_y - min_y).abs() < 1e-12 {
        min_y -= 1.0;
        max_y += 1.0;
    }
    if chart_type == "bar" {
        min_y = min_y.min(0.0);
    }
    let sx = |x: f64| pad + (x - min_x) / (max_x - min_x) * (w - 2.0 * pad);
    let sy = |y: f64| h - pad - (y - min_y) / (max_y - min_y) * (h - 2.0 * pad);

    let mut body = format!(
        r##"<svg viewBox="0 0 {w} {h}" xmlns="http://www.w3.org/2000/svg">
<rect width="{w}" height="{h}" fill="#0d111a" rx="8"/>
<line x1="{pad}" y1="{b}" x2="{r}" y2="{b}" stroke="#334155" stroke-width="1"/>
<line x1="{pad}" y1="{pad}" x2="{pad}" y2="{b}" stroke="#334155" stroke-width="1"/>
<text x="{pad}" y="{tl}" fill="#94a3b8" font-size="11">{min_x:.2}</text>
<text x="{r}" y="{tl}" fill="#94a3b8" font-size="11" text-anchor="end">{max_x:.2}</text>
<text x="8" y="{pad}" fill="#94a3b8" font-size="11">{max_y:.2}</text>
<text x="8" y="{b}" fill="#94a3b8" font-size="11">{min_y:.2}</text>
"##,
        b = h - pad,
        r = w - pad,
        tl = h - pad + 18.0
    );

    if chart_type == "bar" {
        let bw = ((w - 2.0 * pad) / (points.len() as f64).max(1.0) * 0.72).max(4.0);
        let y0 = sy(0.0);
        for (i, (_, y, label)) in points.iter().enumerate() {
            let cx = pad + (i as f64 + 0.5) * (w - 2.0 * pad) / (points.len() as f64);
            let yv = sy(*y);
            let top = y0.min(yv);
            let bh = (y0 - yv).abs().max(1.0);
            body.push_str(&format!(
                r##"<rect x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" fill="#34d399" rx="3"/>"##,
                cx - bw / 2.0,
                top,
                bw,
                bh
            ));
            if let Some(lbl) = label {
                body.push_str(&format!(
                    r##"<text x="{:.1}" y="{:.1}" fill="#94a3b8" font-size="10" text-anchor="middle">{}</text>"##,
                    cx,
                    h - pad + 32.0,
                    escape_html(lbl)
                ));
            }
        }
    } else {
        if chart_type != "scatter" {
            let poly: Vec<String> = points
                .iter()
                .map(|(x, y, _)| format!("{:.1},{:.1}", sx(*x), sy(*y)))
                .collect();
            body.push_str(&format!(
                r##"<polyline fill="none" stroke="#34d399" stroke-width="2.5" points="{}"/>"##,
                poly.join(" ")
            ));
        }
        for (x, y, _) in points {
            body.push_str(&format!(
                r##"<circle cx="{:.1}" cy="{:.1}" r="3.5" fill="#6ee7b7"/>"##,
                sx(*x),
                sy(*y)
            ));
        }
    }
    body.push_str("</svg>");
    body
}

/// 1D Crank-Nicolson evolution of a Gaussian wavepacket (free or harmonic `0.5*k*x^2`).
/// Returns `(x, |psi(x)|^2)` sampled across the grid after `steps` time steps.
#[allow(clippy::too_many_arguments)]
pub fn simulate_quantum_1d(
    grid: usize,
    domain: (f64, f64),
    dt: f64,
    steps: usize,
    center: f64,
    width: f64,
    momentum: f64,
    harmonic_k: f64,
) -> Vec<(f64, f64)> {
    let n = grid.clamp(32, 256);
    let dx = (domain.1 - domain.0) / (n - 1) as f64;
    let kinetic = 0.5 / (dx * dx);
    let off = -0.5 * dt * kinetic;
    let count = n - 2;

    let mut real = vec![0.0_f64; n];
    let mut imag = vec![0.0_f64; n];
    let mut norm = 0.0_f64;
    for i in 1..n - 1 {
        let x = domain.0 + i as f64 * dx;
        let env = (-(x - center).powi(2) / (2.0 * width * width)).exp();
        let phase = momentum * x;
        real[i] = env * phase.cos();
        imag[i] = env * phase.sin();
        norm += real[i] * real[i] + imag[i] * imag[i];
    }
    let scale = (norm * dx).sqrt().max(1e-12);
    for i in 1..n - 1 {
        real[i] /= scale;
        imag[i] /= scale;
    }

    let mut diag = vec![0.0_f64; count];
    let mut inv_r = vec![0.0_f64; count];
    let mut inv_i = vec![0.0_f64; count];
    let mut cp_r = vec![0.0_f64; count];
    let mut cp_i = vec![0.0_f64; count];
    for i in 0..count {
        let x = domain.0 + (i + 1) as f64 * dx;
        let v = 0.5 * harmonic_k * x * x;
        let d = 0.5 * dt * (2.0 * kinetic + v);
        diag[i] = d;
        let ar = 1.0 + if i > 0 { off * cp_i[i - 1] } else { 0.0 };
        let ai = d - if i > 0 { off * cp_r[i - 1] } else { 0.0 };
        let denom = ar * ar + ai * ai;
        inv_r[i] = ar / denom;
        inv_i[i] = -ai / denom;
        cp_r[i] = -off * inv_i[i];
        cp_i[i] = off * inv_r[i];
    }

    let mut rhs_r = vec![0.0_f64; count];
    let mut rhs_i = vec![0.0_f64; count];
    for _ in 0..steps.min(2000) {
        for i in 0..count {
            let k = i + 1;
            let d = diag[i];
            let sum_r = real[k - 1] + real[k + 1];
            let sum_i = imag[k - 1] + imag[k + 1];
            rhs_r[i] = real[k] + d * imag[k] + off * sum_i;
            rhs_i[i] = imag[k] - d * real[k] - off * sum_r;
            if i > 0 {
                rhs_r[i] -= -off * rhs_i[i - 1];
                rhs_i[i] -= off * rhs_r[i - 1];
            }
            let nr = rhs_r[i] * inv_r[i] - rhs_i[i] * inv_i[i];
            let ni = rhs_r[i] * inv_i[i] + rhs_i[i] * inv_r[i];
            rhs_r[i] = nr;
            rhs_i[i] = ni;
        }
        for i in (0..count).rev() {
            let k = i + 1;
            if i + 1 < count {
                let nr = real[k + 1];
                let ni = imag[k + 1];
                real[k] = rhs_r[i] - (cp_r[i] * nr - cp_i[i] * ni);
                imag[k] = rhs_i[i] - (cp_r[i] * ni + cp_i[i] * nr);
            } else {
                real[k] = rhs_r[i];
                imag[k] = rhs_i[i];
            }
        }
    }

    (0..n)
        .map(|i| {
            let x = domain.0 + i as f64 * dx;
            (x, real[i] * real[i] + imag[i] * imag[i])
        })
        .collect()
}

/// Standalone `visualize` tool.
#[derive(Debug, Default, Clone, Copy)]
pub struct VisualizeTool;

impl VisualizeTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ToolTrait for VisualizeTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "visualize".to_string(),
            description: "Render a standalone HTML/SVG visualization (kind: chart | mermaid | \
                          svg | html | quantum) to disk and return its path."
                .to_string(),
            parameters: object_schema(
                json!({
                    "kind": { "type": "string", "description": "chart | mermaid | svg | html | quantum" },
                    "title": { "type": "string", "description": "Title shown on the visualization" },
                    "chart_type": { "type": "string", "description": "line | bar | scatter (for kind=chart)" },
                    "points": {
                        "type": "array",
                        "description": "Array of {x, y, label?} objects (for kind=chart)"
                    },
                    "content": { "type": "string", "description": "Mermaid source, SVG markup, or HTML snippet" },
                    "steps": { "type": "integer", "description": "Evolution steps for kind=quantum (default 80)" },
                    "harmonic_k": { "type": "number", "description": "Harmonic potential stiffness for kind=quantum (default 1.0)" },
                    "path": { "type": "string", "description": "Optional output HTML path" },
                    "open": { "type": "boolean", "description": "Open in the default browser (default false)" }
                }),
                &["kind", "title"],
            ),
            risk: ToolRisk::Mutating,
            category: "output".to_string(),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let kind = req_str(&args, "visualize", "kind")?.to_ascii_lowercase();
        let title = req_str(&args, "visualize", "title")?;
        let html_body = match kind.as_str() {
            "chart" => {
                let chart_type = opt_str(&args, "chart_type")
                    .unwrap_or_else(|| "line".to_string())
                    .to_ascii_lowercase();
                let mut pts = Vec::new();
                if let Some(arr) = args.get("points").and_then(Value::as_array) {
                    for (idx, item) in arr.iter().enumerate() {
                        let x = item
                            .get("x")
                            .and_then(Value::as_f64)
                            .unwrap_or(idx as f64);
                        if let Some(y) = item.get("y").and_then(Value::as_f64) {
                            let label = item
                                .get("label")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            pts.push((x, y, label));
                        }
                    }
                }
                render_chart_svg(&chart_type, &pts)
            }
            "mermaid" => {
                let src = opt_str(&args, "content").unwrap_or_default();
                format!(
                    "<pre class=\"mermaid\">{}</pre>\
                     <script type=\"module\">import mermaid from 'https://cdn.jsdelivr.net/npm/mermaid@11/dist/mermaid.esm.min.mjs'; mermaid.initialize({{startOnLoad:true,theme:'dark'}});</script>",
                    escape_html(&src)
                )
            }
            "svg" | "html" => opt_str(&args, "content").unwrap_or_default(),
            "quantum" => {
                let steps = args.get("steps").and_then(Value::as_u64).unwrap_or(80) as usize;
                let k = args
                    .get("harmonic_k")
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0);
                let density = simulate_quantum_1d(128, (-6.0, 6.0), 0.01, steps, -1.5, 0.7, 2.0, k);
                let pts: Vec<(f64, f64, Option<String>)> =
                    density.into_iter().map(|(x, p)| (x, p, None)).collect();
                render_chart_svg("line", &pts)
            }
            other => {
                return Ok(ToolOutput::error(format!(
                    "visualize: unsupported kind '{other}' (expected chart|mermaid|svg|html|quantum)"
                )));
            }
        };

        let html = wrap_html(&title, &html_body);
        let out_path: PathBuf = match opt_str(&args, "path") {
            Some(p) => resolve_path(ctx, &p),
            None => {
                let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S");
                ctx.cwd
                    .join(".porcupine/visuals")
                    .join(format!("{ts}-{}.html", slugify(&title)))
            }
        };
        if let Err(e) = atomic_write(&out_path, html.as_bytes(), true) {
            return Ok(ToolOutput::error(format!(
                "visualize: failed to write {}: {e}",
                out_path.display()
            )));
        }
        let mut opened = false;
        if opt_bool(&args, "open", false) {
            let cmd = if cfg!(target_os = "macos") {
                Some("open")
            } else if cfg!(target_os = "linux") {
                Some("xdg-open")
            } else {
                None
            };
            if let Some(bin) = cmd {
                opened = std::process::Command::new(bin)
                    .arg(&out_path)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .is_ok();
            }
        }
        Ok(ToolOutput::ok(format!(
            "wrote {kind} visualization to file://{} ({} bytes){}",
            out_path.display(),
            html.len(),
            if opened { " · opened" } else { "" }
        ))
        .with_metadata(json!({
            "kind": kind,
            "path": out_path.display().to_string(),
            "bytes": html.len(),
            "opened": opened,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::test_cwd;

    #[test]
    fn quantum_wavepacket_preserves_probability_norm() {
        let pts = simulate_quantum_1d(128, (-8.0, 8.0), 0.01, 60, -1.0, 0.8, 1.5, 0.5);
        let dx = 16.0 / 127.0;
        let norm: f64 = pts.iter().map(|(_, p)| p * dx).sum();
        assert!((norm - 1.0).abs() < 1e-2, "norm drifted: {norm}");
    }

    #[tokio::test]
    async fn chart_writes_standalone_html() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_cwd(dir.path());
        let out = VisualizeTool::new()
            .execute(
                json!({
                    "kind": "chart",
                    "title": "Loss Curve",
                    "chart_type": "line",
                    "points": [{"x": 1, "y": 2.0}, {"x": 2, "y": 1.1}, {"x": 3, "y": 0.4}]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        let p = out.metadata.unwrap()["path"].as_str().unwrap().to_string();
        let html = std::fs::read_to_string(p).unwrap();
        assert!(html.contains("<polyline"));
        assert!(html.contains("Loss Curve"));
    }
}
