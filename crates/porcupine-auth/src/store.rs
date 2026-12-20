//! JSON credential store persisted at `$PORCUPINE_RS_HOME/auth.json`.
//!
//! The file is written with `0600` permissions on unix (owner read/write
//! only), atomically (temp file in the same directory + rename), and parent
//! directories are created with `0700`.

use crate::redact::redact_secret;
use porcupine_core::{Config, PorcupineError, Result};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

/// File name used for the credential store.
pub const AUTH_FILE_NAME: &str = "auth.json";

/// On-disk schema wrapper. Unknown/extra top-level fields are preserved so a
/// forward-compatible store is not clobbered by an older binary.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct StoreFile {
    #[serde(default)]
    api_keys: BTreeMap<String, String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

/// A persisted OAuth credential: the access token plus everything needed to
/// refresh it.
///
/// Stored under the `oauth` top-level key of `auth.json`, alongside (and
/// independent from) `api_keys`. `Debug` redacts both tokens.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct StoredOAuthCredential {
    /// Current access token.
    pub access_token: String,
    /// Refresh token, when the provider issued one.
    pub refresh_token: Option<String>,
    /// Absolute expiry (RFC 3339 in the file), when the provider reported one.
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    /// `token_type`, defaulting to `Bearer`.
    pub token_type: String,
}

impl std::fmt::Debug for StoredOAuthCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredOAuthCredential")
            .field("access_token", &redact_secret(&self.access_token))
            .field(
                "refresh_token",
                &self.refresh_token.as_deref().map(redact_secret),
            )
            .field("expires_at", &self.expires_at)
            .field("token_type", &self.token_type)
            .finish()
    }
}

impl StoredOAuthCredential {
    /// Build from a token set returned by the token endpoint.
    pub fn from_token_set(tokens: &crate::oauth::TokenSet) -> Self {
        StoredOAuthCredential {
            access_token: tokens.access_token.clone(),
            refresh_token: tokens.refresh_token.clone(),
            expires_at: tokens.expires_at,
            token_type: tokens.token_type.clone(),
        }
    }

    /// Convert back into the wire-facing [`crate::oauth::TokenSet`].
    pub fn to_token_set(&self) -> crate::oauth::TokenSet {
        crate::oauth::TokenSet {
            access_token: self.access_token.clone(),
            refresh_token: self.refresh_token.clone(),
            expires_at: self.expires_at,
            token_type: if self.token_type.trim().is_empty() {
                "Bearer".to_string()
            } else {
                self.token_type.clone()
            },
        }
    }

    /// True when a refresh token is present and non-blank.
    pub fn can_refresh(&self) -> bool {
        self.refresh_token
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty())
    }
}

/// Persisted provider API-key store.
///
/// `Debug` prints redacted values only — it is never safe to derive `Debug`
/// here because the struct holds raw secrets.
#[derive(Clone, Default)]
pub struct AuthStore {
    path: Option<PathBuf>,
    keys: BTreeMap<String, String>,
    oauth: BTreeMap<String, StoredOAuthCredential>,
    extra: Map<String, Value>,
}

impl fmt::Debug for AuthStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthStore")
            .field("path", &self.path)
            .field("providers", &self.redacted_providers())
            .finish()
    }
}

impl AuthStore {
    /// Load the store from `path`. A missing file yields an empty store that
    /// still remembers `path` so [`AuthStore::save`] writes there.
    pub fn load_at(path: &Path) -> Result<Self> {
        let mut store = AuthStore::new_empty();
        store.path = Some(path.to_path_buf());
        if !path.exists() {
            return Ok(store);
        }
        let text = fs::read_to_string(path)
            .map_err(|e| PorcupineError::Auth(format!("cannot read {}: {e}", path.display())))?;
        // An empty (or whitespace-only) file is treated as an empty store, which
        // is what a user gets after `touch auth.json`.
        if text.trim().is_empty() {
            return Ok(store);
        }
        let parsed: StoreFile = serde_json::from_str(&text)
            .map_err(|e| PorcupineError::Auth(format!("cannot parse {}: {e}", path.display())))?;
        store.keys = parsed.api_keys;
        store.extra = parsed.extra;
        store.oauth = parse_oauth_section(store.extra.get("oauth"));
        Ok(store)
    }

