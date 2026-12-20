//! Native LSP client: JSON-RPC 2.0 over stdio with `Content-Length` framing.
//!
//! The client speaks the Language Server Protocol directly (no external LSP
//! library): it spawns a language server per `(workspace root, language)` pair,
//! runs the `initialize`/`initialized` handshake, keeps documents in sync with
//! `textDocument/didOpen`/`didChange` (full text) and exposes diagnostics,
//! definition, references and hover to the tools in this crate.
//!
//! Language servers are optional: when a server binary is not installed the
//! manager records a `not installed` status and every public API degrades to
//! an empty result instead of an error. Nothing here panics or hangs: all
//! waits are bounded by `LspConfig::diagnostic_timeout_ms`.

use crate::util::{object_schema, opt_bool, opt_nonempty, opt_u64, req_str};
use async_trait::async_trait;
use porcupine_core::{
    LspConfig, PorcupineError, Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{oneshot, Mutex, Notify};

/// Maximum number of diagnostic lines rendered by [`format_diagnostics_block`].
const MAX_DIAGNOSTIC_LINES: usize = 20;
/// Upper bound for the `initialize` handshake.
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound for an ordinary request (definition/references/hover).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Best-effort bound for the `shutdown` handshake.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(300);
/// Maximum accepted JSON-RPC message size (guards against a runaway server).
const MAX_MESSAGE_BYTES: usize = 32 * 1024 * 1024;

const DISABLED_MSG: &str = "LSP is disabled (settings.json lsp.enabled=false)";

// ---------------------------------------------------------------------------
// Public data types
// ---------------------------------------------------------------------------

/// Severity of a diagnostic, mapped from LSP `DiagnosticSeverity` (1..=4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LspSeverity {
    Error,
    Warning,
    Info,
    Hint,
}

impl LspSeverity {
    fn from_lsp(value: Option<i64>) -> Self {
        match value {
            Some(1) => LspSeverity::Error,
            Some(2) => LspSeverity::Warning,
            Some(3) => LspSeverity::Info,
            _ => LspSeverity::Hint,
        }
    }

    /// Lower-case label used in the rendered diagnostics block.
    pub fn label(&self) -> &'static str {
        match self {
            LspSeverity::Error => "error",
            LspSeverity::Warning => "warning",
            LspSeverity::Info => "info",
            LspSeverity::Hint => "hint",
        }
    }
}

/// One diagnostic reported by a language server (1-based line/column).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspDiagnostic {
    /// Display path of the file the diagnostic belongs to.
    pub file: String,
    /// 1-based line.
    pub line: u32,
    /// 1-based column.
    pub column: u32,
    pub severity: LspSeverity,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// A resolved source location (1-based line/column).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspLocation {
    pub file: String,
    pub line: u32,
    pub column: u32,
}

impl LspLocation {
    /// `path:line:column` rendering.
    pub fn display(&self) -> String {
        format!("{}:{}:{}", self.file, self.line, self.column)
    }
}

/// Status of one language server, as reported by [`LspManager::statuses`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspServerStatus {
    pub language: String,
    pub root: String,
    pub server: String,
    pub running: bool,
    pub detail: String,
}

// ---------------------------------------------------------------------------
// URI helpers
// ---------------------------------------------------------------------------

/// Characters percent-encoded when building a `file://` URI.
const PATH_ENCODE_SET: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'<')
    .add(b'>')
    .add(b'`')
    .add(b'#')
    .add(b'?')
    .add(b'{')
    .add(b'}')
    .add(b'%')
    .add(b'\\');

/// Absolute path -> `file://` URI.
fn path_to_uri(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let encoded = percent_encoding::utf8_percent_encode(&raw, PATH_ENCODE_SET).to_string();
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

/// `file://` URI -> absolute path (best effort; returns the input on failure).
fn uri_to_path(uri: &str) -> PathBuf {
    let rest = uri.strip_prefix("file://").unwrap_or(uri);
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    match percent_encoding::percent_decode_str(rest).decode_utf8() {
        Ok(decoded) => PathBuf::from(decoded.to_string()),
        Err(_) => PathBuf::from(rest),
    }
}

/// Display form for a file path: relative to the workspace root when possible.
fn display_file(root: &Path, path: &Path) -> String {
    let root = crate::util::normalize_lexical(root);
    let path = crate::util::normalize_lexical(path);
    match path.strip_prefix(&root) {
        Ok(rel) if !rel.as_os_str().is_empty() => rel.to_string_lossy().replace('\\', "/"),
        _ => path.to_string_lossy().replace('\\', "/"),
    }
}

// ---------------------------------------------------------------------------
// Language detection + server command resolution
// ---------------------------------------------------------------------------

/// Map a file extension to the language key used by `LspConfig::servers`.
pub fn language_for_path(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_string_lossy().to_ascii_lowercase();
    match ext.as_str() {
        "rs" => Some("rs"),
        "tsx" => Some("tsx"),
        "jsx" => Some("jsx"),
        "ts" | "mts" | "cts" => Some("ts"),
        "js" | "mjs" | "cjs" => Some("js"),
        "py" | "pyi" => Some("py"),
        "go" => Some("go"),
        "c" | "h" => Some("c"),
        "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => Some("cpp"),
        _ => None,
    }
}

/// Built-in server command for a language key.
fn default_server_for(language: &str) -> &'static [&'static str] {
    match language {
        "rs" => &["rust-analyzer"],
        "ts" | "tsx" | "js" | "jsx" => &["typescript-language-server", "--stdio"],
        "py" => &["pyright-langserver", "--stdio"],
        "go" => &["gopls"],
        "c" | "cpp" => &["clangd"],
        _ => &[],
    }
}

/// Every language key the built-in defaults know about.
const BUILTIN_LANGUAGES: &[&str] = &["rs", "ts", "tsx", "js", "jsx", "py", "go", "c", "cpp"];

