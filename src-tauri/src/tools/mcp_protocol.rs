//! Wire-level constants and helpers shared by the MCP server ([`super::mcp_server`])
//! and client ([`super::mcp_client`]).
//!
//! MCP now has two eras with different lifecycles:
//!
//! - **Modern (2026-07-28)**: stateless. There is no `initialize` handshake. Every
//!   request carries its protocol version and client capabilities in
//!   `params._meta`, every result carries `resultType`, and `server/discover`
//!   replaces the handshake as the way to learn what a server supports.
//! - **Legacy (2025-11-25 and earlier)**: `initialize` → `notifications/initialized`,
//!   version negotiated once per connection (stdio process or HTTP session).
//!
//! Both halves support both eras so we interoperate with every client and server
//! in the wild during the transition.

use serde_json::{json, Value};

/// The stateless revision.
pub const MODERN_VERSION: &str = "2026-07-28";

/// Newest handshake-based revision. What we offer in a legacy `initialize`.
pub const LATEST_LEGACY_VERSION: &str = "2025-11-25";

/// Every handshake-based revision we can speak, newest first. Our feature use
/// (tools, resources, prompts, text content, annotations as optional hints) is
/// identical across all of them, so accepting the older ones costs nothing.
pub const LEGACY_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// All supported revisions, newest first, as advertised in `server/discover`
/// and in `UnsupportedProtocolVersion` error data.
pub fn supported_versions() -> Vec<&'static str> {
    let mut v = vec![MODERN_VERSION];
    v.extend_from_slice(LEGACY_VERSIONS);
    v
}

// ── Reserved `_meta` keys (2026-07-28) ─────────────────────────────────────

pub const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
pub const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
pub const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
pub const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";

// ── `resultType` values ────────────────────────────────────────────────────

pub const RESULT_COMPLETE: &str = "complete";
pub const RESULT_INPUT_REQUIRED: &str = "input_required";

// ── MCP-specific JSON-RPC error codes (2026-07-28, range -32020..-32099) ───

pub const ERR_HEADER_MISMATCH: i64 = -32020;
pub const ERR_MISSING_CLIENT_CAPABILITY: i64 = -32021;
pub const ERR_UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

/// Our implementation identity, in the `Implementation` shape both eras use.
pub fn implementation_info() -> Value {
    json!({
        "name": "ZettelAgent",
        "title": "ZettelAgent",
        "version": env!("CARGO_PKG_VERSION"),
    })
}

/// Encode a value for an `Mcp-Name` / `Mcp-Param-*` header.
///
/// Header values must be visible ASCII. Anything else (a CJK tool name, a
/// `zettel://` URI with an encoded path is fine but a raw one is not) goes out as
/// `=?base64?<standard base64 of the UTF-8 bytes>?=`, which is what the
/// Streamable HTTP transport specifies for non-ASCII names.
pub fn encode_header_value(value: &str) -> String {
    let plain = !value.is_empty()
        && value.bytes().all(|b| (0x20..=0x7e).contains(&b))
        && !value.starts_with(' ')
        && !value.ends_with(' ')
        && !value.starts_with("=?");
    if plain {
        value.to_string()
    } else {
        use base64::Engine;
        format!("=?base64?{}?=", base64::engine::general_purpose::STANDARD.encode(value.as_bytes()))
    }
}

/// Inverse of [`encode_header_value`]. A value that is not an encoded word is
/// returned as is; a malformed encoded word is `None`.
pub fn decode_header_value(value: &str) -> Option<String> {
    let Some(inner) = value.strip_prefix("=?base64?").and_then(|v| v.strip_suffix("?=")) else {
        return Some(value.to_string());
    };
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(inner).ok()?;
    String::from_utf8(bytes).ok()
}

/// The `Mcp-Name` header value for a request, if the method has one.
///
/// `tools/call` and `prompts/get` name their target with `params.name`;
/// `resources/read` with `params.uri`. Other methods send no `Mcp-Name`.
pub fn request_name(method: &str, params: &Value) -> Option<String> {
    let key = match method {
        "tools/call" | "prompts/get" => "name",
        "resources/read" => "uri",
        _ => return None,
    };
    params.get(key).and_then(|v| v.as_str()).map(encode_header_value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_header_values_pass_through() {
        assert_eq!(encode_header_value("search_notes"), "search_notes");
        assert_eq!(encode_header_value("zettel://note/a%20b.md"), "zettel://note/a%20b.md");
    }

    #[test]
    fn non_ascii_header_values_are_base64_wrapped() {
        // "笔记" → UTF-8 e7 ac 94 e8 ae b0 → base64 "56yU6K6w"
        assert_eq!(encode_header_value("笔记"), "=?base64?56yU6K6w?=");
        // Control characters and leading/trailing spaces are not safe either.
        assert!(encode_header_value("a\nb").starts_with("=?base64?"));
        assert!(encode_header_value(" x").starts_with("=?base64?"));
        // A literal value that looks like an encoded word must itself be encoded,
        // or the receiver would decode it.
        assert!(encode_header_value("=?base64?x?=").starts_with("=?base64?"));
    }

    #[test]
    fn header_values_round_trip() {
        for v in ["read_note", "笔记", " x", "=?base64?x?="] {
            assert_eq!(decode_header_value(&encode_header_value(v)).as_deref(), Some(v));
        }
        assert_eq!(decode_header_value("=?base64?!!!?="), None);
    }

    #[test]
    fn request_name_follows_method() {
        let p = json!({"name": "read_note", "uri": "zettel://x"});
        assert_eq!(request_name("tools/call", &p).as_deref(), Some("read_note"));
        assert_eq!(request_name("prompts/get", &p).as_deref(), Some("read_note"));
        assert_eq!(request_name("resources/read", &p).as_deref(), Some("zettel://x"));
        assert_eq!(request_name("tools/list", &p), None);
    }

    #[test]
    fn supported_versions_lead_with_modern() {
        let v = supported_versions();
        assert_eq!(v[0], MODERN_VERSION);
        assert!(v.contains(&LATEST_LEGACY_VERSION));
        assert!(v.contains(&"2024-11-05"));
    }
}
