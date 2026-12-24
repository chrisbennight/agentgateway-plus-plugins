//! Agents: programs that sign in with the identity provider's OAuth client credentials grant and
//! act through the MCP interface (see [`super::mcp`]) or the admin API.
//!
//! A token is an agent's when a role mapping marks it with the role `agent` (see
//! [`super::roles`]). The first time an agent's token is used, the agent is recorded in the
//! `agents` table as `issuer#subject` with the default permission sets
//! ([`Permission::AGENT_DEFAULTS`]: read, and propose prices). A platform admin grants it other
//! sets through the admin API (`PATCH /agents/{id}`), recorded like every change. The sets are read
//! from the table on each of the agent's requests, so a change applies from its next request, at
//! every instance.
//!
//! Each permission set is named after the one permission it grants; every permission can be
//! granted except changing role mappings and changing agents' permissions
//! ([`Permission::reserved_for_people`]), which are refused to agents in code, whatever the table
//! holds, so no change to data can grant them; the API also refuses to grant them.

use deadpool_postgres::Pool;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_postgres::Transaction;

use super::auth::{Admin, Verified};
use super::operations::Permission;
use super::store::{Actor, StoreError};

/// The longest display name kept, in characters.
const MAX_DISPLAY_NAME_CHARACTERS: usize = 200;

/// The columns [`agent_json`] reads.
const COLUMNS: &str = "id, issuer, subject, display_name, permission_sets,
    to_char(first_seen_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'),
    to_char(last_seen_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'),
    version";

/// The agent a verified token whose role is [`AdminRole::Agent`] names, with the permissions its
/// data grants now. Records the agent, with the default permission sets, on its first use, and
/// when it was last seen.
pub async fn sign_in(
    pool: &Pool,
    verified: Verified,
    user_claim: &str,
) -> Result<Admin, StoreError> {
    let text = |name: &str| {
        verified
            .claims
            .get(name)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    };
    // The verifier checked both: the token names its issuer and its user.
    let (Some(issuer), Some(subject)) = (text("iss"), text(user_claim)) else {
        return Err(StoreError::Invalid(
            "the token names no issuer or user".to_owned(),
        ));
    };
    let display_name: String = text("azp")
        .or_else(|| text("client_id"))
        .unwrap_or(subject)
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_DISPLAY_NAME_CHARACTERS)
        .collect();
    let defaults: Vec<&str> = Permission::AGENT_DEFAULTS
        .iter()
        .map(|permission| permission.name())
        .collect();
    let client = pool.get().await?;
    let row = client
        .query_one(
            "INSERT INTO agents (issuer, subject, display_name, permission_sets)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (issuer, subject) DO UPDATE SET last_seen_at = now()
             RETURNING permission_sets",
            &[&issuer, &subject, &display_name, &defaults],
        )
        .await?;
    let sets: Vec<String> = row.try_get(0)?;
    Ok(Admin::agent(verified.id, granted(&sets)))
}

/// The permissions the permission sets `names` grant. Only the agent permission sets grant
/// anything: any other name, whether written by a newer release or by hand, grants nothing.
pub(super) fn granted(names: &[String]) -> Vec<Permission> {
    names
        .iter()
        .filter_map(|name| Permission::named(name))
        .filter(|permission| Permission::AGENT_SETS.contains(permission))
        .collect()
}

fn agent_json(row: &tokio_postgres::Row) -> Result<Value, StoreError> {
    Ok(json!({
        "id": row.try_get::<_, i64>(0)?,
        "issuer": row.try_get::<_, String>(1)?,
        "subject": row.try_get::<_, String>(2)?,
        "display_name": row.try_get::<_, String>(3)?,
        "permission_sets": row.try_get::<_, Vec<String>>(4)?,
        "first_seen_at": row.try_get::<_, String>(5)?,
        "last_seen_at": row.try_get::<_, String>(6)?,
        "version": row.try_get::<_, i64>(7)?,
    }))
}

/// Every agent, oldest first. A key's permission sets are kept in the same table but are read and
/// changed with the key (see [`super::keys`]).
pub async fn list(pool: &Pool) -> Result<Vec<Value>, StoreError> {
    let client = pool.get().await?;
    let rows = client
        .query(
            &format!("SELECT {COLUMNS} FROM agents WHERE key_id IS NULL ORDER BY id"),
            &[],
        )
        .await?;
    rows.iter().map(agent_json).collect()
}

/// A change to an agent's permission sets, as the API takes it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetsChange {
    pub version: i64,
    pub permission_sets: Vec<String>,
}

