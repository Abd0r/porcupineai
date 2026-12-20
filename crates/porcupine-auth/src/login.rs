//! Interactive provider login.
//!
//! Prompts on stderr, reads a single API key line from stdin, and persists it
//! to `<home_dir>/auth.json` with `0600` permissions. The key is never echoed
//! back to the terminal and never logged.

use crate::redact::redact_secret;
use crate::resolver::env_var_for;
use crate::store::{normalize_provider, AuthStore};
use porcupine_core::{PorcupineError, Result};
use std::io::{BufRead, Write};
use std::path::Path;

/// Strip common paste artefacts from a pasted API key.
///
/// Handles surrounding whitespace, CRLF, an `export NAME=value` / `NAME=value`
/// shell line, and one layer of matching quotes. Only the *first* `=` splits a
/// shell assignment, and only when the left side looks like an env-var name
/// (uppercase letters, digits, underscores, length >= 3) — so a key that
/// merely contains `=` (base64 padding, for instance) is left untouched.
pub fn normalize_pasted_key(input: &str) -> String {
    let mut s = input.trim();
    // Drop a leading `export `.
    if let Some(rest) = s.strip_prefix("export ") {
        s = rest.trim();
    }
    // `FOO_API_KEY=value` -> value.
    if let Some((lhs, rhs)) = s.split_once('=') {
        let looks_like_env_name = lhs.len() >= 3
            && lhs
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            && lhs.chars().any(|c| c.is_ascii_uppercase());
        if looks_like_env_name {
            s = rhs.trim();
        }
    }
    // Strip one pair of matching quotes.
    for quote in ['"', '\''] {
        if s.len() >= 2 && s.starts_with(quote) && s.ends_with(quote) {
            s = &s[1..s.len() - 1];
        }
    }
    s.trim().to_string()
}

/// Login entry point used by the CLI.
///
/// * `key_override = Some(key)` — use the key as given (still normalized).
/// * `key_override = None` — print `Paste API key for <provider>:` on stderr
///   and read one line from stdin.
///
/// The key is validated, stored and written to `<home_dir>/auth.json` (mode
/// `0600`). Returns the redacted preview of what was stored in the `Ok(())`
/// path's log line — callers print their own confirmation using
/// [`redact_secret`].
pub async fn interactive_login(
    home_dir: &Path,
    provider: &str,
    key_override: Option<&str>,
) -> Result<()> {
    let provider = normalize_provider(provider);
    if provider.is_empty() {
        return Err(PorcupineError::Auth(
            "provider name must not be empty".to_string(),
        ));
    }

    let raw = match key_override {
        Some(key) => key.to_string(),
        None => {
            eprintln!("{}", prompt_line(&provider));
            // Flush so the prompt appears before we block on stdin.
            let _ = std::io::stderr().flush();
            read_key_line()?
        }
    };

    let key = normalize_pasted_key(&raw);
    if key.is_empty() {
        return Err(PorcupineError::Auth(format!(
            "no API key provided for provider `{provider}`"
        )));
    }
    if key.contains('\n') || key.contains('\r') {
        return Err(PorcupineError::Auth(format!(
            "API key for provider `{provider}` must be a single line"
        )));
    }

    let path = crate::store::auth_path_in(home_dir);
    let mut store = AuthStore::load_at(&path)?;
    store.set_api_key(&provider, &key)?;
    store.save()?;

    tracing::info!(
        provider,
        path = %path.display(),
        key = %redact_secret(&key),
        "stored provider credential"
    );
    Ok(())
}

/// Read one line from stdin (blocking), off the async reactor thread.
fn read_key_line() -> Result<String> {
    // stdin reads are blocking; keep them off the async reactor.
    let handle = std::thread::spawn(read_key_line_from_stdin);
    handle
        .join()
        .map_err(|_| PorcupineError::Auth("failed to read API key from stdin".to_string()))?
}

/// Blocking stdin read, factored out so the EOF path is unit-testable.
fn read_key_line_from_stdin() -> Result<String> {
    let stdin = std::io::stdin();
    let mut locked = stdin.lock();
    let mut line = String::new();
    let read = locked.read_line(&mut line)?;
    if read == 0 {
        return Err(PorcupineError::Auth(
            "no API key provided on stdin (end of input)".to_string(),
        ));
    }
    Ok(line)
}

