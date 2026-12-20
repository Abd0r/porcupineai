//! Credential resolution with a strict, documented precedence order.
//!
//! `runtime override` > `file store (auth.json)` > `OS keychain` > `environment`
//!
//! The resolver never logs or returns a raw secret through `Debug`; use
//! [`ResolvedCredential::redacted`] for display.

use crate::keychain;
use crate::oauth::{OAuthClient, TokenSet};
use crate::providers::oauth_provider;
use crate::redact::redact_secret;
use crate::store::{normalize_provider, AuthStore, StoredOAuthCredential};
use porcupine_core::Result;
use serde_json::json;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Where a resolved credential came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    /// Set in-process, e.g. by the CLI from a flag or the server from a request.
    RuntimeOverride,
    /// `auth.json` in the Porcupine home directory.
    FileStore,
    /// OS keychain entry (feature `keychain`).
    Keychain,
    /// Provider-specific environment variable.
    Environment,
}

impl CredentialSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            CredentialSource::RuntimeOverride => "runtime_override",
            CredentialSource::FileStore => "file_store",
            CredentialSource::Keychain => "keychain",
            CredentialSource::Environment => "environment",
        }
    }
}

impl fmt::Display for CredentialSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A resolved credential. `Debug` redacts the value.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedCredential {
    pub value: String,
    pub source: CredentialSource,
}

impl fmt::Debug for ResolvedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedCredential")
            .field("value", &redact_secret(&self.value))
            .field("source", &self.source)
            .finish()
    }
}

impl ResolvedCredential {
    pub fn new(value: impl Into<String>, source: CredentialSource) -> Self {
        ResolvedCredential {
            value: value.into(),
            source,
        }
    }

    /// Display-safe copy of the value.
    pub fn redacted(&self) -> String {
        redact_secret(&self.value)
    }

    /// `{"value": "sk-a…1234", "source": "file_store"}` — safe for logs/RPC.
    pub fn to_redacted_json(&self) -> serde_json::Value {
        json!({ "value": self.redacted(), "source": self.source.as_str() })
    }

    /// Consume the credential and return the raw secret.
    pub fn into_value(self) -> String {
        self.value
    }
}

/// Environment variable for a provider, if the provider has a documented one.
///
/// `opencode` and `opencode-go` share `OPENCODE_API_KEY`. `google` prefers
/// `GEMINI_API_KEY`; `primary_env_var` is the first candidate.
pub fn env_var_for(provider: &str) -> Option<&'static str> {
    env_vars_for(provider).first().copied()
}

/// All environment variables checked for a provider, in priority order.
pub fn env_vars_for(provider: &str) -> &'static [&'static str] {
    match normalize_provider(provider).as_str() {
        "anthropic" | "claude" | "claude-code" => &["ANTHROPIC_API_KEY"],
        "openai" | "codex" => &["OPENAI_API_KEY"],
        "opencode" | "opencode-go" | "opencode-go-sub" | "opencode-zen" => &["OPENCODE_API_KEY"],
        "xai" | "grok" => &["XAI_API_KEY"],
        "google" | "gemini" | "google-genai" | "google-ai" => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        "openrouter" => &["OPENROUTER_API_KEY"],
        "deepseek" => &["DEEPSEEK_API_KEY"],
        "groq" => &["GROQ_API_KEY"],
        "mistral" => &["MISTRAL_API_KEY"],
        "cerebras" => &["CEREBRAS_API_KEY"],
        "together" | "togetherai" | "together-ai" => &["TOGETHER_API_KEY"],
        _ => &[],
    }
}

/// Resolves provider credentials from every available source.
///
/// `Debug` prints only which providers have overrides and how big the file
/// store is — never a key.
#[derive(Clone)]
pub struct CredentialResolver {
    /// Cached snapshot of `auth.json`; refreshed when the file's mtime/size
    /// changes so a key written by another process (`porcupine login`) is
    /// picked up without rebuilding the resolver.
    store: Arc<std::sync::RwLock<AuthStore>>,
    overrides: BTreeMap<String, String>,
    keychain_enabled: bool,
    /// File stamp (mtime, len) of the last successful load.
    file_stamp: Arc<std::sync::RwLock<Option<FileStamp>>>,
    /// Serialises OAuth refreshes so concurrent `resolve()` calls do not
    /// stampede the token endpoint with the same refresh token.
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
    /// Whether [`CredentialResolver::resolve`] may refresh an expiring OAuth
    /// token. Disabled by [`CredentialResolver::with_auto_refresh`].
    auto_refresh: bool,
    /// Test seam: replace the token endpoint for one provider. `None` keeps
    /// the catalog endpoint from [`crate::providers::oauth_provider`].
    #[cfg(test)]
    refresh_endpoint_override: Option<(String, String)>,
}

/// Cheap fingerprint used to decide whether `auth.json` needs re-reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: Option<std::time::SystemTime>,
    len: u64,
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        Some(FileStamp {
            modified: meta.modified().ok(),
            len: meta.len(),
        })
    }
}

impl fmt::Debug for CredentialResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let store = self.store_read();
        f.debug_struct("CredentialResolver")
            .field("store_path", &store.path())
            .field("store_providers", &store.providers())
            .field(
                "overrides",
                &self
                    .overrides
                    .iter()
                    .map(|(k, v)| (k.clone(), redact_secret(v)))
                    .collect::<BTreeMap<_, _>>(),
            )
            .field("keychain_enabled", &self.keychain_enabled)
            .finish()
    }
}

