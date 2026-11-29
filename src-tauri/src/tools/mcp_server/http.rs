//! Local **Streamable HTTP** endpoint for the MCP server, hosted by the running
//! desktop app at `http://127.0.0.1:<port>/mcp`.
//!
//! stdio (`--mcp-server`) needs the client to launch our executable. HTTP lets
//! agents that are already running — Claude Code, Cursor, scripts — connect to
//! the app the user has open, share its live index, and be told apart: each
//! client authenticates with its own revocable token (see [`super::clients`]).
//!
//! ## Exposure
//! - Off by default. Listens on **127.0.0.1 only**, never on other interfaces.
//! - `Host` must name this loopback port and any `Origin` must be this origin,
//!   which stops a web page from reaching the endpoint through DNS rebinding.
//! - Every request needs `Authorization: Bearer <token>` of an active client.
//! - Same tool surface and write rules as stdio: retrieval plus *proposals*,
//!   which do nothing until the user approves them in the app. Read-only clients
//!   do not get the proposal tools.
//!
//! ## Protocol
//! POST only (GET/DELETE → 405: we offer no server-initiated stream and keep no
//! sessions, which both eras allow). Every response is a single JSON object.
//! For 2026-07-28 requests the `MCP-Protocol-Version`, `Mcp-Method` and
//! `Mcp-Name` headers must agree with the body (`HeaderMismatch` otherwise).

use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use rusqlite::Connection;
use serde::Serialize;
use serde_json::{json, Value};

use super::{clients, handle_message, resolve_vaults, McpServerState};
use crate::tools::mcp_protocol::{
    self as proto, ERR_HEADER_MISMATCH, ERR_MISSING_CLIENT_CAPABILITY, ERR_UNSUPPORTED_PROTOCOL_VERSION,
    META_PROTOCOL_VERSION,
};

pub const DEFAULT_PORT: u16 = 47821;
pub const SETTING_ENABLED: &str = "mcp_http_enabled";
pub const SETTING_PORT: &str = "mcp_http_port";

const ENDPOINT_PATH: &str = "/mcp";
/// Large enough for a long note in `propose_edit_note`, small enough that a
/// misbehaving client cannot make us buffer arbitrary amounts.
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Concurrent requests. Tool calls are short and mostly wait on the database.
const WORKERS: usize = 4;
const POLL_INTERVAL: Duration = Duration::from_millis(500);

// ── Server lifecycle ───────────────────────────────────────────────────────

/// A listening endpoint. Dropping it stops the workers and frees the port.
pub struct Running {
    port: u16,
    server: Arc<tiny_http::Server>,
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

impl Running {
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.server.unblock();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        log::info!("MCP HTTP: stopped listening on 127.0.0.1:{}", self.port);
    }
}

/// What the workers need to answer a request.
struct Context {
    db: Arc<Mutex<Connection>>,
    port: u16,
}

/// Bind `127.0.0.1:port` (0 = any free port) and start serving.
pub fn spawn(db: Arc<Mutex<Connection>>, port: u16) -> anyhow::Result<Running> {
    {
        let conn = db.lock().map_err(|_| anyhow::anyhow!("DB lock error"))?;
        clients::ensure_table(&conn)?;
    }
    let server = bind(port)?;
    let port = server.server_addr().to_ip().map(|a| a.port()).unwrap_or(port);
    let server = Arc::new(server);
    let stop = Arc::new(AtomicBool::new(false));
    let ctx = Arc::new(Context { db, port });

    let mut workers = Vec::with_capacity(WORKERS);
    for i in 0..WORKERS {
        let (server, stop, ctx) = (server.clone(), stop.clone(), ctx.clone());
        let worker = std::thread::Builder::new()
            .name(format!("mcp-http-{}", i))
            .spawn(move || {
                // `handle_message` drives async tools with `block_on`, which needs
                // a runtime this thread owns (not the app's shared one).
                let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        log::error!("MCP HTTP: worker runtime failed: {}", e);
                        return;
                    }
                };
                while !stop.load(Ordering::SeqCst) {
                    match server.recv_timeout(POLL_INTERVAL) {
                        Ok(Some(mut request)) => {
                            let reply = respond(&mut request, &ctx, &rt);
                            if let Err(e) = request.respond(reply.into_response()) {
                                log::debug!("MCP HTTP: client went away: {}", e);
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            log::warn!("MCP HTTP: accept failed: {}", e);
                            std::thread::sleep(POLL_INTERVAL);
                        }
                    }
                }
            })?;
        workers.push(worker);
    }

    log::info!("MCP HTTP: listening on http://127.0.0.1:{}{}", port, ENDPOINT_PATH);
    Ok(Running { port, server, stop, workers })
}

