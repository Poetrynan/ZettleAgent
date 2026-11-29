//! MCP **client** — lets the in-app agent call tools on external MCP servers.
//!
//! Mirror of [`crate::tools::mcp_server`]. Both halves speak hand-rolled
//! JSON-RPC 2.0 and share wire constants through [`crate::tools::mcp_protocol`].
//!
//! ## Eras and transports
//! A server is probed once per connection and then spoken to in the newest era
//! it supports:
//!
//! 1. **2026-07-28 (stateless)** — probe with `server/discover`. If it answers,
//!    every later request carries `_meta` with our protocol version and
//!    capabilities, and no handshake happens.
//! 2. **Handshake era (2025-11-25 and older)** — anything else (an error, no
//!    answer within the probe timeout) falls back to `initialize` +
//!    `notifications/initialized`. The fallback is deliberately not keyed to a
//!    single error code, as the spec requires.
//!
//! Transports: **stdio** for a local command; **Streamable HTTP** for a URL
//! (both eras; `Mcp-Session-Id` is honoured for handshake-era servers); and, if a
//! URL rejects Streamable HTTP outright, the deprecated **HTTP+SSE** transport of
//! 2024-11-05, where responses arrive on a long-lived GET stream.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::llm::ToolDef;
use crate::tools::mcp_protocol::{
    self as proto, ERR_UNSUPPORTED_PROTOCOL_VERSION, LATEST_LEGACY_VERSION, LEGACY_VERSIONS,
    META_CLIENT_CAPABILITIES, META_CLIENT_INFO, META_PROTOCOL_VERSION, MODERN_VERSION,
    RESULT_COMPLETE, RESULT_INPUT_REQUIRED,
};

/// Configuration for an MCP server, stored in app_settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
    pub enabled: bool,
}

impl McpServerConfig {
    /// Returns true if the command field looks like a URL (remote MCP over HTTP).
    pub fn is_remote(&self) -> bool {
        self.command.starts_with("http://") || self.command.starts_with("https://")
    }
}

// ── Timeouts ───────────────────────────────────────────────────────────────

/// Upper bound for one request (tool calls can be slow: web fetches, LLM-backed tools).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a stdio server gets to answer the `server/discover` probe. Long
/// enough for an `npx`/`uvx` cold start; a server that is merely slow still has
/// its late reply discarded safely, because responses are matched by id.
const STDIO_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// The 2024-11-05 HTTP+SSE transport announces its POST endpoint first thing.
const SSE_ENDPOINT_TIMEOUT: Duration = Duration::from_secs(15);
/// Guard against a server that hands out cursors forever.
const MAX_TOOL_PAGES: usize = 50;

/// The only version the deprecated HTTP+SSE transport was ever defined for.
const HTTP_SSE_VERSION: &str = "2024-11-05";

// ── Errors ─────────────────────────────────────────────────────────────────

/// A JSON-RPC error object from the server, kept structured so version
/// negotiation can read `code` and `data`.
#[derive(Debug, Clone, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default)]
    pub data: Option<Value>,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MCP error {}: {}", self.code, self.message)
    }
}

impl std::error::Error for RpcError {}

/// An HTTP status the server answered with instead of a JSON-RPC message.
#[derive(Debug, Clone)]
struct HttpStatusError {
    status: u16,
    body: String,
}

impl std::fmt::Display for HttpStatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MCP HTTP request failed: HTTP {} — {}", self.status, truncate(&self.body, 300))
    }
}

impl std::error::Error for HttpStatusError {}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max_chars).collect::<String>())
    }
}

// ── Era and transport ──────────────────────────────────────────────────────

/// The protocol era negotiated with one server.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Era {
    /// 2026-07-28: per-request `_meta`, no handshake.
    Modern,
    /// Handshake era, with the version the server agreed to.
    Legacy(String),
}

enum Transport {
    /// Spawned process. A reader thread turns stdout lines into `lines`, so a
    /// read can time out and nothing buffered is ever lost between requests.
    Stdio {
        process: Child,
        stdin: ChildStdin,
        lines: Receiver<String>,
    },
    /// Streamable HTTP: one endpoint, a POST per message.
    Http {
        url: String,
        client: reqwest::blocking::Client,
        /// Assigned by handshake-era servers in the `initialize` response.
        session_id: Option<String>,
    },
    /// Deprecated HTTP+SSE (2024-11-05): POST to `messages_url`, responses come
    /// back on the GET event stream that a reader thread feeds into `lines`.
    LegacySse {
        messages_url: String,
        client: reqwest::blocking::Client,
        lines: Receiver<String>,
    },
}

