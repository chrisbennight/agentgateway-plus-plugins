//! Which caller each MCP session belongs to.
//!
//! agentgateway hands out one session id per MCP session but serves anyone who presents it, so
//! the hook binds each session to a caller, as the MCP security best practices ask ("bind session
//! IDs to user-specific information", with the user taken from the verified token, never from
//! the client). The first caller whose request carries a session id owns it; a request from
//! anyone else on that session is refused. agentgateway sends `initialize` without a session id
//! and hands the id out in its answer, which the hook does not see, so the session is bound by
//! the client's next request that the hook checks.
//!
//! Bindings are in Postgres, shared by every instance of the service. The session id is kept
//! only as its SHA-256 digest. One statement claims a new session or reads the owner of a known
//! one, so two first requests at the same time cannot both own it: the second insert waits for
//! the first and then reads its owner.
//!
//! Bindings are never deleted by the service: agentgateway keeps accepting a session id it
//! encrypted for as long as its session key is unchanged, so a deleted binding would let the
//! next caller to present the id own a session that is still in use. Each binding is one small
//! row; after changing agentgateway's session key, which invalidates every earlier id, the
//! operator may delete them all.

use deadpool_postgres::Pool;
use sha2::{Digest, Sha256};

use crate::Error;

/// Claims session `$1` (a digest) for user `$2` if no one owns it, and returns its owner.
const BIND: &str = "INSERT INTO mcp_sessions (session_digest, user_id) VALUES ($1, $2)
     ON CONFLICT (session_digest) DO UPDATE SET last_seen_at = now()
     RETURNING user_id";

/// Whether `user` owns `session`: true if they claimed it now or before, false if someone else
/// did.
pub async fn owns(pool: &Pool, session: &str, user: &str) -> Result<bool, Error> {
    let digest = Sha256::digest(session.as_bytes()).to_vec();
    let client = pool.get().await?;
    let statement = client.prepare_cached(BIND).await?;
    let row = client.query_one(&statement, &[&digest, &user]).await?;
    let owner: String = row.try_get(0)?;
    Ok(owner == user)
}