/// Bind the listener, retrying briefly.
///
/// tiny_http closes its listening socket on a background thread after the
/// server is dropped, so turning the endpoint off and on again (or changing
/// its port back) can find the port still held for a moment.
fn bind(port: u16) -> anyhow::Result<tiny_http::Server> {
    const ATTEMPTS: u32 = 20;
    let mut last_error = None;
    for attempt in 0..ATTEMPTS {
        match tiny_http::Server::http(("127.0.0.1", port)) {
            Ok(server) => return Ok(server),
            Err(e) => {
                last_error = Some(e.to_string());
                if port == 0 || attempt + 1 == ATTEMPTS {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    anyhow::bail!(
        "Cannot listen on 127.0.0.1:{}: {}",
        port,
        last_error.unwrap_or_default()
    )
}

#[derive(Default)]
struct Slot {
    running: Option<Running>,
    last_error: Option<String>,
}

fn slot() -> &'static Mutex<Slot> {
    static SLOT: OnceLock<Mutex<Slot>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(Slot::default()))
}

/// (Re)start the app's endpoint on `port`. A failure is kept for [`status`].
fn start_global(db: Arc<Mutex<Connection>>, port: u16) {
    let mut slot = slot().lock().unwrap_or_else(|e| e.into_inner());
    // Free the old port first: restarting on the same port must not collide.
    slot.running = None;
    match spawn(db, port) {
        Ok(running) => {
            slot.running = Some(running);
            slot.last_error = None;
        }
        Err(e) => {
            log::warn!("MCP HTTP: {}", e);
            slot.last_error = Some(e.to_string());
        }
    }
}

fn stop_global() {
    let mut slot = slot().lock().unwrap_or_else(|e| e.into_inner());
    slot.running = None;
    slot.last_error = None;
}

fn configured(conn: &Connection) -> (bool, u16) {
    let get = |k| crate::db::schema::get_setting(conn, k).ok().flatten();
    let enabled = get(SETTING_ENABLED).is_some_and(|v| v == "true");
    let port = get(SETTING_PORT)
        .and_then(|p| p.parse::<u16>().ok())
        .filter(|p| *p >= 1024)
        .unwrap_or(DEFAULT_PORT);
    (enabled, port)
}

/// Start the endpoint at app launch if the user turned it on.
pub fn restore(db: Arc<Mutex<Connection>>) {
    let (enabled, port) = match db.lock() {
        Ok(conn) => configured(&conn),
        Err(_) => return,
    };
    if enabled {
        start_global(db, port);
    }
}

fn endpoint_url(port: u16) -> String {
    format!("http://127.0.0.1:{}{}", port, ENDPOINT_PATH)
}

// ── Request handling ───────────────────────────────────────────────────────

struct Reply {
    status: u16,
    body: Option<String>,
    headers: Vec<(&'static str, String)>,
}

impl Reply {
    fn json(status: u16, body: String) -> Self {
        Reply { status, body: Some(body), headers: vec![("Content-Type", "application/json".into())] }
    }

    fn text(status: u16, message: &str) -> Self {
        Reply {
            status,
            body: Some(message.to_string()),
            headers: vec![("Content-Type", "text/plain; charset=utf-8".into())],
        }
    }

    fn rpc_error(status: u16, id: Value, code: i64, message: &str) -> Self {
        let body = json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}});
        Self::json(status, body.to_string())
    }

    fn into_response(self) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
        let mut response = tiny_http::Response::from_data(self.body.unwrap_or_default().into_bytes())
            .with_status_code(self.status);
        for (name, value) in self.headers {
            if let Ok(h) = tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()) {
                response.add_header(h);
            }
        }
        response
    }
}

