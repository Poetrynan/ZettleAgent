//! End-to-end tests of the local HTTP endpoint: a real listener on a free port,
//! driven by raw HTTP and by our own MCP client.

use super::*;
use crate::tools::mcp_client::McpServer;
use crate::tools::mcp_protocol::{META_CLIENT_CAPABILITIES, MODERN_VERSION};
use std::collections::HashMap;

struct Env {
    running: Running,
    db: Arc<Mutex<Connection>>,
    vault: std::path::PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.vault);
    }
}

impl Env {
    fn url(&self) -> String {
        endpoint_url(self.running.port())
    }

    fn token(&self, name: &str, read_only: bool) -> (clients::McpClient, String) {
        let conn = self.db.lock().unwrap();
        clients::create_client(&conn, name, read_only).unwrap()
    }
}

fn env(tag: &str) -> Env {
    crate::db::register_sqlite_vec();
    let conn = Connection::open_in_memory().unwrap();
    crate::db::schema::setup_database_schema(&conn).unwrap();
    crate::db::schema::migrate_schema_columns(&conn).unwrap();
    crate::knowledge::migration::run_knowledge_migrations(&conn).unwrap();

    let vault = std::env::temp_dir().join(format!("zettel_mcp_http_{}_{}", tag, std::process::id()));
    std::fs::create_dir_all(&vault).unwrap();
    let note = vault.join("note.md");
    std::fs::write(&note, "# Note\n\nhello\n").unwrap();
    let stored = crate::tools::internal_tools::helpers::normalize_db_path(&note);
    conn.execute(
        "INSERT INTO files (path, hash, title) VALUES (?1, 'h', 'Note')",
        rusqlite::params![&stored],
    )
    .unwrap();
    crate::db::schema::set_setting(&conn, "vault_path", &vault.to_string_lossy()).unwrap();

    let db = Arc::new(Mutex::new(conn));
    let running = spawn(db.clone(), 0).unwrap();
    Env { running, db, vault }
}

fn http() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder().timeout(Duration::from_secs(20)).build().unwrap()
}

