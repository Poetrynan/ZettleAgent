use super::*;
use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;

// ── Pure helpers ─────────────────────────────────────────────────────────

#[test]
fn discover_result_listing_modern_is_modern() {
    let ok: anyhow::Result<Value> = Ok(json!({"resultType": "complete", "supportedVersions": [MODERN_VERSION, "2025-11-25"]}));
    assert_eq!(classify_discover(&ok), Probe::Modern);
}

#[test]
fn anything_else_falls_back_to_the_handshake() {
    let legacy_only: anyhow::Result<Value> = Ok(json!({"supportedVersions": ["2025-11-25"]}));
    assert_eq!(classify_discover(&legacy_only), Probe::Handshake);

    let unknown_method: anyhow::Result<Value> =
        Err(RpcError { code: -32601, message: "Method not found".into(), data: None }.into());
    assert_eq!(classify_discover(&unknown_method), Probe::Handshake);

    let timeout: anyhow::Result<Value> = Err(anyhow::anyhow!("MCP request 1 timed out after 15s"));
    assert_eq!(classify_discover(&timeout), Probe::Handshake);

    let unsupported_legacy_only: anyhow::Result<Value> = Err(RpcError {
        code: ERR_UNSUPPORTED_PROTOCOL_VERSION,
        message: "Unsupported protocol version".into(),
        data: Some(json!({"supported": ["2025-11-25"], "requested": MODERN_VERSION})),
    }
    .into());
    assert_eq!(classify_discover(&unsupported_legacy_only), Probe::Handshake);
}

#[test]
fn modern_params_carry_meta_and_keep_arguments() {
    let p = decorate_params(&Era::Modern, Some(json!({"name": "x", "arguments": {"a": 1}}))).unwrap();
    assert_eq!(p["name"], json!("x"));
    assert_eq!(p["arguments"]["a"], json!(1));
    assert_eq!(p["_meta"][META_PROTOCOL_VERSION], json!(MODERN_VERSION));
    assert!(p["_meta"][META_CLIENT_CAPABILITIES].is_object());
    assert_eq!(p["_meta"][META_CLIENT_INFO]["name"], json!("ZettelAgent"));

    // A request with no params still gets them in the modern era…
    assert!(decorate_params(&Era::Modern, None).unwrap()["_meta"].is_object());
    // …and legacy params are untouched.
    assert_eq!(decorate_params(&Era::Legacy("2025-11-25".into()), None), None);
    assert_eq!(
        decorate_params(&Era::Legacy("2025-11-25".into()), Some(json!({"cursor": "c"}))),
        Some(json!({"cursor": "c"}))
    );
}

#[test]
fn sse_reader_skips_notifications_and_joins_multiline_data() {
    let body = concat!(
        ": keep-alive\n",
        "event: message\n",
        "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n",
        "\n",
        "id: 7\n",
        "data: {\"jsonrpc\":\"2.0\",\"id\":3,\n",
        "data:  \"result\":{\"ok\":true}}\n",
        "\n",
    );
    let v = read_sse_response(BufReader::new(body.as_bytes()), 3).unwrap();
    assert_eq!(v, json!({"ok": true}));
}

#[test]
fn sse_reader_ignores_other_ids_and_reports_errors() {
    let body = "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"error\":{\"code\":-32602,\"message\":\"bad\"}}\n\n";
    let err = read_sse_response(BufReader::new(body.as_bytes()), 2).unwrap_err();
    assert_eq!(err.downcast_ref::<RpcError>().unwrap().code, -32602);

    let missing = read_sse_response(BufReader::new("data: {}\n\n".as_bytes()), 5);
    assert!(missing.is_err());
}

#[test]
fn tool_errors_and_structured_results_are_flattened_honestly() {
    let err = json!({"content": [{"type": "text", "text": "no such note"}], "isError": true});
    assert_eq!(tool_result_text(&err), "Error: no such note");

    let structured = json!({"content": [], "structuredContent": {"n": 2}});
    assert!(tool_result_text(&structured).contains("\"n\": 2"));
}

#[test]
fn input_required_results_are_refused_only_in_the_modern_era() {
    let r = json!({"resultType": "input_required", "requestState": "x"});
    assert!(check_result_type(&Era::Modern, &r).is_err());
    assert!(check_result_type(&Era::Modern, &json!({"resultType": "complete"})).is_ok());
    assert!(check_result_type(&Era::Modern, &json!({})).is_ok());
    assert!(check_result_type(&Era::Modern, &json!({"resultType": "weird"})).is_err());
    assert!(check_result_type(&Era::Legacy("2025-11-25".into()), &r).is_ok());
}