fn header<'a>(request: &'a tiny_http::Request, name: &'static str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
}

/// `Host` must be this loopback endpoint. A rebinding attack arrives with the
/// attacker's host name here even though the TCP peer is 127.0.0.1.
fn host_allowed(host: Option<&str>, port: u16) -> bool {
    let Some(host) = host else { return false };
    let host = host.trim().to_ascii_lowercase();
    host == format!("127.0.0.1:{}", port) || host == format!("localhost:{}", port)
}

/// Browsers always send `Origin` on cross-origin requests. Native clients send
/// none; a page served from this same origin does not exist.
fn origin_allowed(origin: Option<&str>, port: u16) -> bool {
    let Some(origin) = origin else { return true };
    let origin = origin.trim().to_ascii_lowercase();
    origin == format!("http://127.0.0.1:{}", port) || origin == format!("http://localhost:{}", port)
}

fn bearer_token(request: &tiny_http::Request) -> Option<&str> {
    let value = header(request, "Authorization")?.trim();
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// Check the routing headers of a 2026-07-28 request against its body.
fn check_modern_headers(request: &tiny_http::Request, msg: &Value) -> Result<(), String> {
    let meta_version = msg
        .get("params")
        .and_then(|p| p.get("_meta"))
        .and_then(|m| m.get(META_PROTOCOL_VERSION))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if header(request, "MCP-Protocol-Version") != Some(meta_version) {
        return Err(format!(
            "Header mismatch: MCP-Protocol-Version header value '{}' does not match body value '{}'",
            header(request, "MCP-Protocol-Version").unwrap_or(""),
            meta_version
        ));
    }

    let method = msg.get("method").and_then(Value::as_str).unwrap_or_default();
    if header(request, "Mcp-Method") != Some(method) {
        return Err(format!(
            "Header mismatch: Mcp-Method header value '{}' does not match body value '{}'",
            header(request, "Mcp-Method").unwrap_or(""),
            method
        ));
    }

    let expected = msg.get("params").and_then(|p| proto::request_name(method, p));
    if let Some(expected) = expected.and_then(|e| proto::decode_header_value(&e)) {
        let sent = header(request, "Mcp-Name").and_then(proto::decode_header_value);
        if sent.as_deref() != Some(expected.as_str()) {
            return Err(format!(
                "Header mismatch: Mcp-Name header value '{}' does not match body value '{}'",
                sent.unwrap_or_default(),
                expected
            ));
        }
    }
    Ok(())
}

fn respond(request: &mut tiny_http::Request, ctx: &Context, rt: &tokio::runtime::Runtime) -> Reply {
    if !host_allowed(header(request, "Host"), ctx.port) || !origin_allowed(header(request, "Origin"), ctx.port) {
        return Reply::text(403, "Forbidden");
    }
    let path = request.url().split('?').next().unwrap_or_default();
    if path != ENDPOINT_PATH {
        return Reply::text(404, "Not found");
    }
    if *request.method() != tiny_http::Method::Post {
        let mut reply = Reply::text(405, "Method not allowed: this endpoint accepts POST only");
        reply.headers.push(("Allow", "POST".into()));
        return reply;
    }

    // Authenticate before reading the body: unauthenticated callers do not get
    // to make us buffer or parse anything.
    let client = {
        let Some(token) = bearer_token(request) else {
            return unauthorized();
        };
        let conn = match ctx.db.lock() {
            Ok(c) => c,
            Err(_) => return Reply::text(500, "Database unavailable"),
        };
        match clients::authenticate(&conn, token) {
            Ok(Some(client)) => client,
            Ok(None) => return unauthorized(),
            Err(e) => {
                log::warn!("MCP HTTP: token check failed: {}", e);
                return Reply::text(500, "Token check failed");
            }
        }
    };

    if request.body_length().is_some_and(|n| n > MAX_BODY_BYTES) {
        return Reply::text(413, "Request body too large");
    }
    let mut body = String::new();
    let read = request
        .as_reader()
        .take(MAX_BODY_BYTES as u64 + 1)
        .read_to_string(&mut body);
    if read.is_err() {
        return Reply::rpc_error(400, Value::Null, -32700, "Parse error: body is not UTF-8");
    }
    if body.len() > MAX_BODY_BYTES {
        return Reply::text(413, "Request body too large");
    }

    if let Ok(msg) = serde_json::from_str::<Value>(&body) {
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let is_modern = msg
            .get("params")
            .and_then(|p| p.get("_meta"))
            .and_then(|m| m.get(META_PROTOCOL_VERSION))
            .is_some();
        if is_modern {
            if let Err(message) = check_modern_headers(request, &msg) {
                return Reply::rpc_error(400, id, ERR_HEADER_MISMATCH, &message);
            }
        } else if let Some(version) = header(request, "MCP-Protocol-Version") {
            // A handshake-era client repeats its negotiated version on every
            // request after `initialize`.
            if !proto::supported_versions().contains(&version) {
                let body = json!({"jsonrpc": "2.0", "id": id, "error": {
                    "code": ERR_UNSUPPORTED_PROTOCOL_VERSION,
                    "message": "Unsupported protocol version",
                    "data": {"supported": proto::supported_versions(), "requested": version},
                }});
                return Reply::json(400, body.to_string());
            }
        }
    }

    // Resolve the vault per request, so switching vaults in the app applies here
    // without restarting the endpoint.
    let vaults = match ctx.db.lock() {
        Ok(conn) => resolve_vaults(&conn, &[]),
        Err(_) => return Reply::text(500, "Database unavailable"),
    };
    let (vault_path, all_vault_paths) = match vaults {
        Ok(v) => v,
        Err(e) => return Reply::text(503, &e.to_string()),
    };
    let state = McpServerState::new(ctx.db.clone(), vault_path, all_vault_paths).for_client(&client);

    match handle_message(&state, rt, &body) {
        // Notifications are accepted without a body.
        None => Reply { status: 202, body: None, headers: vec![] },
        Some(response) => {
            let status = match serde_json::from_str::<Value>(&response)
                .ok()
                .and_then(|v| v.get("error")?.get("code")?.as_i64())
            {
                // Protocol-level failures are HTTP 400; tool errors and ordinary
                // JSON-RPC errors travel in a 200 like any other response.
                Some(ERR_HEADER_MISMATCH | ERR_MISSING_CLIENT_CAPABILITY | ERR_UNSUPPORTED_PROTOCOL_VERSION) => 400,
                Some(-32700 | -32600) => 400,
                _ => 200,
            };
            Reply::json(status, response)
        }
    }
}

fn unauthorized() -> Reply {
    let mut reply = Reply::text(401, "Unauthorized: send Authorization: Bearer <token> of a registered client");
    reply.headers.push(("WWW-Authenticate", "Bearer realm=\"ZettelAgent\"".into()));
    reply
}

// ── Tauri commands ─────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpHttpStatus {
    /// What the user chose (persisted).
    pub enabled: bool,
    /// Whether the endpoint is actually listening right now.
    pub running: bool,
    pub port: u16,
    pub url: String,
    /// Why it is not running although enabled (e.g. port in use).
    pub error: Option<String>,
}

