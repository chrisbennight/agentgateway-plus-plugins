//! The users, teams, and organizations the service has seen, and blocking.
//!
//! At every gateway check of a signed-in caller, one statement ([`RECORD_CALLER`]) creates the
//! caller's user, team, and organization records if they do not exist yet, gives each record it
//! creates the default budgets of its kind, and reads whether the user or the team is blocked.
//! A blocked caller is refused with 403.
//!
//! The rules:
//!
//! - **Each record is created once**, however many first requests arrive at the same time: the
//!   inserts skip a record whose id already exists (`ON CONFLICT DO NOTHING`), and Postgres makes
//!   an insert that collides with one not yet committed wait for it, then skip. Only the insert
//!   that created a record copies the default budgets for it, in the same statement, so a new
//!   record gets its default budgets exactly once and never exists without them.
//! - **Nothing is ever changed or removed** by this: an existing record, its budgets, and its
//!   blocked flag stay as they are.
//! - **A block applies from the next request.** Nothing is cached: every gateway check reads the
//!   flags as committed when its statement starts. The server checks of a request already
//!   allowed at the gateway do not read them again, so its retries and failovers continue.
//! - Records are inserted in a fixed order (organization, team, user), so two statements that
//!   wait for each other's new records cannot deadlock. Were Postgres ever to run them in
//!   another order, it would detect the deadlock and fail one of the two checks, which is then
//!   refused with 503 like any other failure.
//!
//! The statement reads existing records without locking them, so callers of the same team do not
//! wait for each other.
//!
//! Like charging, this is written for read committed, which every connection of the service sets
//! whatever the database's default (see [`crate::db::pool`]): a first request that collides with
//! another's record not yet committed waits for that transaction to end and then finds it.

use deadpool_postgres::Pool;

use crate::Error;
use crate::check::identity::Caller;
use crate::check::input::{CheckInput, Point};
use crate::check::pipeline::{AfterSignIn, Identified, IdentityStage, Refusal};

/// Creates the records of a user (`$1`), team (`$2`), and organization (`$3`), each optional,
/// that do not exist yet, with the default budgets of each record created; returns whether the
/// user and whether the team is blocked, and how many records were created.
///
/// Postgres runs each insert when the statement first reads its result, so in practice they run
/// in the order `created` reads them: organization, team, user. Postgres does not promise that
/// order; see the module documentation for what happens without it.
pub const RECORD_CALLER: &str = "WITH new_org AS (
         INSERT INTO organizations (id)
         SELECT $3::text WHERE $3::text IS NOT NULL
         ON CONFLICT (id) DO NOTHING
         RETURNING id
     ),
     new_team AS (
         INSERT INTO teams (id)
         SELECT $2::text WHERE $2::text IS NOT NULL
         ON CONFLICT (id) DO NOTHING
         RETURNING id
     ),
     new_user AS (
         INSERT INTO users (id)
         SELECT $1::text WHERE $1::text IS NOT NULL
         ON CONFLICT (id) DO NOTHING
         RETURNING id
     ),
     created (owner_kind, owner_id) AS (
         SELECT 'org', id FROM new_org
         UNION ALL SELECT 'team', id FROM new_team
         UNION ALL SELECT 'user', id FROM new_user
     ),
     default_budgets_given AS (
         INSERT INTO budgets (owner_kind, owner_id, period_kind, period_seconds, period_anchor,
                              limit_nanos)
         SELECT c.owner_kind, c.owner_id, d.period_kind, d.period_seconds, d.period_anchor,
                d.limit_nanos
         FROM created c JOIN default_budgets d ON d.owner_kind = c.owner_kind
         ORDER BY d.id
         RETURNING id
     )
     SELECT coalesce((SELECT blocked FROM users WHERE id = $1::text), false),
            coalesce((SELECT blocked FROM teams WHERE id = $2::text), false),
            (SELECT count(*) FROM created)";

/// Whether a caller may make requests, as recorded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Standing {
    pub user_blocked: bool,
    pub team_blocked: bool,
    /// How many records the statement created now.
    pub created: i64,
}

impl Standing {
    /// The refusal for a blocked caller, if the user or the team is blocked.
    pub fn refusal(&self) -> Option<Refusal> {
        let (whom, reason) = if self.user_blocked {
            ("user", "the user is blocked")
        } else if self.team_blocked {
            ("team", "the team is blocked")
        } else {
            return None;
        };
        Some(Refusal::new(
            403,
            "blocked",
            &format!("This {whom} is blocked. Ask an administrator to unblock it."),
            reason,
        ))
    }
}

