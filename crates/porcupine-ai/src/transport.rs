//! HTTP transport: retries with exponential backoff, normalized provider
//! errors, and secret redaction.

use porcupine_core::PorcupineError;
use std::time::Duration;

/// Base backoff delay (milliseconds) per the contract.
pub const BACKOFF_BASE_MS: u64 = 500;
/// Backoff multiplier.
pub const BACKOFF_FACTOR: u64 = 2;
/// Backoff cap (milliseconds).
pub const BACKOFF_CAP_MS: u64 = 8_000;
/// Maximum characters of an upstream error body we echo back.
const MAX_ERROR_BODY_CHARS: usize = 600;

/// Compute the backoff delay before retry number `attempt` (0-based).
///
/// `jitter` is a value in `0..=1000` (per-mille) folded into the delay, so
/// tests can pass a deterministic value.
pub fn backoff_delay(attempt: u32, jitter: u64, base_ms: u64, cap_ms: u64) -> Duration {
    let shift = attempt.min(16);
    let factor = BACKOFF_FACTOR.saturating_pow(shift);
    let exp = base_ms.saturating_mul(factor.max(1));
    let capped = exp.min(cap_ms);
    // Jitter: +/- up to 10% of the delay, derived from `jitter` in 0..=1000.
    let per_mille = (jitter % 1000) as i128;
    let delta = (capped as i128 * (per_mille - 500)) / 500 / 10;
    let mut out = capped as i128 + delta;
    if out < 0 {
        out = 0;
    }
    Duration::from_millis(out as u64)
}

/// A deterministic-ish jitter value in `0..1000`, derived from the system
/// clock so retries from different processes do not all stampede.
pub fn jitter_from_clock() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let pid = std::process::id() as u64;
    nanos.wrapping_add(pid.wrapping_mul(7919)) % 1000
}

/// Whether an HTTP status is worth retrying.
pub fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 409 | 425 | 429 | 500 | 502 | 503 | 504 | 529)
        || (500..600).contains(&status)
}

/// Strip anything that looks like a credential from a message.
///
/// Covers `sk-...`, `Bearer x`, `key=...`, `x-api-key: ...`, `api_key=` and
/// the raw API key if it is known.
pub fn redact_secrets(message: &str, known_secret: Option<&str>) -> String {
    let mut out = message.to_string();
    if let Some(secret) = known_secret {
        let secret = secret.trim();
        if secret.len() >= 6 {
            out = out.replace(secret, "***");
        }
    }
    out = redact_pattern(&out, "sk-");
    out = redact_pattern(&out, "sk-ant-");
    out = redact_pattern(&out, "Bearer ");
    out = redact_pattern(&out, "bearer ");
    out = redact_after(&out, "key=");
    out = redact_after(&out, "api_key=");
    out = redact_after(&out, "api-key=");
    out = redact_after(&out, "x-api-key:");
    out = redact_after(&out, "Authorization:");
    out = redact_after(&out, "authorization:");
    out
}

