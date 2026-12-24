//! API keys as identities: what a key looks like, and how a presented key is found.
//!
//! A key is a record in `users` with the id `key:<name>` (see [`crate::admin::keys`], which
//! creates and changes them). Its secret is [`KEY_PREFIX`] followed by 64 hexadecimal digits: 256
//! bits from the operating system's secure generator. Only the SHA-256 digest of the whole secret
//! and its last four characters are stored, in `key_secrets`. The secret is long and random, so a
//! fast hash is enough: there is nothing to guess.
//!
//! [`find`] is the one way to tell which key a secret is. Nothing is cached, so a change to a
//! key applies from the next lookup, at every instance.

use deadpool_postgres::{GenericClient, Pool};
use sha2::{Digest, Sha256};
use tokio_postgres::Row;

use crate::Error;
use crate::check::identity::NAMED_KEY_PREFIX;
use crate::config::AdminRole;

/// What every key's secret starts with. The gateway's configuration and secret scanners may match
/// on it, so it never changes.
pub const KEY_PREFIX: &str = "agwp_";

/// The longest key name accepted, in bytes.
pub const MAX_NAME_BYTES: usize = 128;

/// Whether `name` can name a key: 1 to [`MAX_NAME_BYTES`] ASCII letters, digits, `.`, `_` and
/// `-`, so an id is safe to write in a URL, a policy and a log. `.` and `..` are not names: in a
/// URL's path they mean a place, not a name, and clients rewrite them away. A key's secret is not
/// a name either: a name is kept, and shown, for good.
pub fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !holds_secret(name)
        && name.len() <= MAX_NAME_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

/// The id of the key called `name`. It does not depend on the key's team, so it stays the same
/// when the key moves.
pub fn key_id(name: &str) -> String {
    format!("{NAMED_KEY_PREFIX}{name}")
}

/// Whether the user id `id` is that of a key, which only creating the key may make a record for.
/// An id with a `#` is not: earlier releases recorded keys listed in the gateway's configuration as
/// `key:<team>#<name>`, and no name of a key kept here can hold one.
pub fn is_key_id(id: &str) -> bool {
    id.strip_prefix(NAMED_KEY_PREFIX)
        .is_some_and(|name| !name.contains('#'))
}

/// The digest a secret is stored and looked up by.
pub fn hash(secret: &str) -> Vec<u8> {
    Sha256::digest(secret.as_bytes()).to_vec()
}

/// `text` with the random part of everything in it that looks like a key's secret removed, for
/// text that is kept as a caller sent it.
pub fn without_secrets(text: &str) -> String {
    let mut parts = text.split(KEY_PREFIX);
    let mut clean = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        clean.push_str(KEY_PREFIX);
        let random = part.len()
            - part
                .trim_start_matches(|c: char| c.is_ascii_hexdigit())
                .len();
        // Also most of a secret, pasted short, is not kept.
        if random >= 16 {
            clean.push_str("[removed]");
            clean.push_str(&part[random..]);
        } else {
            clean.push_str(part);
        }
    }
    clean
}

/// Whether `text` holds what looks like a key's secret, in whole or in large part.
pub fn holds_secret(text: &str) -> bool {
    without_secrets(text) != text
}

/// The characters of a secret that are stored as they are, to tell secrets apart.
pub fn hint(secret: &str) -> &str {
    &secret[secret.len().saturating_sub(4)..]
}

/// A key as its record says, and whether it may be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// `key:<name>`.
    pub id: String,
    pub team: Option<String>,
    pub org: Option<String>,
    pub roles: Vec<String>,
    pub model_access: bool,
    pub tool_access: bool,
    pub dashboard_role: Option<AdminRole>,
    /// The names of the limited admin permissions granted to the key.
    pub permission_sets: Vec<String>,
    /// The key is blocked. Its team may be blocked too, which the caller's records say (see
    /// [`crate::callers`]).
    pub blocked: bool,
    pub revoked: bool,
    /// The key has passed its expiry, or the secret it was found by was replaced and its time is
    /// over.
    pub expired: bool,
}

impl Found {
    /// Whether the secret signs its key in.
    pub fn usable(&self) -> bool {
        !(self.blocked || self.revoked || self.expired)
    }
}