/// Resolve `program` to an executable path: absolute paths must exist, bare
/// names are looked up on `PATH`. Returns `None` when the binary is missing.
fn resolve_binary(program: &str) -> Option<PathBuf> {
    if program.is_empty() {
        return None;
    }
    let candidate = Path::new(program);
    if candidate.is_absolute() {
        return if is_executable(candidate) {
            Some(candidate.to_path_buf())
        } else {
            None
        };
    }
    // Explicit relative path (contains a separator) -> resolve against cwd.
    if program.contains('/') || program.contains('\\') {
        let rel = std::env::current_dir().ok()?.join(candidate);
        return if is_executable(&rel) { Some(rel) } else { None };
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(program);
        if is_executable(&full) {
            return Some(full);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// A resolved server command: `argv[0]` replaced by its absolute path.
#[derive(Debug, Clone)]
struct ResolvedServer {
    program: String,
    argv: Vec<String>,
}

/// Raw (unresolved) argv for `language`, honouring `cfg.servers`.
fn configured_argv(cfg: &LspConfig, language: &str) -> Vec<String> {
    match cfg.servers.get(language) {
        Some(custom) if !custom.is_empty() => custom.clone(),
        _ => default_server_for(language)
            .iter()
            .map(|s| s.to_string())
            .collect(),
    }
}

/// Resolve the server command for `language`, honouring `cfg.servers`.
fn resolve_server_command(
    cfg: &LspConfig,
    language: &str,
) -> std::result::Result<ResolvedServer, String> {
    let argv = configured_argv(cfg, language);
    let Some(program) = argv.first().cloned() else {
        return Err(format!(
            "no LSP server configured for language `{language}`"
        ));
    };
    match resolve_binary(&program) {
        Some(resolved) => {
            let mut full = argv.clone();
            full[0] = resolved.to_string_lossy().to_string();
            Ok(ResolvedServer {
                program,
                argv: full,
            })
        }
        None => Err("not installed".to_string()),
    }
}

// ---------------------------------------------------------------------------
// JSON-RPC transport
// ---------------------------------------------------------------------------

type Pending = HashMap<i64, oneshot::Sender<std::result::Result<serde_json::Value, String>>>;

/// Diagnostics for one document URI.
#[derive(Debug, Clone, Default)]
struct UriDiagnostics {
    version: Option<i64>,
    items: Vec<LspDiagnostic>,
}

/// Parse `Content-Length: N` out of a header block.
fn header_content_length(headers: &str) -> Option<usize> {
    for line in headers.split('\n') {
        let line = line.trim();
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            return value.trim().parse::<usize>().ok();
        }
    }
    None
}

/// Read one framed JSON-RPC message. `Ok(None)` on clean EOF.
async fn read_message(
    stdout: &mut BufReader<ChildStdout>,
) -> std::result::Result<Option<serde_json::Value>, String> {
    let mut content_length: Option<usize> = None;
    let mut header_bytes = 0usize;
    loop {
        let mut line = String::new();
        let read = stdout
            .read_line(&mut line)
            .await
            .map_err(|e| format!("read header: {e}"))?;
        if read == 0 {
            if header_bytes == 0 && content_length.is_none() {
                return Ok(None);
            }
            return Err("language server closed the connection mid-header".to_string());
        }
        header_bytes += read;
        if header_bytes > 64 * 1024 {
            return Err("language server sent an oversized header block".to_string());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if content_length.is_none() {
            content_length = header_content_length(trimmed);
        }
    }
    let Some(length) = content_length else {
        return Err("language server sent headers without Content-Length".to_string());
    };
    if length > MAX_MESSAGE_BYTES {
        return Err(format!("language server message too large: {length} bytes"));
    }
    let mut buf = vec![0u8; length];
    stdout
        .read_exact(&mut buf)
        .await
        .map_err(|e| format!("read body: {e}"))?;
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|e| format!("invalid JSON from language server: {e}"))
}

/// Dispatch one inbound JSON-RPC frame (response or notification).
///
/// Returns the response for `request_id` when this frame is that response.
fn handle_frame(
    frame: serde_json::Value,
    pending: &mut Pending,
    diagnostics: &mut HashMap<String, UriDiagnostics>,
    notify: &Notify,
    request_id: i64,
) -> Option<std::result::Result<serde_json::Value, String>> {
    let method = frame.get("method").and_then(|v| v.as_str());
    // Response to one of our requests?
    if let Some(id) = frame.get("id").and_then(|v| v.as_i64()) {
        if method.is_none() {
            let outcome = match frame.get("error") {
                Some(err) if !err.is_null() => Err(err
                    .get("message")
                    .and_then(|m| m.as_str())
                    .map(|m| m.to_string())
                    .unwrap_or_else(|| err.to_string())),
                _ => Ok(frame
                    .get("result")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null)),
            };
            pending.remove(&id);
            if id == request_id {
                return Some(outcome);
            }
            // A stale response (e.g. one that arrived after a timeout): drop it.
            return None;
        }
        // Server-to-client requests (`workspace/configuration`, ...) are left
        // unanswered; servers fall back to their defaults. The read loop never
        // blocks on a client reply, so these cannot deadlock us.
        return None;
    }
    if method != Some("textDocument/publishDiagnostics") {
        return None;
    }
    let params = frame.get("params")?;
    let uri = params.get("uri").and_then(|v| v.as_str())?;
    let version = params.get("version").and_then(|v| v.as_i64());
    let mut items = Vec::new();
    if let Some(list) = params.get("diagnostics").and_then(|v| v.as_array()) {
        for raw in list {
            let Some(range) = raw.get("range") else {
                continue;
            };
            let Some((line, column)) = range_start(range) else {
                continue;
            };
            let message = raw
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let severity = LspSeverity::from_lsp(raw.get("severity").and_then(|v| v.as_i64()));
            let source = raw
                .get("source")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            items.push(LspDiagnostic {
                // Filled in by the manager, which knows the display path.
                file: String::new(),
                line,
                column,
                severity,
                message,
                source,
            });
        }
    }
    diagnostics.insert(uri.to_string(), UriDiagnostics { version, items });
    notify.notify_waiters();
    None
}

/// Extract the 1-based (line, column) start of an LSP range.
fn range_start(range: &serde_json::Value) -> Option<(u32, u32)> {
    let start = range.get("start")?;
    let line = start.get("line").and_then(|v| v.as_u64()).unwrap_or(0) as u32 + 1;
    let column = start.get("character").and_then(|v| v.as_u64()).unwrap_or(0) as u32 + 1;
    Some((line, column))
}

/// One running language server for a `(root, language)` pair.
pub struct LspClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
    pending: Pending,
    diagnostics: HashMap<String, UriDiagnostics>,
    notify: Notify,
    /// Document versions per URI; `None` = not opened yet.
    versions: HashMap<String, i64>,
    /// Fingerprint of the last text sent per document URI.
    sent: HashMap<String, String>,
    root: PathBuf,
    language: String,
    /// Bounded tail of the server's stderr, for status details.
    stderr_tail: Arc<std::sync::Mutex<String>>,
}