/// Reads whether a caller is blocked, and creates nothing. A user or team without a record is not
/// blocked.
pub async fn standing(pool: &Pool, caller: &Caller) -> Result<Standing, Error> {
    let client = pool.get().await?;
    let row = client
        .query_one(
            "SELECT coalesce((SELECT blocked FROM users WHERE id = $1::text), false),
                    coalesce((SELECT blocked FROM teams WHERE id = $2::text), false)",
            &[&caller.user, &caller.team],
        )
        .await?;
    Ok(Standing {
        user_blocked: row.try_get(0)?,
        team_blocked: row.try_get(1)?,
        created: 0,
    })
}

/// Creates the caller's records that do not exist yet and reads whether they are blocked, in one
/// statement (see the module documentation).
pub async fn record_caller(pool: &Pool, caller: &Caller) -> Result<Standing, Error> {
    let client = pool.get().await?;
    let statement = client.prepare_cached(RECORD_CALLER).await?;
    let row = client
        .query_one(&statement, &[&caller.user, &caller.team, &caller.org])
        .await?;
    Ok(Standing {
        user_blocked: row.try_get(0)?,
        team_blocked: row.try_get(1)?,
        created: row.try_get(2)?,
    })
}

/// Creates the record of one owner of `kind` named `id`, as [`RECORD_CALLER`] creates a caller's
/// records when first seen: with each default budget of its kind, in one statement, and nothing
/// if the record exists already (an insert colliding with one not yet committed waits for it,
/// then does nothing). Returns the ids of the budgets given, or `None` if the record existed.
pub async fn create_record(
    client: &tokio_postgres::Transaction<'_>,
    kind: crate::ledger::OwnerKind,
    id: &str,
) -> Result<Option<Vec<i64>>, Error> {
    use crate::ledger::OwnerKind;
    // Fixed text chosen here, never request input.
    let table = match kind {
        OwnerKind::User => "users",
        OwnerKind::Team => "teams",
        OwnerKind::Org => "organizations",
    };
    let statement = format!(
        "WITH new_owner AS (
             INSERT INTO {table} (id) VALUES ($1::text)
             ON CONFLICT (id) DO NOTHING
             RETURNING id
         ),
         given AS (
             INSERT INTO budgets (owner_kind, owner_id, period_kind, period_seconds,
                                  period_anchor, limit_nanos)
             SELECT d.owner_kind, o.id, d.period_kind, d.period_seconds, d.period_anchor,
                    d.limit_nanos
             FROM new_owner o JOIN default_budgets d ON d.owner_kind = $2::text
             ORDER BY d.id
             RETURNING id
         )
         SELECT (SELECT count(*) FROM new_owner),
                coalesce((SELECT array_agg(id ORDER BY id) FROM given), '{{}}'::bigint[])"
    );
    let row = client.query_one(&statement, &[&id, &kind.stored()]).await?;
    let created: i64 = row.try_get(0)?;
    Ok((created == 1).then(|| row.try_get(1)).transpose()?)
}

/// The identity stage with records: `sign_in` decides who is calling; then, at the gateway
/// check, the caller's records are created when first seen and a blocked caller is refused.
pub struct CallerRecords<I> {
    pub sign_in: I,
    pub pool: Pool,
}

impl<I: IdentityStage> IdentityStage for CallerRecords<I> {
    async fn identify(&self, check: &CheckInput) -> Result<Identified, Error> {
        let identified = self.sign_in.identify(check).await?;
        let Identified::Caller(caller) = identified else {
            return Ok(identified);
        };
        // Only the gateway check reads the records: the server checks belong to a request it has
        // already allowed.
        if check.point != Point::Gateway {
            return Ok(Identified::Caller(caller));
        }
        let standing = record_caller(&self.pool, &caller)
            .await
            .map_err(|error| AfterSignIn {
                caller: caller.clone(),
                error,
            })?;
        Ok(match standing.refusal() {
            None => Identified::Caller(caller),
            Some(refusal) => Identified::Blocked { caller, refusal },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blocked_user_or_team_is_refused_with_403_naming_which() {
        assert_eq!(Standing::default().refusal(), None);
        let user = Standing {
            user_blocked: true,
            team_blocked: true,
            created: 0,
        }
        .refusal()
        .expect("refused");
        assert_eq!(user.status, 403);
        assert_eq!(user.body["error"]["type"], "blocked");
        assert_eq!(user.reason, "the user is blocked");
        let team = Standing {
            team_blocked: true,
            ..Standing::default()
        }
        .refusal()
        .expect("refused");
        assert_eq!(team.status, 403);
        assert_eq!(team.reason, "the team is blocked");
        assert!(
            team.body["error"]["message"]
                .as_str()
                .expect("message")
                .contains("team")
        );
    }
}
