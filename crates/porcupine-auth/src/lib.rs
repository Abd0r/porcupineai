//! `porcupine-auth` — credential storage, resolution, OAuth scaffolding and
//! interactive login for porcupine-rs.
//!
//! # Credential precedence
//!
//! Resolution always walks the same ordered list and stops at the first hit:
//!
//! 1. **Runtime override** — [`CredentialResolver::with_override`] /
//!    [`CredentialResolver::set_override`] (CLI flag, RPC request value).
//! 2. **File store** — `$PORCUPINE_RS_HOME/auth.json`, written with `0600`
//!    permissions by [`AuthStore`].
//! 3. **OS keychain** — service `"porcupine-rs"`, account = provider id.
//!    Only compiled in with the `keychain` cargo feature and always degrades
//!    gracefully (any keychain failure falls through to the environment).
//! 4. **Environment** — see [`CredentialResolver::env_var_for`].
//!
//! # Secret safety
//!
//! No type in this crate exposes a raw secret through `Debug`, `Display`, or
//! an error message. [`ResolvedCredential`], [`AuthStore`], [`TokenSet`] and
//! [`PkcePair`] all have hand-written `Debug` impls that print
//! [`redact_secret`] output; errors are built from provider names and env-var
//! names only.
//!
//! ```
//! use porcupine_auth::{redact_secret, AuthStore, CredentialResolver};
//!
//! assert_eq!(redact_secret("sk-ant-api03-abcdefghijkl1234"), "sk-a…1234");
//! assert_eq!(redact_secret("tiny"), "***");
//!
//! let mut store = AuthStore::new_empty();
//! store.set_api_key("anthropic", "sk-ant-api03-abcdefghijkl1234").unwrap();
//! // `redacted()` and `Debug` both hide the key.
//! assert_eq!(store.redacted()["api_keys"]["anthropic"], "sk-a…1234");
//! assert!(!format!("{store:?}").contains("sk-ant-api03-abcdefghijkl1234"));
//!
//! let resolver = CredentialResolver::with_store(store)
//!     .with_override("openai", "sk-openai-1234567890abcdef");
//! assert_eq!(resolver.overridden_providers(), vec!["openai".to_string()]);
//! ```

#![forbid(unsafe_code)]

pub mod keychain;
pub mod login;
pub mod login_flow;
pub mod oauth;
pub mod providers;
pub mod redact;
pub mod resolver;
pub mod store;

pub use login::{interactive_login, interactive_logout};
pub use login_flow::{
    build_authorize_url, list_provider_statuses, logout, AuthCode, DevicePollOutcome, LoginFlow,
    LoginPrompt, LoginStage, ProviderStatus, CALLBACK_HOST, DEFAULT_LOGIN_TIMEOUT,
};
pub use oauth::{
    generate_pkce, generate_state, pkce_challenge, pkce_pair_from_verifier, random_token,
    DeviceCodeResponse, DevicePollState, OAuthClient, PkcePair, TokenSet, EXPIRY_SKEW_SECONDS,
};
pub use providers::{
    all_known_providers, all_oauth_providers, anthropic_oauth, api_key_env, api_key_env_vars,
    github_copilot_oauth, google_oauth, oauth_flow_kind, oauth_provider, oauth_provider_ids,
    openai_codex_oauth, picker_entries, provider_display_name, supports_oauth, OAuthFlowKind,
    OAuthProviderConfig, PickerAuthType, ProviderPickerEntry, TokenBodyFormat,
    DEFAULT_CALLBACK_PATH,
};
pub use redact::{redact_secret, scrub_secret, scrub_secrets};
pub use resolver::{
    env_var_for, env_vars_for, missing_credential_error, CredentialResolver, CredentialSource,
    ResolvedCredential,
};
pub use store::{
    default_auth_path, normalize_provider, AuthStore, StoredOAuthCredential, AUTH_FILE_NAME,
};

/// Keychain service identifier (`"porcupine-rs"`).
pub const KEYCHAIN_SERVICE: &str = keychain::KEYCHAIN_SERVICE;

/// True when this build includes OS keychain support.
pub const fn keychain_supported() -> bool {
    keychain::feature_enabled()
}

/// Crate version of the frozen contract this crate was built against.
pub const CONTRACT_VERSION: &str = porcupine_core::CONTRACT_VERSION;

#[cfg(test)]
/// Test-only helpers: an env-var serialization lock and a restoring guard.
pub(crate) mod test_support {
    use std::sync::Mutex;

    /// One lock for every test that mutates process-wide environment state.
    static ENV_MUTEX: Mutex<()> = Mutex::new(());

