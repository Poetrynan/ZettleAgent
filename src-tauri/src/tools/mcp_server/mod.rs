//! MCP **server** — exposes the user's vault to external MCP clients
//! (Claude Desktop, Cursor, …) so they can search and read the knowledge base.
//!
//! This is the mirror of [`crate::tools::mcp_client`]: that module lets *us* talk
//! to other people's MCP servers; this one lets other people's agents talk to
//! *us*. Both speak hand-rolled JSON-RPC 2.0 over serde_json — there is no MCP
//! SDK crate in the tree, and adding one just for the server half would mean two
//! protocol implementations. The framing here intentionally matches the client's
//! (`"2024-11-05"` protocol version, `{jsonrpc,id,method,params}` requests,
//! `{jsonrpc,id,result|error}` responses); the request/response structs in
//! `mcp_client` are the *client-side* mirror (Serialize request / Deserialize
//! response), so the server needs the opposite derives and defines its own thin
//! envelope rather than contorting those.
//!
//! ## What is exposed
//! - **Tools**:
//!   - Read-only search & retrieval: dispatched straight through [`crate::tools::internal_tools::try_execute`].
//!   - Proposal writes: external agents may stage proposed notes, edits, and relations via [`crate::knowledge::changeset`].
//! - **Resources**: every note as a `zettel://` URI (see [`uri`]).
//! - **Prompts**: a couple of Zettelkasten method templates.
//!
//! ## Zero Silent Writes & Safe Proposals (the write-approval solution)
//! Direct destructive writes (`create_note`, `edit_note`, etc.) are blocked over stdio MCP because
//! an external client cannot respond to interactive in-app approval dialogs.
//!
//! Instead, ZettelAgent provides **Proposal-based Writes** (`propose_create_note`,
//! `propose_edit_note`, `propose_relation`):
//! - Operations are staged in SQLite as a pending ChangeSet (`actor: "mcp:external"`, `state: "proposed"`).
//! - The user reviews diffs and approves or rejects proposals inside the desktop UI (Knowledge Center -> Change Review).
//! - The external client queries `get_proposal_status` with `changeset_id` to track approval and commit progress.
//! - Zero silent vault overwrites occur without explicit human consent.
//!
//! ## stdio hygiene
//! In stdio mode **stdout carries protocol frames only**. Every log line goes to
//! stderr (`log::*` → `env_logger`, which defaults to stderr). A stray `println!`
//! would corrupt the JSON-RPC stream — the single most common way an MCP stdio
//! server breaks — so there are none in the serve loop.

pub mod clients;
pub mod http;
pub mod uri;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

use crate::knowledge::changeset::{self, NewChangeSet, NewOp, RelationOp};
use crate::knowledge::object_store;
use crate::knowledge::types::{ChangeOpKind, ChangeSetState, ObjectKind, SourceRef};
use crate::tools::internal_tools::helpers::{normalize_db_path, resolve_path_multi_vault};

use crate::tools::mcp_protocol::{
    self as proto, ERR_UNSUPPORTED_PROTOCOL_VERSION, LATEST_LEGACY_VERSION, LEGACY_VERSIONS,
    META_CLIENT_CAPABILITIES, META_PROTOCOL_VERSION, META_SERVER_INFO, MODERN_VERSION,
    RESULT_COMPLETE,
};

/// Which lifecycle a single request is using. Decided per request, never
/// remembered: a 2026-07-28 client may interleave freely, and a legacy client's
/// requests simply carry no per-request version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Era {
    /// No `_meta` protocol version: handshake-era semantics (2025-11-25 and older).
    Legacy,
    /// `_meta` declares 2026-07-28: stateless semantics, `resultType` on results.
    Modern,
}

/// How long a client may cache each list result (2026-07-28 `ttlMs`). Tools and
/// prompts are compiled in, so they only change across app upgrades. Resources
/// mirror the vault, which changes constantly: 0 tells the client to re-list.
const TOOLS_TTL_MS: u64 = 3_600_000;
const PROMPTS_TTL_MS: u64 = 3_600_000;
const DISCOVER_TTL_MS: u64 = 3_600_000;
const RESOURCES_TTL_MS: u64 = 0;

// ── JSON-RPC 2.0 error codes (spec §5.1) ──────────────────────────────────
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;

/// The tools we expose to external clients.
///
/// Deliberately a *hand-picked* subset, not "everything read-only": each entry
/// is (1) classified read-only by [`crate::llm::approval::is_read_only_tool`] and
/// (2) pure retrieval that needs no `LlmConfig` (so we can dispatch with a
/// default config and never make a surprise outbound LLM call on a client's
/// behalf). A unit test enforces the read-only half of that invariant.
const EXPOSED_TOOLS: &[&str] = &[
    "search_notes",       // hybrid FTS+vector search — search_ops.rs:23
    "read_note",          // note_ops.rs:10 (path-safe via resolve_path_multi_vault)
    "list_notes",         // search_ops.rs:237
    "find_similar_notes", // vector neighbours — search_ops.rs:310
    "search_by_tag",      // search_ops.rs:390
    "get_backlinks",      // Zettelkasten link following — graph_ops.rs:170
    "get_note_tags",      // graph_ops.rs:240
    "get_note_metadata",  // graph_ops.rs:308
];

/// Proposal-based write and review tools available to external MCP clients.
pub const PROPOSAL_TOOLS: &[&str] = &[
    "propose_create_note",
    "propose_edit_note",
    "propose_relation",
    "get_proposal_status",
];

/// ChangeSet actor for proposals from external MCP clients. Proposals from a
/// registered HTTP client append its name (`mcp:external:<name>`).
pub const MCP_ACTOR: &str = "mcp:external";

/// Whether a ChangeSet was proposed by an external MCP client (any transport),
/// i.e. whether approving it in the app should apply it.
pub fn is_mcp_actor(actor: &str) -> bool {
    actor == MCP_ACTOR
        || actor
            .strip_prefix(MCP_ACTOR)
            .is_some_and(|rest| rest.starts_with(':'))
}

/// Shared server state. Mirrors what `execute_tool` receives in-app: a DB handle
/// plus the vault list that bounds every path.
pub struct McpServerState {
    pub db: Arc<Mutex<Connection>>,
    /// Primary vault (containment fallback + default create root, though we never
    /// create here).
    pub vault_path: String,
    /// All vault roots a path may legally resolve inside.
    pub all_vault_paths: Vec<String>,
    /// Recorded as the actor of every proposal this caller stages.
    pub actor: String,
    /// `false` for read-only clients: proposal-writing tools are neither listed
    /// nor callable. Status queries stay available.
    pub allow_proposals: bool,
}

impl McpServerState {
    pub fn new(db: Arc<Mutex<Connection>>, vault_path: String, all_vault_paths: Vec<String>) -> Self {
        Self {
            db,
            vault_path,
            all_vault_paths,
            actor: MCP_ACTOR.to_string(),
            allow_proposals: true,
        }
    }

    /// Scope this state to one registered HTTP client.
    pub fn for_client(mut self, client: &clients::McpClient) -> Self {
        self.actor = client.actor();
        self.allow_proposals = !client.read_only;
        self
    }
}

/// Proposal tools that stage changes (everything in [`PROPOSAL_TOOLS`] except
/// the status query).
fn is_proposal_writer(name: &str) -> bool {
    PROPOSAL_TOOLS.contains(&name) && name != "get_proposal_status"
}

// ── JSON-RPC envelope ─────────────────────────────────────────────────────

/// `{"jsonrpc":"2.0","id":<id>,"result":<result>}`
fn success(id: Value, result: Value) -> String {
    // `to_string` on a Value cannot fail for these shapes, but fall back rather
    // than unwrap: a panic in the serve loop would kill the connection.
    serde_json::to_string(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
        .unwrap_or_else(|_| r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"serialize failed"}}"#.to_string())
}

/// `{"jsonrpc":"2.0","id":<id>,"error":{code,message}}`
fn failure(id: Value, code: i64, message: &str) -> String {
    serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message},
    }))
    .unwrap_or_else(|_| r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"serialize failed"}}"#.to_string())
}

/// MCP `tools/call` / `resources/read` payloads are always a content array.
fn text_content(text: String, is_error: bool) -> Value {
    json!({
        "content": [{"type": "text", "text": text}],
        "isError": is_error,
    })
}

// ── Dispatcher ────────────────────────────────────────────────────────────

/// Handle one JSON-RPC message.
///
/// Returns `Some(response_json)` for requests and `None` for notifications and
/// blank lines. Notifications get **no** reply even when malformed — JSON-RPC
/// §4.1 forbids responding to them, and a client that receives an unsolicited
/// frame for its `notifications/initialized` will usually drop the session.
///
/// `rt` is used to drive [`crate::tools::internal_tools::try_execute`], which is
/// `async` because *some* tools in the catalogue are; every tool in
/// [`EXPOSED_TOOLS`] is synchronous underneath, so this never actually parks.
pub fn handle_message(
    state: &McpServerState,
    rt: &tokio::runtime::Runtime,
    raw: &str,
) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let msg: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        // Unparseable input has no recoverable id, so the spec says reply with
        // id = null and -32700.
        Err(e) => {
            log::warn!("MCP server: parse error: {}", e);
            return Some(failure(Value::Null, PARSE_ERROR, "Parse error: invalid JSON"));
        }
    };

    // A batch (top-level array) is legal JSON-RPC but not used by MCP; refuse
    // explicitly instead of silently ignoring half of it.
    if !msg.is_object() {
        return Some(failure(
            Value::Null,
            INVALID_REQUEST,
            "Invalid Request: expected a JSON-RPC object (batches are not supported)",
        ));
    }

    // Absent `id` == notification. `id: null` is technically a request with a
    // null id; treat it as a request so the client still gets its reply.
    let is_notification = msg.get("id").is_none();
    let id = msg.get("id").cloned().unwrap_or(Value::Null);

    let method = match msg.get("method").and_then(|m| m.as_str()) {
        Some(m) => m,
        None => {
            if is_notification {
                return None;
            }
            return Some(failure(id, INVALID_REQUEST, "Invalid Request: missing 'method'"));
        }
    };

    let params = msg.get("params").cloned().unwrap_or(json!({}));

    if is_notification {
        // The only notifications we care about are lifecycle pings; everything
        // else is safely ignorable per spec.
        log::debug!("MCP server: notification '{}'", method);
        return None;
    }

    let era = match request_era(method, &params) {
        Ok(era) => era,
        Err(error) => return Some(failure_with(id, error)),
    };

    let outcome: Result<Value, (i64, String)> = match method {
        // `initialize` is how a handshake-era client opens; a dual-era server
        // keeps answering it (spec: "MAY implement both behaviors").
        "initialize" => Ok(initialize_result(&params)),
        "server/discover" => Ok(discover_result()),
        // Removed from 2026-07-28 but harmless to keep answering, and legacy
        // clients still rely on it as a liveness probe.
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tools_list_result(state.allow_proposals)),
        "tools/call" => handle_tools_call(state, rt, &params),
        "resources/list" => handle_resources_list(state, &params),
        "resources/read" => handle_resources_read(state, rt, &params),
        "prompts/list" => Ok(prompts_list_result()),
        "prompts/get" => handle_prompts_get(&params),
        other => Err((
            METHOD_NOT_FOUND,
            format!("Method not found: {}", other),
        )),
    };

    Some(match outcome {
        Ok(result) => success(id, finish_result(era, method, result)),
        Err((code, message)) => failure(id, code, &message),
    })
}