    /// Load `$PORCUPINE_RS_HOME/auth.json` (missing file -> empty store).
    pub fn load_default() -> Result<Self> {
        Self::load_at(&default_auth_path())
    }

    /// An empty store with no backing path; [`AuthStore::set_path`] binds one.
    pub fn new_empty() -> Self {
        AuthStore {
            path: None,
            keys: BTreeMap::new(),
            oauth: BTreeMap::new(),
            extra: Map::new(),
        }
    }

    /// Bind this store to a backing file path (does not read or write).
    pub fn set_path(&mut self, path: impl Into<PathBuf>) {
        self.path = Some(path.into());
    }

    /// Path this store persists to, if any.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Look up a stored API key. Empty/whitespace values are treated as absent.
    pub fn get_api_key(&self, provider: &str) -> Option<&str> {
        self.keys
            .get(&normalize_provider(provider))
            .map(|s| s.as_str())
            .filter(|s| !s.trim().is_empty())
    }

    /// Insert or replace the API key for `provider`.
    ///
    /// Rejects empty keys and keys containing newlines (which would be a sign
    /// of a paste error) so the store never holds junk.
    pub fn set_api_key(&mut self, provider: &str, key: &str) -> Result<()> {
        let provider = normalize_provider(provider);
        if provider.is_empty() {
            return Err(PorcupineError::Auth(
                "provider name must not be empty".into(),
            ));
        }
        let key = key.trim();
        if key.is_empty() {
            return Err(PorcupineError::Auth(format!(
                "API key for provider `{provider}` must not be empty"
            )));
        }
        if key.contains('\n') || key.contains('\r') {
            return Err(PorcupineError::Auth(format!(
                "API key for provider `{provider}` must be a single line"
            )));
        }
        self.keys.insert(provider, key.to_string());
        Ok(())
    }

    /// Remove the stored API key for `provider`. Removing an unknown provider
    /// is not an error (idempotent).
    pub fn remove_api_key(&mut self, provider: &str) -> Result<()> {
        let provider = normalize_provider(provider);
        if provider.is_empty() {
            return Err(PorcupineError::Auth(
                "provider name must not be empty".into(),
            ));
        }
        self.keys.remove(&provider);
        Ok(())
    }

    /// Look up a stored OAuth credential (with expiry/refresh metadata).
    pub fn get_oauth(&self, provider: &str) -> Option<&StoredOAuthCredential> {
        self.oauth
            .get(&normalize_provider(provider))
            .filter(|c| !c.access_token.trim().is_empty())
    }

    /// Insert or replace the OAuth credential for `provider`.
    ///
    /// Rejects a blank access token and any value containing a newline.
    pub fn set_oauth(&mut self, provider: &str, credential: StoredOAuthCredential) -> Result<()> {
        let provider = normalize_provider(provider);
        if provider.is_empty() {
            return Err(PorcupineError::Auth(
                "provider name must not be empty".into(),
            ));
        }
        let access = credential.access_token.trim().to_string();
        if access.is_empty() {
            return Err(PorcupineError::Auth(format!(
                "OAuth access token for provider `{provider}` must not be empty"
            )));
        }
        if access.contains('\n') || access.contains('\r') {
            return Err(PorcupineError::Auth(format!(
                "OAuth access token for provider `{provider}` must be a single line"
            )));
        }
        let mut credential = credential;
        credential.access_token = access;
        self.oauth.insert(provider, credential);
        Ok(())
    }

    /// Remove the stored OAuth credential for `provider` (idempotent).
    pub fn remove_oauth(&mut self, provider: &str) -> Result<()> {
        let provider = normalize_provider(provider);
        if provider.is_empty() {
            return Err(PorcupineError::Auth(
                "provider name must not be empty".into(),
            ));
        }
        self.oauth.remove(&provider);
        // Drop any raw cached "oauth" entry from `extra` so removing the last
        // OAuth provider never resurrects stale tokens on `save()`.
        if self.oauth.is_empty() {
            self.extra.remove("oauth");
        }
        Ok(())
    }