impl std::fmt::Debug for LspClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LspClient")
            .field("root", &self.root)
            .field("language", &self.language)
            .field("open_documents", &self.versions.len())
            .finish()
    }
}

impl LspClient {
    /// Spawn `server` in `root` and complete the initialize handshake.
    pub async fn start(
        root: &Path,
        language: &str,
        server: &[String],
    ) -> std::result::Result<Self, String> {
        let Some((program, args)) = server.split_first() else {
            return Err("empty LSP server command".to_string());
        };
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn `{program}`: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "language server stdin unavailable".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "language server stdout unavailable".to_string())?;
        let stderr_tail = Arc::new(std::sync::Mutex::new(String::new()));
        if let Some(mut stderr) = child.stderr.take() {
            let sink = Arc::clone(&stderr_tail);
            tokio::spawn(async move {
                let mut reader = BufReader::new(&mut stderr);
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut guard) = sink.lock() {
                        guard.push_str(&line);
                        let len = guard.len();
                        if len > 2048 {
                            let tail = guard[len - 2048..].to_string();
                            *guard = tail;
                        }
                    }
                    line.clear();
                }
            });
        }
        let client = Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
            pending: HashMap::new(),
            diagnostics: HashMap::new(),
            notify: Notify::new(),
            versions: HashMap::new(),
            sent: HashMap::new(),
            root: root.to_path_buf(),
            language: language.to_string(),
            stderr_tail,
        };
        let mut client = client;
        client.initialize().await?;
        Ok(client)
    }

    /// Root URI of the workspace.
    fn root_uri(&self) -> String {
        path_to_uri(&self.root)
    }

    /// Frame and write one JSON-RPC message.
    async fn write_message(&mut self, msg: &serde_json::Value) -> std::result::Result<(), String> {
        let body = serde_json::to_vec(msg).map_err(|e| format!("serialize: {e}"))?;
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        let mut buf = Vec::with_capacity(header.len() + body.len());
        buf.extend_from_slice(header.as_bytes());
        buf.extend_from_slice(&body);
        self.stdin
            .write_all(&buf)
            .await
            .map_err(|e| format!("write: {e}"))
    }

    async fn send_notification(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> std::result::Result<(), String> {
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.write_message(&msg).await
    }

    /// Read frames (servicing notifications) until the response for `id`
    /// arrives. Returns `None` when the server closes the connection first.
    async fn read_until_response(
        &mut self,
        id: i64,
    ) -> Option<std::result::Result<serde_json::Value, String>> {
        loop {
            let frame = read_message(&mut self.stdout).await;
            let frame = match frame {
                Ok(Some(frame)) => frame,
                Ok(None) => return None,
                Err(e) => return Some(Err(e)),
            };
            if let Some(outcome) = handle_frame(
                frame,
                &mut self.pending,
                &mut self.diagnostics,
                &self.notify,
                id,
            ) {
                return Some(outcome);
            }
        }
    }

    /// Send a request and wait (bounded by `timeout`) for its response.
    async fn request(
        &mut self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> std::result::Result<serde_json::Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let (tx, _rx) = oneshot::channel();
        self.pending.insert(id, tx);
        if let Err(e) = self.write_message(&msg).await {
            self.pending.remove(&id);
            return Err(e);
        }
        match tokio::time::timeout(timeout, self.read_until_response(id)).await {
            Ok(Some(outcome)) => outcome,
            Ok(None) => Err("language server exited before responding".to_string()),
            Err(_) => {
                self.pending.remove(&id);
                Err(format!("timed out waiting for `{method}` response"))
            }
        }
    }

    /// `initialize` request + `initialized` notification.
    async fn initialize(&mut self) -> std::result::Result<(), String> {
        let params = serde_json::json!({
            "processId": serde_json::Value::Null,
            "clientInfo": { "name": "porcupine-rs", "version": crate::VERSION },
            "rootUri": self.root_uri(),
            "rootPath": self.root.to_string_lossy(),
            "workspaceFolders": [{
                "uri": self.root_uri(),
                "name": self
                    .root
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "workspace".to_string()),
            }],
            "capabilities": {
                "workspace": { "workspaceFolders": true },
                "textDocument": {
                    "synchronization": { "didSave": true, "dynamicRegistration": false },
                    "publishDiagnostics": { "relatedInformation": false },
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                    "definition": { "linkSupport": true },
                    "references": {},
                },
            },
        });
        self.request("initialize", params, INITIALIZE_TIMEOUT)
            .await?;
        self.send_notification("initialized", serde_json::json!({}))
            .await?;
        Ok(())
    }

    /// Send `textDocument/didOpen` (first touch) or `textDocument/didChange`.
    /// Returns the version written for the document.
    async fn sync_document(
        &mut self,
        path: &Path,
        content: &str,
    ) -> std::result::Result<i64, String> {
        let uri = path_to_uri(path);
        let previous = self.versions.get(&uri).copied();
        let version = previous.unwrap_or(0) + 1;
        self.versions.insert(uri.clone(), version);
        self.sent.insert(uri.clone(), content.to_string());
        let language = self.language.clone();
        if previous.is_none() {
            self.send_notification(
                "textDocument/didOpen",
                serde_json::json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": language,
                        "version": version,
                        "text": content,
                    }
                }),
            )
            .await?;
        } else {
            self.send_notification(
                "textDocument/didChange",
                serde_json::json!({
                    "textDocument": { "uri": uri, "version": version },
                    "contentChanges": [{ "text": content }],
                }),
            )
            .await?;
        }
        Ok(version)
    }

    /// True when the server must be re-synced for `content`.
    fn needs_resync(&self, uri: &str, content: &str) -> bool {
        match self.sent.get(uri) {
            Some(sent) => sent != content,
            None => true,
        }
    }

    /// LSP position for a 1-based (line, column).
    fn position(line: u32, column: u32) -> serde_json::Value {
        serde_json::json!({
            "line": line.saturating_sub(1),
            "character": column.saturating_sub(1),
        })
    }

    /// Map a plain `Location` payload to a public location.
    fn map_location(&self, value: &serde_json::Value) -> Option<LspLocation> {
        let uri = value.get("uri").and_then(|v| v.as_str())?;
        let range = value.get("range")?;
        let (line, column) = range_start(range)?;
        let path = uri_to_path(uri);
        Some(LspLocation {
            file: display_file(&self.root, &path),
            line,
            column,
        })
    }

    /// Collect diagnostics for one URI, waiting at most `timeout`.
    ///
    /// Diagnostics notifications arrive asynchronously; every frame read while
    /// waiting is dispatched (so unrelated notifications are buffered, not
    /// lost). When the budget runs out, whatever is cached for the URI is
    /// returned.
    async fn collect_diagnostics(
        &mut self,
        uri: &str,
        version: i64,
        timeout: Duration,
    ) -> Vec<LspDiagnostic> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(entry) = self.diagnostics.get(uri) {
                let fresh = match entry.version {
                    Some(v) => v >= version,
                    None => true,
                };
                if fresh {
                    return entry.items.clone();
                }
            }
            let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now())
            else {
                break;
            };
            // Register interest before reading so a notification that lands
            // while we wait is never missed.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let frame = tokio::select! {
                biased;
                _ = &mut notified => continue,
                res = tokio::time::timeout(remaining, read_message(&mut self.stdout)) => match res {
                    // EOF, transport error or timeout: stop waiting.
                    Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(frame)) => frame,
                },
            };
            let Some(frame) = frame else { break };
            // Requests whose response we are not waiting for are dropped:
            // `request_id` -1 never matches a real id (ids start at 1).
            let _ = handle_frame(
                frame,
                &mut self.pending,
                &mut self.diagnostics,
                &self.notify,
                -1,
            );
        }
        self.cached_diagnostics(uri)
    }

    fn cached_diagnostics(&self, uri: &str) -> Vec<LspDiagnostic> {
        self.diagnostics
            .get(uri)
            .map(|e| e.items.clone())
            .unwrap_or_default()
    }

    /// Best-effort `shutdown` + `exit`, then kill the child.
    pub async fn close(mut self) {
        let id = self.next_id;
        self.next_id += 1;
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "shutdown",
            "params": serde_json::Value::Null,
        });
        let (tx, rx) = oneshot::channel();
        self.pending.insert(id, tx);
        if self.write_message(&msg).await.is_ok() {
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, async {
                let _ = self.read_until_response(id).await;
            })
            .await;
        }
        drop(rx);
        self.send_notification("exit", serde_json::Value::Null)
            .await
            .ok();
        // Give the server a moment to exit on its own, then kill it.
        if tokio::time::timeout(SHUTDOWN_TIMEOUT, self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.start_kill();
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, self.child.wait()).await;
        }
    }

    /// Whether the server process is still alive.
    pub fn child_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Last stderr lines captured from the server.
    pub fn stderr_tail(&self) -> String {
        self.stderr_tail
            .lock()
            .map(|g| g.trim().to_string())
            .unwrap_or_default()
    }
}