/// A JSON-RPC error that carries `data` (the plain [`failure`] has none).
struct RpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

fn failure_with(id: Value, error: RpcError) -> String {
    let mut body = json!({"code": error.code, "message": error.message});
    if let Some(data) = error.data {
        body["data"] = data;
    }
    serde_json::to_string(&json!({"jsonrpc": "2.0", "id": id, "error": body}))
        .unwrap_or_else(|_| r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"serialize failed"}}"#.to_string())
}

/// Classify one request and validate its per-request metadata.
///
/// A request whose `params._meta` declares a protocol version is modern; the
/// version must be one we serve statelessly and the (required) client
/// capabilities object must be present. A request without one is legacy, except
/// `server/discover`, which only exists in the modern era and so must say which
/// version it speaks.
fn request_era(method: &str, params: &Value) -> Result<Era, RpcError> {
    let meta = params.get("_meta");
    let declared = meta.and_then(|m| m.get(META_PROTOCOL_VERSION));

    let Some(declared) = declared else {
        if method == "server/discover" {
            return Err(RpcError {
                code: INVALID_PARAMS,
                message: format!("Invalid params: server/discover requires _meta[\"{}\"]", META_PROTOCOL_VERSION),
                data: None,
            });
        }
        return Ok(Era::Legacy);
    };

    let version = declared.as_str().unwrap_or_default();
    if version != MODERN_VERSION {
        // Includes a handshake-era version sent per request: those revisions
        // negotiate through `initialize`, not `_meta`.
        return Err(RpcError {
            code: ERR_UNSUPPORTED_PROTOCOL_VERSION,
            message: "Unsupported protocol version".to_string(),
            data: Some(json!({
                "supported": proto::supported_versions(),
                "requested": declared,
            })),
        });
    }

    // Servers MUST NOT infer capabilities from earlier requests, so a modern
    // request without them is malformed rather than "same as last time".
    if !meta
        .and_then(|m| m.get(META_CLIENT_CAPABILITIES))
        .is_some_and(Value::is_object)
    {
        return Err(RpcError {
            code: INVALID_PARAMS,
            message: format!("Invalid params: missing _meta[\"{}\"]", META_CLIENT_CAPABILITIES),
            data: None,
        });
    }

    Ok(Era::Modern)
}

/// Decorate a successful result for its era.
///
/// Modern results all carry `resultType`, identify the server in `_meta`, and
/// list results state how long they may be cached. Legacy results are left
/// exactly as handshake-era clients expect them.
fn finish_result(era: Era, method: &str, mut result: Value) -> Value {
    if era != Era::Modern {
        return result;
    }
    let Some(obj) = result.as_object_mut() else {
        return result;
    };
    obj.entry("resultType").or_insert_with(|| json!(RESULT_COMPLETE));

    let meta = obj.entry("_meta").or_insert_with(|| json!({}));
    if let Some(meta) = meta.as_object_mut() {
        meta.entry(META_SERVER_INFO).or_insert_with(proto::implementation_info);
    }

    // Tools and prompts are the same for every caller. Resources are this
    // user's notes, so a shared cache must not hold them.
    let cache = match method {
        "tools/list" => Some((TOOLS_TTL_MS, "public")),
        "prompts/list" => Some((PROMPTS_TTL_MS, "public")),
        "resources/list" => Some((RESOURCES_TTL_MS, "private")),
        _ => None,
    };
    if let Some((ttl, scope)) = cache {
        obj.entry("ttlMs").or_insert_with(|| json!(ttl));
        obj.entry("cacheScope").or_insert_with(|| json!(scope));
    }
    result
}

// ── initialize / server/discover ────────────────────────────────────────────

const SERVER_INSTRUCTIONS: &str = "Access to a ZettelAgent knowledge vault. Use `search_notes` for hybrid semantic+keyword search, `read_note` to fetch a note by path, and the `zettel://` resources to browse notes. For writes, use proposal tools (`propose_create_note`, `propose_edit_note`, `propose_relation`) to stage changes for human review in ZettelAgent desktop, and `get_proposal_status` to query review status. Direct silent overwrites are blocked by design.";

fn server_capabilities() -> Value {
    // Empty objects = "supported, no sub-features". We do not emit
    // list-changed notifications, so no `listChanged: true`.
    json!({
        "tools": {},
        "resources": {},
        "prompts": {},
    })
}

/// Legacy version negotiation: echo the client's version when we speak it,
/// otherwise offer our newest handshake-era version and let the client decide.
fn negotiate_legacy_version(requested: Option<&str>) -> &'static str {
    requested
        .and_then(|r| LEGACY_VERSIONS.iter().copied().find(|v| *v == r))
        .unwrap_or(LATEST_LEGACY_VERSION)
}

fn initialize_result(params: &Value) -> Value {
    let requested = params.get("protocolVersion").and_then(|v| v.as_str());
    json!({
        "protocolVersion": negotiate_legacy_version(requested),
        "capabilities": server_capabilities(),
        "serverInfo": proto::implementation_info(),
        "instructions": SERVER_INSTRUCTIONS,
    })
}

/// `server/discover` (2026-07-28): what `initialize` used to report, in one
/// stateless call. Identity goes in `_meta`, added by [`finish_result`].
fn discover_result() -> Value {
    json!({
        "supportedVersions": proto::supported_versions(),
        "capabilities": server_capabilities(),
        "instructions": SERVER_INSTRUCTIONS,
        "ttlMs": DISCOVER_TTL_MS,
        "cacheScope": "public",
    })
}

// ── tools/list + tools/call ────────────────────────────────────────────────

fn tools_list_result(allow_proposals: bool) -> Value {
    // Reuse the in-app tool schemas verbatim so descriptions/params never drift
    // from what the internal agent sees. We only project the exposed subset and
    // rename `parameters` → `inputSchema` (the one field name MCP and the
    // OpenAI-style `ToolDef` disagree on).
    let defs = crate::tools::internal_tools::get_internal_tool_defs();
    let mut tools: Vec<Value> = defs
        .into_iter()
        .filter(|d| EXPOSED_TOOLS.contains(&d.function.name.as_str()))
        .map(|d| {
            json!({
                "name": d.function.name,
                "description": d.function.description,
                "inputSchema": d.function.parameters,
                // Every exposed internal tool is pure retrieval over the local
                // index (a unit test enforces it), so clients may auto-approve.
                "annotations": tool_annotations(true),
            })
        })
        .collect();

    let proposal_tools = proposal_tool_defs().into_iter().filter(|t| {
        allow_proposals || !is_proposal_writer(t["name"].as_str().unwrap_or(""))
    });
    tools.extend(proposal_tools.map(|mut t| {
        let read_only = t["name"] == json!("get_proposal_status");
        t["annotations"] = tool_annotations(read_only);
        t
    }));
    // Deterministic order (2026-07-28 SHOULD): clients diff and cache this list.
    tools.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    json!({ "tools": tools })
}

/// MCP tool annotations. They are hints, but accurate ones let clients decide
/// what to auto-approve.
///
/// Proposal tools are not read-only (they stage a ChangeSet row), yet they are
/// **not destructive**: nothing reaches the vault until the user approves it in
/// the app. None of our tools reach outside the local vault (`openWorldHint`).
fn tool_annotations(read_only: bool) -> Value {
    if read_only {
        json!({ "readOnlyHint": true, "openWorldHint": false })
    } else {
        json!({
            "readOnlyHint": false,
            "destructiveHint": false,
            "idempotentHint": false,
            "openWorldHint": false,
        })
    }
}

fn proposal_tool_defs() -> Vec<Value> {
    vec![
        json!({
            "name": "propose_create_note",
            "description": "Propose creating a new Markdown note in the vault. Staged as a pending ChangeSet in ZettelAgent for human review and approval (Zero-Silent-Overwrite). The file is NOT written to disk until approved by the user.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative path (or vault-rooted path) for the new note. Must end with .md, e.g. 'concepts/entropy.md'."
                    },
                    "content": {
                        "type": "string",
                        "description": "Markdown body content of the proposed note."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Optional human-readable explanation of why this note is being proposed."
                    },
                    "tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of initial tags to associate with the note."
                    }
                },
                "required": ["path", "content"]
            }
        }),
        json!({
            "name": "propose_edit_note",
            "description": "Propose modifying an existing Markdown note in the vault. Staged as a pending ChangeSet diff in ZettelAgent for human review. Existing file contents are never overwritten silently.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to the existing note to modify (relative to vault root or stored path)."
                    },
                    "new_content": {
                        "type": "string",
                        "description": "Complete new Markdown content for the note."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Optional explanation of the proposed modifications."
                    }
                },
                "required": ["path", "new_content"]
            }
        }),
        json!({
            "name": "propose_relation",
            "description": "Propose establishing a typed semantic relation (edge) between two notes in the knowledge graph. Staged as a ChangeSet for user review before linking.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source_path": {
                        "type": "string",
                        "description": "Path of the source note (origin of relation)."
                    },
                    "target_path": {
                        "type": "string",
                        "description": "Path of the target note (destination of relation)."
                    },
                    "relation_type": {
                        "type": "string",
                        "description": "Semantic relation type: 'supports', 'contradicts', 'depends_on', 'related', 'extends', or 'example_of'."
                    },
                    "confidence": {
                        "type": "number",
                        "description": "Confidence score between 0.0 and 1.0 (defaults to 0.8)."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Optional rationale explaining why this relation holds."
                    }
                },
                "required": ["source_path", "target_path", "relation_type"]
            }
        }),
        json!({
            "name": "get_proposal_status",
            "description": "Check the review and execution status of a previously submitted ChangeSet proposal (e.g. 'proposed', 'previewed', 'approved', 'committed', 'rejected', 'conflicted').",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "changeset_id": {
                        "type": "string",
                        "description": "The unique identifier of the changeset returned when proposed."
                    }
                },
                "required": ["changeset_id"]
            }
        }),
    ]
}

