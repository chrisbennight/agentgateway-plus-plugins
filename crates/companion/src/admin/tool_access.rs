//! Why a caller sees or does not see one MCP tool.
//!
//! The audit log counts the tools of a list and does not name them. This asks about one tool what
//! a tool list and a call ask, with the same functions and in the same order: whether the caller
//! is blocked, what the policy says, and whether review withholds the tool. Nothing is recorded.

use deadpool_postgres::{Client, Pool};
use serde_json::{Value, json};

use super::store::StoreError;
use crate::check::identity::{Caller, CallerKind};
use crate::check::policy::ConfiguredPolicy;
use crate::config::ToolReviewSettings;
use crate::mcp::reviews::{self, Withheld};
use crate::mcp::{MAX_NAME_BYTES, storable_name};

/// Whether the caller with the id `user` sees `tool` of `server` in a tool list now, and what each check says.
pub async fn explain(
    pool: &Pool,
    policy: &ConfiguredPolicy,
    settings: &ToolReviewSettings,
    user: &str,
    server: &str,
    tool: &str,
) -> Result<Value, StoreError> {
    if !storable_name(tool) {
        return Err(StoreError::Invalid(format!(
            "Nobody sees or can call a tool with this name. A tool name has 1 to {MAX_NAME_BYTES} \
             bytes and no zero character."
        )));
    }
    let client = pool.get().await?;
    let (identity, seen_at, refusal) = match key(&client, user).await? {
        Some((caller, refusal)) => (caller, None, refusal),
        None => {
            let (caller, seen_at) = last_request(&client, user).await?;
            (caller, Some(seen_at), None)
        }
    };
    let listed: bool = client
        .query_one(
            "SELECT EXISTS (SELECT FROM mcp_tool_reviews WHERE server = $1 AND tool = $2)",
            &[&server, &tool],
        )
        .await?
        .try_get(0)?;
    drop(client);

    let standing = crate::callers::standing(pool, &identity).await?;
    // The key itself is checked before blocks are, so its own refusal is the one the caller gets.
    let blocked = refusal.or_else(|| standing.refusal().map(|refusal| refusal.reason));
    let listings = policy
        .list_tools(&identity, &[(server.to_owned(), tool.to_owned())])
        .await
        .map_err(StoreError::Policy)?;
    let answer = listings.first();
    let allowed = answer.is_some_and(|answer| answer.allowed.first() == Some(&true));
    let withheld = reviews::withheld(pool, settings, server, tool).await?;

    let mut explanation = match (&blocked, allowed, withheld) {
        (Some(reason), _, _) => format!("The caller sees no tools, because {reason}."),
        (None, false, _) => {
            "The policy does not allow this caller to use the tool, whatever its arguments."
                .to_owned()
        }
        (None, true, Some(Withheld::Rejected)) => {
            "The policy allows it, but an admin rejected the tool in review.".to_owned()
        }
        (None, true, Some(Withheld::NotRecorded | Withheld::AwaitingReview)) => {
            "The policy allows it, but the tool waits for approval in review.".to_owned()
        }
        (None, true, None) => {
            "Neither the policy nor review hides the tool. The caller sees it if the server offers \
             it and the gateway's file offers the server to this caller: a server's `condition` \
             can leave out callers with a key. The client may have to ask for the tool list again."
                .to_owned()
        }
    };
    if !listed {
        explanation.push_str(
            " No definition of this tool is recorded: check the names of the server and the tool, \
             and whether the server offers it. With the review mode off, none are recorded.",
        );
    }
    Ok(json!({
        "visible": blocked.is_none() && allowed && withheld.is_none(),
        "explanation": explanation,
        "caller": {
            "caller_kind": identity.kind.name(),
            "user": identity.user,
            "team": identity.team,
            "organization": identity.org,
            "roles": identity.roles,
            "seen_at": seen_at,
        },
        "blocked": blocked,
        "policy": {
            "allowed": allowed,
            "reason": answer.and_then(|answer| answer.reasons.first().cloned().flatten()),
            "version": answer.and_then(|answer| answer.policy_version.clone()),
        },
        "review": withheld.map(Withheld::reason),
        "recorded": listed,
    }))
}

/// The key `id` as its record says now, and why it may not use tools at all, if that is so.
async fn key(client: &Client, id: &str) -> Result<Option<(Caller, Option<String>)>, StoreError> {
    let row = client
        .query_opt(
            "SELECT team_id, org_id, roles,
                    CASE WHEN revoked_at IS NOT NULL THEN 'the API key is revoked'
                         WHEN expires_at <= now() THEN 'the API key has expired'
                         WHEN NOT tool_access THEN 'the API key may not use tools' END
             FROM users WHERE id = $1 AND kind = 'key'",
            &[&id],
        )
        .await?;
    row.map(|row| {
        let caller = Caller {
            kind: CallerKind::ApiKey,
            user: Some(id.to_owned()),
            team: row.try_get(0)?,
            org: row.try_get(1)?,
            roles: row.try_get(2)?,
        };
        Ok((caller, row.try_get(3)?))
    })
    .transpose()
}

/// The person `user` as in their latest recorded MCP request, and the time of that request. What
/// a token says of a caller is known only from their requests. A recorded key without a record of
/// its own is one that an earlier release read from the gateway's file. It no longer works.
async fn last_request(client: &Client, user: &str) -> Result<(Caller, String), StoreError> {
    // Only records of requests count: that of an answer to a slow list can come after a newer
    // request, and every list has a request.
    let last = client
        .query_opt(
            "SELECT user_id, team_id, org_id, roles::text,
                    to_char(recorded_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')
             FROM audit_log
             WHERE user_id = $1 AND point = 'mcp' AND caller_kind = 'token'
             ORDER BY id DESC LIMIT 1",
            &[&user],
        )
        .await?
        .ok_or(StoreError::NotFound(
            "No MCP request of this caller is recorded, so its team and roles are not known.",
        ))?;
    let roles: Option<String> = last.try_get(3)?;
    let caller = Caller {
        kind: CallerKind::Token,
        user: last.try_get(0)?,
        team: last.try_get(1)?,
        org: last.try_get(2)?,
        roles: roles
            .map(|roles| serde_json::from_str(&roles))
            .transpose()?
            .unwrap_or_default(),
    };
    Ok((caller, last.try_get(4)?))
}