/// Map a `Location | Location[] | LocationLink[]` payload to locations.
fn map_locations(raw: &serde_json::Value, client: &LspClient) -> Vec<LspLocation> {
    let mut out = Vec::new();
    match raw {
        serde_json::Value::Array(items) => {
            for item in items {
                if let Some(loc) = map_one_location(item, client) {
                    out.push(loc);
                }
            }
        }
        serde_json::Value::Object(_) => {
            if let Some(loc) = map_one_location(raw, client) {
                out.push(loc);
            }
        }
        _ => {}
    }
    out
}

/// One location entry: a plain `Location` or a `LocationLink`.
fn map_one_location(value: &serde_json::Value, client: &LspClient) -> Option<LspLocation> {
    if let Some(loc) = client.map_location(value) {
        return Some(loc);
    }
    let uri = value.get("targetUri").and_then(|v| v.as_str())?;
    let range = value
        .get("targetSelectionRange")
        .or_else(|| value.get("targetRange"))?;
    let (line, column) = range_start(range)?;
    let path = uri_to_path(uri);
    Some(LspLocation {
        file: display_file(&client.root, &path),
        line,
        column,
    })
}

/// Flatten a hover payload (`string | MarkupContent | MarkedString[]`).
fn flatten_hover(raw: &serde_json::Value) -> Option<String> {
    if raw.is_null() {
        return None;
    }
    let contents = raw.get("contents").unwrap_or(raw);
    let text = flatten_marked(contents)?;
    let trimmed = text.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// Flatten the `MarkedString` shapes into plain text.
fn flatten_marked(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(items) => {
            let parts: Vec<String> = items.iter().filter_map(flatten_marked).collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        }
        serde_json::Value::Object(obj) => {
            if let Some(value) = obj.get("value").and_then(|v| v.as_str()) {
                return Some(value.to_string());
            }
            obj.get("language")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Manager
// ---------------------------------------------------------------------------

/// Per-`(root, language)` client handle.
type ClientHandle = Arc<Mutex<LspClient>>;

/// Owns every language-server client, keyed by `(workspace root, language)`.
pub struct LspManager {
    cfg: LspConfig,
    clients: Mutex<HashMap<(PathBuf, String), ClientHandle>>,
    /// Resolved commands per language (`Ok(program)` / `Err(reason)`).
    commands: Mutex<HashMap<String, std::result::Result<String, String>>>,
    /// Last failure per `(root, language)` so repeated calls stay quiet.
    failures: Mutex<HashMap<(PathBuf, String), String>>,
    /// Last root seen per language, for the status listing.
    roots: Mutex<HashMap<String, PathBuf>>,
    /// Status rows (not-installed servers, failures, running states).
    statuses: Mutex<HashMap<String, LspServerStatus>>,
}

impl std::fmt::Debug for LspManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LspManager")
            .field("enabled", &self.cfg.enabled)
            .field("servers", &self.cfg.servers.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl LspManager {
    /// Build a manager from an explicit [`LspConfig`].
    pub fn new(cfg: LspConfig) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            clients: Mutex::new(HashMap::new()),
            commands: Mutex::new(HashMap::new()),
            failures: Mutex::new(HashMap::new()),
            roots: Mutex::new(HashMap::new()),
            statuses: Mutex::new(HashMap::new()),
        })
    }

    /// Build a manager from a full core config.
    pub fn from_config(cfg: &porcupine_core::Config) -> Arc<Self> {
        Self::new(cfg.lsp.clone())
    }

    /// True when the LSP client is switched on in settings.
    pub fn enabled(&self) -> bool {
        self.cfg.enabled
    }

    /// The active configuration.
    pub fn config(&self) -> &LspConfig {
        &self.cfg
    }

    /// Workspace root for `path`: the file's parent directory, canonicalized
    /// when possible (lexically normalized otherwise). Files in the same
    /// directory therefore share one language server.
    pub fn workspace_root(path: &Path) -> PathBuf {
        let start = if path.is_dir() {
            path
        } else {
            match path.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => Path::new("."),
            }
        };
        if let Ok(canonical) = std::fs::canonicalize(start) {
            return canonical;
        }
        crate::util::normalize_lexical(start)
    }

    /// Resolve (and cache) the server command for a language.
    async fn command_for(&self, language: &str) -> std::result::Result<ResolvedServer, String> {
        {
            let guard = self.commands.lock().await;
            if let Some(entry) = guard.get(language) {
                return match entry {
                    Ok(program) => {
                        let mut argv = configured_argv(&self.cfg, language);
                        if argv.is_empty() {
                            argv.push(program.clone());
                        } else {
                            argv[0] = program.clone();
                        }
                        Ok(ResolvedServer {
                            program: program.clone(),
                            argv,
                        })
                    }
                    Err(reason) => Err(reason.clone()),
                };
            }
        }
        let resolved = resolve_server_command(&self.cfg, language);
        let cache_value = match &resolved {
            Ok(server) => Ok(server.program.clone()),
            Err(reason) => Err(reason.clone()),
        };
        self.commands
            .lock()
            .await
            .insert(language.to_string(), cache_value);
        resolved
    }

    /// Record a status row for `language`.
    async fn set_status(&self, status: LspServerStatus) {
        self.statuses
            .lock()
            .await
            .insert(status.language.clone(), status);
    }

    /// Get (or lazily start) the client for `(root, language)`.
    async fn client_for(
        self: &Arc<Self>,
        root: &Path,
        language: &str,
    ) -> std::result::Result<ClientHandle, String> {
        if !self.cfg.enabled {
            return Err(DISABLED_MSG.to_string());
        }
        let key = (root.to_path_buf(), language.to_string());
        if let Some(handle) = self.clients.lock().await.get(&key).cloned() {
            return Ok(handle);
        }
        if let Some(reason) = self.failures.lock().await.get(&key).cloned() {
            return Err(reason);
        }
        let server = match self.command_for(language).await {
            Ok(server) => server,
            Err(reason) => {
                let label = self.server_label(language);
                let detail = if reason == "not installed" {
                    format!("not installed ({label})")
                } else {
                    reason.clone()
                };
                self.set_status(LspServerStatus {
                    language: language.to_string(),
                    root: root.to_string_lossy().to_string(),
                    server: label,
                    running: false,
                    detail,
                })
                .await;
                self.failures.lock().await.insert(key, reason.clone());
                return Err(reason);
            }
        };
        self.roots
            .lock()
            .await
            .entry(language.to_string())
            .or_insert_with(|| root.to_path_buf());
        // Hold the clients lock across the spawn so two concurrent callers
        // cannot start two servers for the same key.
        let mut clients = self.clients.lock().await;
        if let Some(handle) = clients.get(&key).cloned() {
            return Ok(handle);
        }
        match LspClient::start(root, language, &server.argv).await {
            Ok(client) => {
                let handle: ClientHandle = Arc::new(Mutex::new(client));
                clients.insert(key.clone(), Arc::clone(&handle));
                drop(clients);
                self.set_status(LspServerStatus {
                    language: language.to_string(),
                    root: root.to_string_lossy().to_string(),
                    server: server.program.clone(),
                    running: true,
                    detail: "running".to_string(),
                })
                .await;
                Ok(handle)
            }
            Err(reason) => {
                drop(clients);
                self.set_status(LspServerStatus {
                    language: language.to_string(),
                    root: root.to_string_lossy().to_string(),
                    server: server.program.clone(),
                    running: false,
                    detail: reason.clone(),
                })
                .await;
                self.failures
                    .lock()
                    .await
                    .insert(key, format!("language server failed to start: {reason}"));
                Err(reason)
            }
        }
    }

    /// Human label of the configured server command for `language`.
    fn server_label(&self, language: &str) -> String {
        configured_argv(&self.cfg, language)
            .first()
            .cloned()
            .unwrap_or_default()
    }

    /// Resolve the `(root, language)` pair for a file path.
    fn key_for(path: &Path) -> std::result::Result<(PathBuf, String), String> {
        let language = language_for_path(path)
            .ok_or_else(|| format!("no LSP language for {}", path.display()))?;
        Ok((Self::workspace_root(path), language.to_string()))
    }

    /// Diagnostics for `path` after syncing `content` into the server.
    ///
    /// Waits up to `LspConfig::diagnostic_timeout_ms` for the server's
    /// `textDocument/publishDiagnostics` notification. On timeout, or when no
    /// server is available, the result is empty (never an error).
    pub async fn diagnostics_for_file(
        self: &Arc<Self>,
        path: &Path,
        content: &str,
    ) -> Vec<LspDiagnostic> {
        if !self.cfg.enabled {
            return Vec::new();
        }
        let Ok((root, language)) = Self::key_for(path) else {
            return Vec::new();
        };
        let Ok(handle) = self.client_for(&root, &language).await else {
            return Vec::new();
        };
        let timeout = Duration::from_millis(self.cfg.diagnostic_timeout_ms.max(1));
        let mut client = handle.lock().await;
        let version = match client.sync_document(path, content).await {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, "lsp: didOpen/didChange failed");
                return Vec::new();
            }
        };
        let uri = path_to_uri(path);
        let mut items = client.collect_diagnostics(&uri, version, timeout).await;
        let file = display_file(&root, path);
        for item in &mut items {
            item.file = file.clone();
        }
        items
    }

    /// `textDocument/definition` at a 1-based position.
    pub async fn definition(
        self: &Arc<Self>,
        path: &Path,
        line: u32,
        column: u32,
    ) -> Result<Vec<LspLocation>> {
        let raw = self
            .request_at("textDocument/definition", path, line, column, None)
            .await?;
        let handle = self.handle_for(path).await?;
        let guard = handle.lock().await;
        Ok(map_locations(&raw, &guard))
    }

    /// `textDocument/references` at a 1-based position.
    pub async fn references(
        self: &Arc<Self>,
        path: &Path,
        line: u32,
        column: u32,
        include_declaration: bool,
    ) -> Result<Vec<LspLocation>> {
        let raw = self
            .request_at(
                "textDocument/references",
                path,
                line,
                column,
                Some(serde_json::json!({ "includeDeclaration": include_declaration })),
            )
            .await?;
        let handle = self.handle_for(path).await?;
        let guard = handle.lock().await;
        Ok(map_locations(&raw, &guard))
    }

    /// `textDocument/hover` at a 1-based position, flattened to text.
    pub async fn hover(
        self: &Arc<Self>,
        path: &Path,
        line: u32,
        column: u32,
    ) -> Result<Option<String>> {
        let raw = self
            .request_at("textDocument/hover", path, line, column, None)
            .await?;
        Ok(flatten_hover(&raw))
    }

    /// Ensure a client exists for `path`'s `(root, language)`.
    async fn handle_for(self: &Arc<Self>, path: &Path) -> Result<ClientHandle> {
        let (root, language) = Self::key_for(path).map_err(PorcupineError::Other)?;
        self.client_for(&root, &language)
            .await
            .map_err(PorcupineError::Other)
    }

    /// Shared plumbing for position-based requests: ensure the client, make
    /// sure the file is open with its current content, then request.
    async fn request_at(
        self: &Arc<Self>,
        method: &str,
        path: &Path,
        line: u32,
        column: u32,
        extra: Option<serde_json::Value>,
    ) -> Result<serde_json::Value> {
        if !self.cfg.enabled {
            return Err(PorcupineError::Other(DISABLED_MSG.to_string()));
        }
        let handle = self.handle_for(path).await?;
        let content = std::fs::read_to_string(path).unwrap_or_default();
        let mut client = handle.lock().await;
        let uri = path_to_uri(path);
        if client.needs_resync(&uri, &content) {
            client
                .sync_document(path, &content)
                .await
                .map_err(PorcupineError::Other)?;
        }
        let mut params = serde_json::json!({
            "textDocument": { "uri": uri },
            "position": LspClient::position(line, column),
        });
        if let Some(extra) = extra {
            if let (Some(obj), Some(extra_obj)) = (params.as_object_mut(), extra.as_object()) {
                for (k, v) in extra_obj {
                    obj.insert(k.clone(), v.clone());
                }
            }
        }
        client
            .request(method, params, REQUEST_TIMEOUT)
            .await
            .map_err(|e| PorcupineError::Other(format!("lsp {method}: {e}")))
    }

    /// Status of every configured / started server, sorted by language.
    pub async fn statuses(&self) -> Vec<LspServerStatus> {
        if !self.cfg.enabled {
            return vec![LspServerStatus {
                language: "all".to_string(),
                root: String::new(),
                server: String::new(),
                running: false,
                detail: DISABLED_MSG.to_string(),
            }];
        }
        let mut out: HashMap<String, LspServerStatus> = self.statuses.lock().await.clone();
        let running: Vec<((PathBuf, String), ClientHandle)> = self
            .clients
            .lock()
            .await
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect();
        for ((root, language), handle) in &running {
            let alive = handle.lock().await.child_alive();
            out.insert(
                language.clone(),
                LspServerStatus {
                    language: language.clone(),
                    root: root.to_string_lossy().to_string(),
                    server: self.server_label(language),
                    running: alive,
                    detail: if alive {
                        "running".to_string()
                    } else {
                        "server exited".to_string()
                    },
                },
            );
        }
        // Languages known to the built-ins, plus configured overrides.
        let mut languages: Vec<String> = self.cfg.servers.keys().cloned().collect();
        for lang in BUILTIN_LANGUAGES {
            if !languages.iter().any(|k| k == lang) {
                languages.push((*lang).to_string());
            }
        }
        let roots = self.roots.lock().await.clone();
        for language in languages {
            if out.contains_key(&language) {
                continue;
            }
            let label = self.server_label(&language);
            let installed = resolve_server_command(&self.cfg, &language).is_ok();
            out.insert(
                language.clone(),
                LspServerStatus {
                    language: language.clone(),
                    root: roots
                        .get(&language)
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    server: label,
                    running: false,
                    detail: if installed {
                        "available (not started)".to_string()
                    } else {
                        "not installed".to_string()
                    },
                },
            );
        }
        let mut list: Vec<LspServerStatus> = out.into_values().collect();
        list.sort_by(|a, b| a.language.cmp(&b.language));
        list
    }

    /// Display paths of every document currently open under `root`.
    pub async fn open_documents(&self, root: Option<&Path>) -> Vec<String> {
        let snapshot: Vec<(PathBuf, ClientHandle)> = self
            .clients
            .lock()
            .await
            .iter()
            .map(|((r, _), h)| (r.clone(), Arc::clone(h)))
            .collect();
        let mut seen: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        for (client_root, handle) in snapshot {
            if let Some(root) = root {
                if client_root != root {
                    continue;
                }
            }
            let guard = handle.lock().await;
            for uri in guard.versions.keys() {
                let path = uri_to_path(uri);
                let display = display_file(&client_root, &path);
                if seen.insert(display.clone()) {
                    out.push(display);
                }
            }
        }
        out.sort();
        out
    }

    /// Best-effort shutdown of every language server.
    pub async fn shutdown(&self) {
        let snapshot: Vec<((PathBuf, String), ClientHandle)> = self
            .clients
            .lock()
            .await
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect();
        self.clients.lock().await.clear();
        for ((root, language), handle) in snapshot {
            // Take the client out of its slot (replacing it with a fresh copy
            // is impossible), so we instead move the handle out of the map: the
            // Arc we hold is the only strong reference, so `try_unwrap` works
            // whenever no request is in flight.
            let client = match Arc::try_unwrap(handle) {
                Ok(mutex) => Ok(mutex.into_inner()),
                Err(shared) => Err(shared),
            };
            match client {
                Ok(client) => client.close().await,
                Err(shared) => {
                    let mut guard = shared.lock().await;
                    // Still in use: kill the child without the handshake.
                    let _ = guard.child.start_kill();
                    let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, guard.child.wait()).await;
                }
            }
            self.set_status(LspServerStatus {
                language: language.clone(),
                root: root.to_string_lossy().to_string(),
                server: self.server_label(&language),
                running: false,
                detail: "stopped".to_string(),
            })
            .await;
        }
    }
}