fn handle_tools_call(
    state: &McpServerState,
    rt: &tokio::runtime::Runtime,
    params: &Value,
) -> Result<Value, (i64, String)> {
    let name = params
        .get("name")
        .and_then(|n| n.as_str())
        .ok_or((INVALID_PARAMS, "Invalid params: missing tool 'name'".to_string()))?;

    // MCP nests the args under `arguments`; try_execute wants a JSON string.
    let args = params.get("arguments").cloned().unwrap_or(json!({}));

    if PROPOSAL_TOOLS.contains(&name) {
        if !state.allow_proposals && is_proposal_writer(name) {
            return Err((
                INVALID_PARAMS,
                format!("Tool '{}' is not available: this client is read-only.", name),
            ));
        }
        return match name {
            "propose_create_note" => handle_propose_create_note(state, &args),
            "propose_edit_note" => handle_propose_edit_note(state, &args),
            "propose_relation" => handle_propose_relation(state, &args),
            "get_proposal_status" => handle_get_proposal_status(state, &args),
            other => Err((INTERNAL_ERROR, format!("Unhandled proposal tool '{}'", other))),
        };
    }

    // Gate on the exposed allow-list *before* touching the dispatcher. This is
    // the enforcement point for read-only: a client asking for `create_note`
    // (or any un-exposed / direct write tool) is refused here, never dispatched.
    if !EXPOSED_TOOLS.contains(&name) {
        return Err((
            INVALID_PARAMS,
            format!("Unknown or unavailable tool '{}'. Direct writes are disabled; use proposal tools (propose_create_note, propose_edit_note, propose_relation) or call tools/list.", name),
        ));
    }

    let args_str = args.to_string();

    // Default LlmConfig is fine: every exposed tool is pure retrieval and never
    // consults it. Dispatch through `internal_tools::try_execute` directly —
    // NOT `tools::execute_tool` — to keep the MCP *client* branch (and its
    // comctl32/TaskDialog link dependency) out of this call graph, exactly as
    // the note in tools/mod.rs's test explains.
    let config = crate::llm::LlmConfig::default();
    let dispatched = rt.block_on(crate::tools::internal_tools::try_execute(
        name,
        &args_str,
        &state.db,
        &state.vault_path,
        &state.all_vault_paths,
        &config,
    ));

    match dispatched {
        // Tool error (bad path, missing note, …) is a *tool* result with
        // isError:true, not a protocol error — that is how MCP clients surface
        // it to their model without aborting the session.
        Some(Ok(text)) => Ok(text_content(text, false)),
        Some(Err(e)) => Ok(text_content(format!("Error: {}", e), true)),
        // Should be unreachable given the allow-list, but map it honestly.
        None => Err((INTERNAL_ERROR, format!("Tool '{}' is not dispatchable", name))),
    }
}

// ── Proposal Handlers ──────────────────────────────────────────────────────

fn handle_propose_create_note(
    state: &McpServerState,
    args: &Value,
) -> Result<Value, (i64, String)> {
    let path = match args.get("path").and_then(|p| p.as_str()) {
        Some(p) if !p.trim().is_empty() => p.trim(),
        _ => return Ok(text_content("Error: Missing required parameter 'path'".to_string(), true)),
    };

    if path.contains("..") || path.contains('\0') {
        return Ok(text_content("Security error: Path cannot contain '..' traversal or null bytes".to_string(), true));
    }

    if !path.to_lowercase().ends_with(".md") {
        return Ok(text_content("Error: Note path must end with .md".to_string(), true));
    }

    let content = match args.get("content").and_then(|c| c.as_str()) {
        Some(c) => c,
        None => return Ok(text_content("Error: Missing required parameter 'content'".to_string(), true)),
    };

    let reason = args.get("reason").and_then(|r| r.as_str()).map(|s| s.to_string());

    let resolved = match resolve_path_multi_vault(path, &state.vault_path, &state.all_vault_paths) {
        Ok(p) => p,
        Err(e) => return Ok(text_content(format!("Security / path error: {}", e), true)),
    };

    if resolved.exists() {
        return Ok(text_content(
            format!("File already exists at '{}'. Use propose_edit_note to propose modifications.", path),
            true,
        ));
    }

    let stored_path = normalize_db_path(&resolved);

    let conn = state.db.lock().map_err(|_| (INTERNAL_ERROR, "DB lock error".to_string()))?;

    let existing_db: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM files WHERE path = ?1 COLLATE NOCASE",
            params![&stored_path],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| (INTERNAL_ERROR, e.to_string()))?;

    if existing_db.is_some() {
        return Ok(text_content(
            format!("Note already indexed in database at '{}'. Use propose_edit_note instead.", path),
            true,
        ));
    }

    let mut new_cs = NewChangeSet::new(state.actor.clone());
    new_cs.intent = Some(format!("External MCP proposal: create note '{}'", path));
    new_cs.scopes = state.all_vault_paths.clone();

    let cs = match changeset::propose(&conn, &new_cs) {
        Ok(cs) => cs,
        Err(e) => return Ok(text_content(format!("Failed to stage proposal: {}", e), true)),
    };

    let op = NewOp {
        op_kind: ChangeOpKind::Create,
        target_object_id: None,
        legacy_path: Some(stored_path.clone()),
        legacy_chunk_id: None,
        new_content: Some(content.to_string()),
        patch: None,
        reason: reason.clone().or_else(|| Some("Created via MCP external proposal".to_string())),
        evidence_ids: Vec::new(),
        tool_name: "propose_create_note".to_string(),
        target_kind: ObjectKind::Document,
        side_effects: None,
        observed_read: None,
    };

    let add_res = match changeset::add_op(&conn, &cs.id, &new_cs.scopes, &op) {
        Ok(res) => res,
        Err(e) => return Ok(text_content(format!("Failed to add operation: {}", e), true)),
    };

    if let Err(refusal) = add_res {
        return Ok(text_content(format!("Proposal refused: {}", refusal.message()), true));
    }

    let dry_run = match changeset::dry_run(&conn, &cs.id) {
        Ok(report) => report,
        Err(e) => return Ok(text_content(format!("Dry run failed: {}", e), true)),
    };

    let status_str = if dry_run.has_conflicts {
        "conflicted"
    } else {
        "previewed"
    };

    let payload = json!({
        "changeset_id": cs.id,
        "status": status_str,
        "action": "create_note",
        "path": stored_path,
        "has_conflicts": dry_run.has_conflicts,
        "message": "Note creation proposal staged successfully. Awaiting human review in ZettelAgent.",
        "review_hint": "Open ZettelAgent desktop (Knowledge Center -> Change Review) to inspect diff and approve. Use get_proposal_status with this changeset_id to track review and commit status."
    });

    Ok(text_content(serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()), false))
}

fn handle_propose_edit_note(
    state: &McpServerState,
    args: &Value,
) -> Result<Value, (i64, String)> {
    let path = match args.get("path").and_then(|p| p.as_str()) {
        Some(p) if !p.trim().is_empty() => p.trim(),
        _ => return Ok(text_content("Error: Missing required parameter 'path'".to_string(), true)),
    };

    if path.contains("..") || path.contains('\0') {
        return Ok(text_content("Security error: Path cannot contain '..' traversal or null bytes".to_string(), true));
    }

    let new_content = match args.get("new_content").and_then(|c| c.as_str()) {
        Some(c) => c,
        None => return Ok(text_content("Error: Missing required parameter 'new_content'".to_string(), true)),
    };

    let reason = args.get("reason").and_then(|r| r.as_str()).map(|s| s.to_string());

    let resolved = match resolve_path_multi_vault(path, &state.vault_path, &state.all_vault_paths) {
        Ok(p) => p,
        Err(e) => return Ok(text_content(format!("Security / path error: {}", e), true)),
    };

    if !resolved.exists() {
        return Ok(text_content(
            format!("File does not exist: '{}'. Use propose_create_note to propose creating a new note.", path),
            true,
        ));
    }

    let stored_path = normalize_db_path(&resolved);

    let conn = state.db.lock().map_err(|_| (INTERNAL_ERROR, "DB lock error".to_string()))?;

    let target_obj = object_store::find_by_source(&conn, &SourceRef::file(&stored_path)).ok().flatten();
    let target_object_id = target_obj.map(|o| o.id);

    let mut new_cs = NewChangeSet::new(state.actor.clone());
    new_cs.intent = Some(format!("External MCP proposal: edit note '{}'", path));
    new_cs.scopes = state.all_vault_paths.clone();

    let cs = match changeset::propose(&conn, &new_cs) {
        Ok(cs) => cs,
        Err(e) => return Ok(text_content(format!("Failed to stage proposal: {}", e), true)),
    };

    let op = NewOp {
        op_kind: ChangeOpKind::Edit,
        target_object_id,
        legacy_path: Some(stored_path.clone()),
        legacy_chunk_id: None,
        new_content: Some(new_content.to_string()),
        patch: None,
        reason: reason.clone().or_else(|| Some("Edited via MCP external proposal".to_string())),
        evidence_ids: Vec::new(),
        tool_name: "propose_edit_note".to_string(),
        target_kind: ObjectKind::Document,
        side_effects: None,
        observed_read: None,
    };

    let add_res = match changeset::add_op(&conn, &cs.id, &new_cs.scopes, &op) {
        Ok(res) => res,
        Err(e) => return Ok(text_content(format!("Failed to add operation: {}", e), true)),
    };

    if let Err(refusal) = add_res {
        return Ok(text_content(format!("Proposal refused: {}", refusal.message()), true));
    }

    let dry_run = match changeset::dry_run(&conn, &cs.id) {
        Ok(report) => report,
        Err(e) => return Ok(text_content(format!("Dry run failed: {}", e), true)),
    };

    let status_str = if dry_run.has_conflicts {
        "conflicted"
    } else {
        "previewed"
    };

    let payload = json!({
        "changeset_id": cs.id,
        "status": status_str,
        "action": "edit_note",
        "path": stored_path,
        "has_conflicts": dry_run.has_conflicts,
        "message": "Note edit proposal staged successfully. Awaiting human review in ZettelAgent.",
        "review_hint": "Open ZettelAgent desktop (Knowledge Center -> Change Review) to inspect diff and approve. Use get_proposal_status with this changeset_id to track review and commit status."
    });

    Ok(text_content(serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()), false))
}