fn current_status(conn: &Connection) -> McpHttpStatus {
    let (enabled, configured_port) = configured(conn);
    let slot = slot().lock().unwrap_or_else(|e| e.into_inner());
    let port = slot.running.as_ref().map_or(configured_port, Running::port);
    McpHttpStatus {
        enabled,
        running: slot.running.is_some(),
        port,
        url: endpoint_url(port),
        error: slot.last_error.clone(),
    }
}

#[tauri::command]
pub fn mcp_http_status(state: tauri::State<'_, crate::AppState>) -> Result<McpHttpStatus, String> {
    let conn = state.db.lock().map_err(|e| e.to_string())?;
    Ok(current_status(&conn))
}

/// Turn the endpoint on or off, optionally moving it to another port. The
/// choice is saved and applies at the next launch too. A failure to bind is
/// reported in the returned status, not as an error, so the UI can show it.
#[tauri::command]
pub fn mcp_http_configure(
    state: tauri::State<'_, crate::AppState>,
    enabled: bool,
    port: Option<u16>,
) -> Result<McpHttpStatus, String> {
    if let Some(p) = port {
        if p < 1024 {
            return Err("Port must be between 1024 and 65535".to_string());
        }
    }
    let port = {
        let conn = state.db.lock().map_err(|e| e.to_string())?;
        crate::db::schema::set_setting(&conn, SETTING_ENABLED, if enabled { "true" } else { "false" })
            .map_err(|e| e.to_string())?;
        if let Some(p) = port {
            crate::db::schema::set_setting(&conn, SETTING_PORT, &p.to_string()).map_err(|e| e.to_string())?;
        }
        configured(&conn).1
    };

    if enabled {
        start_global(state.db.clone(), port);
    } else {
        stop_global();
    }

    let conn = state.db.lock().map_err(|e| e.to_string())?;
    Ok(current_status(&conn))
}