// ---------------------------------------------------------------------------
// Formatting
// ---------------------------------------------------------------------------

/// Render diagnostics as a compact text block, or `None` when empty.
///
/// ```text
/// [LSP diagnostics: 1 error, 2 warnings]
///   src/main.rs:12:5 error: message
/// ```
pub fn format_diagnostics_block(diags: &[LspDiagnostic]) -> Option<String> {
    if diags.is_empty() {
        return None;
    }
    let errors = diags
        .iter()
        .filter(|d| d.severity == LspSeverity::Error)
        .count();
    let warnings = diags
        .iter()
        .filter(|d| d.severity == LspSeverity::Warning)
        .count();
    let mut parts: Vec<String> = Vec::new();
    if errors > 0 {
        parts.push(format!(
            "{errors} error{}",
            if errors == 1 { "" } else { "s" }
        ));
    }
    if warnings > 0 {
        parts.push(format!(
            "{warnings} warning{}",
            if warnings == 1 { "" } else { "s" }
        ));
    }
    if parts.is_empty() {
        parts.push(format!("{} info/hint", diags.len()));
    }
    let header = format!("[LSP diagnostics: {}]", parts.join(", "));
    let mut lines = vec![header];
    for diag in diags.iter().take(MAX_DIAGNOSTIC_LINES) {
        let mut line = format!(
            "  {}:{}:{} {}: {}",
            diag.file,
            diag.line,
            diag.column,
            diag.severity.label(),
            diag.message.replace('\n', " ").trim()
        );
        if let Some(source) = &diag.source {
            line.push_str(&format!(" ({source})"));
        }
        lines.push(line);
    }
    if diags.len() > MAX_DIAGNOSTIC_LINES {
        lines.push(format!("  … {} more", diags.len() - MAX_DIAGNOSTIC_LINES));
    }
    Some(lines.join("\n"))
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

/// LSP tools (`lsp_diagnostics`, `lsp_definition`, `lsp_references`,
/// `lsp_hover`) bound to a shared manager.
pub fn lsp_tools(manager: Arc<LspManager>) -> Vec<Arc<dyn ToolTrait>> {
    vec![
        Arc::new(LspDiagnosticsTool::new(Arc::clone(&manager))),
        Arc::new(LspDefinitionTool::new(Arc::clone(&manager))),
        Arc::new(LspReferencesTool::new(Arc::clone(&manager))),
        Arc::new(LspHoverTool::new(manager)),
    ]
}

fn position_schema() -> serde_json::Value {
    serde_json::json!({
        "path": { "type": "string", "description": "File path relative to cwd (or absolute)" },
        "line": { "type": "integer", "minimum": 1, "description": "1-based line number" },
        "column": { "type": "integer", "minimum": 1, "description": "1-based column number" }
    })
}

fn require_position(args: &serde_json::Value, tool: &str) -> Result<(String, u32, u32)> {
    let path = req_str(args, tool, "path")?;
    let line = opt_u64(args, "line", 0);
    let column = opt_u64(args, "column", 0);
    if line == 0 || column == 0 {
        return Err(PorcupineError::tool_args(
            tool,
            "`line` and `column` are required 1-based positive integers",
        ));
    }
    Ok((path, line as u32, column as u32))
}

/// `lsp_diagnostics`: diagnostics for one file (or every open document).
pub struct LspDiagnosticsTool {
    manager: Arc<LspManager>,
}

impl LspDiagnosticsTool {
    pub fn new(manager: Arc<LspManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl ToolTrait for LspDiagnosticsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "lsp_diagnostics".to_string(),
            description: "Return language-server diagnostics (errors, warnings, info, hints) for \
                          a file after syncing its current contents. Omit `path` to report \
                          diagnostics for every document currently open in a language server."
                .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "path": { "type": "string", "description": "File path relative to cwd or absolute; omit to list all open documents" }
                }),
                &[],
            ),
            risk: ToolRisk::ReadOnly,
            category: "lsp".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        if !self.manager.enabled() {
            return Ok(ToolOutput::ok(DISABLED_MSG));
        }
        let Some(raw_path) = opt_nonempty(&args, "path") else {
            let root = LspManager::workspace_root(&ctx.cwd);
            let open = self.manager.open_documents(Some(&root)).await;
            if open.is_empty() {
                return Ok(ToolOutput::ok(
                    "no open LSP documents in this workspace yet; pass `path` to check a file",
                ));
            }
            let mut blocks = Vec::new();
            for rel in open {
                let abs = crate::util::resolve(ctx, &rel);
                let content = std::fs::read_to_string(&abs).unwrap_or_default();
                let diags = self.manager.diagnostics_for_file(&abs, &content).await;
                if let Some(block) = format_diagnostics_block(&diags) {
                    blocks.push(block);
                }
            }
            if blocks.is_empty() {
                return Ok(ToolOutput::ok("no diagnostics"));
            }
            return Ok(ToolOutput::ok(blocks.join("\n")));
        };

        let abs = crate::util::resolve(ctx, &raw_path);
        if !abs.exists() {
            return Ok(ToolOutput::ok(format!(
                "lsp_diagnostics: file not found: {}",
                crate::util::display_path(ctx, &abs)
            )));
        }
        let content = match std::fs::read_to_string(&abs) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolOutput::ok(format!(
                    "lsp_diagnostics: cannot read {}: {e}",
                    crate::util::display_path(ctx, &abs)
                )));
            }
        };
        let diags = self.manager.diagnostics_for_file(&abs, &content).await;
        match format_diagnostics_block(&diags) {
            Some(block) => Ok(ToolOutput::ok(block)),
            None => Ok(ToolOutput::ok(format!(
                "no diagnostics for {}",
                crate::util::display_path(ctx, &abs)
            ))),
        }
    }
}