fn handle_propose_relation(
    state: &McpServerState,
    args: &Value,
) -> Result<Value, (i64, String)> {
    let source_path = match args.get("source_path").and_then(|p| p.as_str()) {
        Some(p) if !p.trim().is_empty() => p.trim(),
        _ => return Ok(text_content("Error: Missing required parameter 'source_path'".to_string(), true)),
    };
    let target_path = match args.get("target_path").and_then(|p| p.as_str()) {
        Some(p) if !p.trim().is_empty() => p.trim(),
        _ => return Ok(text_content("Error: Missing required parameter 'target_path'".to_string(), true)),
    };
    let relation_type = match args.get("relation_type").and_then(|r| r.as_str()) {
        Some(r) if !r.trim().is_empty() => r.trim(),
        _ => return Ok(text_content("Error: Missing required parameter 'relation_type'".to_string(), true)),
    };

    if source_path.contains("..") || target_path.contains("..") || source_path.contains('\0') || target_path.contains('\0') {
        return Ok(text_content("Security error: Path cannot contain '..' traversal or null bytes".to_string(), true));
    }

    let confidence = args.get("confidence").and_then(|c| c.as_f64()).unwrap_or(0.8).clamp(0.0, 1.0);
    let reason = args.get("reason").and_then(|r| r.as_str()).map(|s| s.to_string());

    let res_source = match resolve_path_multi_vault(source_path, &state.vault_path, &state.all_vault_paths) {
        Ok(p) => p,
        Err(e) => return Ok(text_content(format!("Source path error: {}", e), true)),
    };
    let res_target = match resolve_path_multi_vault(target_path, &state.vault_path, &state.all_vault_paths) {
        Ok(p) => p,
        Err(e) => return Ok(text_content(format!("Target path error: {}", e), true)),
    };

    let norm_source = normalize_db_path(&res_source);
    let norm_target = normalize_db_path(&res_target);

    let conn = state.db.lock().map_err(|_| (INTERNAL_ERROR, "DB lock error".to_string()))?;

    // Check if relation already exists
    let exists = changeset::relation_exists(&conn, &norm_source, &norm_target, relation_type).unwrap_or(false);
    if exists {
        return Ok(text_content(
            format!("Relation already exists between '{}' and '{}' with type '{}'", norm_source, norm_target, relation_type),
            true,
        ));
    }

    let rel_payload = RelationOp {
        source_path: norm_source.clone(),
        target_path: norm_target.clone(),
        relation_type: relation_type.to_string(),
        confidence,
        reason: reason.clone(),
        origin: "external_mcp".to_string(),
        old_confidence: None,
        old_reason: None,
        expected_source_version: None,
        expected_target_version: None,
    };

    let patch_str = match serde_json::to_string(&rel_payload) {
        Ok(s) => s,
        Err(e) => return Ok(text_content(format!("Serialization error: {}", e), true)),
    };

    let mut new_cs = NewChangeSet::new(state.actor.clone());
    new_cs.intent = Some(format!("External MCP proposal: relation {} --[{}]--> {}", norm_source, relation_type, norm_target));
    new_cs.scopes = state.all_vault_paths.clone();

    let cs = match changeset::propose(&conn, &new_cs) {
        Ok(cs) => cs,
        Err(e) => return Ok(text_content(format!("Failed to stage proposal: {}", e), true)),
    };

    let op = NewOp {
        op_kind: ChangeOpKind::AddRelation,
        target_object_id: None,
        legacy_path: Some(norm_source.clone()),
        legacy_chunk_id: None,
        new_content: None,
        patch: Some(patch_str),
        reason: reason.clone().or_else(|| Some(format!("Proposed {} relation via MCP", relation_type))),
        evidence_ids: Vec::new(),
        tool_name: "propose_relation".to_string(),
        target_kind: ObjectKind::Relation,
        side_effects: None,
        observed_read: None,
    };

    let add_res = match changeset::add_op(&conn, &cs.id, &new_cs.scopes, &op) {
        Ok(res) => res,
        Err(e) => return Ok(text_content(format!("Failed to add operation: {}", e), true)),
    };

    if let Err(refusal) = add_res {
        return Ok(text_content(format!("Proposal refused: {}", refusal.message()), true));
    }

    let dry_run = match changeset::dry_run(&conn, &cs.id) {
        Ok(report) => report,
        Err(e) => return Ok(text_content(format!("Dry run failed: {}", e), true)),
    };

    let status_str = if dry_run.has_conflicts {
        "conflicted"
    } else {
        "previewed"
    };

    let payload = json!({
        "changeset_id": cs.id,
        "status": status_str,
        "action": "add_relation",
        "source_path": norm_source,
        "target_path": norm_target,
        "relation_type": relation_type,
        "confidence": confidence,
        "has_conflicts": dry_run.has_conflicts,
        "message": "Relation proposal staged successfully. Awaiting human review in ZettelAgent.",
        "review_hint": "Open ZettelAgent desktop (Knowledge Center -> Change Review) to inspect and approve. Use get_proposal_status with this changeset_id to track review and commit status."
    });

    Ok(text_content(serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()), false))
}

fn handle_get_proposal_status(
    state: &McpServerState,
    args: &Value,
) -> Result<Value, (i64, String)> {
    let changeset_id = match args.get("changeset_id").and_then(|id| id.as_str()) {
        Some(id) if !id.trim().is_empty() => id.trim(),
        _ => return Ok(text_content("Error: Missing required parameter 'changeset_id'".to_string(), true)),
    };

    let conn = state.db.lock().map_err(|_| (INTERNAL_ERROR, "DB lock error".to_string()))?;

    let cs = match changeset::get(&conn, changeset_id) {
        Ok(Some(cs)) => cs,
        Ok(None) => return Ok(text_content(format!("ChangeSet with id '{}' not found", changeset_id), true)),
        Err(e) => return Ok(text_content(format!("Error fetching changeset: {}", e), true)),
    };

    let ops = changeset::list_ops(&conn, changeset_id).unwrap_or_default();
    let ops_summary: Vec<Value> = ops
        .iter()
        .map(|op| {
            json!({
                "op_id": op.id,
                "seq": op.seq,
                "op_kind": op.op_kind.as_str(),
                "path": op.legacy_path,
                "reason": op.reason,
            })
        })
        .collect();

    let is_committed = cs.state == ChangeSetState::Committed;
    let is_approved = cs.state == ChangeSetState::Approved;
    let is_rejected = cs.state == ChangeSetState::Rejected;

    let payload = json!({
        "changeset_id": cs.id,
        "actor": cs.actor,
        "state": cs.state.as_str(),
        "intent": cs.intent,
        "is_committed": is_committed,
        "is_approved": is_approved,
        "is_rejected": is_rejected,
        "created_at_ms": cs.created_at_ms,
        "updated_at_ms": cs.updated_at_ms,
        "commit_error": cs.commit_error,
        "ops": ops_summary,
    });

    Ok(text_content(serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()), false))
}

/// Apply an approved MCP proposal ChangeSet to disk and DB, then record its commit.
///
/// This is invoked when the user approves an `mcp:external` proposal in the desktop review UI,
/// turning the staged proposal into actual file modifications and graph edges.
pub fn apply_proposal_changeset(
    conn: &Connection,
    vault_override: Option<&str>,
    changeset_id: &str,
) -> anyhow::Result<usize> {
    let cs = changeset::get(conn, changeset_id)?
        .ok_or_else(|| anyhow::anyhow!("ChangeSet {} not found", changeset_id))?;

    if cs.state != ChangeSetState::Approved {
        anyhow::bail!(
            "ChangeSet {} is in state '{}' - only approved proposals can be applied",
            changeset_id,
            cs.state.as_str()
        );
    }

    let (primary_vault, all_vaults) = if let Some(vo) = vault_override {
        (vo.to_string(), vec![vo.to_string()])
    } else {
        match resolve_vaults(conn, &[]) {
            Ok((p, a)) => (p, a),
            Err(_) => {
                let p: String = conn
                    .query_row(
                        "SELECT scope FROM knowledge_audit WHERE actor = ?1 AND action = 'changeset_proposed' ORDER BY created_at_ms DESC LIMIT 1",
                        params![&cs.actor],
                        |r| r.get(0),
                    )
                    .unwrap_or_default();
                let a = if p.is_empty() { Vec::new() } else { vec![p.clone()] };
                (p, a)
            }
        }
    };

    let ops = changeset::list_ops(conn, changeset_id)?;
    for op in &ops {
        match op.op_kind {
            ChangeOpKind::Create => {
                let path = op
                    .legacy_path
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("Create op missing legacy_path"))?;
                let content = op.new_content.as_deref().unwrap_or("");
                let full_path = resolve_path_multi_vault(path, &primary_vault, &all_vaults)?;
                if let Some(parent) = full_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let sanitized = crate::frontmatter::sanitize_frontmatter(content);
                crate::file_lock::safe_write(&full_path, &sanitized)?;

                let stored = normalize_db_path(&full_path);
                let title = full_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Untitled");
                conn.execute(
                    "INSERT OR REPLACE INTO files (path, hash, title) VALUES (?1, ?2, ?3)",
                    params![&stored, "mcp_proposal", title],
                )?;

                let new_obj = object_store::NewObject::new(ObjectKind::Document, &stored, &cs.actor)
                    .with_source(SourceRef::file(&stored))
                    .with_title(title)
                    .with_content(content);
                let obj = object_store::create_object(conn, new_obj)?;
                conn.execute(
                    "UPDATE changeset_ops SET target_object_id = ?1 WHERE id = ?2",
                    params![&obj.id, &op.id],
                )?;
            }
            ChangeOpKind::Edit => {
                let path = op
                    .legacy_path
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("Edit op missing legacy_path"))?;
                let content = op.new_content.as_deref().unwrap_or("");
                let full_path = resolve_path_multi_vault(path, &primary_vault, &all_vaults)?;
                let sanitized = crate::frontmatter::sanitize_frontmatter(content);
                crate::file_lock::safe_write(&full_path, &sanitized)?;

                let stored = normalize_db_path(&full_path);
                conn.execute(
                    "UPDATE files SET hash = 'mcp_proposal' WHERE path = ?1",
                    params![&stored],
                )?;

                if op.target_object_id.is_none() {
                    if let Ok(Some(obj)) = object_store::find_by_source(conn, &SourceRef::file(&stored)) {
                        let _ = conn.execute(
                            "UPDATE changeset_ops SET target_object_id = ?1 WHERE id = ?2",
                            params![&obj.id, &op.id],
                        );
                    }
                }
            }
            ChangeOpKind::AddRelation => {
                if let Some(payload) = changeset::relation_payload(op) {
                    let _ = crate::knowledge::relations::add_relation(
                        conn,
                        &payload,
                        Some(changeset_id),
                        None,
                    )?;
                }
            }
            other => {
                log::warn!("Unsupported op kind in external proposal: {:?}", other);
            }
        }
    }

    let versioned = changeset::record_commit(conn, changeset_id)?;
    Ok(versioned)
}