impl CredentialResolver {
    /// Build a resolver backed by `<home_dir>/auth.json`.
    ///
    /// A missing file is fine (empty store). A corrupt file is *not* fatal for
    /// resolution: the error is logged and the resolver continues with an
    /// empty store so environment/keychain fallbacks still work.
    pub fn new(home_dir: impl AsRef<Path>) -> Self {
        let path = crate::store::auth_path_in(home_dir.as_ref());
        let store = match AuthStore::load_at(&path) {
            Ok(store) => store,
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "credential store could not be read; continuing with an empty store"
                );
                let mut empty = AuthStore::new_empty();
                empty.set_path(&path);
                empty
            }
        };
        CredentialResolver {
            file_stamp: Arc::new(std::sync::RwLock::new(FileStamp::of(&path))),
            store: Arc::new(std::sync::RwLock::new(store)),
            overrides: BTreeMap::new(),
            keychain_enabled: keychain::feature_enabled(),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            auto_refresh: true,
            #[cfg(test)]
            refresh_endpoint_override: None,
        }
    }

    /// Build a resolver around an existing store.
    pub fn with_store(store: AuthStore) -> Self {
        let stamp = store.path().and_then(FileStamp::of);
        CredentialResolver {
            file_stamp: Arc::new(std::sync::RwLock::new(stamp)),
            store: Arc::new(std::sync::RwLock::new(store)),
            overrides: BTreeMap::new(),
            keychain_enabled: keychain::feature_enabled(),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            auto_refresh: true,
            #[cfg(test)]
            refresh_endpoint_override: None,
        }
    }

    /// Enable/disable automatic OAuth token refresh.
    ///
    /// Enabled by default. With it off, [`Self::resolve`] returns the stored
    /// access token verbatim even when it is inside the refresh skew window.
    pub fn with_auto_refresh(mut self, enabled: bool) -> Self {
        self.auto_refresh = enabled;
        self
    }

    /// True when automatic OAuth token refresh is enabled.
    pub fn auto_refresh_enabled(&self) -> bool {
        self.auto_refresh
    }

    /// Register a runtime override (highest precedence).
    pub fn with_override(mut self, provider: &str, key: impl Into<String>) -> Self {
        self.set_override(provider, key);
        self
    }

    /// Enable/disable the OS keychain step. A no-op unless the `keychain`
    /// feature is compiled in.
    pub fn with_keychain(mut self, enabled: bool) -> Self {
        self.keychain_enabled = enabled && keychain::feature_enabled();
        self
    }

    /// Set (or replace) a runtime override for `provider`.
    ///
    /// A blank key clears the override so resolution falls through.
    pub fn set_override(&mut self, provider: &str, key: impl Into<String>) {
        let provider = normalize_provider(provider);
        if provider.is_empty() {
            return;
        }
        let key = key.into();
        let trimmed = key.trim();
        if trimmed.is_empty() {
            self.overrides.remove(&provider);
        } else {
            self.overrides.insert(provider, trimmed.to_string());
        }
    }

    /// Remove a runtime override.
    pub fn clear_override(&mut self, provider: &str) -> bool {
        self.overrides
            .remove(&normalize_provider(provider))
            .is_some()
    }

    /// Providers with a runtime override (sorted, never the values).
    pub fn overridden_providers(&self) -> Vec<String> {
        self.overrides.keys().cloned().collect()
    }

    /// True when the keychain step is active.
    pub fn keychain_enabled(&self) -> bool {
        self.keychain_enabled
    }

    /// The file store snapshot backing this resolver.
    pub fn store(&self) -> AuthStore {
        self.store_read().clone()
    }

    /// Mutable access to the file store, for in-process edits. Call
    /// [`AuthStore::save`] (or [`Self::store_key`]) to persist.
    pub fn store_mut(&mut self) -> &mut AuthStore {
        // `&mut self` guarantees exclusive access, so unwrapping the lock is
        // always sound; poisoning (from a panic in another test thread) is
        // recovered rather than propagated.
        let lock = std::sync::Arc::get_mut(&mut self.store)
            .expect("resolver store lock is uniquely owned while `&mut self` is held");
        lock.get_mut().unwrap_or_else(|e| e.into_inner())
    }

    /// Read the cached store snapshot.
    fn store_read(&self) -> std::sync::RwLockReadGuard<'_, AuthStore> {
        self.store.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Re-read `auth.json` if the file changed since the last load.
    ///
    /// Keeps `resolve()` cheap (one `stat` per call) while still picking up
    /// credentials stored by another process. A read/parse failure keeps the
    /// previous snapshot: resolution degrades to whatever is already in memory.
    fn refresh_store_if_changed(&self) {
        let path = {
            let store = self.store_read();
            match store.path() {
                Some(p) => p.to_path_buf(),
                None => return,
            }
        };
        let stamp = FileStamp::of(&path);
        {
            let cached = self.file_stamp.read().unwrap_or_else(|e| e.into_inner());
            if *cached == stamp {
                return;
            }
        }
        match AuthStore::load_at(&path) {
            Ok(fresh) => {
                {
                    let mut guard = self.store.write().unwrap_or_else(|e| e.into_inner());
                    *guard = fresh;
                }
                {
                    let mut cached = self.file_stamp.write().unwrap_or_else(|e| e.into_inner());
                    *cached = stamp;
                }
            }
            Err(err) => {
                tracing::debug!(
                    path = %path.display(),
                    error = %err,
                    "credential store refresh failed; keeping the cached snapshot"
                );
            }
        }
    }

    /// Resolve the credential for `provider` following the precedence order.
    ///
    /// Precedence: `runtime override` > `file store` > `keychain` >
    /// `environment`.
    ///
    /// # OAuth token refresh
    ///
    /// A *file-store* OAuth credential (one stored with a `refresh_token` via
    /// `oauth` in `auth.json`) whose access token is inside the 60 second skew
    /// window (`now + 60s >= expires_at`, see [`EXPIRY_SKEW_SECONDS`]) is
    /// refreshed synchronously here: the refresh grant is awaited, the fresh
    /// token is persisted back to `auth.json` atomically (temp file + rename,
    /// `0600`), and the new access token is returned.
    ///
    /// Refresh failures fail **soft**:
    ///
    /// * if the current access token is not yet actually expired it is
    ///   returned as-is (the caller gets a usable credential and the next
    ///   `resolve` retries the refresh), and
    /// * if it *is* expired, `None` is returned — an expired token is never
    ///   handed out, and resolution does **not** fall through to the
    ///   environment (a stale OAuth login must not silently become a different
    ///   credential).
    ///
    /// Runtime overrides, keychain entries and environment variables never
    /// trigger a refresh.
    pub async fn resolve(&self, provider: &str) -> Option<ResolvedCredential> {
        let provider = normalize_provider(provider);
        if provider.is_empty() {
            return None;
        }
        // Overrides are the highest precedence and never touch the network.
        if let Some(key) = self.overrides.get(&provider) {
            if !key.trim().is_empty() {
                return self.resolve_sync(&provider);
            }
        }
        self.refresh_store_if_changed();
        if self.auto_refresh {
            match self.maybe_refresh_oauth(&provider).await {
                RefreshOutcome::Credential(cred) => return Some(cred),
                // The stored OAuth login is dead and could not be refreshed:
                // refuse to resolve rather than silently falling through to a
                // different credential source.
                RefreshOutcome::Dead => return None,
                RefreshOutcome::NotApplicable => {}
            }
        }
        self.resolve_sync(&provider)
    }

    /// Refresh the stored OAuth credential for `provider` when it is due.
    async fn maybe_refresh_oauth(&self, provider: &str) -> RefreshOutcome {
        let Some(stored) = ({
            let store = self.store_read();
            store.get_oauth(provider).cloned()
        }) else {
            return RefreshOutcome::NotApplicable;
        };
        if !stored.can_refresh() {
            return RefreshOutcome::NotApplicable;
        }
        let tokens = stored.to_token_set();
        if !tokens.needs_refresh(chrono::Utc::now()) {
            return RefreshOutcome::NotApplicable;
        }
        // Serialise refreshes: a concurrent `resolve()` may have refreshed the
        // credential while we waited for the lock, so re-read it first.
        let _guard = self.refresh_lock.lock().await;
        let stored = {
            let store = self.store_read();
            match store.get_oauth(provider) {
                Some(cred) => cred.clone(),
                None => return RefreshOutcome::NotApplicable,
            }
        };
        let tokens = stored.to_token_set();
        let now = chrono::Utc::now();
        if !tokens.needs_refresh(now) {
            // Another caller refreshed it while we waited.
            return RefreshOutcome::Credential(ResolvedCredential::new(
                tokens.access_token,
                CredentialSource::FileStore,
            ));
        }
        let client = match oauth_provider(provider) {
            Some(config) => self.refresh_client_for(&config),
            None => {
                tracing::warn!(
                    provider,
                    "stored OAuth credential has no provider configuration; skipping refresh"
                );
                return stale_fallback(&tokens, now);
            }
        };
        match client.refresh_token(&tokens).await {
            Ok(refreshed) => {
                let credential = StoredOAuthCredential::from_token_set(&refreshed);
                if let Err(err) = self.persist_oauth(provider, credential, &refreshed) {
                    tracing::warn!(
                        provider,
                        error = %err,
                        "refreshed OAuth token could not be persisted; using it in memory only"
                    );
                }
                tracing::debug!(provider, "refreshed expiring OAuth credential");
                RefreshOutcome::Credential(ResolvedCredential::new(
                    refreshed.access_token,
                    CredentialSource::FileStore,
                ))
            }
            Err(err) => {
                tracing::warn!(
                    provider,
                    error = %err,
                    "OAuth token refresh failed; using the stored token if it is still valid"
                );
                stale_fallback(&tokens, chrono::Utc::now())
            }
        }
    }

    /// Build the refresh client for a provider config.
    fn refresh_client_for(&self, config: &crate::providers::OAuthProviderConfig) -> OAuthClient {
        let client = OAuthClient::for_provider(config);
        #[cfg(test)]
        if let Some((name, url)) = &self.refresh_endpoint_override {
            if *name == normalize_provider(&config.provider) {
                return client.with_refresh_url(url.clone());
            }
        }
        client
    }

    /// Synchronous core of [`CredentialResolver::resolve`].
    pub fn resolve_sync(&self, provider: &str) -> Option<ResolvedCredential> {
        let provider = normalize_provider(provider);
        if provider.is_empty() {
            return None;
        }
        self.resolve_sync_normalized(&provider)
    }

    fn resolve_sync_normalized(&self, provider: &str) -> Option<ResolvedCredential> {
        // 1. runtime override
        if let Some(key) = self.overrides.get(provider) {
            if !key.trim().is_empty() {
                tracing::debug!(provider, source = "runtime_override", "credential resolved");
                return Some(ResolvedCredential::new(
                    key.clone(),
                    CredentialSource::RuntimeOverride,
                ));
            }
        }
        // 2. file store (re-read if another process changed auth.json)
        self.refresh_store_if_changed();
        {
            let store = self.store_read();
            if let Some(key) = store.get_api_key(provider) {
                tracing::debug!(provider, source = "file_store", "credential resolved");
                return Some(ResolvedCredential::new(
                    key.to_string(),
                    CredentialSource::FileStore,
                ));
            }
        }
        // 3. OS keychain (degrades gracefully: any failure -> fall through)
        if self.keychain_enabled {
            if let Some(key) = keychain::get(provider) {
                if !key.trim().is_empty() {
                    tracing::debug!(provider, source = "keychain", "credential resolved");
                    return Some(ResolvedCredential::new(key, CredentialSource::Keychain));
                }
            }
        }
        // 4. environment
        for var in env_vars_for(provider) {
            if let Some(value) = env_nonempty(var) {
                tracing::debug!(provider, var, source = "environment", "credential resolved");
                return Some(ResolvedCredential::new(
                    value,
                    CredentialSource::Environment,
                ));
            }
        }
        None
    }

    /// Resolve and return just the raw key.
    pub async fn resolve_value(&self, provider: &str) -> Option<String> {
        self.resolve(provider).await.map(|c| c.value)
    }

    /// Like [`Self::resolve`] but returns a [`porcupine_core::PorcupineError::Auth`]
    /// with a secret-free message when nothing is found.
    pub async fn require(&self, provider: &str) -> Result<ResolvedCredential> {
        self.resolve(provider)
            .await
            .ok_or_else(|| missing_credential_error(provider))
    }

    /// A redacted snapshot of everything the resolver knows: which providers
    /// have credentials and from where. Safe to log or expose over RPC.
    pub async fn redacted_snapshot(&self) -> serde_json::Value {
        let mut providers = BTreeMap::new();
        let mut names: Vec<String> = Vec::new();
        names.extend(self.overrides.keys().cloned());
        names.extend(self.store_read().providers());
        if self.keychain_enabled {
            names.extend(KEYCHAIN_PROVIDERS.iter().map(|s| s.to_string()));
        }
        names.extend(ENV_PROVIDERS.iter().map(|s| s.to_string()));
        names.sort();
        names.dedup();
        for name in names {
            if let Some(cred) = self.resolve(&name).await {
                providers.insert(name, cred.to_redacted_json());
            }
        }
        json!({
            "store_path": self.store_read().path().map(|p| p.display().to_string()),
            "keychain_enabled": self.keychain_enabled,
            "providers": serde_json::Value::Object(providers.into_iter().collect()),
        })
    }

    /// Store (and persist) `key` for `provider` in the file store.
    ///
    /// Mirrors [`crate::interactive_login`] minus the stdin prompt: the key is
    /// written to `auth.json` with `0600` permissions. Fails with an auth error
    /// when the store has no backing path, rather than silently dropping it.
    pub fn store_key(&mut self, provider: &str, key: &str) -> Result<()> {
        let result = {
            let mut store = self.store_write();
            store.set_api_key(provider, key).and_then(|_| store.save())
        };
        self.resync_stamp();
        result
    }

    /// Remove and persist the removal of a provider key.
    pub fn remove_key(&mut self, provider: &str) -> Result<()> {
        let result = {
            let mut store = self.store_write();
            store.remove_api_key(provider).and_then(|_| store.save())
        };
        self.resync_stamp();
        result
    }

    /// Mutable store access for in-process edits.
    fn store_write(&self) -> std::sync::RwLockWriteGuard<'_, AuthStore> {
        self.store.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Refresh the cached file stamp after we wrote the file ourselves.
    fn resync_stamp(&self) {
        let stamp = self.store_read().path().and_then(FileStamp::of);
        let mut cached = self.file_stamp.write().unwrap_or_else(|e| e.into_inner());
        *cached = stamp;
    }

    /// Persist a refreshed OAuth credential (atomically: the store writes a
    /// temp file and renames it into place) and keep the in-memory snapshot in
    /// sync.
    fn persist_oauth(
        &self,
        provider: &str,
        credential: StoredOAuthCredential,
        tokens: &TokenSet,
    ) -> Result<()> {
        {
            let mut store = self.store_write();
            store.set_oauth(provider, credential)?;
            // Keep the flat `api_keys` entry in step: that is what every
            // `get_api_key` caller (and any older build) reads.
            store.set_api_key(provider, &tokens.access_token)?;
            store.save()?;
        }
        self.resync_stamp();
        Ok(())
    }

    /// Replace the token endpoint used to refresh `provider` (tests only).
    #[cfg(test)]
    pub(crate) fn with_refresh_endpoint(mut self, provider: &str, url: impl Into<String>) -> Self {
        self.refresh_endpoint_override = Some((normalize_provider(provider), url.into()));
        self
    }
}

