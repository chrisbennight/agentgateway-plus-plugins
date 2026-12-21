//! Role mappings: which identity-provider claim values grant which role in the admin interface.
//!
//! The mappings are data in the `role_mappings` table. The settings' `sign_in.admin_claims` are
//! written there once, at the first start with an admin interface ([`seed`]); after that the
//! admin API changes them, and the settings' list is not read again. Every change raises the
//! `role_mappings` data revision, so every instance reads the table again within about a second
//! (see [`crate::revisions`]). Roles are worked out on each request from the current mappings,
//! for access tokens and for browser sessions alike, so a change applies to people already
//! signed in.

use std::sync::{Arc, RwLock};

use deadpool_postgres::Pool;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_postgres::Transaction;

use super::store::{Actor, StoreError};
use crate::Error;
use crate::check::identity::AdminAccess;
use crate::config::{AdminClaim, AdminRole};
use crate::revisions::{Area, Reload};

/// The longest issuer, claim name or value accepted, in characters, as the table counts them.
const MAX_TEXT_CHARACTERS: usize = 512;

/// The role mappings this instance holds, read from the database.
#[derive(Default)]
pub struct RoleMappings {
    /// `None` until the first reading.
    access: RwLock<Option<AdminAccess>>,
}

impl RoleMappings {
    /// Mappings holding `entries`, as if just read; for tests.
    pub fn holding(entries: Vec<AdminClaim>) -> Self {
        Self {
            access: RwLock::new(Some(AdminAccess::from_entries(entries))),
        }
    }

    /// The highest role the mappings grant to verified `claims`; `Err` before the mappings were
    /// first read.
    pub fn role_of(&self, claims: &Map<String, Value>) -> Result<Option<AdminRole>, NotRead> {
        let access = self
            .access
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        access
            .as_ref()
            .map(|access| access.role_of(claims))
            .ok_or(NotRead)
    }