/// A running MCP server connection.
pub struct McpServer {
    transport: Transport,
    era: Era,
    pub server_name: String,
    pub tools: Vec<ToolDef>,
    request_id: u64,
}

/// What a `server/discover` probe says about the server.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Probe {
    /// Speaks 2026-07-28: stay stateless.
    Modern,
    /// Fall back to `initialize`.
    Handshake,
}

/// Decide the era from the outcome of a `server/discover` probe.
///
/// - A result listing 2026-07-28 → modern.
/// - An `UnsupportedProtocolVersion` error that nonetheless lists 2026-07-28 is
///   contradictory; trust the list and stay modern.
/// - Anything else — a result or error that only lists handshake versions, an
///   unknown-method error, a timeout, a dead connection — means handshake.
fn classify_discover(outcome: &anyhow::Result<Value>) -> Probe {
    let lists_modern = |versions: Option<&Value>| {
        versions
            .and_then(Value::as_array)
            .is_some_and(|v| v.iter().any(|s| s.as_str() == Some(MODERN_VERSION)))
    };
    match outcome {
        Ok(result) if lists_modern(result.get("supportedVersions")) => Probe::Modern,
        Err(e) => match e.downcast_ref::<RpcError>() {
            Some(rpc) if rpc.code == ERR_UNSUPPORTED_PROTOCOL_VERSION
                && lists_modern(rpc.data.as_ref().and_then(|d| d.get("supported"))) =>
            {
                Probe::Modern
            }
            _ => Probe::Handshake,
        },
        Ok(_) => Probe::Handshake,
    }
}

/// The per-request metadata every 2026-07-28 request must carry.
fn modern_meta() -> Value {
    json!({
        META_PROTOCOL_VERSION: MODERN_VERSION,
        META_CLIENT_CAPABILITIES: {},
        META_CLIENT_INFO: proto::implementation_info(),
    })
}

/// Merge `_meta` into request params for the modern era; leave legacy params alone.
fn decorate_params(era: &Era, params: Option<Value>) -> Option<Value> {
    if *era != Era::Modern {
        return params;
    }
    let mut params = match params {
        Some(Value::Object(map)) => Value::Object(map),
        _ => json!({}),
    };
    let meta = params
        .as_object_mut()
        .expect("params is an object")
        .entry("_meta")
        .or_insert_with(|| json!({}));
    if let (Some(meta), Value::Object(ours)) = (meta.as_object_mut(), modern_meta()) {
        for (k, v) in ours {
            meta.insert(k, v);
        }
    }
    Some(params)
}

/// If `raw` is the JSON-RPC response to request `id`, return its result, or the
/// server's error as an [`RpcError`]. Anything else — a notification, a request
/// from the server, a response to an older request, a non-JSON line — is `None`.
fn match_response(raw: &str, id: u64) -> anyhow::Result<Option<Value>> {
    let Ok(msg) = serde_json::from_str::<Value>(raw.trim()) else {
        return Ok(None);
    };
    if msg.get("method").is_some() || msg.get("id").and_then(Value::as_u64) != Some(id) {
        return Ok(None);
    }
    if let Some(err) = msg.get("error") {
        let rpc = serde_json::from_value::<RpcError>(err.clone()).unwrap_or(RpcError {
            code: -32603,
            message: err.to_string(),
            data: None,
        });
        return Err(rpc.into());
    }
    Ok(Some(msg.get("result").cloned().unwrap_or(Value::Null)))
}

/// Read a `text/event-stream` body until the response to `id` arrives.
///
/// Each event's `data:` lines are joined with `\n` and hold one JSON-RPC
/// message. Progress notifications and other events before the response are
/// skipped; `event:`, `id:`, `retry:` and `:` comment lines carry nothing we use.
fn read_sse_response<R: BufRead>(reader: R, id: u64) -> anyhow::Result<Value> {
    let mut data = String::new();
    for line in reader.lines() {
        let line = line?;
        if line.is_empty() {
            if !data.is_empty() {
                if let Some(result) = match_response(&data, id)? {
                    return Ok(result);
                }
                data.clear();
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    // A final event without the trailing blank line.
    if !data.is_empty() {
        if let Some(result) = match_response(&data, id)? {
            return Ok(result);
        }
    }
    anyhow::bail!("MCP event stream ended without a response to request {}", id)
}

/// Reply to a request the *server* sent us (stdio or HTTP+SSE stream). We
/// declare no client capabilities, so only `ping` is answerable; everything else
/// gets "method not found" rather than silence, so the server is not left waiting.
fn reply_to_server_request(msg: &Value) -> Value {
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    if msg.get("method").and_then(Value::as_str) == Some("ping") {
        json!({"jsonrpc": "2.0", "id": id, "result": {}})
    } else {
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}})
    }
}