/// Outcome of the OAuth auto-refresh step inside [`CredentialResolver::resolve`].
enum RefreshOutcome {
    /// A fresh (or fail-soft still-valid) credential to return.
    Credential(ResolvedCredential),
    /// The stored OAuth token is expired and a refresh failed: resolution must
    /// stop instead of falling through to another credential source.
    Dead,
    /// No refresh was needed/possible; carry on with normal resolution.
    NotApplicable,
}

/// Fail-soft outcome after a refresh could not produce a fresh token.
///
/// Inside the skew window the stored token is still usable until its actual
/// expiry, so it is returned; once it is actually expired the resolution is
/// marked dead so no caller can use a stale credential.
fn stale_fallback(tokens: &TokenSet, now: chrono::DateTime<chrono::Utc>) -> RefreshOutcome {
    if tokens.is_actually_expired(now) {
        return RefreshOutcome::Dead;
    }
    RefreshOutcome::Credential(ResolvedCredential::new(
        tokens.access_token.clone(),
        CredentialSource::FileStore,
    ))
}

/// Providers probed by [`CredentialResolver::redacted_snapshot`].
const ENV_PROVIDERS: &[&str] = &[
    "anthropic",
    "openai",
    "opencode",
    "opencode-go",
    "xai",
    "google",
    "openrouter",
    "deepseek",
    "groq",
    "mistral",
    "cerebras",
    "together",
];