/// The statement of [`find`]: one lookup of the digest `$1` in the unique index of
/// `key_secrets`, and the key's record by its id.
const FIND: &str = "SELECT u.id, u.team_id, u.org_id, u.roles, u.model_access, u.tool_access,
            u.dashboard_role, coalesce(a.permission_sets, '{}'), u.blocked,
            u.revoked_at IS NOT NULL,
            coalesce(u.expires_at <= now(), false) OR coalesce(s.ends_at <= now(), false)
     FROM key_secrets s
     JOIN users u ON u.id = s.key_id
     LEFT JOIN agents a ON a.key_id = u.id
     WHERE s.hash = $1";

/// The statement of [`by_id`], with the columns of [`FIND`]. No secret is asked about.
const BY_ID: &str = "SELECT u.id, u.team_id, u.org_id, u.roles, u.model_access, u.tool_access,
            u.dashboard_role, coalesce(a.permission_sets, '{}'), u.blocked,
            u.revoked_at IS NOT NULL, coalesce(u.expires_at <= now(), false)
     FROM users u
     LEFT JOIN agents a ON a.key_id = u.id
     WHERE u.id = $1 AND u.kind = 'key'";

/// The key `secret` belongs to, if it is a key's secret, whether or not it may still be used.
/// Times are compared with the database's clock, which every instance shares.
pub async fn find(pool: &Pool, secret: &str) -> Result<Option<Found>, Error> {
    if !secret.starts_with(KEY_PREFIX) {
        return Ok(None);
    }
    let client = pool.get().await?;
    find_by_hash(&client, &hash(secret)).await
}

/// The key whose secret has the digest `hashed` (see [`hash`]), as [`find`] answers it. For what
/// keeps the digest of a secret presented earlier, such as a browser session.
pub async fn find_by_hash(
    client: &impl GenericClient,
    hashed: &[u8],
) -> Result<Option<Found>, Error> {
    let statement = client.prepare_cached(FIND).await?;
    let row = client.query_opt(&statement, &[&hashed]).await?;
    row.as_ref().map(found).transpose()
}

/// The key with the id `id`, if there is one, to say what [`find`] would say of its secret.
pub async fn by_id(pool: &Pool, id: &str) -> Result<Option<Found>, Error> {
    let row = pool.get().await?.query_opt(BY_ID, &[&id]).await?;
    row.as_ref().map(found).transpose()
}

/// A row of [`FIND`] or [`BY_ID`].
fn found(row: &Row) -> Result<Found, Error> {
    let dashboard_role: Option<&str> = row.try_get(6)?;
    Ok(Found {
        id: row.try_get(0)?,
        team: row.try_get(1)?,
        org: row.try_get(2)?,
        roles: row.try_get(3)?,
        model_access: row.try_get(4)?,
        tool_access: row.try_get(5)?,
        dashboard_role: dashboard_role.and_then(AdminRole::named),
        permission_sets: row.try_get(7)?,
        blocked: row.try_get(8)?,
        revoked: row.try_get(9)?,
        expired: row.try_get(10)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_plain_text_and_ids_are_only_the_name() {
        for name in ["ci", "CI-pipeline.2_a", &"n".repeat(MAX_NAME_BYTES)] {
            assert!(valid_name(name), "{name:?}");
            assert_eq!(key_id(name), format!("key:{name}"));
            assert!(is_key_id(&key_id(name)));
        }
        for name in [
            "",
            ".",
            "..",
            "a b",
            "a/b",
            "team#ci",
            "a%23",
            "a:b",
            "caf\u{e9}",
            &"n".repeat(MAX_NAME_BYTES + 1),
            &format!("{KEY_PREFIX}{}", "0123456789abcdef".repeat(4)),
        ] {
            assert!(!valid_name(name), "{name:?}");
        }
        // A key listed in the gateway's configuration, and a person.
        assert!(!is_key_id("key:blue#ci"));
        assert!(!is_key_id("https://issuer#key:ci"));
    }

    #[test]
    fn text_kept_as_sent_holds_no_secret() {
        let random = "0123456789abcdef".repeat(4);
        let secret = format!("{KEY_PREFIX}{random}");
        assert_eq!(without_secrets(&secret), "agwp_[removed]");
        assert_eq!(
            without_secrets(&format!("a {secret} and {secret}, {}", &secret[..30])),
            "a agwp_[removed] and agwp_[removed], agwp_[removed]"
        );
        for text in ["", "agwp_", "agwp_ keys", "agwp_cafe", "caf\u{e9}"] {
            assert_eq!(without_secrets(text), text);
        }
    }

    #[test]
    fn the_hint_is_the_last_four_characters() {
        assert_eq!(hint("agwp_0123456789abcdef"), "cdef");
        assert_eq!(hint("abc"), "abc");
    }
}