fn is_server_request(raw: &str) -> Option<Value> {
    let msg = serde_json::from_str::<Value>(raw.trim()).ok()?;
    (msg.get("method").is_some() && msg.get("id").is_some()).then_some(msg)
}

/// Wait on a line channel (stdio, HTTP+SSE) for the response to `id`.
fn wait_on_channel(
    lines: &Receiver<String>,
    id: u64,
    timeout: Duration,
    mut answer_server: impl FnMut(&Value),
) -> anyhow::Result<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            anyhow::bail!("MCP request {} timed out after {}s", id, timeout.as_secs());
        }
        match lines.recv_timeout(left) {
            Ok(line) => {
                if let Some(req) = is_server_request(&line) {
                    answer_server(&req);
                    continue;
                }
                if let Some(result) = match_response(&line, id)? {
                    return Ok(result);
                }
                log::debug!("MCP: (skipping) {}", truncate(line.trim(), 200));
            }
            Err(RecvTimeoutError::Timeout) => {
                anyhow::bail!("MCP request {} timed out after {}s", id, timeout.as_secs())
            }
            Err(RecvTimeoutError::Disconnected) => {
                anyhow::bail!("MCP server closed its output stream")
            }
        }
    }
}

/// Outcome of one Streamable HTTP POST.
struct HttpReply {
    /// `None` for notifications (202 Accepted).
    result: Option<Value>,
    session_id: Option<String>,
}

/// POST one JSON-RPC message over Streamable HTTP.
///
/// Sends the headers each era requires — `MCP-Protocol-Version` and, for
/// 2026-07-28, `Mcp-Method` / `Mcp-Name` mirroring the body — and accepts both
/// response shapes the transport allows: a single JSON object or an SSE stream.
fn http_post(
    client: &reqwest::blocking::Client,
    url: &str,
    era: &Era,
    session_id: Option<&str>,
    message: &Value,
    id: Option<u64>,
    timeout: Duration,
) -> anyhow::Result<HttpReply> {
    use reqwest::header::{ACCEPT, CONTENT_TYPE};

    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    let mut req = client
        .post(url)
        .timeout(timeout)
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json, text/event-stream");

    match era {
        Era::Modern => {
            req = req.header("MCP-Protocol-Version", MODERN_VERSION).header("Mcp-Method", method);
            if let Some(name) = message.get("params").and_then(|p| proto::request_name(method, p)) {
                req = req.header("Mcp-Name", name);
            }
        }
        // The version is only agreed once `initialize` has been answered.
        Era::Legacy(version) if method != "initialize" => {
            req = req.header("MCP-Protocol-Version", version.as_str());
        }
        Era::Legacy(_) => {}
    }
    if let Some(session) = session_id {
        req = req.header("Mcp-Session-Id", session);
    }

    let body = message.to_string();
    log::debug!("MCP HTTP: → {}", truncate(&body, 500));
    let resp = req.body(body).send()?;
    let status = resp.status();
    let new_session = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    if !status.is_success() {
        let text = resp.text().unwrap_or_default();
        // A modern server reports protocol problems as JSON-RPC errors inside a
        // 400; surface those structured so negotiation can read them.
        if let Some(id) = id {
            match_response(&text, id)?;
        }
        return Err(HttpStatusError { status: status.as_u16(), body: text }.into());
    }

    let Some(id) = id else {
        return Ok(HttpReply { result: None, session_id: new_session });
    };

    let is_sse = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.trim_start().starts_with("text/event-stream"));
    let result = if is_sse {
        read_sse_response(BufReader::new(resp), id)?
    } else {
        let text = resp.text()?;
        log::debug!("MCP HTTP: ← {}", truncate(&text, 500));
        match match_response(&text, id)? {
            Some(result) => result,
            None => anyhow::bail!("MCP HTTP: unexpected response body: {}", truncate(&text, 300)),
        }
    };
    Ok(HttpReply { result: Some(result), session_id: new_session })
}