fn modern_body(id: i64, method: &str, extra: Value) -> Value {
    let mut params = json!({"_meta": {META_PROTOCOL_VERSION: MODERN_VERSION, META_CLIENT_CAPABILITIES: {}}});
    if let (Some(p), Some(x)) = (params.as_object_mut(), extra.as_object()) {
        for (k, v) in x {
            p.insert(k.clone(), v.clone());
        }
    }
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn post_modern(e: &Env, token: &str, body: &Value) -> reqwest::blocking::Response {
    let method = body["method"].as_str().unwrap();
    let mut req = http()
        .post(e.url())
        .bearer_auth(token)
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", MODERN_VERSION)
        .header("Mcp-Method", method);
    if let Some(name) = proto::request_name(method, &body["params"]) {
        req = req.header("Mcp-Name", name);
    }
    req.json(body).send().unwrap()
}

#[test]
fn requests_without_a_valid_token_are_rejected() {
    let e = env("auth");
    let body = modern_body(1, "tools/list", json!({}));

    let none = http().post(e.url()).json(&body).send().unwrap();
    assert_eq!(none.status().as_u16(), 401);
    assert!(none.headers().get("www-authenticate").is_some());

    let wrong = http().post(e.url()).bearer_auth("zat_0000").json(&body).send().unwrap();
    assert_eq!(wrong.status().as_u16(), 401);

    let (client, token) = e.token("revoked", false);
    assert_eq!(post_modern(&e, &token, &body).status().as_u16(), 200);
    clients::revoke_client(&e.db.lock().unwrap(), &client.id).unwrap();
    assert_eq!(post_modern(&e, &token, &body).status().as_u16(), 401);
}

#[test]
fn foreign_hosts_origins_paths_and_methods_are_refused() {
    let e = env("guards");
    let (_, token) = e.token("t", false);
    let body = modern_body(1, "tools/list", json!({}));

    // DNS rebinding: right socket, wrong Host.
    let rebound = http()
        .post(e.url())
        .bearer_auth(&token)
        .header("Host", format!("evil.example:{}", e.running.port()))
        .json(&body)
        .send()
        .unwrap();
    assert_eq!(rebound.status().as_u16(), 403);

    let cross_origin = http()
        .post(e.url())
        .bearer_auth(&token)
        .header("Origin", "https://evil.example")
        .json(&body)
        .send()
        .unwrap();
    assert_eq!(cross_origin.status().as_u16(), 403);

    let wrong_path = http()
        .post(e.url().replace("/mcp", "/other"))
        .bearer_auth(&token)
        .json(&body)
        .send()
        .unwrap();
    assert_eq!(wrong_path.status().as_u16(), 404);

    let get = http().get(e.url()).bearer_auth(&token).send().unwrap();
    assert_eq!(get.status().as_u16(), 405);
    assert_eq!(get.headers().get("allow").unwrap(), "POST");
    let delete = http().delete(e.url()).bearer_auth(&token).send().unwrap();
    assert_eq!(delete.status().as_u16(), 405);
}

#[test]
fn oversized_bodies_are_refused() {
    let e = env("size");
    let (_, token) = e.token("t", false);
    let huge = "x".repeat(MAX_BODY_BYTES + 10);
    let resp = http().post(e.url()).bearer_auth(&token).body(huge).send().unwrap();
    assert_eq!(resp.status().as_u16(), 413);
}

#[test]
fn modern_requests_must_carry_matching_routing_headers() {
    let e = env("headers");
    let (_, token) = e.token("t", false);

    let ok = post_modern(&e, &token, &modern_body(1, "tools/list", json!({})));
    assert_eq!(ok.status().as_u16(), 200);
    assert_eq!(ok.headers().get("content-type").unwrap(), "application/json");
    let v: Value = ok.json().unwrap();
    assert_eq!(v["result"]["resultType"], json!("complete"));

    // Mcp-Method says one thing, the body another.
    let body = modern_body(2, "tools/list", json!({}));
    let resp = http()
        .post(e.url())
        .bearer_auth(&token)
        .header("MCP-Protocol-Version", MODERN_VERSION)
        .header("Mcp-Method", "tools/call")
        .json(&body)
        .send()
        .unwrap();
    assert_eq!(resp.status().as_u16(), 400);
    let v: Value = resp.json().unwrap();
    assert_eq!(v["error"]["code"], json!(ERR_HEADER_MISMATCH));
    assert_eq!(v["id"], json!(2));

    // Missing Mcp-Name on a tools/call.
    let body = modern_body(3, "tools/call", json!({"name": "list_notes", "arguments": {}}));
    let resp = http()
        .post(e.url())
        .bearer_auth(&token)
        .header("MCP-Protocol-Version", MODERN_VERSION)
        .header("Mcp-Method", "tools/call")
        .json(&body)
        .send()
        .unwrap();
    assert_eq!(resp.status().as_u16(), 400);

    // An unsupported version is a 400 carrying the spec's error.
    let mut body = modern_body(4, "tools/list", json!({}));
    body["params"]["_meta"][META_PROTOCOL_VERSION] = json!("1900-01-01");
    let resp = http()
        .post(e.url())
        .bearer_auth(&token)
        .header("MCP-Protocol-Version", "1900-01-01")
        .header("Mcp-Method", "tools/list")
        .json(&body)
        .send()
        .unwrap();
    assert_eq!(resp.status().as_u16(), 400);
    let v: Value = resp.json().unwrap();
    assert_eq!(v["error"]["code"], json!(ERR_UNSUPPORTED_PROTOCOL_VERSION));
}

#[test]
fn handshake_era_clients_work_without_sessions() {
    let e = env("legacy");
    let (_, token) = e.token("t", false);

    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}});
    let resp = http().post(e.url()).bearer_auth(&token).json(&init).send().unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert!(resp.headers().get("mcp-session-id").is_none(), "stateless: no session minted");
    let v: Value = resp.json().unwrap();
    assert_eq!(v["result"]["protocolVersion"], json!("2025-06-18"));

    let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let resp = http()
        .post(e.url())
        .bearer_auth(&token)
        .header("MCP-Protocol-Version", "2025-06-18")
        .json(&note)
        .send()
        .unwrap();
    assert_eq!(resp.status().as_u16(), 202);
    assert!(resp.text().unwrap().is_empty());

    let bad = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
    let resp = http()
        .post(e.url())
        .bearer_auth(&token)
        .header("MCP-Protocol-Version", "1999-01-01")
        .json(&bad)
        .send()
        .unwrap();
    assert_eq!(resp.status().as_u16(), 400);
}

