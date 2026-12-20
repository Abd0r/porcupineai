//! `computer_use`: native macOS observational screenshot + confirm-gated input
//! dispatch (`screencapture` + `osascript`).

use crate::util::{object_schema, opt_bool, opt_str, req_str, resolve_path};
use async_trait::async_trait;
use porcupine_core::{Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait};
use serde_json::{json, Value};

fn command_exists(name: &str) -> bool {
    std::process::Command::new("which")
        .arg(name)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn escape_applescript_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn key_code_for(name: &str) -> Option<u32> {
    match name.to_ascii_lowercase().as_str() {
        "enter" | "return" => Some(36),
        "tab" => Some(48),
        "space" => Some(49),
        "backspace" | "delete" => Some(51),
        "escape" | "esc" => Some(53),
        "left" => Some(123),
        "right" => Some(124),
        "down" => Some(125),
        "up" => Some(126),
        "home" => Some(115),
        "end" => Some(119),
        "pageup" => Some(116),
        "pagedown" => Some(121),
        _ => None,
    }
}

/// Cross-platform-aware `computer_use` tool (native macOS backend).
#[derive(Debug, Default, Clone, Copy)]
pub struct ComputerUseTool {
    dry_run: bool,
}

impl ComputerUseTool {
    pub fn new() -> Self {
        Self { dry_run: false }
    }

    /// Create a tool that validates arguments and returns planned commands
    /// without touching the host screen or input devices (for tests).
    pub fn dry_run() -> Self {
        Self { dry_run: true }
    }
}

#[async_trait]
impl ToolTrait for ComputerUseTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "computer_use".to_string(),
            description: "Inspect or interact with the desktop (status | screenshot | click | \
                          type | key). Screenshots are observational; input actions require \
                          `confirm: true`."
                .to_string(),
            parameters: object_schema(
                json!({
                    "action": { "type": "string", "description": "status | screenshot | click | type | key" },
                    "path": { "type": "string", "description": "Output PNG path for screenshot" },
                    "x": { "type": "integer", "description": "X coordinate in pixels (for click)" },
                    "y": { "type": "integer", "description": "Y coordinate in pixels (for click)" },
                    "text": { "type": "string", "description": "Text to type (for type)" },
                    "key": { "type": "string", "description": "Named key (enter, escape, tab, space, up/down/left/right, etc.)" },
                    "confirm": { "type": "boolean", "description": "Must be true for click/type/key actions" }
                }),
                &["action"],
            ),
            risk: ToolRisk::Mutating,
            category: "desktop".to_string(),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let action = req_str(&args, "computer_use", "action")?.to_ascii_lowercase();
        if action == "status" {
            let os = std::env::consts::OS;
            let has_sc = cfg!(target_os = "macos") && command_exists("screencapture");
            let has_osa = cfg!(target_os = "macos") && command_exists("osascript");
            return Ok(ToolOutput::ok(format!(
                "os={os} screencapture={has_sc} osascript={has_osa}"
            ))
            .with_metadata(json!({
                "os": os,
                "screencapture": has_sc,
                "osascript": has_osa,
            })));
        }

        if action == "screenshot" {
            let out_path = match opt_str(&args, "path") {
                Some(p) => resolve_path(ctx, &p),
                None => {
                    let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S");
                    ctx.cwd
                        .join(".porcupine/screenshots")
                        .join(format!("screen-{ts}.png"))
                }
            };
            if let Some(parent) = out_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if self.dry_run {
                return Ok(ToolOutput::ok(format!(
                    "dry-run: screencapture -x {}",
                    out_path.display()
                )));
            }
            if !cfg!(target_os = "macos") {
                return Ok(ToolOutput::error(
                    "computer_use: native screenshot is currently implemented for macOS only",
                ));
            }
            let status = std::process::Command::new("screencapture")
                .args(["-x"])
                .arg(&out_path)
                .status();
            return match status {
                Ok(s) if s.success() => Ok(ToolOutput::ok(format!(
                    "saved screenshot to {}",
                    out_path.display()
                ))
                .with_metadata(json!({ "path": out_path.display().to_string() }))),
                Ok(s) => Ok(ToolOutput::error(format!(
                    "computer_use: screencapture exited with {s} (check Screen Recording permission)"
                ))),
                Err(e) => Ok(ToolOutput::error(format!(
                    "computer_use: failed to launch screencapture: {e}"
                ))),
            };
        }

        if !opt_bool(&args, "confirm", false) {
            return Ok(ToolOutput::error(format!(
                "computer_use: action '{action}' requires explicit `confirm: true`"
            )));
        }

        let script = match action.as_str() {
            "click" => {
                let x = args.get("x").and_then(Value::as_i64);
                let y = args.get("y").and_then(Value::as_i64);
                let (Some(x), Some(y)) = (x, y) else {
                    return Ok(ToolOutput::error(
                        "computer_use: click requires integer `x` and `y`",
                    ));
                };
                format!("tell application \"System Events\" to click at {{{x}, {y}}}")
            }
            "type" => {
                let text = req_str(&args, "computer_use", "text")?;
                if text.len() > 2000 {
                    return Ok(ToolOutput::error(
                        "computer_use: text exceeds 2000-character limit",
                    ));
                }
                format!(
                    "tell application \"System Events\" to keystroke \"{}\"",
                    escape_applescript_string(&text)
                )
            }
            "key" => {
                let key = req_str(&args, "computer_use", "key")?;
                let Some(code) = key_code_for(&key) else {
                    return Ok(ToolOutput::error(format!(
                        "computer_use: unsupported key '{key}'"
                    )));
                };
                format!("tell application \"System Events\" to key code {code}")
            }
            other => {
                return Ok(ToolOutput::error(format!(
                    "computer_use: unsupported action '{other}'"
                )));
            }
        };

        if self.dry_run {
            return Ok(ToolOutput::ok(format!("dry-run: osascript -e '{script}'")));
        }
        if !cfg!(target_os = "macos") {
            return Ok(ToolOutput::error(
                "computer_use: native input dispatch is currently implemented for macOS only",
            ));
        }
        let status = std::process::Command::new("osascript")
            .args(["-e", &script])
            .status();
        match status {
            Ok(s) if s.success() => Ok(ToolOutput::ok(format!("computer_use: {action} ok"))),
            Ok(s) => Ok(ToolOutput::error(format!(
                "computer_use: osascript exited with {s} (check Accessibility permission)"
            ))),
            Err(e) => Ok(ToolOutput::error(format!(
                "computer_use: failed to launch osascript: {e}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::test_cwd;

    #[tokio::test]
    async fn input_actions_require_confirm() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_cwd(dir.path());
        let out = ComputerUseTool::dry_run()
            .execute(json!({"action": "type", "text": "hi"}), &ctx)
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("confirm: true"));

        let ok = ComputerUseTool::dry_run()
            .execute(
                json!({"action": "key", "key": "enter", "confirm": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!ok.is_error);
        assert!(ok.content.contains("key code 36"));
    }
}