/// Keychain accounts probed by the redacted snapshot.
const KEYCHAIN_PROVIDERS: &[&str] = ENV_PROVIDERS;

/// Secret-free error for a provider with no credential anywhere.
pub fn missing_credential_error(provider: &str) -> porcupine_core::PorcupineError {
    let provider = normalize_provider(provider);
    let hint = match env_var_for(&provider) {
        Some(var) => {
            format!("set {var}, run `porcupine login {provider}`, or store it in auth.json")
        }
        None => format!("run `porcupine login {provider}` or store it in auth.json"),
    };
    porcupine_core::PorcupineError::Auth(format!(
        "no credential found for provider `{provider}` ({hint})"
    ))
}

/// Read an environment variable, treating empty/whitespace as unset.
pub(crate) fn env_nonempty(var: &str) -> Option<String> {
    match std::env::var(var) {
        Ok(v) if !v.trim().is_empty() => Some(v.trim().to_string()),
        _ => None,
    }
}

/// Convenience: resolve `provider` for an explicit home dir (loads the file
/// store, checks environment; keychain per build features).
pub async fn resolve_for_home(home_dir: &Path, provider: &str) -> Option<ResolvedCredential> {
    CredentialResolver::new(home_dir).resolve(provider).await
}

/// Convenience: auth.json path for a home dir.
pub fn auth_path(home_dir: &Path) -> PathBuf {
    crate::store::auth_path_in(home_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{env_lock_async, EnvGuard};
    use std::fs;

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().expect("temp dir")
    }

    #[test]
    fn env_var_mapping_matches_contract() {
        assert_eq!(env_var_for("anthropic"), Some("ANTHROPIC_API_KEY"));
        assert_eq!(env_var_for("openai"), Some("OPENAI_API_KEY"));
        assert_eq!(env_var_for("opencode"), Some("OPENCODE_API_KEY"));
        assert_eq!(env_var_for("opencode-go"), Some("OPENCODE_API_KEY"));
        assert_eq!(env_var_for("xai"), Some("XAI_API_KEY"));
        assert_eq!(env_var_for("google"), Some("GEMINI_API_KEY"));
        assert_eq!(env_var_for("openrouter"), Some("OPENROUTER_API_KEY"));
        assert_eq!(env_var_for("deepseek"), Some("DEEPSEEK_API_KEY"));
        assert_eq!(env_var_for("groq"), Some("GROQ_API_KEY"));
        assert_eq!(env_var_for("mistral"), Some("MISTRAL_API_KEY"));
        assert_eq!(env_var_for("cerebras"), Some("CEREBRAS_API_KEY"));
        assert_eq!(env_var_for("together"), Some("TOGETHER_API_KEY"));
        assert_eq!(env_var_for("unknown-provider"), None);
    }

    #[test]
    fn google_accepts_gemini_or_google_env() {
        assert_eq!(
            env_vars_for("google"),
            &["GEMINI_API_KEY", "GOOGLE_API_KEY"]
        );
        assert_eq!(
            env_vars_for("gemini"),
            &["GEMINI_API_KEY", "GOOGLE_API_KEY"]
        );
    }

    #[test]
    fn provider_lookup_is_case_insensitive() {
        assert_eq!(env_var_for("  Anthropic "), Some("ANTHROPIC_API_KEY"));
        assert_eq!(env_var_for("OPENCODE-GO"), Some("OPENCODE_API_KEY"));
    }

    #[tokio::test]
    async fn override_wins_over_file_store_and_environment() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let _env = EnvGuard::set("ANTHROPIC_API_KEY", "sk-env-anthropic-000000000000");

        let dir = tempdir();
        let mut store = AuthStore::load_at(&dir.path().join("auth.json")).expect("load");
        store
            .set_api_key("anthropic", "sk-file-anthropic-111111111111")
            .expect("set");
        store.save().expect("save");

        let resolver = CredentialResolver::new(dir.path())
            .with_override("anthropic", "sk-override-anthropic-222222222222");

        let cred = resolver.resolve("anthropic").await.expect("credential");
        assert_eq!(cred.value, "sk-override-anthropic-222222222222");
        assert_eq!(cred.source, CredentialSource::RuntimeOverride);
    }

    #[tokio::test]
    async fn file_store_wins_over_environment() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let _env = EnvGuard::set("OPENAI_API_KEY", "sk-env-openai-000000000000");

        let dir = tempdir();
        let mut store = AuthStore::load_at(&dir.path().join("auth.json")).expect("load");
        store
            .set_api_key("openai", "sk-file-openai-111111111111")
            .expect("set");
        store.save().expect("save");

        let resolver = CredentialResolver::new(dir.path());
        let cred = resolver.resolve("openai").await.expect("credential");
        assert_eq!(cred.value, "sk-file-openai-111111111111");
        assert_eq!(cred.source, CredentialSource::FileStore);
    }

    #[tokio::test]
    async fn environment_is_the_last_resort() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let _env = EnvGuard::set("GROQ_API_KEY", "gsk-env-groq-000000000000");

        let dir = tempdir();
        let resolver = CredentialResolver::new(dir.path());
        let cred = resolver.resolve("groq").await.expect("credential");
        assert_eq!(cred.value, "gsk-env-groq-000000000000");
        assert_eq!(cred.source, CredentialSource::Environment);
    }

    #[tokio::test]
    async fn nothing_available_resolves_to_none() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let _env = EnvGuard::remove("MISTRAL_API_KEY");

        let dir = tempdir();
        let resolver = CredentialResolver::new(dir.path());
        assert!(resolver.resolve("mistral").await.is_none());
        assert!(resolver.resolve("totally-unknown-provider").await.is_none());
    }

    #[tokio::test]
    async fn empty_override_is_ignored() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let _env = EnvGuard::set("DEEPSEEK_API_KEY", "sk-env-deepseek-000000000000");

        let dir = tempdir();
        let resolver = CredentialResolver::new(dir.path());
        let mut resolver = resolver.with_override("deepseek", "   ");
        assert!(resolver.overridden_providers().is_empty());
        let cred = resolver.resolve("deepseek").await.expect("credential");
        assert_eq!(cred.source, CredentialSource::Environment);

        resolver.set_override("deepseek", "sk-override-deepseek-111111111111");
        let cred = resolver.resolve("deepseek").await.expect("credential");
        assert_eq!(cred.source, CredentialSource::RuntimeOverride);
        assert!(resolver.clear_override("deepseek"));
        let cred = resolver.resolve("deepseek").await.expect("credential");
        assert_eq!(cred.source, CredentialSource::Environment);
    }

    #[tokio::test]
    async fn opencode_and_opencode_go_share_env_var() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let _env = EnvGuard::set("OPENCODE_API_KEY", "opencode-env-000000000000");

        let dir = tempdir();
        let resolver = CredentialResolver::new(dir.path());
        for provider in ["opencode", "opencode-go"] {
            let cred = resolver.resolve(provider).await.expect("credential");
            assert_eq!(cred.value, "opencode-env-000000000000");
            assert_eq!(cred.source, CredentialSource::Environment);
        }
    }

    #[tokio::test]
    async fn google_falls_back_to_google_api_key() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let _g1 = EnvGuard::remove("GEMINI_API_KEY");
        let _g2 = EnvGuard::set("GOOGLE_API_KEY", "google-env-000000000000");

        let dir = tempdir();
        let resolver = CredentialResolver::new(dir.path());
        let cred = resolver.resolve("google").await.expect("credential");
        assert_eq!(cred.value, "google-env-000000000000");
        assert_eq!(cred.source, CredentialSource::Environment);

        let _g3 = EnvGuard::set("GEMINI_API_KEY", "gemini-env-000000000000");
        let cred = resolver.resolve("google").await.expect("credential");
        assert_eq!(cred.value, "gemini-env-000000000000");
    }

    #[tokio::test]
    async fn blank_env_value_is_ignored() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let _env = EnvGuard::set("TOGETHER_API_KEY", "   ");

        let dir = tempdir();
        let resolver = CredentialResolver::new(dir.path());
        assert!(resolver.resolve("together").await.is_none());
    }

    #[tokio::test]
    async fn keychain_never_shadows_the_file_store() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let _env = EnvGuard::remove("CEREBRAS_API_KEY");

        let dir = tempdir();
        let mut store = AuthStore::load_at(&dir.path().join("auth.json")).expect("load");
        store
            .set_api_key("cerebras", "csk-file-cerebras-111111111111")
            .expect("set");
        store.save().expect("save");

        // Even with the keychain step enabled (and likely empty/unusable) the
        // file store must win, and resolution must not fail.
        let resolver = CredentialResolver::new(dir.path()).with_keychain(true);
        let cred = resolver.resolve("cerebras").await.expect("credential");
        assert_eq!(cred.value, "csk-file-cerebras-111111111111");
        assert_eq!(cred.source, CredentialSource::FileStore);
    }

    #[tokio::test]
    async fn keychain_unavailable_degrades_to_environment() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let _env = EnvGuard::set("CEREBRAS_API_KEY", "csk-env-cerebras-000000000000");

        let dir = tempdir();
        let resolver = CredentialResolver::new(dir.path()).with_keychain(true);
        let cred = resolver.resolve("cerebras").await.expect("credential");
        // Without the feature the keychain step is compiled out; with it the
        // CI keychain has no entry. Either way we reach the environment.
        assert_eq!(cred.value, "csk-env-cerebras-000000000000");
        assert_eq!(cred.source, CredentialSource::Environment);
    }

    #[tokio::test]
    async fn corrupt_store_does_not_break_resolution() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let _env = EnvGuard::set("XAI_API_KEY", "xai-env-000000000000");

        let dir = tempdir();
        fs::write(dir.path().join("auth.json"), b"{not json").expect("write");

        let resolver = CredentialResolver::new(dir.path());
        let cred = resolver.resolve("xai").await.expect("credential");
        assert_eq!(cred.value, "xai-env-000000000000");
        assert_eq!(cred.source, CredentialSource::Environment);
    }

    #[test]
    fn debug_redacts_values() {
        let dir = tempdir();
        let resolver = CredentialResolver::new(dir.path())
            .with_override("anthropic", "sk-ant-api03-abcdefghijkl1234");
        let debug = format!("{resolver:?}");
        assert!(!debug.contains("sk-ant-api03-abcdefghijkl1234"), "{debug}");
        assert!(debug.contains("sk-a…1234"), "{debug}");
    }

    #[test]
    fn store_key_persists_and_remove_key_persists() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        let mut resolver = CredentialResolver::new(dir.path());
        resolver
            .store_key("mistral", "mistral-key-1234567890abcd")
            .expect("store_key");
        assert_eq!(
            AuthStore::load_at(&path)
                .expect("load")
                .get_api_key("mistral"),
            Some("mistral-key-1234567890abcd")
        );
        let mode = fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        resolver.remove_key("mistral").expect("remove_key");
        assert!(AuthStore::load_at(&path).expect("load").is_empty());
    }

    #[test]
    fn store_key_without_path_is_an_error() {
        let mut resolver = CredentialResolver::with_store(AuthStore::new_empty());
        let err = resolver
            .store_key("mistral", "mistral-key-1234567890abcd")
            .expect_err("no path");
        assert!(err.to_string().contains("no backing path"));
    }

    #[test]
    fn resolved_credential_debug_and_json_redact() {
        let cred =
            ResolvedCredential::new("sk-ant-api03-abcdefghijkl1234", CredentialSource::FileStore);
        let debug = format!("{cred:?}");
        assert!(!debug.contains("sk-ant-api03-abcdefghijkl1234"));
        assert!(debug.contains("sk-a…1234"));
        assert!(debug.contains("FileStore"));

        let json = cred.to_redacted_json();
        assert_eq!(json["value"], "sk-a…1234");
        assert_eq!(json["source"], "file_store");
        assert!(!json.to_string().contains("sk-ant-api03-abcdefghijkl1234"));
    }

    #[tokio::test]
    async fn require_reports_a_secret_free_error() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let _env = EnvGuard::remove("OPENROUTER_API_KEY");
        let dir = tempdir();
        let resolver = CredentialResolver::new(dir.path());
        let err = resolver.require("openrouter").await.expect_err("missing");
        let text = err.to_string();
        assert!(text.contains("openrouter"));
        assert!(text.contains("OPENROUTER_API_KEY"));
        assert_eq!(err.code(), "auth");
    }

    #[tokio::test]
    async fn redacted_snapshot_has_no_secrets() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let _env = EnvGuard::set("ANTHROPIC_API_KEY", "sk-ant-api03-abcdefghijkl1234");

        let dir = tempdir();
        let resolver = CredentialResolver::new(dir.path())
            .with_override("openai", "sk-openai-1234567890abcdef");
        let snapshot = resolver.redacted_snapshot().await;
        let text = snapshot.to_string();
        assert!(!text.contains("sk-ant-api03-abcdefghijkl1234"), "{text}");
        assert!(!text.contains("sk-openai-1234567890abcdef"), "{text}");
        assert_eq!(snapshot["providers"]["anthropic"]["source"], "environment");
        assert_eq!(
            snapshot["providers"]["openai"]["source"],
            "runtime_override"
        );
        assert!(snapshot["providers"].get("mistral").is_none());
    }

    #[tokio::test]
    async fn resolver_sees_keys_written_to_auth_json_by_another_process() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        assert!(!path.exists(), "store must start empty");

        // Long-lived resolver built before any credential exists (the CLI or
        // server keeps one for the whole process).
        let resolver = CredentialResolver::new(dir.path());
        assert!(resolver.resolve("groq").await.is_none());

        // Another process (a separate `porcupine login`) writes the key.
        crate::interactive_login(dir.path(), "groq", Some("gsk_written_by_login_123456"))
            .await
            .expect("login");

        // The existing resolver must observe the new credential without being
        // rebuilt, and must report the file-store source.
        let cred = resolver.resolve("groq").await.expect("credential");
        assert_eq!(cred.value, "gsk_written_by_login_123456");
        assert_eq!(cred.source, CredentialSource::FileStore);

        // A later removal is observed too: falling back to "no credential".
        crate::interactive_logout(dir.path(), "groq")
            .await
            .expect("logout");
        assert!(resolver.resolve("groq").await.is_none());
    }

    #[tokio::test]
    async fn resolver_store_snapshot_still_works_after_refresh() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        let mut store = AuthStore::load_at(&path).expect("load");
        store
            .set_api_key("xai", "xai-first-1234567890abcd")
            .expect("set");
        store.save().expect("save");

        let resolver = CredentialResolver::new(dir.path());
        assert_eq!(
            resolver.resolve("xai").await.expect("first").value,
            "xai-first-1234567890abcd"
        );

        // Overwrite the file with a different key (same path, new content).
        let mut store = AuthStore::load_at(&path).expect("load");
        store
            .set_api_key("xai", "xai-second-zyxwvutsrq9876")
            .expect("set");
        store.save().expect("save");

        assert_eq!(
            resolver.resolve("xai").await.expect("second").value,
            "xai-second-zyxwvutsrq9876"
        );
        // The snapshot exposed by the resolver reflects the refreshed file.
        assert_eq!(
            resolver.store().get_api_key("xai"),
            Some("xai-second-zyxwvutsrq9876")
        );
    }

    // ------------------------------------------------------------------
    // OAuth auto-refresh
    // ------------------------------------------------------------------

    /// Scripted one-shot HTTP server for the refresh endpoint: answers each
    /// connection with the next (status, body) pair and records every raw
    /// request. Mirrors the mock server in `oauth.rs`.
    fn spawn_refresh_server(
        responses: Vec<(u16, String)>,
    ) -> (
        String,
        Arc<std::sync::Mutex<Vec<String>>>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::Read;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&recorded);
        let handle = std::thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            for (status, body) in responses {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                let stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break Some(stream),
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            if std::time::Instant::now() >= deadline {
                                break None;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Err(_) => break None,
                    }
                };
                let Some(mut stream) = stream else { return };
                let _ = stream.set_nonblocking(false);
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                let mut header_end = None;
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if header_end.is_none() {
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    header_end = Some(pos + 4);
                                }
                            }
                            if let Some(end) = header_end {
                                let headers = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                                let len = headers
                                    .lines()
                                    .find_map(|l| {
                                        l.strip_prefix("content-length:")
                                            .and_then(|v| v.trim().parse::<usize>().ok())
                                    })
                                    .unwrap_or(0);
                                if buf.len() >= end + len {
                                    break;
                                }
                            }
                        }
                    }
                }
                sink.lock()
                    .expect("recorded")
                    .push(String::from_utf8_lossy(&buf).to_string());
                use std::io::Write as _;
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), recorded, handle)
    }

    /// Store an OAuth credential whose access token expires `in_secs` from now.
    fn store_oauth_expiring(path: &Path, provider: &str, in_secs: i64) {
        let mut store = AuthStore::load_at(path).expect("load");
        store
            .set_api_key(provider, "old-access-token-abcdefghijkl")
            .expect("api key");
        store
            .set_oauth(
                provider,
                StoredOAuthCredential {
                    access_token: "old-access-token-abcdefghijkl".to_string(),
                    refresh_token: Some("old-refresh-token-abcdefghijkl".to_string()),
                    expires_at: Some(chrono::Utc::now() + chrono::Duration::seconds(in_secs)),
                    token_type: "Bearer".to_string(),
                },
            )
            .expect("oauth");
        store.save().expect("save");
    }

    fn refresh_ok_body() -> String {
        serde_json::json!({
            "access_token": "new-access-token-abcdefghijkl",
            "refresh_token": "new-refresh-token-abcdefghijkl",
            "expires_in": 3600,
            "token_type": "Bearer"
        })
        .to_string()
    }

    #[tokio::test]
    async fn resolve_refreshes_an_expiring_oauth_token_and_persists_it() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        // 30s of life left: inside the 60s skew window.
        store_oauth_expiring(&path, "anthropic", 30);

        let (base, requests, handle) = spawn_refresh_server(vec![(200, refresh_ok_body())]);
        let resolver = CredentialResolver::new(dir.path())
            .with_refresh_endpoint("anthropic", format!("{base}/v1/oauth/token"));

        let cred = resolver.resolve("anthropic").await.expect("refreshed");
        assert_eq!(cred.value, "new-access-token-abcdefghijkl");
        assert_eq!(cred.source, CredentialSource::FileStore);

        // Anthropic's token endpoint takes a JSON body.
        let raw = requests.lock().unwrap().clone();
        assert_eq!(raw.len(), 1, "exactly one refresh request: {raw:?}");
        let raw = &raw[0];
        assert!(raw.starts_with("POST /v1/oauth/token"), "{raw}");
        assert!(
            raw.to_ascii_lowercase()
                .contains("content-type: application/json"),
            "{raw}"
        );
        let body = raw.split("\r\n\r\n").nth(1).unwrap_or("");
        let parsed: serde_json::Value =
            serde_json::from_str(body).unwrap_or_else(|e| panic!("body must be JSON: {e}: {body}"));
        assert_eq!(parsed["grant_type"], "refresh_token");
        assert_eq!(parsed["refresh_token"], "old-refresh-token-abcdefghijkl");

        // Reload from disk: the fresh token (and rotated refresh token) was
        // persisted atomically, in both the `oauth` and `api_keys` sections.
        let reloaded = AuthStore::load_at(&path).expect("reload");
        let stored = reloaded.get_oauth("anthropic").expect("oauth entry");
        assert_eq!(stored.access_token, "new-access-token-abcdefghijkl");
        assert_eq!(
            stored.refresh_token.as_deref(),
            Some("new-refresh-token-abcdefghijkl")
        );
        assert!(stored.expires_at.is_some());
        assert_eq!(
            reloaded.get_api_key("anthropic"),
            Some("new-access-token-abcdefghijkl")
        );
        handle.join().expect("server thread");

        // No credential leaked into the resolver's Debug output.
        assert!(!format!("{resolver:?}").contains("new-access-token-abcdefghijkl"));
    }

    #[tokio::test]
    async fn resolve_does_not_refresh_outside_the_skew_window() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        // 10 minutes of life left: well outside the 60s skew window.
        store_oauth_expiring(&path, "anthropic", 600);

        // No scripted responses: any HTTP call would time out and fail the test.
        let (base, requests, handle) = spawn_refresh_server(Vec::new());
        let resolver = CredentialResolver::new(dir.path())
            .with_refresh_endpoint("anthropic", format!("{base}/v1/oauth/token"));

        let cred = resolver.resolve("anthropic").await.expect("stored token");
        assert_eq!(cred.value, "old-access-token-abcdefghijkl");
        assert_eq!(cred.source, CredentialSource::FileStore);
        assert!(
            requests.lock().unwrap().is_empty(),
            "no HTTP call may be made while the token is fresh"
        );
        handle.join().expect("server thread");
    }

    #[tokio::test]
    async fn resolve_fails_soft_when_refresh_fails_but_token_is_still_valid() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        // 30s left: inside the skew window but not yet expired.
        store_oauth_expiring(&path, "anthropic", 30);

        let (base, _requests, handle) = spawn_refresh_server(vec![(
            400,
            serde_json::json!({"error": "invalid_grant"}).to_string(),
        )]);
        let resolver = CredentialResolver::new(dir.path())
            .with_refresh_endpoint("anthropic", format!("{base}/v1/oauth/token"));

        let cred = resolver
            .resolve("anthropic")
            .await
            .expect("fail-soft: the stored token is still usable");
        assert_eq!(cred.value, "old-access-token-abcdefghijkl");
        assert_eq!(cred.source, CredentialSource::FileStore);
        handle.join().expect("server thread");
    }

    #[tokio::test]
    async fn resolve_returns_none_when_the_token_is_expired_and_refresh_fails() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        // A stale OAuth login must not silently become a different credential.
        let _env = EnvGuard::set("ANTHROPIC_API_KEY", "sk-env-anthropic-000000000000");
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        // Already expired.
        store_oauth_expiring(&path, "anthropic", -30);

        let (base, _requests, handle) = spawn_refresh_server(vec![(
            400,
            serde_json::json!({"error": "invalid_grant"}).to_string(),
        )]);
        let resolver = CredentialResolver::new(dir.path())
            .with_refresh_endpoint("anthropic", format!("{base}/v1/oauth/token"));

        assert!(
            resolver.resolve("anthropic").await.is_none(),
            "an expired token must never be handed out"
        );
        handle.join().expect("server thread");
    }

    #[tokio::test]
    async fn overrides_never_trigger_a_refresh() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        store_oauth_expiring(&path, "anthropic", -30);

        let (base, requests, handle) = spawn_refresh_server(Vec::new());
        let resolver = CredentialResolver::new(dir.path())
            .with_refresh_endpoint("anthropic", format!("{base}/v1/oauth/token"))
            .with_override("anthropic", "sk-override-anthropic-222222222222");

        let cred = resolver.resolve("anthropic").await.expect("override");
        assert_eq!(cred.value, "sk-override-anthropic-222222222222");
        assert_eq!(cred.source, CredentialSource::RuntimeOverride);
        assert!(
            requests.lock().unwrap().is_empty(),
            "overrides must never trigger a refresh"
        );
        handle.join().expect("server thread");
    }

    #[tokio::test]
    async fn auto_refresh_can_be_disabled() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let dir = tempdir();
        let path = dir.path().join("auth.json");
        store_oauth_expiring(&path, "anthropic", 1);

        let (base, requests, handle) = spawn_refresh_server(Vec::new());
        let resolver = CredentialResolver::new(dir.path())
            .with_refresh_endpoint("anthropic", format!("{base}/v1/oauth/token"))
            .with_auto_refresh(false);
        assert!(!resolver.auto_refresh_enabled());

        let cred = resolver.resolve("anthropic").await.expect("stored token");
        assert_eq!(cred.value, "old-access-token-abcdefghijkl");
        assert!(requests.lock().unwrap().is_empty());
        handle.join().expect("server thread");
    }

    #[tokio::test]
    async fn resolve_value_returns_the_raw_key() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let _env = EnvGuard::set("GROQ_API_KEY", "gsk-env-groq-000000000000");
        let dir = tempdir();
        let resolver = CredentialResolver::new(dir.path());
        assert_eq!(
            resolver.resolve_value("groq").await.as_deref(),
            Some("gsk-env-groq-000000000000")
        );
        assert_eq!(resolver.resolve_value("nope").await, None);
    }

    #[test]
    fn source_display_and_serde_names() {
        assert_eq!(
            CredentialSource::RuntimeOverride.as_str(),
            "runtime_override"
        );
        assert_eq!(CredentialSource::FileStore.to_string(), "file_store");
        assert_eq!(CredentialSource::Keychain.to_string(), "keychain");
        assert_eq!(CredentialSource::Environment.to_string(), "environment");
        let json = serde_json::to_string(&CredentialSource::FileStore).expect("ser");
        assert_eq!(json, "\"file_store\"");
    }
}