#[test]
fn server_pings_get_answers_and_other_requests_get_method_not_found() {
    let ping = reply_to_server_request(&json!({"jsonrpc": "2.0", "id": 4, "method": "ping"}));
    assert_eq!(ping, json!({"jsonrpc": "2.0", "id": 4, "result": {}}));
    let roots = reply_to_server_request(&json!({"jsonrpc": "2.0", "id": "r", "method": "roots/list"}));
    assert_eq!(roots["error"]["code"], json!(-32601));
    assert_eq!(roots["id"], json!("r"));
}

// ── A minimal HTTP/1.1 server for transport tests ────────────────────────

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Value,
}

struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
}

impl Reply {
    fn json(v: Value) -> Self {
        Reply { status: 200, headers: vec![("Content-Type", "application/json".into())], body: v.to_string() }
    }
    fn sse(events: &[Value]) -> Self {
        let body = events.iter().map(|e| format!("event: message\ndata: {}\n\n", e)).collect::<String>();
        Reply { status: 200, headers: vec![("Content-Type", "text/event-stream".into())], body }
    }
    fn status(status: u16) -> Self {
        Reply { status, headers: vec![], body: String::new() }
    }
}

/// Read one HTTP request (headers + Content-Length body) from `stream`.
fn read_request(stream: &mut TcpStream) -> Option<Seen> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).ok()? == 0 {
            return None;
        }
        buf.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&buf).to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_string();
    let path = first.next()?.to_string();
    let mut headers = HashMap::new();
    for line in lines.filter(|l| !l.is_empty()) {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let len: usize = headers.get("content-length").and_then(|l| l.parse().ok()).unwrap_or(0);
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).ok()?;
    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
    Some(Seen { method, path, headers, body })
}

fn write_reply(stream: &mut TcpStream, reply: &Reply) {
    let mut out = format!("HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n", reply.status, reply.body.len());
    for (k, v) in &reply.headers {
        out.push_str(&format!("{}: {}\r\n", k, v));
    }
    out.push_str("\r\n");
    out.push_str(&reply.body);
    let _ = stream.write_all(out.as_bytes());
    let _ = stream.flush();
}

/// Serve `handler` on a random local port; returns the base URL and a log of
/// every request seen.
fn serve(handler: impl Fn(&Seen) -> Reply + Send + 'static) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let Some(req) = read_request(&mut stream) else { continue };
            let reply = handler(&req);
            log.lock().unwrap().push(req);
            write_reply(&mut stream, &reply);
        }
    });
    (url, seen)
}

fn rpc_method(req: &Seen) -> &str {
    req.body.get("method").and_then(Value::as_str).unwrap_or("")
}

fn rpc_result(req: &Seen, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": req.body["id"], "result": result})
}

// ── Transport behaviour ──────────────────────────────────────────────────

