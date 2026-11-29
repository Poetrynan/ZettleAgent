//! Registered clients of the local MCP HTTP endpoint, and their bearer tokens.
//!
//! Each external agent (Claude Code, Cursor, a script…) gets its own token so
//! access can be revoked per client and proposals can be attributed to the
//! client that made them.
//!
//! ## Token handling
//! - A token is shown to the user **once**, at creation. Only its SHA-256 is
//!   stored, so a copy of the database does not leak working credentials.
//! - 244 bits of randomness (two v4 UUIDs), prefixed `zat_` so it is
//!   recognisable in logs and secret scanners.
//! - Revocation is a timestamp, not a delete: the row stays so the review UI
//!   can still show who made an old proposal.

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use sha2::{Digest, Sha256};

const TOKEN_PREFIX: &str = "zat_";

/// How often `last_used_at_ms` is rewritten. Writing on every request would put
/// a write on the shared writer connection for each tool call.
const LAST_USED_GRANULARITY_MS: i64 = 60_000;

/// Longest client name we keep. The name is user-supplied and shown in the UI
/// and in proposal attribution.
const MAX_NAME_CHARS: usize = 64;

/// A registered client, as shown in the settings UI. Never carries the token.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpClient {
    pub id: String,
    pub name: String,
    /// Last four characters of the token, so the user can tell two apart.
    pub token_hint: String,
    /// Read-only clients see no proposal tools and cannot stage changes.
    pub read_only: bool,
    pub created_at_ms: i64,
    pub last_used_at_ms: Option<i64>,
    pub revoked_at_ms: Option<i64>,
}

impl McpClient {
    /// The ChangeSet actor recorded for proposals from this client.
    pub fn actor(&self) -> String {
        format!("{}:{}", super::MCP_ACTOR, self.name)
    }
}

pub fn ensure_table(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS mcp_clients (
            id              TEXT PRIMARY KEY,
            name            TEXT NOT NULL,
            token_hash      TEXT NOT NULL UNIQUE,
            token_hint      TEXT NOT NULL,
            read_only       INTEGER NOT NULL DEFAULT 0,
            created_at_ms   INTEGER NOT NULL,
            last_used_at_ms INTEGER,
            revoked_at_ms   INTEGER
        );",
    )
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn hash_token(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    digest.iter().map(|b| format!("{:02x}", b)).collect()
}

fn new_token() -> String {
    format!(
        "{}{}{}",
        TOKEN_PREFIX,
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn row_to_client(row: &rusqlite::Row<'_>) -> rusqlite::Result<McpClient> {
    Ok(McpClient {
        id: row.get(0)?,
        name: row.get(1)?,
        token_hint: row.get(2)?,
        read_only: row.get::<_, i64>(3)? != 0,
        created_at_ms: row.get(4)?,
        last_used_at_ms: row.get(5)?,
        revoked_at_ms: row.get(6)?,
    })
}

const SELECT_COLUMNS: &str =
    "id, name, token_hint, read_only, created_at_ms, last_used_at_ms, revoked_at_ms";

/// Normalise a user-supplied client name: trimmed, control characters removed,
/// bounded length. Empty after that is an error.
fn clean_name(name: &str) -> anyhow::Result<String> {
    let cleaned: String = name
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME_CHARS)
        .collect();
    let cleaned = cleaned.trim().to_string();
    if cleaned.is_empty() {
        anyhow::bail!("Client name must not be empty");
    }
    Ok(cleaned)
}

/// Register a client. Returns it together with its token, which is not
/// retrievable afterwards.
pub fn create_client(conn: &Connection, name: &str, read_only: bool) -> anyhow::Result<(McpClient, String)> {
    ensure_table(conn)?;
    let name = clean_name(name)?;
    let token = new_token();
    let client = McpClient {
        id: uuid::Uuid::new_v4().to_string(),
        name,
        token_hint: token.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect(),
        read_only,
        created_at_ms: now_ms(),
        last_used_at_ms: None,
        revoked_at_ms: None,
    };
    conn.execute(
        "INSERT INTO mcp_clients (id, name, token_hash, token_hint, read_only, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            client.id,
            client.name,
            hash_token(&token),
            client.token_hint,
            client.read_only as i64,
            client.created_at_ms
        ],
    )?;
    Ok((client, token))
}

