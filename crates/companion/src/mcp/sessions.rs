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
//! A binding unused for [`RETENTION`] is deleted. agentgateway keeps accepting a session id it
//! encrypted for as long as its session key is unchanged, so after that time the next caller to
//! use the id owns it.

use std::time::Duration;

use deadpool_postgres::Pool;
use sha2::{Digest, Sha256};

use crate::Error;

/// How long a session may go unused before its binding is deleted.
pub const RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// How often bindings older than [`RETENTION`] are deleted.
pub const CLEANUP_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Claims session `$1` (a digest) for user `$2` if no one owns it, and returns its owner.
const BIND: &str = "INSERT INTO mcp_sessions (session_digest, user_id) VALUES ($1, $2)
     ON CONFLICT (session_digest) DO UPDATE SET last_seen_at = now()
     RETURNING user_id";

/// Deletes bindings unused for longer than `$1` seconds.
const FORGET_IDLE: &str =
    "DELETE FROM mcp_sessions WHERE last_seen_at < now() - make_interval(secs => $1)";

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

/// Deletes bindings unused for longer than [`RETENTION`]; returns how many.
pub async fn forget_idle(pool: &Pool) -> Result<u64, Error> {
    let client = pool.get().await?;
    let seconds = RETENTION.as_secs() as f64;
    Ok(client.execute(FORGET_IDLE, &[&seconds]).await?)
}

/// Deletes idle bindings every [`CLEANUP_INTERVAL`] until `stop` resolves. A failed deletion is
/// logged and tried again at the next interval; bindings only grow meanwhile.
pub async fn keep_forgetting_idle(pool: Pool, stop: impl std::future::Future<Output = ()>) {
    tokio::pin!(stop);
    let mut interval = tokio::time::interval(CLEANUP_INTERVAL);
    loop {
        tokio::select! {
            () = &mut stop => return,
            _ = interval.tick() => {}
        }
        match forget_idle(&pool).await {
            Ok(0) => {}
            Ok(count) => tracing::info!(count, "deleted idle MCP session bindings"),
            Err(error) => tracing::warn!(
                error = %crate::db::describe_any(&error),
                "could not delete idle MCP session bindings; trying again later"
            ),
        }
    }
}