/// `lsp_definition`: go-to-definition at a 1-based position.
pub struct LspDefinitionTool {
    manager: Arc<LspManager>,
}

impl LspDefinitionTool {
    pub fn new(manager: Arc<LspManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl ToolTrait for LspDefinitionTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "lsp_definition".to_string(),
            description: "Resolve the definition of the symbol at a 1-based line/column using a \
                          language server. Returns `path:line:column` lines."
                .to_string(),
            parameters: object_schema(position_schema(), &["path", "line", "column"]),
            risk: ToolRisk::ReadOnly,
            category: "lsp".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        if !self.manager.enabled() {
            return Ok(ToolOutput::ok(DISABLED_MSG));
        }
        let (raw_path, line, column) = require_position(&args, "lsp_definition")?;
        let abs = crate::util::resolve(ctx, &raw_path);
        match self.manager.definition(&abs, line, column).await {
            Ok(locations) if locations.is_empty() => Ok(ToolOutput::ok(format!(
                "no definition found for {}:{line}:{column}",
                crate::util::display_path(ctx, &abs)
            ))),
            Ok(locations) => Ok(ToolOutput::ok(
                locations
                    .iter()
                    .map(|l| l.display())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )),
            Err(e) => Ok(ToolOutput::error(format!("lsp_definition: {e}"))),
        }
    }
}