fn http_client(env: &HashMap<String, String>, timeout: Option<Duration>) -> anyhow::Result<reqwest::blocking::Client> {
    let mut headers = reqwest::header::HeaderMap::new();
    // Pass API key as Bearer token if provided.
    if let Some(api_key) = env.get("API_KEY") {
        headers.insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_str(&format!("Bearer {}", api_key))?,
        );
    }
    Ok(reqwest::blocking::Client::builder()
        .default_headers(headers)
        .timeout(timeout)
        .build()?)
}

/// Open the GET event stream of a 2024-11-05 HTTP+SSE server. Returns the POST
/// endpoint it announces and a channel of the JSON-RPC messages that follow.
fn open_legacy_sse(sse_url: &str, env: &HashMap<String, String>) -> anyhow::Result<(String, Receiver<String>)> {
    // No overall timeout: this stream is meant to stay open for the session.
    let stream_client = http_client(env, None)?;
    let response = stream_client
        .get(sse_url)
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .send()?;
    if !response.status().is_success() {
        anyhow::bail!("SSE connection failed: HTTP {}", response.status());
    }

    let (tx, rx) = mpsc::channel::<String>();
    let (endpoint_tx, endpoint_rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let reader = BufReader::new(response);
        let mut event = String::new();
        let mut data = String::new();
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if line.is_empty() {
                if event == "endpoint" {
                    let _ = endpoint_tx.send(data.trim().to_string());
                } else if !data.is_empty() && tx.send(data.clone()).is_err() {
                    break; // connection dropped
                }
                event.clear();
                data.clear();
            } else if let Some(rest) = line.strip_prefix("event:") {
                event = rest.trim().to_string();
            } else if let Some(rest) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            }
        }
    });

    let endpoint = endpoint_rx
        .recv_timeout(SSE_ENDPOINT_TIMEOUT)
        .map_err(|_| anyhow::anyhow!("SSE endpoint discovery timed out: no 'endpoint' event from {}", sse_url))?;
    let resolved = if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
        endpoint
    } else {
        let base = url::Url::parse(sse_url).map_err(|e| anyhow::anyhow!("Invalid SSE URL: {}", e))?;
        base.join(&endpoint)
            .map_err(|e| anyhow::anyhow!("Failed to resolve endpoint: {}", e))?
            .to_string()
    };
    Ok((resolved, rx))
}

impl McpServer {
    fn new(transport: Transport, server_name: &str) -> Self {
        Self {
            transport,
            era: Era::Modern,
            server_name: server_name.to_string(),
            tools: Vec::new(),
            request_id: 0,
        }
    }

    /// Connect to an MCP server — stdio for a command, HTTP for a URL.
    pub fn connect(command: &str, args: &[String], server_name: &str, env: &HashMap<String, String>) -> anyhow::Result<Self> {
        let mut server = if command.starts_with("http://") || command.starts_with("https://") {
            Self::connect_http(command, server_name, env)?
        } else {
            Self::connect_stdio(command, args, server_name, env)?
        };
        server.load_tools()?;
        log::info!(
            "MCP: '{}' ready ({:?}), {} tools",
            server_name,
            server.era,
            server.tools.len()
        );
        Ok(server)
    }

    // ── Negotiation ──────────────────────────────────────────────

    /// Probe with `server/discover`; fall back to the handshake when it does not
    /// identify a 2026-07-28 server.
    fn negotiate(&mut self, probe_timeout: Duration) -> anyhow::Result<()> {
        self.era = Era::Modern;
        let probe = self.request_with_timeout("server/discover", None, probe_timeout);
        match classify_discover(&probe) {
            Probe::Modern => Ok(()),
            Probe::Handshake => {
                if let Err(e) = &probe {
                    log::debug!("MCP: '{}' did not answer server/discover ({}); using initialize", self.server_name, e);
                }
                self.legacy_handshake(LATEST_LEGACY_VERSION)
            }
        }
    }