/// Parse one stdin line the way [`interactive_login`] does, from an arbitrary
/// reader (used by tests so the prompt path is covered without a TTY).
#[cfg_attr(not(test), allow(dead_code))]
fn read_key_line_from<R: BufRead>(reader: &mut R) -> Result<String> {
    let mut line = String::new();
    let read = reader.read_line(&mut line)?;
    if read == 0 {
        return Err(PorcupineError::Auth(
            "no API key provided on stdin (end of input)".to_string(),
        ));
    }
    Ok(line)
}

/// Completion prompt shown before reading a key (stderr, never logged).
pub fn prompt_line(provider: &str) -> String {
    let hint = env_var_for(provider)
        .map(|v| format!(" (or set {v} in your environment)"))
        .unwrap_or_default();
    format!("Paste API key for {provider}:{hint}")
}

/// Remove a stored provider key from `<home_dir>/auth.json`.
pub async fn interactive_logout(home_dir: &Path, provider: &str) -> Result<()> {
    let provider = normalize_provider(provider);
    if provider.is_empty() {
        return Err(PorcupineError::Auth(
            "provider name must not be empty".to_string(),
        ));
    }
    let path = crate::store::auth_path_in(home_dir);
    let mut store = AuthStore::load_at(&path)?;
    let has_key = store.get_api_key(&provider).is_some();
    let has_oauth = store.get_oauth(&provider).is_some();
    if !has_key && !has_oauth {
        return Err(PorcupineError::Auth(format!(
            "no stored credential for provider `{provider}`"
        )));
    }
    if has_key {
        store.remove_api_key(&provider)?;
    }
    if has_oauth {
        store.remove_oauth(&provider)?;
    }
    store.save()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().expect("temp dir")
    }

    #[test]
    fn normalizes_whitespace_and_crlf() {
        assert_eq!(
            normalize_pasted_key("  sk-ant-api03-abc123  "),
            "sk-ant-api03-abc123"
        );
        assert_eq!(
            normalize_pasted_key("sk-ant-api03-abc123\r\n"),
            "sk-ant-api03-abc123"
        );
        assert_eq!(
            normalize_pasted_key("\n\t sk-ant-api03-abc123 \n"),
            "sk-ant-api03-abc123"
        );
    }

    #[test]
    fn normalizes_shell_assignment_and_quotes() {
        assert_eq!(
            normalize_pasted_key("export ANTHROPIC_API_KEY=sk-ant-api03-abc123"),
            "sk-ant-api03-abc123"
        );
        assert_eq!(
            normalize_pasted_key("ANTHROPIC_API_KEY=sk-ant-api03-abc123"),
            "sk-ant-api03-abc123"
        );
        assert_eq!(
            normalize_pasted_key("\"sk-ant-api03-abc123\""),
            "sk-ant-api03-abc123"
        );
        assert_eq!(
            normalize_pasted_key("'sk-ant-api03-abc123'"),
            "sk-ant-api03-abc123"
        );
        assert_eq!(normalize_pasted_key(""), "");
    }

    #[test]
    fn leaves_keys_containing_equals_intact_when_prefix_is_not_a_name() {
        // base64 keys can contain '='; the lhs here has non-name characters.
        let key = "sk-ant-api03-abc123==";
        assert_eq!(normalize_pasted_key(key), key);
        let key2 = "dG9rZW4=with=equals";
        assert_eq!(normalize_pasted_key(key2), "dG9rZW4=with=equals");
    }

    #[tokio::test]
    async fn login_with_override_persists_key_to_auth_json() {
        let dir = tempdir();
        interactive_login(
            dir.path(),
            "anthropic",
            Some("sk-ant-api03-abcdefghijkl1234"),
        )
        .await
        .expect("login");

        let path = dir.path().join("auth.json");
        assert!(path.exists(), "auth.json must be written");
        let store = AuthStore::load_at(&path).expect("load");
        assert_eq!(
            store.get_api_key("anthropic"),
            Some("sk-ant-api03-abcdefghijkl1234")
        );
        let mode = fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[tokio::test]
    async fn login_normalizes_provider_and_pasted_key() {
        let dir = tempdir();
        interactive_login(
            dir.path(),
            "  Anthropic ",
            Some("export ANTHROPIC_API_KEY=\"sk-ant-api03-abcdefghijkl1234\"\n"),
        )
        .await
        .expect("login");

        let store = AuthStore::load_at(&dir.path().join("auth.json")).expect("load");
        assert_eq!(store.providers(), vec!["anthropic"]);
        assert_eq!(
            store.get_api_key("anthropic"),
            Some("sk-ant-api03-abcdefghijkl1234")
        );
    }

    #[tokio::test]
    async fn login_merges_with_existing_credentials() {
        let dir = tempdir();
        interactive_login(
            dir.path(),
            "anthropic",
            Some("sk-ant-api03-abcdefghijkl1234"),
        )
        .await
        .expect("first login");
        interactive_login(dir.path(), "openai", Some("sk-openai-1234567890abcdef"))
            .await
            .expect("second login");

        let store = AuthStore::load_at(&dir.path().join("auth.json")).expect("load");
        assert_eq!(store.providers(), vec!["anthropic", "openai"]);
    }

    #[tokio::test]
    async fn login_rejects_empty_key() {
        let dir = tempdir();
        let err = interactive_login(dir.path(), "anthropic", Some("   "))
            .await
            .expect_err("empty key");
        assert!(err.to_string().contains("no API key provided"));
        assert!(!dir.path().join("auth.json").exists());

        let err = interactive_login(dir.path(), "anthropic", Some(""))
            .await
            .expect_err("empty key");
        assert!(err.to_string().contains("no API key provided"));
    }

    #[tokio::test]
    async fn login_rejects_empty_provider() {
        let dir = tempdir();
        let err = interactive_login(dir.path(), "  ", Some("sk-ant-api03-abcdefghijkl1234"))
            .await
            .expect_err("empty provider");
        assert!(err.to_string().contains("provider name"));
    }

    #[tokio::test]
    async fn login_rejects_multiline_key() {
        let dir = tempdir();
        let err = interactive_login(dir.path(), "openai", Some("sk-one\nsk-two"))
            .await
            .expect_err("multiline");
        assert!(err.to_string().contains("single line"));
        assert!(!dir.path().join("auth.json").exists());
    }

    #[tokio::test]
    async fn login_creates_home_dir_when_missing() {
        let dir = tempdir();
        let home = dir.path().join("state").join("porcupine-rs");
        interactive_login(&home, "groq", Some("gsk_1234567890abcdefgh"))
            .await
            .expect("login");
        assert!(home.join("auth.json").exists());
        let mode = fs::metadata(&home).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode & 0o077, 0);
    }

    #[tokio::test]
    async fn logout_removes_stored_key() {
        let dir = tempdir();
        interactive_login(dir.path(), "mistral", Some("mistral-key-1234567890abcd"))
            .await
            .expect("login");
        interactive_logout(dir.path(), "mistral")
            .await
            .expect("logout");
        let store = AuthStore::load_at(&dir.path().join("auth.json")).expect("load");
        assert!(store.is_empty());

        let err = interactive_logout(dir.path(), "mistral")
            .await
            .expect_err("nothing stored");
        assert!(err.to_string().contains("no stored credential"));
    }

    #[test]
    fn reads_a_key_line_from_a_reader_and_normalizes_it() {
        let mut input: &[u8] = b"  sk-ant-api03-abcdefghijkl1234  \n";
        let line = read_key_line_from(&mut input).expect("line");
        assert_eq!(normalize_pasted_key(&line), "sk-ant-api03-abcdefghijkl1234");
    }

    #[test]
    fn eof_on_the_reader_is_a_clear_error() {
        let mut input: &[u8] = b"";
        let err = read_key_line_from(&mut input).expect_err("eof");
        assert!(err.to_string().contains("no API key provided on stdin"));
    }

    #[test]
    fn prompt_line_mentions_provider_and_env_var() {
        let line = prompt_line("anthropic");
        assert!(line.starts_with("Paste API key for anthropic:"), "{line}");
        assert!(line.contains("ANTHROPIC_API_KEY"), "{line}");
        let line = prompt_line("some-unknown-provider");
        assert!(!line.contains("ANTHROPIC_API_KEY"));
        assert!(line.starts_with("Paste API key for some-unknown-provider:"));
    }

    #[tokio::test]
    async fn login_never_writes_raw_key_into_error_messages() {
        let dir = tempdir();
        // A key with a newline is rejected; the error must not echo the key.
        let secret = "sk-ant-api03-abcdefghijkl1234\nsecond-line";
        let err = interactive_login(dir.path(), "anthropic", Some(secret))
            .await
            .expect_err("multiline");
        assert!(!err.to_string().contains("sk-ant-api03-abcdefghijkl1234"));
    }
}
