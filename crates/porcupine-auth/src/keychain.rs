//! OS keychain access, compiled in with the `keychain` cargo feature.
//!
//! Service name is always `"porcupine-rs"`, account is the provider id. Every
//! failure path degrades gracefully: the resolver simply falls through to the
//! environment, and callers never see an error from a missing/locked keychain.

/// Keychain service identifier shared by every entry.
pub const KEYCHAIN_SERVICE: &str = "porcupine-rs";

/// Outcome of a keychain probe, mostly useful for diagnostics/tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeychainStatus {
    /// Feature compiled in and an entry was found.
    Available,
    /// Feature compiled in but nothing stored for that provider.
    NotFound,
    /// Feature compiled out, or the platform keychain is unusable.
    Unavailable(String),
}

/// True when this build can talk to an OS keychain at all.
pub const fn feature_enabled() -> bool {
    cfg!(feature = "keychain")
}

/// Read a keychain entry. Returns `None` for "not found" and for any platform
/// error (locked keychain, no session, unsupported platform, …).
#[cfg(feature = "keychain")]
pub fn get(provider: &str) -> Option<String> {
    let entry = keyring::Entry::new(KEYCHAIN_SERVICE, provider).ok()?;
    match entry.get_password() {
        Ok(secret) if !secret.trim().is_empty() => Some(secret),
        _ => None,
    }
}

/// Feature compiled out: always absent.
#[cfg(not(feature = "keychain"))]
pub fn get(_provider: &str) -> Option<String> {
    None
}

/// Store a keychain entry. Best-effort: returns the platform error message on
/// failure so a caller can warn without failing the login.
#[cfg(feature = "keychain")]
pub fn set(provider: &str, secret: &str) -> Result<(), String> {
    let entry = keyring::Entry::new(KEYCHAIN_SERVICE, provider).map_err(|e| e.to_string())?;
    entry.set_password(secret).map_err(|e| e.to_string())
}

/// Feature compiled out: no-op failure.
#[cfg(not(feature = "keychain"))]
pub fn set(_provider: &str, _secret: &str) -> Result<(), String> {
    Err("keychain support is not compiled in (enable the `keychain` feature)".to_string())
}

/// Delete a keychain entry. Best-effort.
#[cfg(feature = "keychain")]
pub fn delete(provider: &str) -> Result<(), String> {
    let entry = keyring::Entry::new(KEYCHAIN_SERVICE, provider).map_err(|e| e.to_string())?;
    entry.delete_credential().map_err(|e| e.to_string())
}

/// Feature compiled out: no-op failure.
#[cfg(not(feature = "keychain"))]
pub fn delete(_provider: &str) -> Result<(), String> {
    Err("keychain support is not compiled in (enable the `keychain` feature)".to_string())
}

/// Probe a provider entry without unwrapping the keychain (diagnostics only).
pub fn status(provider: &str) -> KeychainStatus {
    if !feature_enabled() {
        return KeychainStatus::Unavailable("`keychain` feature not enabled".to_string());
    }
    match get(provider) {
        Some(_) => KeychainStatus::Available,
        None => KeychainStatus::NotFound,
    }
}

#[cfg(all(test, feature = "keychain"))]
mod tests {
    use super::*;

    #[test]
    fn service_name_matches_contract() {
        assert_eq!(KEYCHAIN_SERVICE, "porcupine-rs");
    }

    #[test]
    fn probe_never_panics_when_keychain_is_unusable() {
        // On CI (or a locked keychain) this returns None; it must never panic.
        let _ = get("porcupine-rs-test-provider-does-not-exist");
        let status = status("porcupine-rs-test-provider-does-not-exist");
        assert!(matches!(
            status,
            KeychainStatus::NotFound | KeychainStatus::Unavailable(_) | KeychainStatus::Available
        ));
    }
}

#[cfg(all(test, not(feature = "keychain")))]
mod tests_disabled {
    use super::*;

    #[test]
    fn feature_disabled_degrades_to_none() {
        assert!(!feature_enabled());
        assert_eq!(get("anthropic"), None);
        assert!(set("anthropic", "sk-ant-api03-abcdefghijkl1234").is_err());
        assert_eq!(
            status("anthropic"),
            KeychainStatus::Unavailable("`keychain` feature not enabled".to_string())
        );
    }
}