    /// `initialize` → `notifications/initialized`, offering `offer`.
    fn legacy_handshake(&mut self, offer: &str) -> anyhow::Result<()> {
        self.era = Era::Legacy(offer.to_string());
        let params = json!({
            "protocolVersion": offer,
            "capabilities": {},
            "clientInfo": proto::implementation_info(),
        });
        let result = self.send_request("initialize", Some(params))?;
        let agreed = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(offer)
            .to_string();
        if !LEGACY_VERSIONS.contains(&agreed.as_str()) {
            // The spec lets a client disconnect here. Every revision we know uses
            // the same tools/list + tools/call shapes we rely on, so carry on and
            // say so rather than lose the server.
            log::warn!("MCP: '{}' negotiated unknown protocol version {}; continuing", self.server_name, agreed);
        }
        self.era = Era::Legacy(agreed);
        self.send_notification("notifications/initialized", None)
    }

    // ── Stdio ────────────────────────────────────────────────────

    fn connect_stdio(command: &str, args: &[String], server_name: &str, env: &HashMap<String, String>) -> anyhow::Result<Self> {
        let mut server = Self::spawn_stdio(command, args, server_name, env)?;
        match server.negotiate(STDIO_PROBE_TIMEOUT) {
            Ok(()) => Ok(server),
            // Some old servers exit on a method they do not know. Start over
            // without the probe rather than give up on them.
            Err(e) if !server.is_alive() => {
                log::warn!("MCP: '{}' exited after the discover probe ({}); retrying with initialize only", server_name, e);
                let mut server = Self::spawn_stdio(command, args, server_name, env)?;
                server.legacy_handshake(LATEST_LEGACY_VERSION)?;
                Ok(server)
            }
            Err(e) => Err(e),
        }
    }

    fn spawn_stdio(command: &str, args: &[String], server_name: &str, env: &HashMap<String, String>) -> anyhow::Result<Self> {
        log::info!("MCP: Connecting to server '{}' via stdio: {} {:?}", server_name, command, args);

        #[cfg(windows)]
        let resolved_command = if !command.contains('.') && !command.contains('\\') && !command.contains('/') {
            let cmd_name = format!("{}.cmd", command);
            let found_cmd = std::env::var("PATH").ok().map(|path| {
                path.split(';').any(|dir| std::path::Path::new(dir).join(&cmd_name).exists())
            }).unwrap_or(false);
            if found_cmd { cmd_name } else { command.to_string() }
        } else {
            command.to_string()
        };
        #[cfg(not(windows))]
        let resolved_command = command.to_string();

        let mut cmd = Command::new(&resolved_command);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        for (key, value) in env {
            cmd.env(key, value);
        }

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }

        let mut process = cmd.spawn()
            .map_err(|e| anyhow::anyhow!("Failed to start MCP server '{}': {}. Command: {} {:?}", server_name, e, command, args))?;

        let stdin = process.stdin.take().ok_or_else(|| anyhow::anyhow!("MCP server stdin not available"))?;
        let stdout = process.stdout.take().ok_or_else(|| anyhow::anyhow!("MCP server stdout not available"))?;