fn redact_pattern(input: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find(prefix) {
        out.push_str(&rest[..idx]);
        out.push_str(prefix);
        let after = &rest[idx + prefix.len()..];
        // Token ends at whitespace, quote, comma or end.
        let end = after
            .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ',' || c == '&')
            .unwrap_or(after.len());
        let token = &after[..end];
        if token.is_empty() {
            // e.g. "Bearer " followed by space: nothing to redact here.
            rest = after;
            continue;
        }
        // Preserve a short, non-sensitive suffix so error messages stay useful.
        out.push_str("***");
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn redact_after(input: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find(prefix) {
        out.push_str(&rest[..idx]);
        out.push_str(prefix);
        let after = &rest[idx + prefix.len()..];
        let end = after
            .find(|c: char| {
                c.is_whitespace() || c == '"' || c == '\'' || c == ',' || c == '}' || c == '&'
            })
            .unwrap_or(after.len());
        let token = &after[..end];
        if !token.is_empty() {
            out.push_str("***");
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// Normalize an upstream error body into a short, secret-free message.
pub fn normalize_error_message(status: u16, body: &str, known_secret: Option<&str>) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return format!("HTTP {status}");
    }
    // Try to pull a structured message out of the common error envelopes.
    let extracted = extract_error_message(trimmed).unwrap_or_else(|| trimmed.to_string());
    let single_line: String = extracted.split_whitespace().collect::<Vec<_>>().join(" ");
    let clipped: String = single_line.chars().take(MAX_ERROR_BODY_CHARS).collect();
    redact_secrets(&clipped, known_secret)
}

fn extract_error_message(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    // { "error": { "message": "...", "type": "...", "code": "..." } }
    if let Some(err) = value.get("error") {
        if let Some(msg) = err.get("message").and_then(|v| v.as_str()) {
            let mut out = msg.to_string();
            if let Some(code) = err.get("code").and_then(|v| v.as_str()) {
                if !code.is_empty() {
                    out = format!("{code}: {out}");
                }
            }
            return Some(out);
        }
        if let Some(msg) = err.as_str() {
            return Some(msg.to_string());
        }
    }
    // { "message": "..." }
    if let Some(msg) = value.get("message").and_then(|v| v.as_str()) {
        return Some(msg.to_string());
    }
    // Gemini: { "error": { "message": ... } } handled above; also
    // [{ "error": { ... } }] arrays.
    if let Some(arr) = value.as_array() {
        for item in arr {
            if let Some(err) = item.get("error") {
                if let Some(msg) = err.get("message").and_then(|v| v.as_str()) {
                    return Some(msg.to_string());
                }
            }
        }
    }
    None
}

/// Turn an HTTP error response into a normalized [`PorcupineError`].
pub fn http_error(
    provider: &str,
    status: u16,
    body: &str,
    known_secret: Option<&str>,
) -> PorcupineError {
    let message = normalize_error_message(status, body, known_secret);
    PorcupineError::provider_retryable(provider, Some(status), message, is_retryable_status(status))
}

/// Turn a transport error into a normalized, retryable error.
pub fn transport_error(
    provider: &str,
    err: &reqwest::Error,
    known_secret: Option<&str>,
) -> PorcupineError {
    let is_timeout = err.is_timeout();
    let is_connect = err.is_connect();
    let kind = if is_timeout {
        "timeout"
    } else if is_connect {
        "connect"
    } else if err.is_decode() {
        "decode"
    } else if err.is_body() {
        "body"
    } else {
        "transport"
    };
    // Drop the source chain: reqwest's Display for a URL error includes the
    // full URL, which may embed an API key query parameter (google-genai).
    // `reqwest::Error::to_string` includes the URL; strip query strings by
    // formatting the error without its url via a clone-free path.
    let rendered = err.to_string();
    let base = strip_url_query(&rendered);
    let message = redact_secrets(&format!("{kind}: {base}"), known_secret);
    PorcupineError::provider_retryable(provider, None, message, true)
}

/// Drop query strings from any URL-looking tokens in `text`.
pub fn strip_url_query(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        match rest.find("://") {
            Some(scheme_end) => {
                let (before, after) = rest.split_at(scheme_end + 3);
                out.push_str(before);
                // The URL runs until whitespace or a closing bracket/quote.
                let end = after
                    .find(|c: char| c.is_whitespace() || c == ')' || c == ']' || c == '"')
                    .unwrap_or(after.len());
                let url = &after[..end];
                match url.find('?') {
                    Some(q) => {
                        out.push_str(&url[..q]);
                        out.push_str("?<redacted>");
                    }
                    None => out.push_str(url),
                }
                rest = &after[end..];
            }
            None => {
                out.push_str(rest);
                break;
            }
        }
    }
    out
}

/// Render a normalized error for logs/UI, never including secrets.
pub fn error_to_string(err: &PorcupineError, known_secret: Option<&str>) -> String {
    redact_secrets(&err.to_string(), known_secret)
}

/// Retry policy.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub base_ms: u64,
    pub cap_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            base_ms: BACKOFF_BASE_MS,
            cap_ms: BACKOFF_CAP_MS,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_exponentially_and_caps() {
        let mid = 500; // zero delta jitter
        let d0 = backoff_delay(0, mid, BACKOFF_BASE_MS, BACKOFF_CAP_MS);
        let d1 = backoff_delay(1, mid, BACKOFF_BASE_MS, BACKOFF_CAP_MS);
        let d2 = backoff_delay(2, mid, BACKOFF_BASE_MS, BACKOFF_CAP_MS);
        let d3 = backoff_delay(3, mid, BACKOFF_BASE_MS, BACKOFF_CAP_MS);
        let d10 = backoff_delay(10, mid, BACKOFF_BASE_MS, BACKOFF_CAP_MS);
        assert_eq!(d0, Duration::from_millis(500));
        assert_eq!(d1, Duration::from_millis(1000));
        assert_eq!(d2, Duration::from_millis(2000));
        assert_eq!(d3, Duration::from_millis(4000));
        assert_eq!(d10, Duration::from_millis(8000));
    }

    #[test]
    fn backoff_jitter_stays_within_ten_percent() {
        for jitter in [0u64, 250, 499, 500, 700, 999] {
            let d = backoff_delay(2, jitter, BACKOFF_BASE_MS, BACKOFF_CAP_MS);
            let ms = d.as_millis() as i64;
            assert!((1800..=2200).contains(&ms), "jitter {jitter} -> {ms}");
        }
    }

    #[test]
    fn retryable_statuses() {
        for s in [408, 409, 425, 429, 500, 502, 503, 504, 529, 599] {
            assert!(is_retryable_status(s), "{s}");
        }
        for s in [400, 401, 403, 404, 413, 422] {
            assert!(!is_retryable_status(s), "{s}");
        }
    }

    #[test]
    fn extract_error_message_from_envelopes() {
        assert_eq!(
            extract_error_message(
                r#"{"error":{"message":"bad model","type":"invalid_request_error"}}"#
            )
            .unwrap(),
            "bad model"
        );
        assert_eq!(
            extract_error_message(r#"{"error":{"message":"limit","code":"rate_limit_exceeded"}}"#)
                .unwrap(),
            "rate_limit_exceeded: limit"
        );
        assert_eq!(
            extract_error_message(r#"{"message":"plain"}"#).unwrap(),
            "plain"
        );
        assert_eq!(
            extract_error_message(r#"[{"error":{"message":"gemini says no"}}]"#).unwrap(),
            "gemini says no"
        );
        assert!(extract_error_message("not json").is_none());
    }

    #[test]
    fn normalize_error_message_collapses_whitespace() {
        let msg = normalize_error_message(
            400,
            r#"{"error":{"message":"line one\n   line two   three"}}"#,
            None,
        );
        assert_eq!(msg, "line one line two three");
    }

    #[test]
    fn normalize_error_message_truncates_long_bodies() {
        let long = "x".repeat(5000);
        let msg = normalize_error_message(500, &long, None);
        assert!(msg.len() <= MAX_ERROR_BODY_CHARS);
    }

    #[test]
    fn normalize_error_message_handles_empty_body() {
        assert_eq!(normalize_error_message(502, "  ", None), "HTTP 502");
    }

    #[test]
    fn secrets_are_redacted_from_error_bodies() {
        let body = r#"{"error":{"message":"Incorrect API key provided: sk-proj-abcdef1234567890. Bearer sk-abc123456"}}"#;
        let msg = normalize_error_message(401, body, Some("sk-proj-abcdef1234567890"));
        assert!(!msg.contains("abcdef1234567890"), "{msg}");
        assert!(!msg.contains("sk-abc123456"), "{msg}");
        assert!(msg.contains("***"), "{msg}");
        assert!(msg.contains("Incorrect API key provided"), "{msg}");
    }

    #[test]
    fn known_secret_redacted_even_without_pattern() {
        let msg = redact_secrets(
            "upstream rejected token MYSUPERSECRETTOKEN",
            Some("MYSUPERSECRETTOKEN"),
        );
        assert_eq!(msg, "upstream rejected token ***");
    }

    #[test]
    fn query_string_keys_redacted() {
        let msg = redact_secrets(
            "error calling https://generativelanguage.googleapis.com/v1beta/models/x:streamGenerateContent?alt=sse&key=AIzaSyABCDEF123456789",
            None,
        );
        assert!(!msg.contains("AIzaSyABCDEF123456789"), "{msg}");
        assert!(msg.contains("key=***"), "{msg}");
    }

    #[test]
    fn short_secret_untouched_to_avoid_mangling_messages() {
        let msg = redact_secrets("error: invalid value for field", Some("ab"));
        assert_eq!(msg, "error: invalid value for field");
    }

    #[test]
    fn http_error_sets_retryable_flag() {
        let e = http_error(
            "openai",
            429,
            r#"{"error":{"message":"rate limited"}}"#,
            None,
        );
        match e {
            PorcupineError::Provider {
                provider,
                message,
                status,
                retryable,
            } => {
                assert_eq!(provider, "openai");
                assert_eq!(status, Some(429));
                assert!(retryable);
                assert_eq!(message, "rate limited");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let e = http_error("openai", 401, r#"{"error":{"message":"bad key"}}"#, None);
        assert!(!e.is_retryable());
        assert_eq!(e.code(), "provider");
    }

    #[test]
    fn error_display_never_leaks_after_redaction() {
        let e = http_error(
            "openai",
            401,
            r#"{"error":{"message":"key sk-live-999999999999 rejected"}}"#,
            Some("sk-live-999999999999"),
        );
        let s = error_to_string(&e, Some("sk-live-999999999999"));
        assert!(!s.contains("sk-live-999999999999"), "{s}");
    }
}
