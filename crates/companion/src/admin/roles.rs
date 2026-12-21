//! Role mappings: which identity-provider claim values grant which role in the admin interface.
//!
//! A person holds every role their claims are granted (see
//! [`crate::check::identity::AdminAccess`]). A team lead's mapping also names the teams the role
//! reads, or the claim of the person's token that holds them.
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
use crate::check::identity::{Access, AdminAccess};
use crate::config::{AdminClaim, AdminRole};
use crate::revisions::{Area, Reload};

/// The longest issuer, claim name, value or team accepted, in characters, as the table counts
/// them.
const MAX_TEXT_CHARACTERS: usize = 512;

/// The most teams one team lead mapping may name.
pub const MAX_MAPPING_TEAMS: usize = 100;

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

    /// Every role the mappings grant to verified `claims`, with the team lead's teams; `Err`
    /// before the mappings were first read.
    pub fn access_of(&self, claims: &Map<String, Value>) -> Result<Option<Access>, NotRead> {
        let access = self
            .access
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        access
            .as_ref()
            .map(|access| access.access_of(claims))
            .ok_or(NotRead)
    }

    /// Reads every mapping from the database.
    pub async fn refresh(&self, pool: &Pool) -> Result<(), Error> {
        let client = pool.get().await?;
        let entries = client
            .query(
                "SELECT issuer, claim, value, role, teams, team_claim FROM role_mappings
                 ORDER BY id",
                &[],
            )
            .await?
            .iter()
            .map(|row| entry_from(row, 0))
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

fn role_from(text: &str) -> Result<AdminRole, Error> {
    AdminRole::named(text).ok_or_else(|| format!("unknown role {text:?} in role_mappings").into())
}

/// The mapping in the six columns of `row` from `first`: issuer, claim, value, role, teams and
/// team claim.
fn entry_from(row: &tokio_postgres::Row, first: usize) -> Result<AdminClaim, Error> {
    Ok(AdminClaim {
        issuer: row.try_get(first)?,
        claim: row.try_get(first + 1)?,
        value: row.try_get(first + 2)?,
        role: role_from(row.try_get(first + 3)?)?,
        teams: row.try_get(first + 4)?,
        team_claim: row.try_get(first + 5)?,
    })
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
            "INSERT INTO role_mappings (issuer, claim, value, role, teams, team_claim)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (issuer, claim, value, role) DO NOTHING
             RETURNING id",
            &[
                &entry.issuer,
                &entry.claim,
                &entry.value,
                &entry.role.name(),
                &entry.teams,
                &entry.team_claim,
            ],
        )
        .await?;
    row.map(|row| Ok(mapping_json(row.try_get(0)?, entry)))
        .transpose()
}

fn mapping_json(id: i64, entry: &AdminClaim) -> Value {
    let mut mapping = json!({
        "id": id,
        "issuer": entry.issuer,
        "claim": entry.claim,
        "value": entry.value,
        "role": entry.role.name(),
    });
    if let Some(teams) = &entry.teams {
        mapping["teams"] = json!(teams);
    }
    if let Some(claim) = &entry.team_claim {
        mapping["team_claim"] = json!(claim);
    }
    mapping
}

/// Every role mapping, oldest first.
pub async fn list(pool: &Pool) -> Result<Vec<Value>, StoreError> {
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT id, issuer, claim, value, role, teams, team_claim FROM role_mappings
             ORDER BY id",
            &[],
        )
        .await?;
    rows.iter()
        .map(|row| Ok(mapping_json(row.try_get(0)?, &entry_from(row, 1)?)))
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
    /// For a team lead: the teams it reads.
    #[serde(default)]
    pub teams: Option<Vec<String>>,
    /// For a team lead: the claim whose values are the teams it reads.
    #[serde(default)]
    pub team_claim: Option<String>,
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

/// Refuses a mapping whose team scope does not fit its role: a team lead's mapping names either
/// teams (1 to [`MAX_MAPPING_TEAMS`], each like a claim value) or a team claim, and no other
/// role's mapping names either.
pub fn check_scope(entry: &AdminClaim) -> Result<(), String> {
    match (entry.role, &entry.teams, &entry.team_claim) {
        (AdminRole::TeamLead, Some(teams), None) => {
            if teams.is_empty() || teams.len() > MAX_MAPPING_TEAMS {
                return Err(format!(
                    "a team lead mapping names 1 to {MAX_MAPPING_TEAMS} teams"
                ));
            }
            teams
                .iter()
                .try_for_each(|team| check_text("each team", team))
        }
        (AdminRole::TeamLead, None, Some(claim)) => check_text("team_claim", claim),
        (AdminRole::TeamLead, _, _) => Err(
            "a team lead mapping names either its teams or the claim that holds them".to_owned(),
        ),
        (_, None, None) => Ok(()),
        _ => Err("only a team lead mapping names teams or a team claim".to_owned()),
    }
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
        teams: new.teams,
        team_claim: new.team_claim,
    };
    check_scope(&entry).map_err(StoreError::Invalid)?;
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
            "DELETE FROM role_mappings WHERE id = $1
             RETURNING issuer, claim, value, role, teams, team_claim",
            &[&id],
        )
        .await?
    else {
        return Err(StoreError::NotFound("no role mapping has this id"));
    };
    let entry = entry_from(&row, 0)?;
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