    static ASYNC_ENV_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Serialize synchronous tests that touch environment variables.
    pub fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Serialize asynchronous tests that touch environment variables.
    ///
    /// `#[tokio::test]` bodies must `let _guard = env_lock_async().await;`
    /// — a `tokio::sync::MutexGuard` is safe to hold across `.await`.
    pub async fn env_lock_async() -> tokio::sync::MutexGuard<'static, ()> {
        ASYNC_ENV_MUTEX.lock().await
    }

    /// Environment variables this crate's tests may set or clear.
    pub const TEST_ENV_VARS: &[&str] = &[
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "OPENCODE_API_KEY",
        "XAI_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "OPENROUTER_API_KEY",
        "DEEPSEEK_API_KEY",
        "GROQ_API_KEY",
        "MISTRAL_API_KEY",
        "CEREBRAS_API_KEY",
        "TOGETHER_API_KEY",
    ];

    /// Restores every touched environment variable when dropped.
    pub struct EnvGuard {
        previous: Vec<(String, Option<String>)>,
    }

    impl EnvGuard {
        /// Set `key` to `value` for the lifetime of the guard.
        pub fn set(key: &str, value: &str) -> Self {
            let previous = std::env::var(key).ok();
            std::env::set_var(key, value);
            EnvGuard {
                previous: vec![(key.to_string(), previous)],
            }
        }

        /// Remove `key` for the lifetime of the guard.
        pub fn remove(key: &str) -> Self {
            let previous = std::env::var(key).ok();
            std::env::remove_var(key);
            EnvGuard {
                previous: vec![(key.to_string(), previous)],
            }
        }

        /// Clear every provider API-key variable so a test never depends on
        /// (or leaks into) the ambient developer environment.
        pub fn clear_all() -> Self {
            let mut previous = Vec::with_capacity(TEST_ENV_VARS.len());
            for key in TEST_ENV_VARS {
                previous.push(((*key).to_string(), std::env::var(key).ok()));
                std::env::remove_var(key);
            }
            EnvGuard { previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in &self.previous {
                match value {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

#[cfg(test)]
mod crate_tests {
    use super::*;
    use crate::test_support::{env_lock, env_lock_async, EnvGuard};
    use porcupine_core::Config;

    #[test]
    fn contract_version_is_forwarded() {
        assert_eq!(CONTRACT_VERSION, porcupine_core::CONTRACT_VERSION);
        assert_eq!(CONTRACT_VERSION, "1.0.0");
    }

    #[test]
    fn keychain_service_constant_matches_contract() {
        assert_eq!(KEYCHAIN_SERVICE, "porcupine-rs");
    }

    #[test]
    fn keychain_supported_reflects_feature_flag() {
        assert_eq!(keychain_supported(), cfg!(feature = "keychain"));
    }

    #[test]
    fn default_auth_path_is_under_the_resolved_home() {
        let _guard = env_lock();
        let _home = EnvGuard::set("PORCUPINE_RS_HOME", "/tmp/porcupine-test-home");
        let expected = Config::resolve_home_dir().join("auth.json");
        assert_eq!(default_auth_path(), expected);
        assert!(default_auth_path().starts_with("/tmp/porcupine-test-home"));
    }

    #[tokio::test]
    async fn end_to_end_login_then_resolve() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let _env = EnvGuard::remove("ANTHROPIC_API_KEY");
        let dir = tempfile::tempdir().expect("temp dir");

        interactive_login(
            dir.path(),
            "anthropic",
            Some("sk-ant-api03-abcdefghijkl1234"),
        )
        .await
        .expect("login");

        let resolver = CredentialResolver::new(dir.path());
        let cred = resolver.resolve("anthropic").await.expect("resolved");
        assert_eq!(cred.source, CredentialSource::FileStore);
        assert_eq!(cred.redacted(), "sk-a…1234");

        // An override on top of the same store wins.
        let resolver = resolver.with_override("anthropic", "sk-ant-api03-zzzzzzzzzzzz9999");
        let cred = resolver.resolve("anthropic").await.expect("resolved");
        assert_eq!(cred.source, CredentialSource::RuntimeOverride);
        assert_eq!(cred.value, "sk-ant-api03-zzzzzzzzzzzz9999");
    }

    #[tokio::test]
    async fn end_to_end_logout_falls_back_to_environment() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let _env = EnvGuard::set("OPENAI_API_KEY", "sk-env-openai-000000000000");
        let dir = tempfile::tempdir().expect("temp dir");

        interactive_login(dir.path(), "openai", Some("sk-file-openai-111111111111"))
            .await
            .expect("login");

        let resolver = CredentialResolver::new(dir.path());
        assert_eq!(
            resolver.resolve("openai").await.expect("resolved").source,
            CredentialSource::FileStore
        );

        interactive_logout(dir.path(), "openai")
            .await
            .expect("logout");
        let cred = resolver.resolve("openai").await.expect("env fallback");
        assert_eq!(cred.source, CredentialSource::Environment);
        assert_eq!(cred.value, "sk-env-openai-000000000000");
    }
}