#[test]
fn our_own_client_connects_and_proposals_are_attributed() {
    let e = env("e2e");
    let (_, token) = e.token("Claude Code", false);
    let env_vars = HashMap::from([("API_KEY".to_string(), token)]);

    let mut server = McpServer::connect(&e.url(), &[], "zettel", &env_vars).unwrap();
    let names: Vec<&str> = server.tools.iter().map(|t| t.function.name.as_str()).collect();
    assert!(names.contains(&"mcp_zettel_search_notes"));
    assert!(names.contains(&"mcp_zettel_propose_create_note"));

    let listed = server.call_tool("list_notes", "{}").unwrap();
    assert!(listed.contains("note.md"), "{listed}");

    let out = server
        .call_tool("propose_create_note", r##"{"path": "new.md", "content": "# New"}"##)
        .unwrap();
    let staged: Value = serde_json::from_str(&out).unwrap();
    let cs_id = staged["changeset_id"].as_str().unwrap();
    let conn = e.db.lock().unwrap();
    let cs = crate::knowledge::changeset::get(&conn, cs_id).unwrap().unwrap();
    assert_eq!(cs.actor, "mcp:external:Claude Code");
    assert!(super::super::is_mcp_actor(&cs.actor));
    assert!(!e.vault.join("new.md").exists(), "a proposal never writes the vault");
}

#[test]
fn read_only_clients_cannot_propose() {
    let e = env("readonly");
    let (_, token) = e.token("viewer", true);

    let v: Value = post_modern(&e, &token, &modern_body(1, "tools/list", json!({}))).json().unwrap();
    let names: Vec<&str> = v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"search_notes"));
    assert!(names.contains(&"get_proposal_status"));
    for writer in ["propose_create_note", "propose_edit_note", "propose_relation"] {
        assert!(!names.contains(&writer), "{writer} must be hidden from read-only clients");
    }

    let call = modern_body(2, "tools/call", json!({"name": "propose_create_note", "arguments": {"path": "x.md", "content": "x"}}));
    let v: Value = post_modern(&e, &token, &call).json().unwrap();
    assert_eq!(v["error"]["code"], json!(-32602));
    let staged: i64 = e
        .db
        .lock()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))
        .unwrap();
    assert_eq!(staged, 0);
}

#[test]
fn dropping_the_endpoint_frees_its_port() {
    let db = Arc::new(Mutex::new(Connection::open_in_memory().unwrap()));
    let first = spawn(db.clone(), 0).unwrap();
    let port = first.port();
    drop(first);
    let again = spawn(db, port).expect("port is free again after drop");
    assert_eq!(again.port(), port);
}

#[test]
fn host_and_origin_rules() {
    assert!(host_allowed(Some("127.0.0.1:5000"), 5000));
    assert!(host_allowed(Some("LOCALHOST:5000"), 5000));
    assert!(!host_allowed(Some("127.0.0.1:5001"), 5000));
    assert!(!host_allowed(Some("evil.example:5000"), 5000));
    assert!(!host_allowed(None, 5000));

    assert!(origin_allowed(None, 5000));
    assert!(origin_allowed(Some("http://localhost:5000"), 5000));
    assert!(!origin_allowed(Some("null"), 5000));
    assert!(!origin_allowed(Some("http://localhost:5001"), 5000));
}

#[test]
fn setup_snippets_embed_url_and_token() {
    let (cmd, config) = setup_snippets("http://127.0.0.1:47821/mcp", "zat_abc");
    assert!(cmd.starts_with("claude mcp add --transport http zettelagent http://127.0.0.1:47821/mcp"));
    assert!(cmd.contains("Authorization: Bearer zat_abc"));
    let v: Value = serde_json::from_str(&config).unwrap();
    assert_eq!(v["mcpServers"]["zettelagent"]["url"], json!("http://127.0.0.1:47821/mcp"));
    assert_eq!(v["mcpServers"]["zettelagent"]["headers"]["Authorization"], json!("Bearer zat_abc"));
}