// ── resources/list + resources/read ────────────────────────────────────────

/// One `resources/list` page. A vault of 10k notes must not arrive as one frame,
/// so we honour MCP's cursor pagination rather than silently truncating.
const RESOURCE_PAGE_SIZE: usize = 200;

fn handle_resources_list(state: &McpServerState, params: &Value) -> Result<Value, (i64, String)> {
    // The cursor is just the last `path` of the previous page. Keyset pagination
    // (`WHERE path > cursor`) instead of OFFSET so a note added mid-walk cannot
    // make the client skip a row, and so it stays O(log n) per page.
    let cursor = params
        .get("cursor")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_string();

    let conn = state
        .db
        .lock()
        .map_err(|_| (INTERNAL_ERROR, "DB lock error".to_string()))?;

    // Read from the index rather than walking the filesystem: `files` is what
    // the rest of the app treats as the source of truth for "which notes exist",
    // and it already carries titles.
    let mut stmt = conn
        .prepare(
            "SELECT path, COALESCE(title, '') FROM files
             WHERE path > ?1 ORDER BY path LIMIT ?2",
        )
        .map_err(|e| (INTERNAL_ERROR, format!("query failed: {}", e)))?;

    let rows = stmt
        .query_map(rusqlite::params![&cursor, RESOURCE_PAGE_SIZE as i64], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| (INTERNAL_ERROR, format!("query failed: {}", e)))?;

    let mut resources = Vec::new();
    let mut last_path = String::new();
    let mut raw_rows = 0usize;
    for (path, title) in rows.flatten() {
        raw_rows += 1;
        last_path = path.clone();

        // Only advertise notes this server can actually serve. The `files` table
        // is app-wide and can hold rows for vaults the current invocation was not
        // given (`--vault` narrows us, and a stale row can outlive a removed
        // vault). Listing those would hand the client URIs whose `resources/read`
        // is guaranteed to be denied — confusing, and it leaks the existence of
        // paths outside the served scope. Same helper the read path uses, so the
        // two can never disagree.
        if !crate::tools::internal_tools::helpers::is_path_in_any_vault(
            std::path::Path::new(&path),
            &state.vault_path,
            &state.all_vault_paths,
        ) {
            continue;
        }

        let name = if title.is_empty() {
            // Fall back to the file name. Splitting on '/' is safe for non-ASCII
            // paths: '/' is ASCII and can never appear inside a UTF-8 multi-byte
            // sequence, so this cannot land mid-codepoint.
            path.replace('\\', "/")
                .rsplit('/')
                .next()
                .unwrap_or(&path)
                .to_string()
        } else {
            title
        };
        resources.push(json!({
            "uri": uri::encode_note_uri(&path),
            "name": name,
            "mimeType": "text/markdown",
        }));
    }

    // Cursor is driven by *rows scanned*, not rows kept: a page that was full but
    // fully filtered out must still hand back a cursor, or pagination would stop
    // before reaching the notes that do belong to this vault.
    let mut result = json!({ "resources": resources });
    if raw_rows >= RESOURCE_PAGE_SIZE {
        result["nextCursor"] = json!(last_path);
    }
    Ok(result)
}

fn handle_resources_read(
    state: &McpServerState,
    rt: &tokio::runtime::Runtime,
    params: &Value,
) -> Result<Value, (i64, String)> {
    let raw_uri = params
        .get("uri")
        .and_then(|u| u.as_str())
        .ok_or((INVALID_PARAMS, "Invalid params: missing 'uri'".to_string()))?;

    let path = uri::decode_note_uri(raw_uri).ok_or((
        INVALID_PARAMS,
        format!("Invalid params: '{}' is not a zettel:// URI", raw_uri),
    ))?;

    // Path safety is *not* re-implemented here. The decoded value is handed to
    // `read_note`, whose `resolve_path_multi_vault` (helpers.rs:239) does the
    // vault-containment check — including the two traps a naive check misses:
    // `Path::starts_with` compares whole components, and Windows `canonicalize`
    // returns a `\\?\` verbatim prefix that must be on both sides of the compare.
    // A `../../../etc/passwd` payload therefore dies in that function, which is
    // the single audited gate for this whole process.
    let config = crate::llm::LlmConfig::default();
    let args = json!({ "path": path }).to_string();
    let dispatched = rt.block_on(crate::tools::internal_tools::try_execute(
        "read_note",
        &args,
        &state.db,
        &state.vault_path,
        &state.all_vault_paths,
        &config,
    ));

    match dispatched {
        Some(Ok(text)) => Ok(json!({
            "contents": [{
                "uri": raw_uri,
                "mimeType": "text/markdown",
                "text": text,
            }]
        })),
        // A denied path or missing file is a legitimate client error, not a
        // server fault: -32602 so the client knows the *argument* was bad.
        Some(Err(e)) => Err((INVALID_PARAMS, format!("Cannot read resource: {}", e))),
        None => Err((INTERNAL_ERROR, "read_note is not dispatchable".to_string())),
    }
}

// ── prompts/list + prompts/get ──────────────────────────────────────────────
//
// Cheap value-add: a couple of Zettelkasten method templates so a client can
// offer "turn this into a permanent note" without the user hand-writing the
// instruction each time. Static text, no vault access — practically free.

/// (name, description, single `{{topic}}`-style argument name or none).
const PROMPTS: &[(&str, &str, Option<&str>)] = &[
    (
        "permanent_note",
        "Rewrite rough input as an atomic Zettelkasten permanent note: one idea, in your own words, densely linkable.",
        Some("source"),
    ),
    (
        "find_connections",
        "Given a note, brainstorm non-obvious links to other ideas in the vault (use search_notes to check they exist first).",
        Some("note"),
    ),
];

fn prompts_list_result() -> Value {
    let prompts: Vec<Value> = PROMPTS
        .iter()
        .map(|(name, desc, arg)| {
            let arguments = match arg {
                Some(a) => json!([{ "name": a, "description": format!("The {}", a), "required": true }]),
                None => json!([]),
            };
            json!({ "name": name, "description": desc, "arguments": arguments })
        })
        .collect();
    json!({ "prompts": prompts })
}

fn handle_prompts_get(params: &Value) -> Result<Value, (i64, String)> {
    let name = params
        .get("name")
        .and_then(|n| n.as_str())
        .ok_or((INVALID_PARAMS, "Invalid params: missing prompt 'name'".to_string()))?;

    let arg_val = params
        .get("arguments")
        .and_then(|a| a.get(prompt_arg_name(name).unwrap_or("")))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let text = match name {
        "permanent_note" => format!(
            "You are helping build a Zettelkasten. Rewrite the following into a single \
             atomic permanent note: express ONE idea in your own words, self-contained, \
             and phrased so it can be linked from other notes. Suggest 2-3 [[wikilinks]] \
             to related concepts.\n\nSource:\n{}",
            arg_val
        ),
        "find_connections" => format!(
            "Given the note below, propose non-obvious connections to other ideas. For \
             each, name the concept and explain the link in one sentence. Prefer links \
             that would surprise the author.\n\nNote:\n{}",
            arg_val
        ),
        other => return Err((INVALID_PARAMS, format!("Unknown prompt '{}'", other))),
    };

    Ok(json!({
        "messages": [{
            "role": "user",
            "content": { "type": "text", "text": text },
        }]
    }))
}

fn prompt_arg_name(prompt: &str) -> Option<&'static str> {
    PROMPTS.iter().find(|(n, _, _)| *n == prompt).and_then(|(_, _, a)| *a)
}

// ── stdio entrypoint ────────────────────────────────────────────────────────

/// Resolve the vault list for a standalone server run.
///
/// Precedence: explicit `--vault` overrides (repeatable) win; otherwise fall
/// back to the single `vault_path` persisted in `app_settings` (the same key
/// `lint.rs` reads). Returns `(primary, all)`. `all` is always non-empty on
/// success so the containment check has something to compare against.
pub fn resolve_vaults(
    conn: &Connection,
    overrides: &[String],
) -> anyhow::Result<(String, Vec<String>)> {
    let mut vaults: Vec<String> = overrides.iter().filter(|s| !s.trim().is_empty()).cloned().collect();

    if vaults.is_empty() {
        if let Ok(Some(v)) = crate::db::schema::get_setting(conn, "vault_path") {
            if !v.trim().is_empty() {
                vaults.push(v);
            }
        }
    }

    if vaults.is_empty() {
        anyhow::bail!(
            "No vault configured. Pass --vault <path> or set the vault in the app first."
        );
    }
    let primary = vaults[0].clone();
    Ok((primary, vaults))
}

/// Serve MCP over stdio until stdin closes.
///
/// **stdout is protocol-only.** All diagnostics go through `log::*` (stderr).
/// One JSON-RPC frame per line, in and out (newline-delimited JSON — the
/// framing the client half in `mcp_client` also uses).
pub fn serve_stdio(db: Arc<Mutex<Connection>>, vault_overrides: Vec<String>) -> anyhow::Result<()> {
    use std::io::{BufRead, Write};

    let (vault_path, all_vault_paths) = {
        let conn = db.lock().map_err(|_| anyhow::anyhow!("DB lock error"))?;
        resolve_vaults(&conn, &vault_overrides)?
    };
    log::info!(
        "MCP server: stdio ready, vault(s)={:?}, {} tools exposed",
        all_vault_paths,
        EXPOSED_TOOLS.len()
    );

    // No window here, so `search_notes` embeds queries with the bundled model run
    // natively (or the custom API the index was built with). Loading the model
    // takes a few seconds: start it now so the first search does not pay it.
    {
        let warm = {
            let conn = db.lock().map_err(|_| anyhow::anyhow!("DB lock error"))?;
            let has_vectors: bool = conn
                .query_row("SELECT COUNT(*) > 0 FROM chunks_vec LIMIT 1", [], |r| r.get(0))
                .unwrap_or(false);
            has_vectors
                && crate::db::query_embedding::IndexModel::of_db(&conn)
                    == crate::db::query_embedding::IndexModel::Local
        };
        if warm {
            std::thread::spawn(|| {
                if let Err(e) = crate::db::native_embedder::shared() {
                    log::warn!(
                        "MCP server: semantic search unavailable ({}); open the ZettelAgent app once so it can \
                         copy the embedding model to {}, or set {}",
                        e,
                        crate::db::native_embedder::extracted_model_dir()
                            .map(|d| d.display().to_string())
                            .unwrap_or_default(),
                        crate::db::native_embedder::MODEL_DIR_ENV
                    );
                }
            });
        }
    }

    let state = McpServerState::new(db, vault_path, all_vault_paths);
    // One runtime for the whole session; every tool call parks on it briefly.
    let rt = tokio::runtime::Runtime::new()?;

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                log::warn!("MCP server: stdin read error: {}", e);
                break;
            }
        };
        if let Some(response) = handle_message(&state, &rt, &line) {
            // A write failure means the client's pipe is gone — nothing left to
            // serve, so stop rather than spin.
            if writeln!(out, "{}", response).and_then(|_| out.flush()).is_err() {
                log::warn!("MCP server: stdout closed, shutting down");
                break;
            }
        }
    }
    log::info!("MCP server: stdin closed, exiting");
    Ok(())
}