        let (tx, lines) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                if tx.send(line).is_err() {
                    break;
                }
            }
        });

        // Drain stderr. Left unread, a chatty server fills the pipe buffer and
        // then blocks on its next log write — which looks like a hang to us.
        if let Some(stderr) = process.stderr.take() {
            let name = server_name.to_string();
            std::thread::spawn(move || {
                for line in BufReader::new(stderr).lines() {
                    let Ok(line) = line else { break };
                    log::debug!("MCP[{}] stderr: {}", name, line);
                }
            });
        }

        Ok(Self::new(Transport::Stdio { process, stdin, lines }, server_name))
    }

    // ── HTTP ─────────────────────────────────────────────────────

    fn connect_http(url: &str, server_name: &str, env: &HashMap<String, String>) -> anyhow::Result<Self> {
        log::info!("MCP: Connecting to remote server '{}': {}", server_name, url);
        let client = http_client(env, Some(REQUEST_TIMEOUT))?;
        let mut server = Self::new(
            Transport::Http { url: url.to_string(), client, session_id: None },
            server_name,
        );
        match server.negotiate(HTTP_PROBE_TIMEOUT) {
            Ok(()) => Ok(server),
            // Neither a discover nor an initialize POST was accepted: this URL is
            // the GET stream of the deprecated HTTP+SSE transport.
            Err(e) if e.downcast_ref::<HttpStatusError>().is_some_and(|h| (400..500).contains(&h.status)) => {
                log::info!("MCP: '{}' rejected Streamable HTTP ({}); trying HTTP+SSE", server_name, e);
                let (messages_url, lines) = open_legacy_sse(url, env)?;
                let client = http_client(env, Some(REQUEST_TIMEOUT))?;
                let mut server = Self::new(Transport::LegacySse { messages_url, client, lines }, server_name);
                server.legacy_handshake(HTTP_SSE_VERSION)?;
                Ok(server)
            }
            Err(e) => Err(e),
        }
    }

    // ── Requests ─────────────────────────────────────────────────

    fn send_request(&mut self, method: &str, params: Option<Value>) -> anyhow::Result<Value> {
        self.request_with_timeout(method, params, REQUEST_TIMEOUT)
    }

    /// Send a JSON-RPC request and wait for its response.
    fn request_with_timeout(&mut self, method: &str, params: Option<Value>, timeout: Duration) -> anyhow::Result<Value> {
        self.request_id += 1;
        let id = self.request_id;
        let mut message = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(params) = decorate_params(&self.era, params) {
            message["params"] = params;
        }

        let era = self.era.clone();
        let result = match &mut self.transport {
            Transport::Stdio { stdin, lines, .. } => {
                writeln!(stdin, "{}", message)?;
                stdin.flush()?;
                wait_on_channel(lines, id, timeout, |req| {
                    let _ = writeln!(stdin, "{}", reply_to_server_request(req)).and_then(|_| stdin.flush());
                })?
            }
            Transport::Http { url, client, session_id } => {
                let reply = http_post(client, url, &era, session_id.as_deref(), &message, Some(id), timeout)?;
                if reply.session_id.is_some() {
                    *session_id = reply.session_id;
                }
                reply.result.unwrap_or(Value::Null)
            }
            Transport::LegacySse { messages_url, client, lines } => {
                let reply = http_post(client, messages_url, &era, None, &message, Some(id), timeout);
                match reply {
                    // Some servers answer in the POST body instead of on the stream.
                    Ok(HttpReply { result: Some(result), .. }) => result,
                    // The usual case: 202 Accepted, the response arrives on the stream.
                    Ok(_) => wait_on_channel(lines, id, timeout, |_| {})?,
                    Err(e) if e.downcast_ref::<RpcError>().is_some() => return Err(e),
                    // "unexpected response body" for an empty 200/202 body.
                    Err(_) => wait_on_channel(lines, id, timeout, |_| {})?,
                }
            }
        };

        check_result_type(&era, &result)?;
        Ok(result)
    }

    /// Send a JSON-RPC notification (no id, no response expected).
    fn send_notification(&mut self, method: &str, params: Option<Value>) -> anyhow::Result<()> {
        let mut message = json!({"jsonrpc": "2.0", "method": method});
        if let Some(params) = decorate_params(&self.era, params) {
            message["params"] = params;
        }
        let era = self.era.clone();
        match &mut self.transport {
            Transport::Stdio { stdin, .. } => {
                writeln!(stdin, "{}", message)?;
                stdin.flush()?;
            }
            Transport::Http { url, client, session_id } => {
                http_post(client, url, &era, session_id.as_deref(), &message, None, REQUEST_TIMEOUT)?;
            }
            Transport::LegacySse { messages_url, client, .. } => {
                // Best effort: some HTTP+SSE servers reply 200 with junk or 204.
                let _ = http_post(client, messages_url, &era, None, &message, None, REQUEST_TIMEOUT);
            }
        }
        Ok(())
    }

    /// `tools/list`, following `nextCursor` pages.
    fn load_tools(&mut self) -> anyhow::Result<()> {
        self.tools.clear();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOL_PAGES {
            let params = cursor.as_ref().map(|c| json!({ "cursor": c }));
            let result = self.send_request("tools/list", params)?;
            Self::parse_tools(&mut self.tools, &result, &self.server_name);
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(str::to_string);
            if cursor.is_none() {
                return Ok(());
            }
        }
        log::warn!("MCP: '{}' tools/list exceeded {} pages; using what was listed", self.server_name, MAX_TOOL_PAGES);
        Ok(())
    }

    fn parse_tools(tools: &mut Vec<ToolDef>, tools_response: &Value, server_name: &str) {
        let Some(list) = tools_response.get("tools").and_then(Value::as_array) else {
            return;
        };
        for tool in list {
            let name = tool.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if name.is_empty() {
                continue;
            }
            let description = tool.get("description").and_then(|v| v.as_str()).unwrap_or("");
            let input_schema = tool
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));

            tools.push(ToolDef {
                tool_type: "function".to_string(),
                function: crate::llm::ToolFunction {
                    name: format!("mcp_{}_{}", server_name, name),
                    description: format!("[MCP:{}] {}", server_name, description),
                    parameters: input_schema,
                },
            });
        }
    }

    /// Call a tool on this MCP server.
    pub fn call_tool(&mut self, tool_name: &str, arguments: &str) -> anyhow::Result<String> {
        let args: Value = serde_json::from_str(arguments).unwrap_or_else(|_| json!({}));
        let params = json!({
            "name": tool_name,
            "arguments": args,
        });
        let result = self.send_request("tools/call", Some(params))?;
        Ok(tool_result_text(&result))
    }

    /// Disconnect: kill a stdio process, or end a handshake-era HTTP session.
    pub fn disconnect(&mut self) {
        match &mut self.transport {
            Transport::Stdio { process, .. } => {
                log::info!("MCP: Disconnecting stdio server '{}'", self.server_name);
                let _ = process.kill();
                let _ = process.wait();
            }
            Transport::Http { url, client, session_id } => {
                // Spec: the client SHOULD DELETE a session it is done with. A
                // 2026-07-28 server has no sessions, so there is nothing to end.
                if let Some(session) = session_id.take() {
                    let _ = client
                        .delete(url.as_str())
                        .timeout(Duration::from_secs(5))
                        .header("Mcp-Session-Id", session)
                        .send();
                }
            }
            // Dropping the receiver ends the stream reader on its next event.
            Transport::LegacySse { .. } => {}
        }
    }

    /// Check if the process is still alive (stdio only; HTTP always returns true).
    pub fn is_alive(&mut self) -> bool {
        match &mut self.transport {
            Transport::Stdio { process, .. } => matches!(process.try_wait(), Ok(None)),
            Transport::Http { .. } | Transport::LegacySse { .. } => true,
        }
    }
}

