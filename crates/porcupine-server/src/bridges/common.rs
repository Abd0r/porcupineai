//! Shared bridge plumbing: token resolution, secret-safe error strings,
//! allowlist enforcement, HTTP client construction and subprocess helpers.

use porcupine_core::{BridgeConfig, PorcupineError, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// Default HTTP timeout for bridge REST calls.
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(20);

/// Resolve the effective secret for one bridge.
///
/// Order: `cfg.token` (literal) then `std::env::var(cfg.token_env)`. An empty
/// or whitespace-only value counts as absent (fail-closed). The token value
/// itself is never logged or placed in status details.
pub fn resolve_token(cfg: &BridgeConfig) -> Option<String> {
    if let Some(tok) = cfg.token.as_deref() {
        let tok = tok.trim();
        if !tok.is_empty() {
            return Some(tok.to_string());
        }
    }
    if let Some(var) = cfg.token_env.as_deref() {
        let var = var.trim();
        if !var.is_empty() {
            if let Ok(val) = std::env::var(var) {
                let val = val.trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

/// True when the bridge can present a token (either literal or env-backed).
pub fn has_token(cfg: &BridgeConfig) -> bool {
    resolve_token(cfg).is_some()
}

/// Effective base URL: `cfg.base_url` -> `cfg.options["base_url"]` -> default.
pub fn base_url(cfg: &BridgeConfig, default: &str) -> String {
    let raw = cfg
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            option(cfg, "base_url")
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(default);
    raw.trim_end_matches('/').to_string()
}

/// Read one adapter option.
pub fn option<'a>(cfg: &'a BridgeConfig, key: &str) -> Option<&'a str> {
    cfg.options
        .get(key)
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Read a comma/whitespace separated option list (`"a, b"` -> `["a", "b"]`).
pub fn option_list(cfg: &BridgeConfig, key: &str) -> Vec<String> {
    match cfg.options.get(key) {
        None => Vec::new(),
        Some(raw) => raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
    }
}

/// Effective allowlist: `cfg.allow` plus `cfg.options["allow"]` (comma list).
pub fn allowlist(cfg: &BridgeConfig) -> Vec<String> {
    let mut list: Vec<String> = cfg
        .allow
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    for extra in option_list(cfg, "allow") {
        if !list.contains(&extra) {
            list.push(extra);
        }
    }
    list
}

/// Fail-closed allowlist check for outbound actions.
///
/// An empty allowlist means "no restriction" (documented default); a non-empty
/// allowlist rejects any target that is not listed verbatim.
pub fn ensure_allowed(cfg: &BridgeConfig, name: &str, target: &str) -> Result<()> {
    let list = allowlist(cfg);
    if list.is_empty() {
        return Ok(());
    }
    if list.iter().any(|allowed| allowed == target) {
        return Ok(());
    }
    Err(PorcupineError::Config(format!(
        "{name} bridge: target '{target}' is not on the allowlist (allow = {}); \
         add it to bridges.{name}.allow in settings.json to permit",
        list.join(", ")
    )))
}

/// Replace every occurrence of a secret with `[redacted]`.
pub fn redact(text: &str, secrets: &[Option<&str>]) -> String {
    let mut out = text.to_string();
    for secret in secrets.iter().flatten() {
        let secret = secret.trim();
        if secret.len() >= 4 {
            out = out.replace(secret, "[redacted]");
        }
    }
    out
}

/// Build an HTTP client with a bounded timeout.
pub fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .user_agent("porcupine-rs/bridges")
        .build()
        .map_err(|e| PorcupineError::Network(format!("http client: {e}")))
}

/// Parse an HTTP status body for an error message, redacting secrets and
/// truncating so responses cannot blow up logs.
pub fn http_error_message(name: &str, status: u16, body: &str, secrets: &[Option<&str>]) -> String {
    let body = redact(body.trim(), secrets);
    let body: String = body.chars().take(200).collect();
    format!("{name} bridge: HTTP {status}: {body}")
}

/// Short, single-line description without secrets for status details.
pub fn detail(name: &str, configured: bool, why: &str) -> String {
    if configured {
        format!("{name}: {why}")
    } else {
        format!("{name}: not configured ({why})")
    }
}

/// Split an optional `poll_interval_ms`/`poll_interval_secs` option into a
/// Duration clamped to `[20ms, 3600s]`.
pub fn poll_interval(options: &BTreeMap<String, String>, default: Duration) -> Duration {
    let millis = options
        .get("poll_interval_ms")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .or_else(|| {
            options
                .get("poll_interval_secs")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(|secs| secs.saturating_mul(1000))
        });
    match millis {
        Some(ms) => Duration::from_millis(ms.clamp(20, 3_600_000)),
        None => default,
    }
}

/// Normalize a 1..=100 limit option (`limit` first, then `max_results`).
pub fn limit_option(cfg: &BridgeConfig, default: usize) -> usize {
    option(cfg, "limit")
        .or_else(|| option(cfg, "max_results"))
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default)
        .min(100)
}

/// Default for `sleep`/truncation helpers: shorten one-line text previews.
pub fn preview(text: &str, max_chars: usize) -> String {
    let flat = text.replace(['\r', '\n'], " ");
    let flat = flat.trim();
    if flat.chars().count() <= max_chars {
        flat.to_string()
    } else {
        let cut: String = flat.chars().take(max_chars).collect();
        format!("{}...", cut.trim_end())
    }
}

/// Locate an executable either by explicit path (absolute/relative) or by
/// walking `PATH`. Returns `None` when nothing executable is found.
pub fn which(bin: &str) -> Option<PathBuf> {
    if bin.trim().is_empty() {
        return None;
    }
    let path = Path::new(bin);
    if bin.contains('/') {
        return if is_executable(path) {
            Some(path.to_path_buf())
        } else {
            None
        };
    }
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(bin);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file(),
        Err(_) => false,
    }
}

/// Run a short-lived subprocess and capture stdout/stderr.
pub async fn run_command(
    name: &str,
    program: &Path,
    args: &[String],
    timeout: Duration,
) -> Result<String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| {
            PorcupineError::Timeout(format!("{name}: command timed out after {timeout:?}"))
        })?
        .map_err(|e| PorcupineError::Io(format!("{name}: spawn {}: {e}", program.display())))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(PorcupineError::Other(format!(
            "{name}: {} exited with {}: {}",
            program.display(),
            output.status,
            preview(&stderr, 200)
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Shared helper: parse a remote timestamp (RFC3339 or unix seconds).
pub fn parse_msg_timestamp(raw: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&chrono::Utc));
    }
    if let Ok(secs) = raw.parse::<i64>() {
        return chrono::DateTime::from_timestamp(secs, 0);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(pairs: &[(&str, &str)]) -> BridgeConfig {
        let mut options = BTreeMap::new();
        for (k, v) in pairs {
            options.insert(k.to_string(), v.to_string());
        }
        BridgeConfig {
            options,
            ..BridgeConfig::default()
        }
    }

    #[test]
    fn allowlist_empty_permits_any_target() {
        let c = BridgeConfig::default();
        assert!(ensure_allowed(&c, "discord", "anything").is_ok());
    }

    #[test]
    fn allowlist_rejects_unknown_targets_with_helpful_message() {
        let c = BridgeConfig {
            allow: vec!["chan-a".into()],
            ..BridgeConfig::default()
        };
        assert!(ensure_allowed(&c, "discord", "chan-a").is_ok());
        let err = ensure_allowed(&c, "discord", "chan-b")
            .unwrap_err()
            .to_string();
        assert!(err.contains("allowlist"), "{err}");
        assert!(err.contains("chan-b"), "{err}");
    }

    #[test]
    fn allowlist_reads_option_override() {
        let c = cfg(&[("allow", "x, y")]);
        assert!(ensure_allowed(&c, "telegram", "y").is_ok());
        assert!(ensure_allowed(&c, "telegram", "z").is_err());
    }

    #[test]
    fn redact_hides_secrets() {
        let msg = "authorization: Bot super-secret-token failed";
        assert_eq!(
            redact(msg, &[Some("super-secret-token")]),
            "authorization: Bot [redacted] failed"
        );
    }

    #[test]
    fn poll_interval_defaults_and_overrides() {
        let mut options = BTreeMap::new();
        assert_eq!(
            poll_interval(&options, Duration::from_secs(5)),
            Duration::from_secs(5)
        );
        options.insert("poll_interval_ms".into(), "50".into());
        assert_eq!(
            poll_interval(&options, Duration::from_secs(5)).as_millis(),
            50
        );
    }

    #[test]
    fn base_url_prefers_field_then_option_then_default() {
        let default = "https://discord.com";
        let mut c = BridgeConfig::default();
        assert_eq!(base_url(&c, default), default);
        c.options
            .insert("base_url".into(), "http://127.0.0.1:9/".into());
        assert_eq!(base_url(&c, default), "http://127.0.0.1:9");
        c.base_url = Some("http://127.0.0.1:8".into());
        assert_eq!(base_url(&c, default), "http://127.0.0.1:8");
    }

    #[test]
    fn token_resolution_prefers_literal_then_env() {
        let mut c = BridgeConfig::default();
        assert!(resolve_token(&c).is_none());
        c.token_env = Some("PORCUPINE_TEST_MISSING_TOKEN_XYZ".into());
        assert!(resolve_token(&c).is_none());
        c.token = Some("  literal-token  ".into());
        assert_eq!(resolve_token(&c).as_deref(), Some("literal-token"));
    }
}