/// CLI flag that switches the binary from "launch the desktop app" to "be an
/// MCP server on stdio". Kept here (not in `main.rs`) so the whole contract —
/// flag name, arg parsing, DB bootstrap — lives in one file.
pub const MCP_SERVER_FLAG: &str = "--mcp-server";

/// Bootstrap and serve from raw process args.
///
/// Recognised: `--db <path>` (required, or `ZETTELAGENT_DB`) and `--vault <path>`
/// (repeatable; defaults to the `vault_path` in `app_settings`). The DB path is
/// explicit rather than re-derived because Tauri's `app_data_dir()` needs an app
/// handle we do not have here, and `db_config.json` may point somewhere custom —
/// guessing wrong would silently serve an empty vault. The app's Settings page
/// already surfaces the real path (`get_db_path`), and the generated client
/// config snippet bakes it into the args.
pub fn serve_stdio_from_args(args: &[String]) -> anyhow::Result<()> {
    let mut db_path: Option<String> = std::env::var("ZETTELAGENT_DB").ok();
    let mut vaults: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--db" => {
                db_path = args.get(i + 1).cloned();
                i += 2;
            }
            "--vault" => {
                if let Some(v) = args.get(i + 1) {
                    vaults.push(v.clone());
                }
                i += 2;
            }
            _ => i += 1,
        }
    }

    let db_path = db_path.filter(|p| !p.trim().is_empty()).ok_or_else(|| {
        anyhow::anyhow!("--mcp-server requires --db <path> (see Settings → database path)")
    })?;
    let db_path = std::path::PathBuf::from(&db_path);
    if !db_path.is_file() {
        // Refuse rather than let `Connection::open` create a fresh empty file:
        // a typo'd path would otherwise present as a vault with zero notes.
        anyhow::bail!("Database not found at {}", db_path.display());
    }

    // Must precede *any* connection or `chunks_vec` fails with `no such module: vec0`.
    crate::db::register_sqlite_vec();

    // Defence in depth: the tool allow-list already excludes every writer, but
    // opening read-only means even a bug cannot mutate the user's vault index.
    // Falls back to read-write because a WAL database needs a writable `-shm`
    // when no other process has it open, and refusing to serve at all would be
    // worse than serving with the allow-list as the only guard.
    let conn = match rusqlite::Connection::open_with_flags(
        &db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    ) {
        Ok(c) => c,
        Err(e) => {
            log::warn!("MCP server: read-only open failed ({}), retrying read-write", e);
            rusqlite::Connection::open(&db_path)?
        }
    };

    serve_stdio(Arc::new(Mutex::new(conn)), vaults)
}

// ── Tauri commands (registered by the app; see report) ──────────────────────

/// Build the client-config JSON snippet a user pastes into Claude Desktop /
/// Cursor to register this vault. Pure/stateless: takes the resolved db path
/// (frontend already has it via `get_db_path`) and returns ready-to-paste JSON.
///
/// Uses the *current* executable path with a `--mcp-server` flag — the app must
/// wire that flag in `main.rs` (see report). No network, no token: stdio only.
#[tauri::command]
pub fn mcp_server_client_config(db_path: String) -> Result<String, String> {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "zettelagent".to_string());

    let snippet = json!({
        "mcpServers": {
            "zettelagent": {
                "command": exe,
                "args": ["--mcp-server", "--db", db_path],
            }
        }
    });
    serde_json::to_string_pretty(&snippet).map_err(|e| e.to_string())
}