/// The permission sets `names`, each one an agent may hold, in the order of
/// [`Permission::AGENT_SETS`] and without repeats.
pub(super) fn checked_sets(names: &[String]) -> Result<Vec<&'static str>, StoreError> {
    for name in names {
        match Permission::named(name) {
            Some(permission) if Permission::AGENT_SETS.contains(&permission) => {}
            Some(permission) if permission.reserved_for_people() => {
                return Err(StoreError::Invalid(format!(
                    "{name} is never available to agents: changing role mappings and changing \
                     agents' permissions stay with people, so no agent can widen its own access"
                )));
            }
            _ => {
                let sets: Vec<&str> = Permission::AGENT_SETS
                    .iter()
                    .map(|set| set.name())
                    .collect();
                // The value is not repeated: it may be anything, a key's secret pasted into
                // the wrong field among them.
                return Err(StoreError::Invalid(format!(
                    "a name given is not a permission set agents may hold; they are: {}",
                    sets.join(", ")
                )));
            }
        }
    }
    Ok(Permission::AGENT_SETS
        .iter()
        .map(|set| set.name())
        .filter(|set| names.iter().any(|name| name == set))
        .collect())
}

/// Replaces the permission sets of the agent `id`, if it is still at the version read, and
/// records the change. Returns the agent as written, and whether anything changed: granting the
/// sets it holds records nothing.
pub async fn change(
    transaction: &Transaction<'_>,
    actor: &Actor,
    id: i64,
    change: &SetsChange,
) -> Result<(Value, bool), StoreError> {
    let sets = checked_sets(&change.permission_sets)?;
    let Some(row) = transaction
        .query_opt(
            &format!("SELECT {COLUMNS} FROM agents WHERE id = $1 AND key_id IS NULL FOR UPDATE"),
            &[&id],
        )
        .await?
    else {
        return Err(StoreError::NotFound("no agent has this id"));
    };
    let before = agent_json(&row)?;
    if before["version"] != change.version {
        return Err(StoreError::Conflict(
            "the agent changed since it was read",
            before,
        ));
    }
    let held: Vec<String> = row.try_get(4)?;
    if held == sets {
        return Ok((before, false));
    }
    let row = transaction
        .query_one(
            &format!(
                "UPDATE agents SET permission_sets = $2, version = version + 1 WHERE id = $1
                 RETURNING {COLUMNS}"
            ),
            &[&id, &sets],
        )
        .await?;
    let after = agent_json(&row)?;
    super::store::record_change(
        transaction,
        actor,
        "agent.change",
        ("agent", &id.to_string()),
        Some(&without_last_seen(&before)),
        Some(&without_last_seen(&after)),
    )
    .await?;
    Ok((after, true))
}

/// An agent's record without when it was last seen, which every request moves, so a change record
/// shows only what the change changed.
fn without_last_seen(agent: &Value) -> Value {
    let mut fields: Map<String, Value> = agent.as_object().cloned().unwrap_or_default();
    fields.remove("last_seen_at");
    Value::Object(fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn only_agent_sets_are_granted_through_the_api_in_a_fixed_order() {
        assert_eq!(
            checked_sets(&names(&["block_callers", "read", "read"])).expect("valid"),
            ["read", "block_callers"]
        );
        assert_eq!(checked_sets(&[]).expect("valid"), Vec::<&str>::new());
        assert_eq!(
            checked_sets(&names(&[
                "set_prices",
                "approve_models",
                "review_tool_definitions"
            ]))
            .expect("valid"),
            ["approve_models", "review_tool_definitions", "set_prices"]
        );
        for reserved in ["manage_role_mappings", "manage_agents"] {
            let Err(StoreError::Invalid(message)) = checked_sets(&names(&["read", reserved]))
            else {
                panic!("{reserved} is refused");
            };
            assert!(message.contains("never available to agents"), "{message}");
        }
        for other in ["everything", ""] {
            assert!(checked_sets(&names(&[other])).is_err(), "{other:?}");
        }
        let Err(StoreError::Invalid(message)) = checked_sets(&names(&["pasted-by-mistake"])) else {
            panic!("an unknown name is refused");
        };
        assert!(!message.contains("pasted-by-mistake"), "{message}");
    }

    #[test]
    fn data_grants_known_permissions_but_never_the_reserved_ones() {
        let agent = Admin::agent(
            "https://issuer#agent".to_owned(),
            granted(&names(&[
                "read",
                "manage_budgets",
                "review_tool_definitions",
                "manage_role_mappings",
                "manage_agents",
                "from_a_newer_release",
            ])),
        );
        for permission in Permission::ALL {
            // Reading everything includes the narrower reads.
            let expected = matches!(
                permission,
                Permission::Read | Permission::ManageBudgets | Permission::ReviewToolDefinitions
            ) || permission.included_in_read();
            assert_eq!(agent.permits(permission), expected, "{permission:?}");
        }
    }
}