impl Drop for McpServer {
    fn drop(&mut self) {
        self.disconnect();
    }
}

/// Reject results we cannot act on.
///
/// 2026-07-28 results carry `resultType` (absent means complete, for older
/// servers). `input_required` asks the client to gather input (elicitation) and
/// retry; we declare no such capability, so a compliant server should not send
/// it — fail clearly instead of returning a half-finished result to the model.
fn check_result_type(era: &Era, result: &Value) -> anyhow::Result<()> {
    if *era != Era::Modern {
        return Ok(());
    }
    match result.get("resultType").and_then(Value::as_str) {
        None | Some(RESULT_COMPLETE) => Ok(()),
        Some(RESULT_INPUT_REQUIRED) => {
            anyhow::bail!("MCP server needs additional user input for this request, which ZettelAgent does not support yet")
        }
        Some(other) => anyhow::bail!("MCP server returned unknown resultType '{}'", other),
    }
}

/// Flatten a `tools/call` result for the model: text blocks, else the
/// structured result, else the raw JSON. A tool-level failure (`isError`) stays
/// visible as such instead of reading like a normal answer.
fn tool_result_text(result: &Value) -> String {
    let texts: Vec<&str> = result
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|c| c.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|c| c.get("text").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();

    let body = if !texts.is_empty() {
        texts.join("\n")
    } else if let Some(structured) = result.get("structuredContent") {
        serde_json::to_string_pretty(structured).unwrap_or_default()
    } else {
        serde_json::to_string_pretty(result).unwrap_or_default()
    };

    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        format!("Error: {}", body)
    } else {
        body
    }
}

/// Try to connect to an MCP server and return its tool count (for testing).
pub fn test_mcp_connection(config: &McpServerConfig) -> anyhow::Result<Vec<String>> {
    let mut server = McpServer::connect(&config.command, &config.args, &config.name, &config.env)?;
    let tool_names: Vec<String> = server.tools.iter()
        .map(|t| t.function.name.clone())
        .collect();
    server.disconnect();
    Ok(tool_names)
}

// ── Persistent Connection Pool ──────────────────────────────────

static MCP_POOL: OnceLock<Mutex<HashMap<String, McpServer>>> = OnceLock::new();

fn get_pool() -> &'static Mutex<HashMap<String, McpServer>> {
    MCP_POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Call a tool on an MCP server, using a persistent pooled connection.