#[tauri::command]
pub fn mcp_http_clients(state: tauri::State<'_, crate::AppState>) -> Result<Vec<clients::McpClient>, String> {
    let conn = state.db.lock().map_err(|e| e.to_string())?;
    clients::list_clients(&conn).map_err(|e| e.to_string())
}

/// A just-registered client, with the only copy of its token and ready-to-paste
/// setup for common clients.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatedMcpClient {
    pub client: clients::McpClient,
    pub token: String,
    pub url: String,
    /// `claude mcp add …` for Claude Code.
    pub claude_code_command: String,
    /// `mcpServers` JSON for clients configured by file (Cursor and others).
    pub json_config: String,
}

fn setup_snippets(url: &str, token: &str) -> (String, String) {
    let command = format!(
        "claude mcp add --transport http zettelagent {} --header \"Authorization: Bearer {}\"",
        url, token
    );
    let config = json!({
        "mcpServers": {
            "zettelagent": {
                "type": "http",
                "url": url,
                "headers": { "Authorization": format!("Bearer {}", token) },
            }
        }
    });
    (command, serde_json::to_string_pretty(&config).unwrap_or_default())
}

#[tauri::command]
pub fn mcp_http_create_client(
    state: tauri::State<'_, crate::AppState>,
    name: String,
    read_only: bool,
) -> Result<CreatedMcpClient, String> {
    let conn = state.db.lock().map_err(|e| e.to_string())?;
    let (client, token) = clients::create_client(&conn, &name, read_only).map_err(|e| e.to_string())?;
    let url = current_status(&conn).url;
    let (claude_code_command, json_config) = setup_snippets(&url, &token);
    Ok(CreatedMcpClient { client, token, url, claude_code_command, json_config })
}

#[tauri::command]
pub fn mcp_http_revoke_client(state: tauri::State<'_, crate::AppState>, id: String) -> Result<(), String> {
    let conn = state.db.lock().map_err(|e| e.to_string())?;
    match clients::revoke_client(&conn, &id).map_err(|e| e.to_string())? {
        true => Ok(()),
        false => Err(format!("No MCP client with id {}", id)),
    }
}

#[cfg(test)]
mod tests;