/// `lsp_references`: find references at a 1-based position.
pub struct LspReferencesTool {
    manager: Arc<LspManager>,
}

impl LspReferencesTool {
    pub fn new(manager: Arc<LspManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl ToolTrait for LspReferencesTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "lsp_references".to_string(),
            description: "List every reference to the symbol at a 1-based line/column using a \
                          language server. Returns `path:line:column` lines."
                .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "path": { "type": "string", "description": "File path relative to cwd (or absolute)" },
                    "line": { "type": "integer", "minimum": 1, "description": "1-based line number" },
                    "column": { "type": "integer", "minimum": 1, "description": "1-based column number" },
                    "include_declaration": { "type": "boolean", "description": "Include the declaration itself (default true)" }
                }),
                &["path", "line", "column"],
            ),
            risk: ToolRisk::ReadOnly,
            category: "lsp".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        if !self.manager.enabled() {
            return Ok(ToolOutput::ok(DISABLED_MSG));
        }
        let (raw_path, line, column) = require_position(&args, "lsp_references")?;
        let include_declaration = opt_bool(&args, "include_declaration", true);
        let abs = crate::util::resolve(ctx, &raw_path);
        match self
            .manager
            .references(&abs, line, column, include_declaration)
            .await
        {
            Ok(locations) if locations.is_empty() => Ok(ToolOutput::ok(format!(
                "no references found for {}:{line}:{column}",
                crate::util::display_path(ctx, &abs)
            ))),
            Ok(locations) => Ok(ToolOutput::ok(
                locations
                    .iter()
                    .map(|l| l.display())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )),
            Err(e) => Ok(ToolOutput::error(format!("lsp_references: {e}"))),
        }
    }
}

/// `lsp_hover`: hover documentation at a 1-based position.
pub struct LspHoverTool {
    manager: Arc<LspManager>,
}

impl LspHoverTool {
    pub fn new(manager: Arc<LspManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl ToolTrait for LspHoverTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "lsp_hover".to_string(),
            description: "Return the hover documentation for the symbol at a 1-based \
                          line/column using a language server."
                .to_string(),
            parameters: object_schema(position_schema(), &["path", "line", "column"]),
            risk: ToolRisk::ReadOnly,
            category: "lsp".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        if !self.manager.enabled() {
            return Ok(ToolOutput::ok(DISABLED_MSG));
        }
        let (raw_path, line, column) = require_position(&args, "lsp_hover")?;
        let abs = crate::util::resolve(ctx, &raw_path);
        match self.manager.hover(&abs, line, column).await {
            Ok(Some(text)) => Ok(ToolOutput::ok(text)),
            Ok(None) => Ok(ToolOutput::ok(format!(
                "no hover information for {}:{line}:{column}",
                crate::util::display_path(ctx, &abs)
            ))),
            Err(e) => Ok(ToolOutput::error(format!("lsp_hover: {e}"))),
        }
    }
}