/// Creates a new connection if one doesn't exist or if the existing connection is dead.
pub fn call_tool_pooled(config: &McpServerConfig, tool_name: &str, arguments: &str) -> anyhow::Result<String> {
    let pool = get_pool();
    let mut servers = pool.lock().map_err(|e| anyhow::anyhow!("Pool lock: {}", e))?;

    let key = format!("{}:{}", config.name, config.command);

    // Check if existing connection is alive
    if let Some(server) = servers.get_mut(&key) {
        if server.is_alive() {
            return server.call_tool(tool_name, arguments);
        }
        // Dead process — remove and reconnect
        servers.remove(&key);
    }

    // Create new connection
    let mut server = McpServer::connect(&config.command, &config.args, &config.name, &config.env)?;
    let result = server.call_tool(tool_name, arguments);
    servers.insert(key, server);
    result
}

/// Remove a specific server from the pool (for disconnect)
pub fn disconnect_pooled(config: &McpServerConfig) {
    let pool = get_pool();
    if let Ok(mut servers) = pool.lock() {
        let key = format!("{}:{}", config.name, config.command);
        if let Some(mut server) = servers.remove(&key) {
            server.disconnect();
        }
    }
}

/// Kill all pooled connections
pub fn shutdown_mcp_pool() {
    let pool = get_pool();
    if let Ok(mut servers) = pool.lock() {
        for (_, mut server) in servers.drain() {
            server.disconnect();
        }
    }
}

/// Cached tool definitions per enabled-config fingerprint.
///
/// `collect_mcp_tools` used to run on EVERY agent turn, and each run spawns a
/// child process (or opens an HTTP connection) per server, does the
/// handshake + `tools/list`, then immediately kills it. That is a
/// full process cold-start on the critical path of every single message — the
/// user waits for it before the first token. Tool lists only change when the
/// server binary or the config changes, so cache them keyed by a fingerprint
/// of the enabled configs; any config edit yields a different key and refetches.
static TOOL_CACHE: OnceLock<Mutex<HashMap<u64, Vec<ToolDef>>>> = OnceLock::new();

fn config_fingerprint(configs: &[McpServerConfig]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for c in configs.iter().filter(|c| c.enabled) {
        c.name.hash(&mut hasher);
        c.command.hash(&mut hasher);
        c.args.hash(&mut hasher);
        // HashMap iteration order is not stable, so sort the env pairs first —
        // otherwise the same config could hash differently between runs and
        // silently defeat the cache.
        let mut env: Vec<(&String, &String)> = c.env.iter().collect();
        env.sort();
        env.hash(&mut hasher);
    }
    hasher.finish()
}

/// Drop the cached tool lists. Call after the user edits MCP settings so the
/// next turn re-handshakes instead of serving a stale list.
pub fn invalidate_tool_cache() {
    if let Some(cache) = TOOL_CACHE.get() {
        if let Ok(mut map) = cache.lock() {
            map.clear();
        }
    }
}

/// Connect to all enabled MCP servers and collect their tool definitions.
/// Returns (tool_defs, errors). Errors are non-fatal -- servers that fail to connect are skipped.
///
/// Results are cached by config fingerprint (see [`TOOL_CACHE`]). Errors are
/// deliberately NOT cached: a server that was down should be retried next turn.
pub fn collect_mcp_tools(configs: &[McpServerConfig]) -> (Vec<crate::llm::ToolDef>, Vec<String>) {
    let key = config_fingerprint(configs);
    let cache = TOOL_CACHE.get_or_init(|| Mutex::new(HashMap::new()));

    if let Ok(map) = cache.lock() {
        if let Some(hit) = map.get(&key) {
            log::debug!("MCP: tool cache hit ({} tools)", hit.len());
            return (hit.clone(), Vec::new());
        }
    }

    let mut all_tools = Vec::new();
    let mut errors = Vec::new();

    for config in configs {
        if !config.enabled {
            continue;
        }
        match McpServer::connect(&config.command, &config.args, &config.name, &config.env) {
            Ok(mut server) => {
                log::info!("MCP: Collected {} tools from '{}'", server.tools.len(), config.name);
                all_tools.extend(server.tools.drain(..));
                server.disconnect();
            }
            Err(e) => {
                let msg = format!("MCP server '{}' failed to connect: {}", config.name, e);
                log::warn!("{}", msg);
                errors.push(msg);
            }
        }
    }

    // Only cache a clean sweep. If any server errored the list is incomplete,
    // and caching it would hide the missing tools until the app restarts.
    if errors.is_empty() {
        if let Ok(mut map) = cache.lock() {
            map.insert(key, all_tools.clone());
        }
    }

    (all_tools, errors)
}

#[cfg(test)]
mod tests;
