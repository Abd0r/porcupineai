//! iMessage bridge (macOS Messages.app via `osascript`, read side via the
//! Messages SQLite database through the `sqlite3` CLI).
//!
//! - send: `osascript -e 'tell application "Messages" to send "<text>" to buddy "<handle>" of service "iMessage"'`
//! - poll: `sqlite3 -readonly <db> "SELECT ..."` on `~/Library/Messages/chat.db`
//!
//! Subprocess paths are option-injectable so the adapter is testable on any
//! OS: `options["osascript_bin"]`, `options["sqlite3_bin"]`, `options["db_path"]`.
//! Without an injected `osascript_bin` the adapter refuses to run on
//! non-macOS hosts (fail-closed); with one it runs wherever the binary is.

use super::common::{
    allowlist, detail, ensure_allowed, option, parse_msg_timestamp, redact, run_command,
};
use super::types::{Bridge, BridgeMessage, BridgeStatus};
use async_trait::async_trait;
use porcupine_core::{BridgeConfig, PorcupineError, Result};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

const OSASCRIPT_TIMEOUT: Duration = Duration::from_secs(30);
const SQLITE_TIMEOUT: Duration = Duration::from_secs(15);
const FIELD_SEP: char = '\u{1f}';

/// Escape a string for interpolation inside an AppleScript double-quoted literal.
pub fn applescript_escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\\n")
}

/// Build the AppleScript that sends `text` to `handle`.
pub fn build_send_script(handle: &str, text: &str) -> String {
    format!(
        "tell application \"Messages\" to send \"{}\" to buddy \"{}\" of service \"iMessage\"",
        applescript_escape(text),
        applescript_escape(handle)
    )
}

/// iMessage adapter.
pub struct IMessageBridge {
    cfg: BridgeConfig,
    osascript: Option<PathBuf>,
    sqlite3: Option<PathBuf>,
    db_path: PathBuf,
    last_rowid: Mutex<i64>,
    active: Mutex<bool>,
}

impl IMessageBridge {
    pub fn new(cfg: &BridgeConfig) -> Self {
        let osascript = resolve_osascript(cfg);
        let sqlite3 = resolve_sqlite3(cfg);
        let db_path = resolve_db_path(cfg);
        let active = cfg.enabled && osascript.is_some();
        Self {
            cfg: cfg.clone(),
            osascript,
            sqlite3,
            db_path,
            last_rowid: Mutex::new(0),
            active: Mutex::new(active),
        }
    }

    fn configured(&self) -> bool {
        self.cfg.enabled && self.osascript.is_some()
    }

    fn poll_available(&self) -> bool {
        self.sqlite3.is_some() && self.db_path.is_file()
    }

    /// Enable polling explicitly (the cursor starts at 0 = replay history).
    pub fn set_last_rowid(&self, rowid: i64) {
        *self.last_rowid.lock().unwrap_or_else(|e| e.into_inner()) = rowid;
    }

    pub fn last_rowid(&self) -> i64 {
        *self.last_rowid.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn run_osascript(&self, script: &str) -> Result<String> {
        let bin = self.osascript.as_ref().ok_or_else(|| {
            PorcupineError::Config(
                "imessage bridge: osascript unavailable (macOS only; set \
                 bridges.imessage.options.osascript_bin to override)"
                    .to_string(),
            )
        })?;
        run_command(
            "imessage bridge",
            bin,
            &["-e".to_string(), script.to_string()],
            OSASCRIPT_TIMEOUT,
        )
        .await
    }

    async fn query_messages(&self) -> Result<Vec<BridgeMessage>> {
        let (Some(bin), true) = (self.sqlite3.as_ref(), self.db_path.is_file()) else {
            return Ok(Vec::new());
        };
        let cursor = self.last_rowid();
        let query = format!(
            "SELECT m.ROWID, COALESCE(h.id, m.sender, ''), COALESCE(m.text, ''), m.date \
             FROM message m LEFT JOIN handle h ON m.handle_id = h.ROWID \
             WHERE m.ROWID > {cursor} AND m.is_from_me = 0 AND m.text IS NOT NULL \
             ORDER BY m.ROWID ASC LIMIT 50"
        );
        let db = self.db_path.display().to_string();
        // `sqlite3 <<bin>> -readonly -separator <US> <<db>> <query>`: one row per
        // line, columns separated by the unit separator so message text with
        // tabs or pipes survives intact.
        let out = run_command(
            "imessage bridge",
            bin,
            &[
                "-readonly".to_string(),
                "-separator".to_string(),
                FIELD_SEP.to_string(),
                db,
                query,
            ],
            SQLITE_TIMEOUT,
        )
        .await?;
        let mut rows = Vec::new();
        let mut next_cursor = cursor;
        for line in out.split('\n') {
            let line = line.trim_end_matches('\r');
            if line.trim().is_empty() {
                continue;
            }
            let cols: Vec<&str> = line.split(FIELD_SEP).collect();
            if cols.len() < 4 {
                continue;
            }
            let rowid = cols[0].trim().parse::<i64>().unwrap_or(0);
            let sender = cols[1].trim().to_string();
            let text = cols[2].to_string();
            let raw_date = cols[3].trim();
            // Messages stores `date` as nanoseconds since 2001-01-01.
            let timestamp = raw_date
                .parse::<i64>()
                .ok()
                .map(|nanos| nanos / 1_000_000_000)
                .and_then(|apple_secs| {
                    chrono::DateTime::from_timestamp(apple_secs + 978_307_200, 0)
                })
                .or_else(|| parse_msg_timestamp(raw_date));
            if rowid > 0 {
                next_cursor = next_cursor.max(rowid);
            }
            if text.trim().is_empty() {
                continue;
            }
            rows.push(BridgeMessage {
                id: format!("imessage-{rowid}"),
                sender,
                text,
                timestamp,
            });
        }
        *self.last_rowid.lock().unwrap_or_else(|e| e.into_inner()) = next_cursor;
        Ok(rows)
    }
}

fn resolve_osascript(cfg: &BridgeConfig) -> Option<PathBuf> {
    if let Some(injected) = option(cfg, "osascript_bin") {
        // Explicit injection wins on every OS so tests can drive the adapter.
        return super::common::which(injected);
    }
    if !cfg!(target_os = "macos") {
        return None;
    }
    super::common::which("osascript")
}

fn resolve_sqlite3(cfg: &BridgeConfig) -> Option<PathBuf> {
    if let Some(injected) = option(cfg, "sqlite3_bin") {
        return super::common::which(injected);
    }
    super::common::which("sqlite3")
}

fn resolve_db_path(cfg: &BridgeConfig) -> PathBuf {
    if let Some(path) = option(cfg, "db_path") {
        return PathBuf::from(path);
    }
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(&home)
        .join("Library")
        .join("Messages")
        .join("chat.db")
}

#[async_trait]
impl Bridge for IMessageBridge {
    fn name(&self) -> &'static str {
        "imessage"
    }