#[test]
fn modern_http_server_is_spoken_to_statelessly() {
    let (url, seen) = serve(|req| match rpc_method(req) {
        "server/discover" => Reply::json(rpc_result(req, json!({
            "resultType": "complete",
            "supportedVersions": [MODERN_VERSION],
            "capabilities": {"tools": {}},
            "ttlMs": 0, "cacheScope": "public",
        }))),
        // Page 1 as plain JSON, page 2 as an SSE stream with a progress
        // notification first: the client must handle both response shapes.
        "tools/list" if req.body["params"].get("cursor").is_none() => Reply::json(rpc_result(req, json!({
            "resultType": "complete",
            "tools": [{"name": "alpha", "inputSchema": {"type": "object"}}],
            "nextCursor": "page-2",
        }))),
        "tools/list" => Reply::sse(&[
            json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progress": 1}}),
            rpc_result(req, json!({"resultType": "complete", "tools": [{"name": "beta", "inputSchema": {"type": "object"}}]})),
        ]),
        "tools/call" => Reply::json(rpc_result(req, json!({
            "resultType": "complete",
            "content": [{"type": "text", "text": "called"}],
        }))),
        _ => Reply::status(400),
    });

    let mut server = McpServer::connect(&url, &[], "srv", &HashMap::new()).unwrap();
    assert_eq!(server.era, Era::Modern);
    let names: Vec<&str> = server.tools.iter().map(|t| t.function.name.as_str()).collect();
    assert_eq!(names, vec!["mcp_srv_alpha", "mcp_srv_beta"]);
    assert_eq!(server.call_tool("alpha", r#"{"q":"x"}"#).unwrap(), "called");

    let seen = seen.lock().unwrap();
    assert!(seen.iter().all(|r| rpc_method(r) != "initialize"), "no handshake with a modern server");
    for r in seen.iter() {
        assert_eq!(r.method, "POST");
        assert_eq!(r.headers.get("mcp-protocol-version").map(String::as_str), Some(MODERN_VERSION));
        assert_eq!(r.headers.get("mcp-method").map(String::as_str), Some(rpc_method(r)));
        assert!(r.headers.get("accept").unwrap().contains("text/event-stream"));
        assert_eq!(r.body["params"]["_meta"][META_PROTOCOL_VERSION], json!(MODERN_VERSION));
        assert!(r.headers.get("mcp-session-id").is_none());
    }
    let call = seen.iter().find(|r| rpc_method(r) == "tools/call").unwrap();
    assert_eq!(call.headers.get("mcp-name").map(String::as_str), Some("alpha"));
    assert_eq!(call.body["params"]["arguments"]["q"], json!("x"));
}

#[test]
fn handshake_era_http_server_gets_initialize_and_its_session() {
    let (url, seen) = serve(|req| match (req.method.as_str(), rpc_method(req)) {
        // A 2025-era server answers an unknown method with a JSON-RPC error.
        ("POST", "server/discover") => Reply::json(json!({
            "jsonrpc": "2.0", "id": req.body["id"], "error": {"code": -32601, "message": "Method not found"}
        })),
        ("POST", "initialize") => {
            let mut r = Reply::json(rpc_result(req, json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "old", "version": "1"},
            })));
            r.headers.push(("Mcp-Session-Id", "sess-1".into()));
            r
        }
        ("POST", "notifications/initialized") => Reply::status(202),
        ("POST", "tools/list") if req.headers.get("mcp-session-id").map(String::as_str) == Some("sess-1") => {
            Reply::json(rpc_result(req, json!({"tools": [{"name": "gamma", "inputSchema": {"type": "object"}}]})))
        }
        ("DELETE", _) => Reply::status(200),
        _ => Reply::status(400),
    });

    let mut server = McpServer::connect(&url, &[], "old", &HashMap::new()).unwrap();
    assert_eq!(server.era, Era::Legacy("2025-06-18".into()));
    assert_eq!(server.tools.len(), 1);
    server.disconnect();

    let seen = seen.lock().unwrap();
    let init = seen.iter().find(|r| rpc_method(r) == "initialize").unwrap();
    assert_eq!(init.body["params"]["protocolVersion"], json!(LATEST_LEGACY_VERSION));
    assert!(init.body["params"].get("_meta").is_none(), "handshake requests carry no modern _meta");
    assert!(init.headers.get("mcp-protocol-version").is_none(), "version is not agreed yet");

    let list = seen.iter().find(|r| rpc_method(r) == "tools/list").unwrap();
    assert_eq!(list.headers.get("mcp-protocol-version").map(String::as_str), Some("2025-06-18"));
    assert!(list.body.get("params").is_none());

    let delete = seen.iter().find(|r| r.method == "DELETE").expect("session is ended with DELETE");
    assert_eq!(delete.headers.get("mcp-session-id").map(String::as_str), Some("sess-1"));
}

/// The deprecated HTTP+SSE transport: GET opens a stream that announces a POST
/// endpoint; POSTs return 202 and their responses arrive on the stream.
#[test]
fn http_sse_server_is_reached_through_the_fallback() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stream_slot: Arc<Mutex<Option<TcpStream>>> = Arc::new(Mutex::new(None));
    let slot = stream_slot.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let Some(req) = read_request(&mut stream) else { continue };
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/sse") => {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\nevent: endpoint\ndata: /messages?session=abc\n\n",
                    );
                    let _ = stream.flush();
                    *slot.lock().unwrap() = Some(stream);
                }
                ("POST", "/messages?session=abc") => {
                    let result = match rpc_method(&req) {
                        "initialize" => Some(json!({"protocolVersion": "2024-11-05", "capabilities": {}})),
                        "tools/list" => Some(json!({"tools": [{"name": "delta", "inputSchema": {"type": "object"}}]})),
                        _ => None,
                    };
                    if let Some(result) = result {
                        let event = format!("event: message\ndata: {}\n\n", rpc_result(&req, result));
                        if let Some(s) = slot.lock().unwrap().as_mut() {
                            let _ = s.write_all(event.as_bytes());
                            let _ = s.flush();
                        }
                    }
                    write_reply(&mut stream, &Reply::status(202));
                }
                // Streamable HTTP POSTs to the stream URL are not understood.
                _ => write_reply(&mut stream, &Reply::status(405)),
            }
        }
    });

    let url = format!("http://{}/sse", addr);
    let server = McpServer::connect(&url, &[], "sse", &HashMap::new()).unwrap();
    assert_eq!(server.era, Era::Legacy("2024-11-05".into()));
    assert!(matches!(server.transport, Transport::LegacySse { .. }));
    assert_eq!(server.tools[0].function.name, "mcp_sse_delta");
}