    /// Providers with a stored OAuth credential, sorted.
    pub fn oauth_providers(&self) -> Vec<String> {
        self.oauth
            .keys()
            .filter(|k| {
                self.oauth
                    .get(*k)
                    .is_some_and(|c| !c.access_token.trim().is_empty())
            })
            .cloned()
            .collect()
    }

    /// Providers with a stored key, sorted.
    pub fn providers(&self) -> Vec<String> {
        self.keys
            .iter()
            .filter(|(_, v)| !v.trim().is_empty())
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Number of stored credentials (API keys plus OAuth credentials).
    pub fn len(&self) -> usize {
        self.providers().len() + self.oauth_providers().len()
    }

    /// True when nothing is stored.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Persist the store to its backing path with `0600` permissions.
    pub fn save(&self) -> Result<()> {
        let Some(path) = self.path.as_ref() else {
            return Err(PorcupineError::Auth(
                "credential store has no backing path; use load_default()/load_at() or set_path()"
                    .into(),
            ));
        };
        save_json_0600(path, &self.to_file_value())
    }

    /// Save to an explicit path, binding the store to it for later saves.
    pub fn save_at(&mut self, path: &Path) -> Result<()> {
        self.path = Some(path.to_path_buf());
        self.save()
    }

    /// A snapshot with provider names and redacted values only. Safe to log,
    /// print, or return over RPC.
    pub fn redacted(&self) -> Value {
        let mut map = Map::new();
        for (provider, key) in &self.keys {
            if key.trim().is_empty() {
                continue;
            }
            map.insert(provider.clone(), Value::String(redact_secret(key)));
        }
        let mut oauth = Map::new();
        for (provider, cred) in &self.oauth {
            if cred.access_token.trim().is_empty() {
                continue;
            }
            oauth.insert(
                provider.clone(),
                json!({
                    "access_token": redact_secret(&cred.access_token),
                    "refresh_token": cred.refresh_token.as_deref().map(redact_secret),
                    "expires_at": cred.expires_at.map(|t| t.to_rfc3339()),
                    "token_type": cred.token_type,
                }),
            );
        }
        json!({ "api_keys": Value::Object(map), "oauth": Value::Object(oauth) })
    }

    fn redacted_providers(&self) -> BTreeMap<String, String> {
        self.keys
            .iter()
            .filter(|(_, v)| !v.trim().is_empty())
            .map(|(k, v)| (k.clone(), redact_secret(v)))
            .collect()
    }

    fn to_file_value(&self) -> Value {
        let mut root = Map::new();
        let mut keys = Map::new();
        for (provider, key) in &self.keys {
            if key.trim().is_empty() {
                continue;
            }
            keys.insert(provider.clone(), Value::String(key.clone()));
        }
        root.insert("api_keys".to_string(), Value::Object(keys));
        // The `oauth` section is owned by this store when it holds entries; an
        // empty map keeps forward-compatible `extra` payloads intact.
        let mut oauth = Map::new();
        for (provider, cred) in &self.oauth {
            if cred.access_token.trim().is_empty() {
                continue;
            }
            oauth.insert(
                provider.clone(),
                json!({
                    "access_token": cred.access_token,
                    "refresh_token": cred.refresh_token,
                    "expires_at": cred.expires_at.map(|t| t.to_rfc3339()),
                    "token_type": cred.token_type,
                }),
            );
        }
        if !oauth.is_empty() {
            root.insert("oauth".to_string(), Value::Object(oauth));
        } else if let Some(unknown) = self.extra.get("oauth") {
            // `oauth` is a section this store owns, but an unknown/legacy
            // payload (one this build could not parse into credentials) must
            // still round-trip rather than being silently dropped.
            root.insert("oauth".to_string(), unknown.clone());
        }
        for (k, v) in &self.extra {
            if k == "api_keys" || k == "oauth" {
                continue;
            }
            root.insert(k.clone(), v.clone());
        }
        Value::Object(root)
    }
}

/// Parse the `oauth` section of `auth.json`.
///
/// Accepts either the per-provider map this store writes
/// (`{"anthropic": {"access_token": …}}`) or the single-credential legacy
/// shape (`{"provider": "anthropic", "access_token": …}`) that an earlier
/// build wrote, so existing files keep working.
fn parse_oauth_section(value: Option<&Value>) -> BTreeMap<String, StoredOAuthCredential> {
    let mut out = BTreeMap::new();
    let Some(Value::Object(map)) = value else {
        return out;
    };
    let parse_one = |v: &Value| -> Option<StoredOAuthCredential> {
        let access_token = v.get("access_token")?.as_str()?.trim().to_string();
        if access_token.is_empty() {
            return None;
        }
        let expires_at = v
            .get("expires_at")
            .and_then(Value::as_str)
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc));
        Some(StoredOAuthCredential {
            access_token,
            refresh_token: v
                .get("refresh_token")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            expires_at,
            token_type: v
                .get("token_type")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Bearer")
                .to_string(),
        })
    };
    // Single-credential legacy shape.
    if let Some(provider) = map.get("provider").and_then(Value::as_str) {
        if let Some(cred) = parse_one(value.expect("checked Object")) {
            out.insert(normalize_provider(provider), cred);
            return out;
        }
    }
    for (provider, entry) in map {
        if provider == "provider" {
            continue;
        }
        if let Some(cred) = parse_one(entry) {
            out.insert(normalize_provider(provider), cred);
        }
    }
    out
}

