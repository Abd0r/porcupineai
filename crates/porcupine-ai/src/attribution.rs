//! Provider attribution / routing headers.
//!
//! OpenCode (`opencode`, `opencode-go`, or any endpoint hosted on
//! `opencode.ai`) REQUIRES the `x-opencode-session` and `x-opencode-client`
//! headers on every request. A missing header is a hard bug: the gateway
//! rejects/misroutes anonymous traffic. The session header must never be
//! empty, so we fall back to a stable runtime-generated session id.

/// Value sent in `x-opencode-client`.
pub const OPENCODE_CLIENT: &str = "porcupine";
/// Session attribution header.
pub const OPENCODE_SESSION_HEADER: &str = "x-opencode-session";
/// Client attribution header.
pub const OPENCODE_CLIENT_HEADER: &str = "x-opencode-client";

/// True when the provider id itself is an OpenCode gateway provider.
pub fn is_opencode_provider(provider: &str) -> bool {
    let p = provider.trim().to_ascii_lowercase();
    p == "opencode" || p == "opencode-go"
}

/// True when the URL host belongs to OpenCode (`opencode.ai` and subdomains).
pub fn is_opencode_host(base_url: &str) -> bool {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return false;
    }
    let host = extract_host(trimmed);
    let host = host.to_ascii_lowercase();
    let host_only = host.split(':').next().unwrap_or(&host);
    host_only == "opencode.ai" || host_only.ends_with(".opencode.ai")
}

/// Extract the host from an absolute URL, tolerating inputs without a scheme.
pub fn extract_host(url: &str) -> String {
    let s = url.trim();
    if s.is_empty() {
        return String::new();
    }
    let without_scheme = match s.find("://") {
        Some(idx) => &s[idx + 3..],
        None => s,
    };
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(without_scheme);
    // Strip userinfo.
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    host_port.to_string()
}

/// True when attribution headers must be attached.
pub fn requires_attribution(provider: &str, base_url: &str) -> bool {
    is_opencode_provider(provider) || is_opencode_host(base_url)
}

/// Build the attribution headers for a request.
///
/// `request_session_id` is the caller-supplied session (takes precedence);
/// `fallback_session_id` is the stable runtime id. The resolved session value
/// is never empty: if both are blank we fall back to a project-default tag.
pub fn attribution_headers(
    provider: &str,
    base_url: &str,
    request_session_id: Option<&str>,
    fallback_session_id: &str,
) -> Vec<(String, String)> {
    if !requires_attribution(provider, base_url) {
        return Vec::new();
    }
    let session = resolve_session(request_session_id, fallback_session_id);
    vec![
        (OPENCODE_SESSION_HEADER.to_string(), session),
        (
            OPENCODE_CLIENT_HEADER.to_string(),
            OPENCODE_CLIENT.to_string(),
        ),
    ]
}

/// Resolve the non-empty session id used for attribution.
pub fn resolve_session(request_session_id: Option<&str>, fallback_session_id: &str) -> String {
    if let Some(s) = request_session_id {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let fb = fallback_session_id.trim();
    if !fb.is_empty() {
        return fb.to_string();
    }
    // Last-resort: never emit an empty attribution header.
    format!("porcupine-{}", uuid::Uuid::new_v4())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn opencode_go_provider_always_attributed() {
        let h = attribution_headers(
            "opencode-go",
            "https://opencode.ai/zen/go/v1",
            Some("sess-123"),
            "runtime-uuid",
        );
        assert_eq!(find(&h, "x-opencode-session"), Some("sess-123"));
        assert_eq!(find(&h, "x-opencode-client"), Some("porcupine"));
    }

    #[test]
    fn opencode_provider_attributed() {
        let h = attribution_headers("opencode", "https://opencode.ai/zen/v1", Some("s1"), "fb");
        assert_eq!(find(&h, "x-opencode-session"), Some("s1"));
        assert_eq!(find(&h, "x-opencode-client"), Some("porcupine"));
    }

    #[test]
    fn opencode_host_attributed_even_for_other_providers() {
        let h = attribution_headers(
            "anthropic",
            "https://opencode.ai/zen/go",
            None,
            "runtime-uuid",
        );
        assert_eq!(find(&h, "x-opencode-session"), Some("runtime-uuid"));
        assert_eq!(find(&h, "x-opencode-client"), Some("porcupine"));

        // subdomain too
        let h = attribution_headers("custom", "https://zen.opencode.ai/v1", None, "rt");
        assert_eq!(find(&h, "x-opencode-session"), Some("rt"));
    }

    #[test]
    fn other_providers_get_no_attribution() {
        for (prov, url) in [
            ("anthropic", "https://api.anthropic.com"),
            ("openai", "https://api.openai.com/v1"),
            ("google", "https://generativelanguage.googleapis.com/v1beta"),
            ("deepseek", "https://api.deepseek.com/v1"),
            ("openrouter", "https://openrouter.ai/api/v1"),
            // looks similar but is not opencode.ai
            ("evil", "https://notopencode.ai/v1"),
            ("evil", "https://opencode.ai.evil.example/v1"),
        ] {
            let h = attribution_headers(prov, url, Some("s"), "fb");
            assert!(h.is_empty(), "{prov} {url} -> {h:?}");
        }
    }

    #[test]
    fn session_fallback_is_never_empty() {
        let h = attribution_headers(
            "opencode-go",
            "https://opencode.ai/zen/go",
            None,
            "runtime-uuid",
        );
        assert_eq!(find(&h, "x-opencode-session"), Some("runtime-uuid"));

        // Empty/whitespace request session falls back to the runtime id.
        let h = attribution_headers(
            "opencode-go",
            "https://opencode.ai/zen/go",
            Some("   "),
            "runtime-uuid",
        );
        assert_eq!(find(&h, "x-opencode-session"), Some("runtime-uuid"));

        // Both empty -> generated non-empty value.
        let h = attribution_headers("opencode-go", "https://opencode.ai/zen/go", None, "");
        let v = find(&h, "x-opencode-session").unwrap();
        assert!(!v.trim().is_empty(), "session header must never be empty");
        assert!(v.starts_with("porcupine-"), "{v}");
    }

    #[test]
    fn request_session_beats_runtime_session() {
        let h = attribution_headers(
            "opencode-go",
            "https://opencode.ai/zen/go",
            Some("live"),
            "runtime",
        );
        assert_eq!(find(&h, "x-opencode-session"), Some("live"));
    }

    #[test]
    fn host_extraction() {
        assert_eq!(extract_host("https://opencode.ai/zen/go"), "opencode.ai");
        assert_eq!(
            extract_host("https://user:pw@opencode.ai:8443/x"),
            "opencode.ai:8443"
        );
        assert_eq!(extract_host("opencode.ai/zen"), "opencode.ai");
        assert_eq!(extract_host("http://localhost:1234/v1"), "localhost:1234");
        assert_eq!(extract_host(""), "");
    }

    #[test]
    fn host_matching_is_strict() {
        assert!(is_opencode_host("https://opencode.ai/zen"));
        assert!(is_opencode_host("https://api.opencode.ai/zen"));
        assert!(!is_opencode_host("https://opencode.ai.evil.com/zen"));
        assert!(!is_opencode_host("https://notopencode.ai/zen"));
        assert!(!is_opencode_host(""));
    }

    #[test]
    fn provider_matching_case_insensitive() {
        assert!(is_opencode_provider("OpenCode-Go"));
        assert!(is_opencode_provider(" opencode "));
        assert!(!is_opencode_provider("opencode-go2"));
        assert!(!is_opencode_provider("anthropic"));
    }
}