/// Report what the server exposes, for a settings-page summary.
#[tauri::command]
pub fn mcp_server_capabilities() -> Result<String, String> {
    let payload = json!({
        "protocolVersion": MODERN_VERSION,
        "supportedVersions": proto::supported_versions(),
        "readOnly": true,
        "tools": EXPOSED_TOOLS,
        "resources": { "scheme": "zettel://", "mimeType": "text/markdown" },
        "prompts": PROMPTS.iter().map(|(n, _, _)| *n).collect::<Vec<_>>(),
    });
    serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    /// A live-ish server: in-memory DB with the real schema, plus a temp vault
    /// holding one CJK-named note. `register_sqlite_vec` must come *before* the
    /// connection is opened or `chunks_vec` fails with `no such module: vec0`.
    struct Env {
        state: McpServerState,
        rt: tokio::runtime::Runtime,
        vault: std::path::PathBuf,
        note_stored_path: String,
    }

    impl Drop for Env {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.vault);
        }
    }

    fn env(tag: &str) -> Env {
        crate::db::register_sqlite_vec();
        let conn = Connection::open_in_memory().unwrap();
        crate::db::schema::setup_database_schema(&conn).unwrap();
        crate::db::schema::migrate_schema_columns(&conn).unwrap();
        crate::knowledge::migration::run_knowledge_migrations(&conn).unwrap();

        let vault = std::env::temp_dir().join(format!(
            "zettel_mcp_{}_{}",
            tag,
            std::process::id()
        ));
        std::fs::create_dir_all(vault.join("笔记")).unwrap();
        // CJK + space in the filename: the combination that used to panic when
        // anything sliced bytes instead of chars.
        let note = vault.join("笔记").join("测试 笔记.md");
        std::fs::write(&note, "# 测试\n\n这是一个关于知识管理的中文笔记。\n").unwrap();

        let stored = crate::tools::internal_tools::helpers::normalize_db_path(&note);
        conn.execute(
            "INSERT INTO files (path, hash, title) VALUES (?1, ?2, ?3)",
            params![&stored, "deadbeef", "测试 笔记"],
        )
        .unwrap();
        crate::db::schema::set_setting(&conn, "vault_path", &vault.to_string_lossy()).unwrap();

        let vault_str = vault.to_string_lossy().to_string();
        Env {
            state: McpServerState::new(
                Arc::new(Mutex::new(conn)),
                vault_str.clone(),
                vec![vault_str],
            ),
            rt: tokio::runtime::Runtime::new().unwrap(),
            vault,
            note_stored_path: stored,
        }
    }

    fn call(e: &Env, raw: &str) -> Value {
        let out = handle_message(&e.state, &e.rt, raw).expect("expected a response");
        serde_json::from_str(&out).expect("response must be valid JSON")
    }

    fn err_code(v: &Value) -> i64 {
        v["error"]["code"].as_i64().unwrap_or_else(|| panic!("expected an error, got {v}"))
    }

    // ── JSON-RPC framing ──────────────────────────────────────────────

    #[test]
    fn malformed_json_is_parse_error() {
        let e = env("parse");
        let v = call(&e, "{not json at all");
        assert_eq!(err_code(&v), PARSE_ERROR);
        // Spec: an unparseable frame has no recoverable id, so it must be null.
        assert!(v["id"].is_null());
    }

    #[test]
    fn non_object_frame_is_invalid_request() {
        let e = env("batch");
        // Legal JSON, illegal MCP: batches are not part of the protocol.
        assert_eq!(err_code(&call(&e, "[1,2,3]")), INVALID_REQUEST);
    }

    #[test]
    fn missing_method_is_invalid_request() {
        let e = env("nomethod");
        let v = call(&e, r#"{"jsonrpc":"2.0","id":7}"#);
        assert_eq!(err_code(&v), INVALID_REQUEST);
        assert_eq!(v["id"], json!(7));
    }

    #[test]
    fn unknown_method_is_method_not_found() {
        let e = env("nomethodfound");
        let v = call(&e, r#"{"jsonrpc":"2.0","id":1,"method":"vault/nuke"}"#);
        assert_eq!(err_code(&v), METHOD_NOT_FOUND);
    }

    #[test]
    fn notifications_never_get_a_response() {
        let e = env("notify");
        // No `id` → notification. Even a bogus one must stay silent, or the
        // client sees an unsolicited frame and usually drops the session.
        assert!(handle_message(&e.state, &e.rt, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
        assert!(handle_message(&e.state, &e.rt, r#"{"jsonrpc":"2.0","method":"nonsense"}"#).is_none());
        // Blank lines are framing noise, not errors.
        assert!(handle_message(&e.state, &e.rt, "   ").is_none());
    }

    #[test]
    fn initialize_advertises_all_three_capabilities() {
        let e = env("init");
        let v = call(&e, r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#);
        // No version requested → our newest handshake-era version.
        assert_eq!(v["result"]["protocolVersion"], json!(LATEST_LEGACY_VERSION));
        for cap in ["tools", "resources", "prompts"] {
            assert!(v["result"]["capabilities"][cap].is_object(), "missing capability {cap}");
        }
        assert_eq!(v["result"]["serverInfo"]["name"], json!("ZettelAgent"));
        // `id` must be echoed verbatim.
        assert_eq!(v["id"], json!(1));
    }

    // ── protocol eras ─────────────────────────────────────────────────

    /// A 2026-07-28 request: per-request `_meta` instead of a handshake.
    fn modern(id: i64, method: &str, extra: Value) -> String {
        let mut params = json!({
            "_meta": {
                META_PROTOCOL_VERSION: MODERN_VERSION,
                META_CLIENT_CAPABILITIES: {},
                "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "0"},
            }
        });
        if let (Some(p), Some(x)) = (params.as_object_mut(), extra.as_object()) {
            for (k, v) in x {
                p.insert(k.clone(), v.clone());
            }
        }
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
    }

    #[test]
    fn initialize_echoes_a_supported_legacy_version() {
        let e = env("initecho");
        for version in LEGACY_VERSIONS {
            let req = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion": version}});
            let v = call(&e, &req.to_string());
            assert_eq!(v["result"]["protocolVersion"], json!(version));
            // Legacy results must stay legacy-shaped.
            assert!(v["result"].get("resultType").is_none());
        }
        // An unknown (e.g. future handshake) version gets our newest legacy one.
        let v = call(&e, r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2099-01-01"}}"#);
        assert_eq!(v["result"]["protocolVersion"], json!(LATEST_LEGACY_VERSION));
    }

    #[test]
    fn server_discover_reports_versions_capabilities_and_identity() {
        let e = env("discover");
        let v = call(&e, &modern(1, "server/discover", json!({})));
        let r = &v["result"];
        assert_eq!(r["resultType"], json!("complete"));
        let versions: Vec<&str> = r["supportedVersions"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
        assert_eq!(versions[0], MODERN_VERSION);
        assert!(versions.contains(&LATEST_LEGACY_VERSION));
        for cap in ["tools", "resources", "prompts"] {
            assert!(r["capabilities"][cap].is_object(), "missing capability {cap}");
        }
        assert_eq!(r["_meta"][META_SERVER_INFO]["name"], json!("ZettelAgent"));
        assert!(r["ttlMs"].is_u64());
        assert_eq!(r["cacheScope"], json!("public"));
        assert!(r["instructions"].as_str().unwrap().contains("propose_create_note"));
    }

    #[test]
    fn server_discover_without_meta_is_invalid_params() {
        let e = env("discovernometa");
        let v = call(&e, r#"{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{}}"#);
        assert_eq!(err_code(&v), INVALID_PARAMS);
    }

    #[test]
    fn unsupported_modern_version_names_what_we_support() {
        let e = env("badversion");
        let req = json!({"jsonrpc":"2.0","id":9,"method":"tools/list","params":{"_meta":{
            META_PROTOCOL_VERSION: "1900-01-01", META_CLIENT_CAPABILITIES: {}
        }}});
        let v = call(&e, &req.to_string());
        assert_eq!(err_code(&v), ERR_UNSUPPORTED_PROTOCOL_VERSION);
        assert_eq!(v["error"]["data"]["requested"], json!("1900-01-01"));
        let supported = v["error"]["data"]["supported"].as_array().unwrap();
        assert!(supported.contains(&json!(MODERN_VERSION)));
        assert_eq!(v["id"], json!(9));
    }

    #[test]
    fn modern_request_without_client_capabilities_is_invalid_params() {
        let e = env("nocaps");
        let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{"_meta":{
            META_PROTOCOL_VERSION: MODERN_VERSION
        }}});
        assert_eq!(err_code(&call(&e, &req.to_string())), INVALID_PARAMS);
    }

    #[test]
    fn modern_results_carry_result_type_and_cache_hints() {
        let e = env("modernresults");

        let tools = call(&e, &modern(1, "tools/list", json!({})));
        assert_eq!(tools["result"]["resultType"], json!("complete"));
        assert_eq!(tools["result"]["cacheScope"], json!("public"));
        assert!(tools["result"]["ttlMs"].is_u64());

        let resources = call(&e, &modern(2, "resources/list", json!({})));
        assert_eq!(resources["result"]["resultType"], json!("complete"));
        // The user's notes must never land in a shared cache.
        assert_eq!(resources["result"]["cacheScope"], json!("private"));
        assert_eq!(resources["result"]["ttlMs"], json!(0));

        let prompts = call(&e, &modern(3, "prompts/list", json!({})));
        assert_eq!(prompts["result"]["resultType"], json!("complete"));

        let called = call(&e, &modern(4, "tools/call", json!({"name": "list_notes", "arguments": {}})));
        assert_eq!(called["result"]["resultType"], json!("complete"));
        assert!(called["result"]["content"].is_array());

        // The read-only gate does not depend on the era.
        let denied = call(&e, &modern(5, "tools/call", json!({"name": "create_note", "arguments": {"path": "x.md", "content": "pwned"}})));
        assert_eq!(err_code(&denied), INVALID_PARAMS);
        assert!(!e.vault.join("x.md").exists());
    }

    #[test]
    fn legacy_results_have_no_modern_fields() {
        let e = env("legacyresults");
        let v = call(&e, r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
        assert!(v["result"].get("resultType").is_none());
        assert!(v["result"].get("ttlMs").is_none());
        assert!(v["result"].get("_meta").is_none());
    }

    #[test]
    fn tools_carry_accurate_annotations_in_stable_order() {
        let e = env("annotations");
        let v = call(&e, r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
        let tools = v["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "tools/list must be deterministic");

        for t in tools {
            let name = t["name"].as_str().unwrap();
            let a = &t["annotations"];
            assert_eq!(a["openWorldHint"], json!(false), "{name}");
            let expect_read_only = EXPOSED_TOOLS.contains(&name) || name == "get_proposal_status";
            assert_eq!(a["readOnlyHint"], json!(expect_read_only), "{name}");
            if !expect_read_only {
                // Proposals stage; they never overwrite the vault directly.
                assert_eq!(a["destructiveHint"], json!(false), "{name}");
            }
        }
    }

    // ── tools ─────────────────────────────────────────────────────────

    #[test]
    fn tools_list_has_a_well_formed_schema_per_tool() {
        let e = env("toolslist");
        let v = call(&e, r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
        let tools = v["result"]["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), EXPOSED_TOOLS.len() + PROPOSAL_TOOLS.len());
        for t in tools {
            assert!(t["name"].is_string(), "tool needs a name: {t}");
            assert!(
                !t["description"].as_str().unwrap_or("").is_empty(),
                "tool {} needs a description",
                t["name"]
            );
            // MCP calls it `inputSchema`, not `parameters` — getting this wrong
            // makes every client report "tool has no arguments".
            assert_eq!(t["inputSchema"]["type"], json!("object"), "bad schema for {}", t["name"]);
            assert!(t["inputSchema"]["properties"].is_object());
            assert!(t.get("parameters").is_none(), "must not leak the OpenAI field name");
        }
        for p in PROPOSAL_TOOLS {
            assert!(tools.iter().any(|t| t["name"] == *p), "proposal tool {p} must be advertised");
        }
    }

    #[test]
    fn read_only_mode_hides_and_refuses_write_tools() {
        let e = env("readonly");
        let v = call(&e, r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
        let names: Vec<&str> = v["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        for writer in ["create_note", "edit_note", "patch_note", "delete_note", "append_to_note", "move_note"] {
            assert!(!names.contains(&writer), "{writer} must not be advertised");
        }

        // Not advertised is not enough — a client can still *ask*. The allow-list
        // has to refuse it before the dispatcher sees it, otherwise this is a
        // silent write-through backdoor into the user's vault.
        let denied = call(
            &e,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"create_note","arguments":{"path":"x.md","content":"pwned"}}}"#,
        );
        assert_eq!(err_code(&denied), INVALID_PARAMS);
        assert!(!e.vault.join("x.md").exists(), "no file may be created");
    }

    #[test]
    fn every_exposed_tool_is_classified_read_only() {
        // The allow-list and `llm::approval`'s classification must not drift: if
        // someone adds a tool here that the approval gate considers a writer,
        // this fails instead of shipping an unapproved write path.
        for name in EXPOSED_TOOLS {
            assert!(
                crate::llm::approval::is_read_only_tool(name),
                "{name} is exposed over MCP but is not a verified read-only tool"
            );
        }
    }

    #[test]
    fn tools_call_without_name_is_invalid_params() {
        let e = env("callnoname");
        let v = call(&e, r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}"#);
        assert_eq!(err_code(&v), INVALID_PARAMS);
    }

    #[test]
    fn wrong_argument_type_surfaces_as_a_tool_error_not_a_crash() {
        let e = env("badargs");
        // `query` must be a string; passing a number used to be the shape that
        // reached `as_str().ok_or(...)` and became a tool-level error.
        let v = call(
            &e,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"search_notes","arguments":{"query":42}}}"#,
        );
        assert_eq!(v["result"]["isError"], json!(true), "got {v}");
    }

    // ── path traversal (the one data-exfil channel) ───────────────────

    #[test]
    fn read_note_rejects_unix_traversal() {
        let e = env("trav_unix");
        let v = call(
            &e,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read_note","arguments":{"path":"../../../etc/passwd"}}}"#,
        );
        // A refused path is a tool-level error, not a crash; the point is that no
        // file content outside the vault comes back.
        assert_eq!(v["result"]["isError"], json!(true), "got {v}");
        let text = v["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(!text.contains("root:"), "must not leak /etc/passwd: {text}");
    }

    #[test]
    fn read_note_rejects_windows_traversal() {
        let e = env("trav_win");
        let v = call(
            &e,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read_note","arguments":{"path":"..\\..\\..\\Windows\\win.ini"}}}"#,
        );
        assert_eq!(v["result"]["isError"], json!(true), "got {v}");
    }

    #[test]
    fn resources_read_rejects_traversal_uri() {
        let e = env("trav_res");
        // Even wrapped in a valid zettel:// URI, the containment check must bite.
        let bad = uri::encode_note_uri("../../../etc/passwd");
        let req = json!({
            "jsonrpc":"2.0","id":1,"method":"resources/read",
            "params": {"uri": bad}
        });
        let v = call(&e, &req.to_string());
        assert_eq!(err_code(&v), INVALID_PARAMS);
    }

    // ── resources ─────────────────────────────────────────────────────

    #[test]
    fn resources_list_then_read_round_trips_a_cjk_note() {
        let e = env("res_roundtrip");
        let list = call(&e, r#"{"jsonrpc":"2.0","id":1,"method":"resources/list"}"#);
        let resources = list["result"]["resources"].as_array().unwrap();
        assert_eq!(resources.len(), 1);
        let uri = resources[0]["uri"].as_str().unwrap();
        assert!(uri.starts_with("zettel:///"));
        assert_eq!(resources[0]["mimeType"], json!("text/markdown"));

        // The URI a client got from list must read back the actual note — the
        // CJK + space path has to survive the encode/decode round trip.
        let read = call(
            &e,
            &json!({"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"uri":uri}}).to_string(),
        );
        let text = read["result"]["contents"][0]["text"].as_str().unwrap();
        assert!(text.contains("关于知识管理"), "read wrong note: {text}");
        assert_eq!(read["result"]["contents"][0]["uri"].as_str().unwrap(), uri);
    }

    #[test]
    fn resources_read_bad_uri_is_invalid_params() {
        let e = env("res_baduri");
        let v = call(
            &e,
            r#"{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{"uri":"http://evil/x"}}"#,
        );
        assert_eq!(err_code(&v), INVALID_PARAMS);
    }

    #[test]
    fn cjk_query_does_not_panic() {
        let e = env("cjk_query");
        // Chinese query over a Chinese note: exercises FTS on CJK text. The
        // assertion is simply "we got a normal result frame, not a panic".
        let v = call(
            &e,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"search_notes","arguments":{"query":"知识管理"}}}"#,
        );
        assert!(v["result"]["content"].is_array(), "got {v}");
        // Keep the stored path referenced so the fixture field is not dead code.
        assert!(e.note_stored_path.contains("测试"));
    }

    // ── prompts ───────────────────────────────────────────────────────

    #[test]
    fn resources_list_omits_notes_outside_the_served_vaults() {
        let e = env("res_scope");
        // A stale / other-vault row in the app-wide `files` table. Listing it
        // would hand the client a URI that `resources/read` must deny, and would
        // disclose a path outside the served scope.
        {
            let conn = e.state.db.lock().unwrap();
            let outside = e.vault.parent().unwrap().join("outside_vault_note.md");
            conn.execute(
                "INSERT INTO files (path, hash, title) VALUES (?1, ?2, ?3)",
                params![
                    crate::tools::internal_tools::helpers::normalize_db_path(&outside),
                    "cafe",
                    "Outside"
                ],
            )
            .unwrap();
        }

        let list = call(&e, r#"{"jsonrpc":"2.0","id":1,"method":"resources/list"}"#);
        let names: Vec<&str> = list["result"]["resources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"测试 笔记"), "in-vault note must be listed: {names:?}");
        assert!(!names.contains(&"Outside"), "out-of-vault note must be hidden");
    }

    #[test]
    fn resources_list_paginates_by_keyset_cursor() {
        let e = env("res_page");
        let list = call(&e, r#"{"jsonrpc":"2.0","id":1,"method":"resources/list"}"#);
        // Single note → page is not full → no cursor is advertised, which is how
        // a client knows to stop asking.
        assert!(list["result"]["nextCursor"].is_null());

        // Feeding the last path back as the cursor must not re-serve that row;
        // an OFFSET-based implementation would happily loop forever here.
        let next = call(
            &e,
            &json!({"jsonrpc":"2.0","id":2,"method":"resources/list",
                    "params":{"cursor": e.note_stored_path}})
            .to_string(),
        );
        assert_eq!(next["result"]["resources"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn prompts_list_and_get() {
        let e = env("prompts");
        let list = call(&e, r#"{"jsonrpc":"2.0","id":1,"method":"prompts/list"}"#);
        assert_eq!(list["result"]["prompts"].as_array().unwrap().len(), PROMPTS.len());

        let got = call(
            &e,
            r#"{"jsonrpc":"2.0","id":2,"method":"prompts/get","params":{"name":"permanent_note","arguments":{"source":"随手记的一段话"}}}"#,
        );
        let text = got["result"]["messages"][0]["content"]["text"].as_str().unwrap();
        assert!(text.contains("随手记的一段话"), "argument must be interpolated: {text}");

        assert_eq!(
            err_code(&call(&e, r#"{"jsonrpc":"2.0","id":3,"method":"prompts/get","params":{"name":"ghost"}}"#)),
            INVALID_PARAMS
        );
    }

    #[test]
    fn resolve_vaults_prefers_override_then_setting() {
        let e = env("resolve");
        let conn = e.state.db.lock().unwrap();
        // Override wins.
        let (p, all) = resolve_vaults(&conn, &["C:/override".to_string()]).unwrap();
        assert_eq!(p, "C:/override");
        assert_eq!(all, vec!["C:/override".to_string()]);
        // Falls back to the persisted `vault_path` when no override is given.
        let (p2, _) = resolve_vaults(&conn, &[]).unwrap();
        assert_eq!(p2, e.state.vault_path);
    }

    // ── proposal writes ───────────────────────────────────────────────

    #[test]
    fn test_propose_create_note_stages_changeset_without_disk_overwrite() {
        let e = env("prop_create");
        let req = json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "propose_create_note",
                "arguments": {
                    "path": "ideas/entropy.md",
                    "content": "# Entropy\nA measure of randomness.",
                    "reason": "Drafting fundamental physics note"
                }
            }
        });

        let v = call(&e, &req.to_string());
        assert_eq!(v["result"]["isError"], json!(false), "call failed: {v}");
        let text = v["result"]["content"][0]["text"].as_str().unwrap();
        let payload: Value = serde_json::from_str(text).unwrap();

        let cs_id = payload["changeset_id"].as_str().unwrap();
        assert!(!cs_id.is_empty());
        assert_eq!(payload["action"], "create_note");
        assert_eq!(payload["status"], "previewed");

        // ZERO SILENT WRITES: File must NOT exist on disk!
        assert!(!e.vault.join("ideas").join("entropy.md").exists(), "disk write must not happen without approval");

        // Verify SQLite staged the changeset properly
        let conn = e.state.db.lock().unwrap();
        let cs = changeset::get(&conn, cs_id).unwrap().expect("changeset exists");
        assert_eq!(cs.actor, "mcp:external");
        assert_eq!(cs.state, ChangeSetState::Previewed);

        let ops = changeset::list_ops(&conn, cs_id).unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].op_kind, ChangeOpKind::Create);
        assert_eq!(ops[0].new_content.as_deref(), Some("# Entropy\nA measure of randomness."));
    }

    #[test]
    fn test_propose_edit_note_stages_patch() {
        let e = env("prop_edit");
        let req = json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "propose_edit_note",
                "arguments": {
                    "path": "笔记/测试 笔记.md",
                    "new_content": "# 测试\n\n更新后的内容。",
                    "reason": "Fix wording"
                }
            }
        });

        let v = call(&e, &req.to_string());
        assert_eq!(v["result"]["isError"], json!(false), "call failed: {v}");
        let text = v["result"]["content"][0]["text"].as_str().unwrap();
        let payload: Value = serde_json::from_str(text).unwrap();

        let cs_id = payload["changeset_id"].as_str().unwrap();

        // Disk must retain original content until approved
        let disk_content = std::fs::read_to_string(e.vault.join("笔记").join("测试 笔记.md")).unwrap();
        assert!(disk_content.contains("这是一个关于知识管理的中文笔记"), "original content preserved");

        let conn = e.state.db.lock().unwrap();
        let cs = changeset::get(&conn, cs_id).unwrap().expect("changeset exists");
        assert_eq!(cs.actor, "mcp:external");

        let ops = changeset::list_ops(&conn, cs_id).unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].op_kind, ChangeOpKind::Edit);
        assert_eq!(ops[0].new_content.as_deref(), Some("# 测试\n\n更新后的内容。"));
    }

    #[test]
    fn test_propose_relation_stages_edge() {
        let e = env("prop_rel");
        // Create second note for relation linking
        let note2 = e.vault.join("second.md");
        std::fs::write(&note2, "# Second Note\n").unwrap();
        let stored2 = crate::tools::internal_tools::helpers::normalize_db_path(&note2);
        {
            let conn = e.state.db.lock().unwrap();
            conn.execute(
                "INSERT INTO files (path, hash, title) VALUES (?1, 'h2', 'Second Note')",
                params![&stored2],
            ).unwrap();
        }

        let req = json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "propose_relation",
                "arguments": {
                    "source_path": "笔记/测试 笔记.md",
                    "target_path": "second.md",
                    "relation_type": "supports",
                    "confidence": 0.95,
                    "reason": "Physics foundation supports computational complexity"
                }
            }
        });

        let v = call(&e, &req.to_string());
        assert_eq!(v["result"]["isError"], json!(false), "call failed: {v}");
        let text = v["result"]["content"][0]["text"].as_str().unwrap();
        let payload: Value = serde_json::from_str(text).unwrap();

        let cs_id = payload["changeset_id"].as_str().unwrap();
        assert_eq!(payload["action"], "add_relation");

        let conn = e.state.db.lock().unwrap();
        let ops = changeset::list_ops(&conn, cs_id).unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].op_kind, ChangeOpKind::AddRelation);
        let rel = changeset::relation_payload(&ops[0]).expect("relation payload");
        assert_eq!(rel.relation_type, "supports");
        assert_eq!(rel.confidence, 0.95);
    }

    #[test]
    fn test_get_proposal_status_queries_changeset() {
        let e = env("prop_status");
        let create_req = json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": {
                "name": "propose_create_note",
                "arguments": {
                    "path": "status_check.md",
                    "content": "# Status Check\n"
                }
            }
        });
        let v1 = call(&e, &create_req.to_string());
        let cs_id = serde_json::from_str::<Value>(v1["result"]["content"][0]["text"].as_str().unwrap()).unwrap()["changeset_id"].as_str().unwrap().to_string();

        let query_req = json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": {
                "name": "get_proposal_status",
                "arguments": {
                    "changeset_id": cs_id
                }
            }
        });

        let v2 = call(&e, &query_req.to_string());
        assert_eq!(v2["result"]["isError"], json!(false));
        let status_res: Value = serde_json::from_str(v2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(status_res["changeset_id"], cs_id);
        assert_eq!(status_res["actor"], "mcp:external");
        assert_eq!(status_res["is_committed"], false);
        assert_eq!(status_res["is_approved"], false);
        assert_eq!(status_res["ops"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn test_propose_traversal_path_is_rejected() {
        let e = env("prop_trav");
        let bad_req = json!({
            "jsonrpc": "2.0",
            "id": 15,
            "method": "tools/call",
            "params": {
                "name": "propose_create_note",
                "arguments": {
                    "path": "../../../evil.md",
                    "content": "hacked"
                }
            }
        });

        let v = call(&e, &bad_req.to_string());
        assert_eq!(v["result"]["isError"], json!(true));
        let text = v["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("Security error") || text.contains("traversal"));
    }

    #[test]
    fn test_apply_proposal_changeset_commits_changes() {
        let e = env("prop_apply");
        let create_req = json!({
            "jsonrpc": "2.0",
            "id": 16,
            "method": "tools/call",
            "params": {
                "name": "propose_create_note",
                "arguments": {
                    "path": "applied.md",
                    "content": "# Applied Note\nNow on disk."
                }
            }
        });
        let v = call(&e, &create_req.to_string());
        let cs_id = serde_json::from_str::<Value>(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap()["changeset_id"].as_str().unwrap().to_string();

        let conn = e.state.db.lock().unwrap();
        // Simulate human approval via ChangeReview
        changeset::record_decision(&conn, &cs_id, true).unwrap();

        // Apply
        let versioned = apply_proposal_changeset(&conn, Some(&e.vault.to_string_lossy()), &cs_id).unwrap();
        assert_eq!(versioned, 1);

        // Verify file is actually on disk now
        let disk_file = e.vault.join("applied.md");
        assert!(disk_file.exists(), "file must be created upon commit");
        let content = std::fs::read_to_string(disk_file).unwrap();
        assert!(content.contains("Now on disk."));

        let cs = changeset::get(&conn, &cs_id).unwrap().unwrap();
        assert_eq!(cs.state, ChangeSetState::Committed);
    }
}