/// Normalize a provider name: trimmed + lowercase.
///
/// Provider ids in the catalog are lowercase (`anthropic`, `opencode-go`), so
/// callers typing `Anthropic` in `/login` still hit the same entry.
pub fn normalize_provider(provider: &str) -> String {
    provider.trim().to_ascii_lowercase()
}

/// `$PORCUPINE_RS_HOME/auth.json` (via [`Config::resolve_home_dir`]).
pub fn default_auth_path() -> PathBuf {
    Config::resolve_home_dir().join(AUTH_FILE_NAME)
}

/// Auth store path inside an explicit home directory.
pub fn auth_path_in(home_dir: &Path) -> PathBuf {
    home_dir.join(AUTH_FILE_NAME)
}

/// Write JSON to `path` atomically with owner-only permissions.
///
/// Creates the parent directory (`0700`) when missing, writes to a unique temp
/// file in the same directory, tightens its mode to `0600` *before* writing
/// any secret bytes, fsyncs, then renames into place.
pub(crate) fn save_json_0600(path: &Path, value: &Value) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = parent {
        fs::create_dir_all(dir)
            .map_err(|e| PorcupineError::Auth(format!("cannot create {}: {e}", dir.display())))?;
        restrict_dir_permissions(dir);
    }
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| PorcupineError::Auth(format!("cannot serialize credentials: {e}")))?;

    let dir = parent.unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(AUTH_FILE_NAME);
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp_path = dir.join(format!(
        ".{file_name}.{}.{seq}.tmp",
        std::process::id()
    ));

    write_private_file(&tmp_path, text.as_bytes())?;

    // rename(2) is atomic within a directory and preserves the mode of the
    // temp file, so the destination is never world-readable.
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(PorcupineError::Auth(format!(
            "cannot persist {}: {e}",
            path.display()
        )));
    }
    restrict_file_permissions(path);
    Ok(())
}

/// Create/open `path` truncating, set `0600`, then write the bytes and sync.
fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;

    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .map_err(|e| PorcupineError::Auth(format!("cannot open {}: {e}", path.display())))?;
    // Close the race between open() and chmod: tighten before writing.
    restrict_file_permissions(path);
    file.write_all(bytes)
        .map_err(|e| PorcupineError::Auth(format!("cannot write {}: {e}", path.display())))?;
    file.sync_all().ok();
    Ok(())
}

#[cfg(unix)]
fn restrict_file_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_file_permissions(_path: &Path) {}