    /// Reads every mapping from the database.
    pub async fn refresh(&self, pool: &Pool) -> Result<(), Error> {
        let client = pool.get().await?;
        let entries = client
            .query(
                "SELECT issuer, claim, value, role FROM role_mappings ORDER BY id",
                &[],
            )
            .await?
            .iter()
            .map(|row| {
                Ok(AdminClaim {
                    issuer: row.try_get(0)?,
                    claim: row.try_get(1)?,
                    value: row.try_get(2)?,
                    role: role_from(row.try_get(3)?)?,
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        *self
            .access
            .write()
            .unwrap_or_else(|poison| poison.into_inner()) =
            Some(AdminAccess::from_entries(entries));
        Ok(())
    }

    /// How a [`crate::revisions::Watcher`] reads the mappings again when their revision moves.
    pub fn reload(self: &Arc<Self>, pool: &Pool) -> (Area, Reload) {
        let (mappings, pool) = (self.clone(), pool.clone());
        (
            Area::RoleMappings,
            Box::new(move || {
                let (mappings, pool) = (mappings.clone(), pool.clone());
                Box::pin(async move { mappings.refresh(&pool).await })
            }),
        )
    }
}

/// The role mappings have not been read yet, so no role can be worked out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotRead;

fn role_from(text: String) -> Result<AdminRole, Error> {
    match text.as_str() {
        "admin" => Ok(AdminRole::Admin),
        "viewer" => Ok(AdminRole::Viewer),
        "agent" => Ok(AdminRole::Agent),
        _ => Err(format!("unknown role {text:?} in role_mappings").into()),
    }
}

fn role_name(role: AdminRole) -> &'static str {
    match role {
        AdminRole::Admin => "admin",
        AdminRole::Viewer => "viewer",
        AdminRole::Agent => "agent",
    }
}

/// Writes the settings' `entries` as the role mappings, if they were never written before, like
/// the settings' budgets: not as a change in `admin_changes`. Returns whether they were written
/// now. The first instance to start writes them; the claim of
/// the `role_mappings` revision row decides which, so two instances starting at once cannot both
/// write them, and removing every mapping later does not bring the settings' back.
pub async fn seed(pool: &Pool, entries: &[AdminClaim]) -> Result<bool, Error> {
    let mut client = pool.get().await?;
    let transaction = client.transaction().await?;
    let claimed = transaction
        .execute(
            "INSERT INTO data_revisions (area, revision) VALUES ($1, 1)
             ON CONFLICT (area) DO NOTHING",
            &[&Area::RoleMappings.name()],
        )
        .await?;
    if claimed == 0 {
        return Ok(false);
    }
    for entry in entries {
        insert(&transaction, entry).await?;
    }
    transaction.commit().await?;
    Ok(true)
}

/// Adds `entry`, unless the same mapping exists. Returns the mapping added.
async fn insert(transaction: &Transaction<'_>, entry: &AdminClaim) -> Result<Option<Value>, Error> {
    let row = transaction
        .query_opt(
            "INSERT INTO role_mappings (issuer, claim, value, role) VALUES ($1, $2, $3, $4)
             ON CONFLICT (issuer, claim, value, role) DO NOTHING
             RETURNING id",
            &[
                &entry.issuer,
                &entry.claim,
                &entry.value,
                &role_name(entry.role),
            ],
        )
        .await?;
    row.map(|row| Ok(mapping_json(row.try_get(0)?, entry)))
        .transpose()
}

fn mapping_json(id: i64, entry: &AdminClaim) -> Value {
    json!({
        "id": id,
        "issuer": entry.issuer,
        "claim": entry.claim,
        "value": entry.value,
        "role": role_name(entry.role),
    })
}

/// Every role mapping, oldest first.
pub async fn list(pool: &Pool) -> Result<Vec<Value>, StoreError> {
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT id, issuer, claim, value, role FROM role_mappings ORDER BY id",
            &[],
        )
        .await?;
    rows.iter()
        .map(|row| {
            let entry = AdminClaim {
                issuer: row.try_get(1)?,
                claim: row.try_get(2)?,
                value: row.try_get(3)?,
                role: role_from(row.try_get(4)?)?,
            };
            Ok(mapping_json(row.try_get(0)?, &entry))
        })
        .collect()
}

/// A new role mapping as the API takes it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewMapping {
    pub issuer: String,
    pub claim: String,
    pub value: String,
    pub role: AdminRole,
}

/// Refuses a mapping's issuer, claim name or claim value that the `role_mappings` table would
/// not store, so settings that pass `--check` also seed.
pub fn check_text(name: &str, text: &str) -> Result<(), String> {
    if text.is_empty() || text.chars().count() > MAX_TEXT_CHARACTERS || text.contains('\0') {
        return Err(format!(
            "{name} must be 1 to {MAX_TEXT_CHARACTERS} characters without NUL characters"
        ));
    }
    Ok(())
}

/// Adds a role mapping, records the change, and raises the revision so every instance applies
/// it.
pub async fn create(
    transaction: &Transaction<'_>,
    actor: &Actor,
    new: NewMapping,
) -> Result<Value, StoreError> {
    if !crate::check::identity::is_http_url(&new.issuer) {
        return Err(StoreError::Invalid(
            "issuer must be an http or https URL with a host and no query or fragment".to_owned(),
        ));
    }
    for (name, text) in [
        ("issuer", &new.issuer),
        ("claim", &new.claim),
        ("value", &new.value),
    ] {
        check_text(name, text).map_err(StoreError::Invalid)?;
    }
    let entry = AdminClaim {
        issuer: new.issuer,
        claim: new.claim,
        value: new.value,
        role: new.role,
    };
    let Some(created) = insert(transaction, &entry).await? else {
        return Err(StoreError::Conflict(
            "this role mapping exists already",
            Value::Null,
        ));
    };
    crate::revisions::bump(transaction, Area::RoleMappings).await?;
    super::store::record_change(
        transaction,
        actor,
        "role_mapping.create",
        ("role_mapping", &created["id"].to_string()),
        None,
        Some(&created),
    )
    .await?;
    Ok(created)
}

/// Removes the role mapping `id`, records the change, and raises the revision so every instance
/// applies it.
pub async fn remove(
    transaction: &Transaction<'_>,
    actor: &Actor,
    id: i64,
) -> Result<(), StoreError> {
    let Some(row) = transaction
        .query_opt(
            "DELETE FROM role_mappings WHERE id = $1 RETURNING issuer, claim, value, role",
            &[&id],
        )
        .await?
    else {
        return Err(StoreError::NotFound("no role mapping has this id"));
    };
    let entry = AdminClaim {
        issuer: row.try_get(0)?,
        claim: row.try_get(1)?,
        value: row.try_get(2)?,
        role: role_from(row.try_get(3)?)?,
    };
    crate::revisions::bump(transaction, Area::RoleMappings).await?;
    super::store::record_change(
        transaction,
        actor,
        "role_mapping.remove",
        ("role_mapping", &id.to_string()),
        Some(&mapping_json(id, &entry)),
        None,
    )
    .await
}
