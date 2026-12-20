//! Secret redaction helpers.
//!
//! Every secret that crosses a public boundary (Debug impls, logs, CLI output,
//! persisted `redacted()` snapshots) must go through [`redact_secret`]. The
//! function is total: whatever the input, the returned string never contains
//! the full secret.

/// Minimum length for which a prefix/suffix preview is considered safe.
///
/// Shorter secrets (and all very short strings) collapse to `"***"` so that a
/// preview can never reproduce the secret.
const MIN_PREVIEW_LEN: usize = 12;

/// Characters of the secret kept at each end when a preview is produced.
const PREVIEW_CHARS: usize = 4;

/// Redact a secret for display.
///
/// * `"sk-ant-api03-abcdefghijkl1234"` -> `"sk-a…1234"`
/// * `"short"` -> `"***"`
/// * `""` -> `"***"`
///
/// The result is guaranteed not to contain the full secret: for inputs long
/// enough to preview, at most `2 * PREVIEW_CHARS` characters are kept and the
/// input length must be strictly greater than that.
pub fn redact_secret(secret: &str) -> String {
    let trimmed = secret.trim();
    let char_count = trimmed.chars().count();
    if char_count < MIN_PREVIEW_LEN {
        return "***".to_string();
    }
    // Defensive: never allow a preview to reproduce the whole secret.
    if char_count <= PREVIEW_CHARS * 2 + 1 {
        return "***".to_string();
    }
    let prefix: String = trimmed.chars().take(PREVIEW_CHARS).collect();
    let suffix: String = trimmed
        .chars()
        .rev()
        .take(PREVIEW_CHARS)
        .collect::<Vec<char>>()
        .into_iter()
        .rev()
        .collect();
    format!("{prefix}…{suffix}")
}

/// Replace every occurrence of `secret` inside `text` with its redacted form.
///
/// Used to sanitize error messages / logs that may have picked up a key from
/// a URL or an upstream response body.
pub fn scrub_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_string();
    }
    text.replace(secret, &redact_secret(secret))
}

/// Replace every occurrence of every provided secret inside `text`.
pub fn scrub_secrets(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for s in secrets {
        if !s.is_empty() {
            out = out.replace(s.as_str(), &redact_secret(s));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_long_secret_with_prefix_and_suffix() {
        let secret = "sk-ant-api03-abcdefghijkl1234";
        let redacted = redact_secret(secret);
        assert_eq!(redacted, "sk-a…1234");
        assert!(!redacted.contains(secret));
    }

    #[test]
    fn short_secrets_collapse_to_stars() {
        assert_eq!(redact_secret(""), "***");
        assert_eq!(redact_secret("abc"), "***");
        assert_eq!(redact_secret("sk-short"), "***");
        assert_eq!(redact_secret("0123456789"), "***");
        assert_eq!(redact_secret("01234567890"), "***");
    }

    #[test]
    fn never_returns_the_whole_secret() {
        for len in 0..64 {
            let secret = "x".repeat(len);
            let redacted = redact_secret(&secret);
            if len > 3 {
                assert_ne!(redacted, secret, "len {len} leaked the secret");
            }
            if len >= MIN_PREVIEW_LEN {
                assert!(
                    redacted.contains('…'),
                    "len {len} should be a preview, got {redacted}"
                );
            }
        }
    }

    #[test]
    fn trims_whitespace_before_previewing() {
        assert_eq!(
            redact_secret("  sk-ant-api03-abcdefghijkl1234  "),
            "sk-a…1234"
        );
    }

    #[test]
    fn scrubs_secret_from_text() {
        let secret = "sk-ant-api03-abcdefghijkl1234";
        let msg = format!("upstream rejected key {secret} for model");
        let scrubbed = scrub_secret(&msg, secret);
        assert!(!scrubbed.contains(secret));
        assert!(scrubbed.contains("sk-a…1234"));
    }

    #[test]
    fn scrub_secrets_handles_multiple() {
        let a = "aaaaaaaaaaaaaaaaaaaaaaaa";
        let b = "bbbbbbbbbbbbbbbbbbbbbbbb";
        let msg = format!("{a} and {b}");
        let out = scrub_secrets(&msg, &[a.to_string(), b.to_string()]);
        assert!(!out.contains(a));
        assert!(!out.contains(b));
    }
}