#[cfg(unix)]
fn restrict_dir_permissions(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    // Only tighten directories we own; ignore failures (e.g. read-only fs).
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn restrict_dir_permissions(_dir: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().expect("temp dir")
    }

    #[test]
    fn missing_file_loads_as_empty_store() {
        let dir = tempdir();
        let path = dir.path().join("nested").join(AUTH_FILE_NAME);
        let store = AuthStore::load_at(&path).expect("load");
        assert!(store.is_empty());
        assert_eq!(store.path(), Some(path.as_path()));
        assert!(store.get_api_key("anthropic").is_none());
        assert!(store.providers().is_empty());
    }

    #[test]
    fn save_then_load_round_trip() {
        let dir = tempdir();
        let path = dir.path().join("auth.json");

        let mut store = AuthStore::load_at(&path).expect("load");
        store
            .set_api_key("anthropic", "sk-ant-api03-abcdefghijkl1234")
            .expect("set");
        store
            .set_api_key("openai", "sk-openai-1234567890abcdef")
            .expect("set");
        store.save().expect("save");

        let reloaded = AuthStore::load_at(&path).expect("reload");
        assert_eq!(
            reloaded.get_api_key("anthropic"),
            Some("sk-ant-api03-abcdefghijkl1234")
        );
        assert_eq!(
            reloaded.get_api_key("openai"),
            Some("sk-openai-1234567890abcdef")
        );
        assert_eq!(reloaded.providers(), vec!["anthropic", "openai"]);
    }

    #[test]
    fn saved_file_has_0600_permissions() {
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        let mut store = AuthStore::load_at(&path).expect("load");
        store
            .set_api_key("anthropic", "sk-ant-api03-abcdefghijkl1234")
            .expect("set");
        store.save().expect("save");

        let mode = fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "auth.json must be owner-only, got {mode:o}");
    }

    #[test]
    fn save_tightens_pre_existing_loose_permissions() {
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        fs::write(&path, b"{\"api_keys\":{}}").expect("seed");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod");

        let mut store = AuthStore::load_at(&path).expect("load");
        store
            .set_api_key("openai", "sk-openai-1234567890abcdef")
            .expect("set");
        store.save().expect("save");

        let mode = fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn creates_parent_directory_with_private_mode() {
        let dir = tempdir();
        let parent = dir.path().join("home").join("porcupine-rs");
        let path = parent.join(AUTH_FILE_NAME);

        let mut store = AuthStore::load_at(&path).expect("load");
        store
            .set_api_key("xai", "xai-1234567890abcdefgh")
            .expect("set");
        store.save().expect("save");

        assert!(path.exists());
        let mode = fs::metadata(&parent).expect("meta").permissions().mode() & 0o777;
        assert_eq!(
            mode & 0o077,
            0,
            "home dir must not be group/world accessible"
        );
    }

    #[test]
    fn no_temp_files_left_behind() {
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        let mut store = AuthStore::load_at(&path).expect("load");
        store
            .set_api_key("groq", "gsk_1234567890abcdefgh")
            .expect("set");
        store.save().expect("save");

        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n != AUTH_FILE_NAME)
            .collect();
        assert!(leftovers.is_empty(), "leftover files: {leftovers:?}");
    }

    #[test]
    fn remove_api_key_is_idempotent() {
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        let mut store = AuthStore::load_at(&path).expect("load");
        store
            .set_api_key("mistral", "mistral-1234567890abcd")
            .expect("set");
        store.remove_api_key("mistral").expect("remove");
        assert!(store.get_api_key("mistral").is_none());
        store.remove_api_key("mistral").expect("remove again");
        store
            .remove_api_key("never-existed")
            .expect("remove unknown");
        assert!(store.is_empty());
    }

    #[test]
    fn provider_names_are_normalized() {
        let mut store = AuthStore::new_empty();
        store
            .set_api_key("  Anthropic ", "sk-ant-api03-abcdefghijkl1234")
            .expect("set");
        assert_eq!(
            store.get_api_key("anthropic"),
            Some("sk-ant-api03-abcdefghijkl1234")
        );
        assert_eq!(store.providers(), vec!["anthropic"]);
        store.remove_api_key("ANTHROPIC").expect("remove");
        assert!(store.is_empty());
    }

    #[test]
    fn rejects_empty_keys_and_multiline_keys() {
        let mut store = AuthStore::new_empty();
        let err = store.set_api_key("anthropic", "   ").expect_err("empty");
        assert!(err.to_string().contains("must not be empty"));
        let err = store
            .set_api_key("anthropic", "sk-ant-abc\ndef")
            .expect_err("multiline");
        assert!(err.to_string().contains("single line"));
        let err = store
            .set_api_key("", "sk-ant-1234567890abcdef")
            .expect_err("no provider");
        assert!(err.to_string().contains("provider name"));
        assert!(store.is_empty());
    }

    #[test]
    fn debug_and_redacted_never_leak_raw_keys() {
        let mut store = AuthStore::new_empty();
        let secret = "sk-ant-api03-abcdefghijkl1234";
        store.set_api_key("anthropic", secret).expect("set");

        let debug = format!("{store:?}");
        assert!(!debug.contains(secret), "Debug leaked the key: {debug}");
        assert!(
            debug.contains("sk-a…1234"),
            "Debug should show a preview: {debug}"
        );

        let redacted = store.redacted();
        let text = redacted.to_string();
        assert!(!text.contains(secret));
        assert_eq!(
            redacted["api_keys"]["anthropic"].as_str(),
            Some("sk-a…1234")
        );
    }

    #[test]
    fn store_is_never_constructed_with_debug_derived() {
        // Compile-time guard: redaction comes from a manual impl.
        let mut store = AuthStore::new_empty();
        store
            .set_api_key("openai", "sk-openai-1234567890abcdef")
            .expect("set");
        assert!(!format!("{store:?}").contains("sk-openai-1234567890abcdef"));
    }

    #[test]
    fn save_without_path_is_an_error() {
        let store = AuthStore::new_empty();
        let err = store.save().expect_err("no path");
        assert!(err.to_string().contains("no backing path"));
    }

    #[test]
    fn empty_or_blank_file_is_treated_as_empty_store() {
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        fs::write(&path, b"").expect("write");
        assert!(AuthStore::load_at(&path).expect("load").is_empty());
        fs::write(&path, b"  \n").expect("write");
        assert!(AuthStore::load_at(&path).expect("load").is_empty());
    }

    #[test]
    fn corrupt_json_is_reported_as_auth_error() {
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        fs::write(&path, b"{not json").expect("write");
        let err = AuthStore::load_at(&path).expect_err("corrupt");
        assert!(matches!(err, PorcupineError::Auth(_)));
        assert!(err.to_string().contains("cannot parse"));
    }

    #[test]
    fn unknown_top_level_fields_are_preserved() {
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        fs::write(
            &path,
            br#"{"api_keys":{"anthropic":"sk-ant-api03-abcdefghijkl1234"},"oauth":{"provider":"anthropic"}}"#,
        )
        .expect("write");

        let mut store = AuthStore::load_at(&path).expect("load");
        store
            .set_api_key("openai", "sk-openai-1234567890abcdef")
            .expect("set");
        store.save().expect("save");

        let raw: Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("read")).expect("json");
        assert_eq!(raw["oauth"]["provider"], "anthropic");
        assert_eq!(raw["api_keys"]["openai"], "sk-openai-1234567890abcdef");
    }

    #[test]
    fn blank_values_in_file_are_ignored() {
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        fs::write(
            &path,
            br#"{"api_keys":{"anthropic":"   ","openai":"sk-openai-1234567890abcdef"}}"#,
        )
        .expect("write");
        let store = AuthStore::load_at(&path).expect("load");
        assert!(store.get_api_key("anthropic").is_none());
        assert_eq!(store.providers(), vec!["openai"]);
    }

    #[test]
    fn default_path_uses_resolve_home_dir() {
        let expected = Config::resolve_home_dir().join(AUTH_FILE_NAME);
        assert_eq!(default_auth_path(), expected);
    }

    #[test]
    fn oauth_credentials_round_trip_with_expiry_and_refresh_token() {
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        let mut store = AuthStore::load_at(&path).expect("load");
        let expires = chrono::Utc::now() + chrono::Duration::seconds(3600);
        store
            .set_oauth(
                "Anthropic",
                StoredOAuthCredential {
                    access_token: "sk-ant-oat01-access-token-abcdefghijkl".to_string(),
                    refresh_token: Some("sk-ant-ort01-refresh-token-abcdefghijkl".to_string()),
                    expires_at: Some(expires),
                    token_type: "Bearer".to_string(),
                },
            )
            .expect("set_oauth");
        store.save().expect("save");

        let reloaded = AuthStore::load_at(&path).expect("reload");
        let stored = reloaded.get_oauth("anthropic").expect("oauth entry");
        assert_eq!(
            stored.access_token,
            "sk-ant-oat01-access-token-abcdefghijkl"
        );
        assert_eq!(
            stored.refresh_token.as_deref(),
            Some("sk-ant-ort01-refresh-token-abcdefghijkl")
        );
        // RFC 3339 round trip keeps second-level precision.
        assert_eq!(
            stored.expires_at.map(|t| t.timestamp()),
            Some(expires.timestamp())
        );
        assert!(stored.can_refresh());
        assert_eq!(reloaded.oauth_providers(), vec!["anthropic"]);

        // Debug and the redacted snapshot never print a raw token.
        let debug = format!("{stored:?}");
        assert!(
            !debug.contains("sk-ant-oat01-access-token-abcdefghijkl"),
            "{debug}"
        );
        let redacted = reloaded.redacted().to_string();
        assert!(!redacted.contains("sk-ant-oat01-access-token-abcdefghijkl"));
        assert!(!redacted.contains("sk-ant-ort01-refresh-token-abcdefghijkl"));

        // Removal is idempotent.
        let mut store = AuthStore::load_at(&path).expect("load");
        store.remove_oauth("anthropic").expect("remove");
        assert!(store.oauth_providers().is_empty());
        store.remove_oauth("anthropic").expect("remove again");
    }

    #[test]
    fn set_oauth_rejects_blank_and_multiline_tokens() {
        let mut store = AuthStore::new_empty();
        let err = store
            .set_oauth(
                "anthropic",
                StoredOAuthCredential {
                    access_token: "   ".to_string(),
                    ..Default::default()
                },
            )
            .expect_err("blank");
        assert!(err.to_string().contains("must not be empty"), "{err}");

        let err = store
            .set_oauth(
                "anthropic",
                StoredOAuthCredential {
                    access_token: "token\nwith-newline".to_string(),
                    ..Default::default()
                },
            )
            .expect_err("multiline");
        assert!(err.to_string().contains("single line"), "{err}");
        assert!(store.oauth_providers().is_empty());
    }

    #[test]
    fn oauth_section_accepts_the_legacy_single_credential_shape() {
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        fs::write(
            &path,
            br#"{"oauth":{"provider":"anthropic","access_token":"sk-ant-oat01-legacy-token","refresh_token":"sk-ant-ort01-legacy-refresh"}}"#,
        )
        .expect("write");
        let store = AuthStore::load_at(&path).expect("load");
        let stored = store.get_oauth("anthropic").expect("legacy credential");
        assert_eq!(stored.access_token, "sk-ant-oat01-legacy-token");
        assert_eq!(
            stored.refresh_token.as_deref(),
            Some("sk-ant-ort01-legacy-refresh")
        );
        assert_eq!(stored.expires_at, None);
    }

    #[test]
    fn unparseable_oauth_section_is_preserved_verbatim() {
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        fs::write(&path, br#"{"oauth":{"something":"else"}}"#).expect("write");
        let mut store = AuthStore::load_at(&path).expect("load");
        assert!(store.oauth_providers().is_empty());
        store
            .set_api_key("openai", "sk-openai-1234567890abcdef")
            .expect("set");
        store.save().expect("save");
        let raw: Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("read")).expect("json");
        assert_eq!(raw["oauth"]["something"], "else");
    }

    #[test]
    fn save_at_binds_path() {
        let dir = tempdir();
        let path = dir.path().join("bound.json");
        let mut store = AuthStore::new_empty();
        store
            .set_api_key("deepseek", "sk-deepseek-1234567890ab")
            .expect("set");
        store.save_at(&path).expect("save_at");
        assert_eq!(store.path(), Some(path.as_path()));
        assert_eq!(
            AuthStore::load_at(&path)
                .expect("load")
                .get_api_key("deepseek"),
            Some("sk-deepseek-1234567890ab")
        );
    }
}
