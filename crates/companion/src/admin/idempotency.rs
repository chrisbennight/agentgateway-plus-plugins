//! Changes that are safe to repeat.
//!
//! A change may carry an `Idempotency-Key` header: any text the client chooses, the same for
//! every attempt at one change. The key is claimed at the start of the change's transaction, and
//! the answer stored before it commits, so the change and its stored answer are committed
//! together or not at all:
//!
//! - A repeat with the same key and the same request (method, path with query, and body) gets the
//!   stored answer, from any instance, and changes nothing.
//! - The same key with a different request is refused with 422 `idempotency_key_reused`.
//! - A repeat that arrives while the first attempt is still running waits for it, then gets its
//!   answer; if the first attempt failed, nothing was stored and the repeat runs as new.
//! - A change that is refused (for example for a stale version) stores nothing, so a repeat is
//!   decided again.
//!
//! Keys belong to the person or agent that sent them, and are kept for [`KEPT_FOR_HOURS`] hours;
//! after that the same key starts a new change. Expired keys are deleted when their actor next
//! makes a change with a key, so a key and its answer can stay stored longer, never used.

use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio_postgres::Transaction;

use super::store::StoreError;
use crate::keys::holds_secret;

/// The request header that carries the key.
pub const HEADER: &str = "idempotency-key";

/// The longest key accepted, in bytes.
pub const MAX_KEY_BYTES: usize = 255;

/// How long a key and its answer are kept.
pub const KEPT_FOR_HOURS: i32 = 24;

/// A change request's key, and the fingerprint of the request it came with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestKey {
    pub key: String,
    pub fingerprint: String,
}

/// Whether `key` is acceptable: 1 to [`MAX_KEY_BYTES`] printable ASCII characters without spaces.
/// A key's secret is not: the key of a request is kept in the change history.
pub fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_KEY_BYTES
        && key.bytes().all(|byte| byte.is_ascii_graphic())
        && !holds_secret(key)
}

/// The SHA-256 digest, in lowercase hexadecimal, of a request's method, path with query, and
/// body.
pub fn fingerprint(method: &str, path_and_query: &str, body: &[u8]) -> String {
    let mut digest = Sha256::new();
    for part in [
        method.as_bytes(),
        b"\n",
        path_and_query.as_bytes(),
        b"\n",
        body,
    ] {
        digest.update(part);
    }
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// What claiming a key found.
#[derive(Debug, PartialEq, Eq)]
pub enum Claim {
    /// The key is new: make the change, then [`store`] its answer in the same transaction.
    New,
    /// The same request was answered before with this status and body.
    Answered { status: u16, body: Option<Value> },
    /// The key was used for a different request.
    Reused,
}

/// Claims `key` for `actor` in `transaction`. A claim by another transaction still in progress is
/// waited for.
pub async fn claim(
    transaction: &Transaction<'_>,
    actor: &str,
    key: &RequestKey,
) -> Result<Claim, StoreError> {
    // A key past its time is forgotten, so it can start a new change. Rows another change holds
    // are left for a later change, so a long change never makes this one wait.
    transaction
        .execute(
            "DELETE FROM idempotency_keys
             WHERE (actor, key) IN (
                 SELECT actor, key FROM idempotency_keys
                 WHERE actor = $1 AND created_at < now() - make_interval(hours => $2)
                 FOR UPDATE SKIP LOCKED
             )",
            &[&actor, &KEPT_FOR_HOURS],
        )
        .await?;
    let inserted = transaction
        .query_opt(
            "INSERT INTO idempotency_keys (actor, key, fingerprint) VALUES ($1, $2, $3)
             ON CONFLICT (actor, key) DO NOTHING
             RETURNING 1",
            &[&actor, &key.key, &key.fingerprint],
        )
        .await?;
    if inserted.is_some() {
        return Ok(Claim::New);
    }
    // The row was committed by an earlier attempt; this statement sees it.
    let row = transaction
        .query_one(
            "SELECT fingerprint, status, answer::text FROM idempotency_keys
             WHERE actor = $1 AND key = $2",
            &[&actor, &key.key],
        )
        .await?;
    let fingerprint: String = row.try_get(0)?;
    if fingerprint != key.fingerprint {
        return Ok(Claim::Reused);
    }
    let status: Option<i16> = row.try_get(1)?;
    let status = status
        .and_then(|status| u16::try_from(status).ok())
        .ok_or_else(|| StoreError::Database("a stored answer has no status".into()))?;
    let body = row
        .try_get::<_, Option<String>>(2)?
        .map(|text| serde_json::from_str(&text))
        .transpose()
        .map_err(|error| StoreError::Database(error.into()))?;
    Ok(Claim::Answered { status, body })
}

/// Stores the answer to the change claimed with `key`, in the change's transaction.
pub async fn store(
    transaction: &Transaction<'_>,
    actor: &str,
    key: &RequestKey,
    status: u16,
    body: Option<&Value>,
) -> Result<(), StoreError> {
    let status = i16::try_from(status).map_err(|error| StoreError::Database(error.into()))?;
    transaction
        .execute(
            "UPDATE idempotency_keys SET status = $3, answer = $4::text::jsonb
             WHERE actor = $1 AND key = $2",
            &[&actor, &key.key, &status, &body.map(Value::to_string)],
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_short_printable_text() {
        assert!(valid_key("retry-7f3c"));
        assert!(valid_key(&"k".repeat(MAX_KEY_BYTES)));
        assert!(!valid_key(""));
        assert!(!valid_key(&"k".repeat(MAX_KEY_BYTES + 1)));
        assert!(!valid_key("with space"));
        assert!(!valid_key("caf\u{e9}"));
        assert!(!valid_key(&format!(
            "agwp_{}",
            "0123456789abcdef".repeat(4)
        )));
    }

    #[test]
    fn the_fingerprint_covers_method_path_and_body() {
        let base = fingerprint("POST", "/api/v1/budgets", b"{}");
        assert_eq!(base.len(), 64);
        assert_eq!(base, fingerprint("POST", "/api/v1/budgets", b"{}"));
        assert_ne!(base, fingerprint("PATCH", "/api/v1/budgets", b"{}"));
        assert_ne!(base, fingerprint("POST", "/api/v1/budgets?x=1", b"{}"));
        assert_ne!(base, fingerprint("POST", "/api/v1/budgets", b"{ }"));
    }
}