    fn is_configured(&self) -> bool {
        self.configured()
    }

    fn status(&self) -> BridgeStatus {
        let configured = self.configured();
        let allowed = allowlist(&self.cfg);
        let why = if configured {
            format!(
                "Messages.app via {} (read: {}) ({} handle(s) allowed: {})",
                self.osascript
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
                if self.poll_available() {
                    self.db_path.display().to_string()
                } else {
                    "unavailable".to_string()
                },
                allowed.len(),
                if allowed.is_empty() {
                    "none".to_string()
                } else {
                    allowed.join(", ")
                }
            )
        } else if !self.cfg.enabled {
            "set bridges.imessage.enabled = true".to_string()
        } else {
            "Messages.app unavailable (macOS only; inject options.osascript_bin to override)"
                .to_string()
        };
        BridgeStatus {
            name: "imessage".to_string(),
            configured,
            active: *self.active.lock().unwrap_or_else(|e| e.into_inner()),
            detail: redact(&detail("imessage", configured, &why), &[None]),
        }
    }

    async fn send_message(&self, target: &str, text: &str) -> Result<String> {
        ensure_allowed(&self.cfg, "imessage", target)?;
        let script = build_send_script(target, text);
        let out = self.run_osascript(&script).await?;
        Ok(if out.trim().is_empty() {
            format!("imessage-{}", uuid::Uuid::new_v4().simple())
        } else {
            out.trim().to_string()
        })
    }

    async fn poll(&self) -> Result<Vec<BridgeMessage>> {
        if !self.cfg.enabled || !self.poll_available() {
            return Ok(Vec::new());
        }
        self.query_messages().await
    }

    async fn shutdown(&self) {
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping_handles_quotes_backslashes_and_newlines() {
        assert_eq!(applescript_escape("plain"), "plain");
        assert_eq!(applescript_escape(r#"say "hi""#), r#"say \"hi\""#);
        assert_eq!(applescript_escape(r"back\slash"), r"back\\slash");
        assert_eq!(applescript_escape("line1\r\nline2"), "line1\\nline2");
        assert_eq!(applescript_escape("a\nb"), "a\\nb");
    }

    #[test]
    fn send_script_quotes_handle_and_text() {
        let script = build_send_script("+15551234567", r#"hi "there""#);
        assert!(
            script.starts_with("tell application \"Messages\""),
            "{script}"
        );
        assert!(script.contains(r#"to buddy "+15551234567""#), "{script}");
        assert!(script.contains(r#"send "hi \"there\"""#), "{script}");
    }

    #[test]
    fn status_is_graceful_without_osascript() {
        let cfg = BridgeConfig {
            enabled: true,
            ..BridgeConfig::default()
        };
        let bridge = IMessageBridge::new(&cfg);
        // Non-macOS hosts (and macOS hosts without osascript) land here.
        let status = bridge.status();
        if !cfg!(target_os = "macos") {
            assert!(!status.configured);
        }
        assert!(status.detail.contains("imessage"));
        assert!(status.detail.starts_with("imessage:"), "{}", status.detail);
    }

    #[test]
    fn unconfigured_send_is_a_clean_error() {
        let cfg = BridgeConfig::default();
        let bridge = IMessageBridge::new(&cfg);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt.block_on(bridge.send_message("+1555", "hi")).unwrap_err();
        assert!(
            err.to_string().contains("allowlist") || err.to_string().contains("osascript"),
            "{err}"
        );
    }
}
