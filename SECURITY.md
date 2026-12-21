# Security Policy

## Supported Versions

| Version | Supported |
| --- | --- |
| `0.2.x` (native Rust) | Yes |
| `0.1.x` (legacy TS on `legacy-ts`) | No (security fixes target `0.2.x`) |

## Reporting a Vulnerability

Please **do not** report security vulnerabilities through public GitHub issues or pull requests.

Instead, report privately using **GitHub Security Advisories**:

- https://github.com/Abd0r/porcupineai/security/advisories/new

Please include:
- A clear description of the vulnerability and potential impact
- Steps to reproduce or a minimal proof of concept
- Affected version (`porcupine --version`), OS, and mode (`Ask`, `Normal`, `Auto`)

You should receive an initial acknowledgment within **72 hours**. Once verified, we will work on a fix and coordinate disclosure before publishing a patched release.

## Scope Highlights

We especially appreciate reports covering:
- OS sandbox escapes (macOS Seatbelt / Linux `bwrap`)
- Shell AST policy bypasses or `Auto` gate fail-open bugs
- Credential, API key, or OAuth token leakage in logs, transcripts, or bridges
- MCP permission/allowlist bypasses or unauthorized remote HTTP/Discord execution