/// All clients, active first, newest first.
pub fn list_clients(conn: &Connection) -> anyhow::Result<Vec<McpClient>> {
    ensure_table(conn)?;
    let mut stmt = conn.prepare(&format!(
        "SELECT {SELECT_COLUMNS} FROM mcp_clients
         ORDER BY (revoked_at_ms IS NOT NULL), created_at_ms DESC"
    ))?;
    let rows = stmt.query_map([], row_to_client)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Revoke a client. Idempotent; returns whether a client with that id exists.
pub fn revoke_client(conn: &Connection, id: &str) -> anyhow::Result<bool> {
    ensure_table(conn)?;
    let changed = conn.execute(
        "UPDATE mcp_clients SET revoked_at_ms = COALESCE(revoked_at_ms, ?2) WHERE id = ?1",
        params![id, now_ms()],
    )?;
    Ok(changed > 0)
}

/// Resolve a presented bearer token to an active client, recording the use.
///
/// The lookup is by hash, so comparing against stored values never touches the
/// token itself; an attacker would need a SHA-256 preimage, not a timing leak.
pub fn authenticate(conn: &Connection, token: &str) -> anyhow::Result<Option<McpClient>> {
    let token = token.trim();
    if !token.starts_with(TOKEN_PREFIX) {
        return Ok(None);
    }
    ensure_table(conn)?;
    let client = conn
        .query_row(
            &format!(
                "SELECT {SELECT_COLUMNS} FROM mcp_clients
                 WHERE token_hash = ?1 AND revoked_at_ms IS NULL"
            ),
            params![hash_token(token)],
            row_to_client,
        )
        .optional()?;

    if let Some(client) = &client {
        let now = now_ms();
        let stale = client
            .last_used_at_ms
            .map_or(true, |t| now - t >= LAST_USED_GRANULARITY_MS);
        if stale {
            conn.execute(
                "UPDATE mcp_clients SET last_used_at_ms = ?2 WHERE id = ?1",
                params![client.id, now],
            )?;
        }
    }
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        Connection::open_in_memory().unwrap()
    }

    #[test]
    fn a_created_token_authenticates_and_is_stored_only_as_a_hash() {
        let conn = db();
        let (client, token) = create_client(&conn, "  Claude Code\n", false).unwrap();
        assert_eq!(client.name, "Claude Code");
        assert!(token.starts_with(TOKEN_PREFIX));
        assert_eq!(token.len(), TOKEN_PREFIX.len() + 64);
        assert!(token.ends_with(&client.token_hint));

        let stored: String = conn
            .query_row("SELECT token_hash FROM mcp_clients WHERE id = ?1", [&client.id], |r| r.get(0))
            .unwrap();
        assert_ne!(stored, token);
        assert!(!stored.contains(&token));

        let authed = authenticate(&conn, &token).unwrap().expect("valid token");
        assert_eq!(authed.id, client.id);
        assert!(authed.last_used_at_ms.is_none(), "returned row predates this use");
        assert!(list_clients(&conn).unwrap()[0].last_used_at_ms.is_some());
    }

    #[test]
    fn wrong_or_revoked_tokens_are_refused() {
        let conn = db();
        let (client, token) = create_client(&conn, "cursor", true).unwrap();
        assert!(authenticate(&conn, "zat_nope").unwrap().is_none());
        assert!(authenticate(&conn, "").unwrap().is_none());
        assert!(authenticate(&conn, &token.to_uppercase()).unwrap().is_none());

        assert!(revoke_client(&conn, &client.id).unwrap());
        assert!(authenticate(&conn, &token).unwrap().is_none());
        // Idempotent, and the first revocation time is kept.
        let first = list_clients(&conn).unwrap()[0].revoked_at_ms;
        assert!(revoke_client(&conn, &client.id).unwrap());
        assert_eq!(list_clients(&conn).unwrap()[0].revoked_at_ms, first);
        assert!(!revoke_client(&conn, "missing").unwrap());
    }

    #[test]
    fn tokens_are_unique_and_names_are_validated() {
        let conn = db();
        let (_, a) = create_client(&conn, "a", false).unwrap();
        let (_, b) = create_client(&conn, "a", false).unwrap();
        assert_ne!(a, b);
        assert!(create_client(&conn, "   ", false).is_err());
        let (long, _) = create_client(&conn, &"x".repeat(500), false).unwrap();
        assert_eq!(long.name.chars().count(), MAX_NAME_CHARS);
    }

    #[test]
    fn active_clients_list_before_revoked_ones() {
        let conn = db();
        let (old, _) = create_client(&conn, "old", false).unwrap();
        let (_, _) = create_client(&conn, "new", false).unwrap();
        revoke_client(&conn, &old.id).unwrap();
        let names: Vec<String> = list_clients(&conn).unwrap().into_iter().map(|c| c.name).collect();
        assert_eq!(names, vec!["new", "old"]);
    }

    #[test]
    fn actor_names_the_client() {
        let conn = db();
        let (client, _) = create_client(&conn, "Claude Code", false).unwrap();
        assert_eq!(client.actor(), "mcp:external:Claude Code");
    }
}
