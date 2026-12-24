//! What the admin interface reads and changes in Postgres.
//!
//! Every change runs in one transaction, which the caller opens and commits (see
//! [`super::idempotency`]), and which also writes its record to `admin_changes`, with the actor,
//! the kind of actor, the interface, the time, and the target before and after the change; so a
//! change is never committed without its record. Changes to budgets and default budgets take the budget settings' advisory
//! lock first, so they take turns with each other and with instances writing the settings file's
//! budgets at startup. A change to an existing budget, default budget, user, or team locks its
//! row and is made only if it is still at the version the admin read (for budgets), so the record
//! says exactly what it replaced; a stale version is refused with a conflict.
//!
//! Nothing here is cached by the checks: the budget stage reads budgets on every server check and
//! the gateway check reads the blocked flags on every request, so a committed change applies to
//! the next check that starts after it, at every instance.

use std::collections::BTreeMap;

use deadpool_postgres::Pool;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_postgres::Transaction;
use tokio_postgres::types::ToSql;

use crate::budgets::{
    ADD_BUDGET_UNLESS_SAME_PERIODS, BudgetSpec, MAX_ID_BYTES, SETTINGS_LOCK, budget_parameters,
    parse_entry,
};
use crate::config::{BudgetEntry, ReviewMode, ToolReviewSettings};
use crate::keys::is_key_id;
use crate::ledger::{BUDGET_LIST, BudgetState, OwnerKind, budget_state, current_starts};
use crate::mcp::reviews::{Modes, Standing, Withheld, choose_mode};
use crate::money::{format_dollars, parse_limit};
use crate::period::{Period, Zone};

/// The most rows one list answer holds.
pub const MAX_PAGE: i64 = 500;

/// The most budgets and default budgets one budget file may hold, exported or imported, so every
/// export can be imported again.
pub const MAX_FILE_ENTRIES: usize = 10_000;

/// The largest budget file, in bytes, exported or imported: room for [`MAX_FILE_ENTRIES`] entries
/// with long owner ids.
pub const MAX_FILE_BYTES: usize = 16 << 20;

/// The format name written in exported budget files.
pub const EXPORT_FORMAT: &str = "agentgateway-plus budgets 1";

/// Why a read or change did not happen.
#[derive(Debug)]
pub enum StoreError {
    /// The target does not exist.
    NotFound(&'static str),
    /// The caller may not make this change to this target.
    Forbidden(&'static str),
    /// The change conflicts with the current state, which is given.
    Conflict(&'static str, Value),
    /// The request is not valid; the message names the rule, never a value.
    Invalid(String),
    /// The answer would be larger than the API allows.
    TooLarge(String),
    /// The policy service gave no answer.
    Policy(crate::Error),
    /// The database failed.
    Database(crate::Error),
}

impl<E: Into<crate::Error>> From<E> for StoreError {
    fn from(error: E) -> Self {
        Self::Database(error.into())
    }
}

type Result<T> = std::result::Result<T, StoreError>;

/// Who makes a change, and through which interface, as its record says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Actor {
    /// `issuer#subject` of the verified token.
    pub id: String,
    pub kind: ActorKind,
    pub interface: Interface,
    /// The key the change was requested with, if any.
    pub key: Option<super::idempotency::RequestKey>,
    /// The MCP tool call the change was made by, if any (see [`super::mcp`]).
    pub call: Option<super::mcp::Call>,
}

impl Actor {
    /// A person making a change through the admin API, without an `Idempotency-Key`.
    pub fn person(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: ActorKind::Person,
            interface: Interface::Api,
            key: None,
            call: None,
        }
    }

    /// A trusted price source named `name`, in its scheduled run.
    pub fn source(name: impl Into<String>) -> Self {
        Self {
            id: name.into(),
            kind: ActorKind::Source,
            interface: Interface::SourceJob,
            key: None,
            call: None,
        }
    }

    /// The settings file, imported at the first start of a new deployment.
    pub fn settings() -> Self {
        Self {
            id: "settings".to_owned(),
            kind: ActorKind::Settings,
            interface: Interface::Settings,
            key: None,
            call: None,
        }
    }
}

/// What kind of actor made a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActorKind {
    Person,
    /// A program with the permission sets granted to it (see [`super::agents`]).
    Agent,
    /// The settings file.
    Settings,
    /// A trusted price source, applying its list's prices (see [`crate::sources`]).
    Source,
}

impl ActorKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Agent => "agent",
            Self::Settings => "settings",
            Self::Source => "source",
        }
    }
}

/// The interface a change came through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interface {
    /// The admin API, with an access token.
    Api,
    /// The settings file, read at startup.
    Settings,
    /// The admin interface in a browser, with a session from browser sign-in.
    Dashboard,
    /// The MCP interface, with an access token (see [`super::mcp`]).
    Mcp,
    /// A scheduled job, such as a trusted price source's run.
    SourceJob,
    /// A command run where the service is installed (see [`crate::admin::keys::create_admin_key`]).
    Command,
}

impl Interface {
    pub fn name(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Settings => "settings",
            Self::Dashboard => "dashboard",
            Self::Mcp => "mcp",
            Self::SourceJob => "source_job",
            Self::Command => "command",
        }
    }
}

/// The owner kind as written in the API and the settings file: `user`, `team`, or
/// `organization`.
pub fn owner_kind(text: &str) -> Result<OwnerKind> {
    match text {
        "user" => Ok(OwnerKind::User),
        "team" => Ok(OwnerKind::Team),
        "organization" => Ok(OwnerKind::Org),
        _ => Err(StoreError::Invalid(
            "owner must be user, team, or organization".to_owned(),
        )),
    }
}

/// A user, team, or organization id from a request: 1 to [`MAX_ID_BYTES`] bytes without NUL.
pub fn checked_id(id: &str) -> Result<&str> {
    if id.is_empty() || id.len() > MAX_ID_BYTES || id.contains('\0') {
        return Err(StoreError::Invalid(format!(
            "an id must be 1 to {MAX_ID_BYTES} bytes without NUL characters"
        )));
    }
    Ok(id)
}

/// A page size from a request: 1 to [`MAX_PAGE`], 100 when not given.
pub fn page_size(limit: Option<i64>) -> Result<i64> {
    match limit {
        None => Ok(100),
        Some(limit) if (1..=MAX_PAGE).contains(&limit) => Ok(limit),
        Some(_) => Err(StoreError::Invalid(format!(
            "limit must be from 1 to {MAX_PAGE}"
        ))),
    }
}

/// Dollars as plain text without the dollar sign, such as `5.00` or `0.000068`.
fn dollars(nanos: i64) -> String {
    format_dollars(nanos).replacen('$', "", 1)
}

/// A budget's definition as the API and change records show it.
fn definition_json(
    id: i64,
    version: i64,
    kind: OwnerKind,
    owner: Option<&str>,
    period: Period,
    limit_nanos: i64,
    zone: &Zone,
) -> Value {
    let (length, anchor) = period.custom_parts();
    let mut value = json!({
        "id": id,
        "version": version,
        "owner": kind.shown(),
        "period": period.name(),
        "limit": dollars(limit_nanos),
    });
    if let Some(owner) = owner {
        value["owner_id"] = owner.into();
    }
    if let (Some(length), Some(anchor)) = (length, anchor) {
        value["length"] = format!("{length}s").into();
        value["start"] = zone.show(anchor).into();
    }
    value
}

/// A budget with its spending in the current period.
fn budget_json(state: &BudgetState, version: i64, zone: &Zone) -> Value {
    let mut value = definition_json(
        state.id,
        version,
        state.owner_kind,
        Some(&state.owner_id),
        state.period,
        state.limit_nanos,
        zone,
    );
    value["spent"] = dollars(state.spent_nanos).into();
    value["remaining"] = dollars((state.limit_nanos - state.spent_nanos).max(0)).into();
    value["used_up"] = state.used_up().into();
    value["period_start"] = zone.show(state.period_start).into();
    value["resets_at"] = zone.show(state.period_end).into();
    value
}

/// Budgets with their spending, by id: of owner kind `kind` and owner `owner` when given, only
/// the budgets of the teams `teams` when given, with id above `after`, at most `limit`.
#[allow(clippy::too_many_arguments)]
pub async fn budgets(
    pool: &Pool,
    zone: &Zone,
    now: i64,
    kind: Option<OwnerKind>,
    owner: Option<&str>,
    teams: Option<&[String]>,
    after: i64,
    limit: i64,
) -> Result<Vec<Value>> {
    let client = pool.get().await?;
    let [hour, day, week, month] = current_starts(now, zone)?;
    let rows = client
        .query(
            BUDGET_LIST,
            &[
                &kind.map(OwnerKind::stored),
                &owner,
                &after,
                &now,
                &hour,
                &day,
                &week,
                &month,
                &limit,
                &teams,
            ],
        )
        .await?;
    let mut budgets = Vec::with_capacity(rows.len());
    for row in &rows {
        let (state, version) = budget_state(row, now, zone)?;
        budgets.push(budget_json(&state, version, zone));
    }
    Ok(budgets)
}

/// The signed-in person's applicable budgets, in the same order as the budget list.
pub(super) async fn applicable(
    pool: &Pool,
    zone: &Zone,
    now: i64,
    admin: &super::Admin,
    after: i64,
    limit: i64,
) -> Result<Vec<Value>> {
    let client = pool.get().await?;
    let [hour, day, week, month] = current_starts(now, zone)?;
    let team = admin.caller.as_ref().and_then(|c| c.team.as_deref());
    let org = admin.caller.as_ref().and_then(|c| c.org.as_deref());
    let rows = client
        .query(
            crate::ledger::BUDGET_READ,
            &[&admin.id, &team, &org, &now, &hour, &day, &week, &month],
        )
        .await?;
    let mut items = Vec::new();
    for row in rows {
        let (budget, version) = budget_state(&row, now, zone)?;
        if budget.id > after {
            items.push(budget_json(&budget, version, zone));
        }
    }
    items.sort_by_key(|item| item["id"].as_i64());
    items.truncate(limit as usize);
    Ok(items)
}

pub(super) async fn members(
    pool: &Pool,
    zone: &Zone,
    now: i64,
    team: &str,
    after: &str,
    limit: i64,
) -> Result<Vec<Value>> {
    let client = pool.get().await?;
    let [hour, day, week, month] = current_starts(now, zone)?;
    client
        .query(
            crate::ledger::TEAM_MEMBERS,
            &[&team, &after, &limit, &now, &hour, &day, &week, &month],
        )
        .await?
        .iter()
        .map(|row| {
            let mut member =
                json!({"id":row.try_get::<_,String>(0)?, "near_limit":row.try_get::<_,bool>(1)?});
            if row.try_get::<_, bool>(2)? {
                member["key"] = json!({
                    "blocked": row.try_get::<_, bool>(3)?,
                    "expires_at": row.try_get::<_, Option<String>>(4)?,
                    "revoked_at": row.try_get::<_, Option<String>>(5)?,
                });
            }
            Ok(member)
        })
        .collect()
}

/// One budget with its spending.
pub async fn budget(pool: &Pool, zone: &Zone, now: i64, id: i64) -> Result<Value> {
    let found = budgets(pool, zone, now, None, None, None, id.saturating_sub(1), 1).await?;
    found
        .into_iter()
        .find(|budget| budget["id"] == id)
        .ok_or(StoreError::NotFound("no budget has this id"))
}

/// The default budgets, in the order new records receive them.
pub async fn default_budgets(pool: &Pool, zone: &Zone) -> Result<Vec<Value>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT id, version, owner_kind, period_kind, period_seconds,
                    floor(extract(epoch FROM period_anchor))::bigint, limit_nanos
             FROM default_budgets ORDER BY id",
            &[],
        )
        .await?;
    rows.iter()
        .map(|row| default_from_row(row, zone).map(|(value, _)| value))
        .collect()
}

/// A default budget row (id, version, owner kind, period kind, length, anchor, limit) as JSON and
/// as a checked budget.
fn default_from_row(row: &tokio_postgres::Row, zone: &Zone) -> Result<(Value, BudgetSpec)> {
    let id: i64 = row.try_get(0)?;
    let version: i64 = row.try_get(1)?;
    let kind = OwnerKind::parse(row.try_get(2)?)
        .ok_or_else(|| StoreError::Database(format!("default budget {id} is unreadable").into()))?;
    let period = Period::from_parts(row.try_get(3)?, row.try_get(4)?, row.try_get(5)?)
        .ok_or_else(|| StoreError::Database(format!("default budget {id} is unreadable").into()))?;
    let limit: i64 = row.try_get(6)?;
    Ok((
        definition_json(id, version, kind, None, period, limit, zone),
        BudgetSpec {
            owner_kind: kind,
            owner_id: None,
            period,
            limit_nanos: limit,
        },
    ))
}

/// Takes the budget settings' lock for the rest of a budget change's transaction.
pub(super) async fn lock_budgets(transaction: &Transaction<'_>) -> Result<()> {
    transaction
        .execute("SELECT pg_advisory_xact_lock($1)", &[&SETTINGS_LOCK])
        .await?;
    Ok(())
}

/// Writes one change record.
pub(crate) async fn record_change(
    client: &Transaction<'_>,
    actor: &Actor,
    action: &str,
    target: (&str, &str),
    before: Option<&Value>,
    after: Option<&Value>,
) -> Result<()> {
    let (kind, id) = target;
    record_changes(client, actor, action, kind, &[(id, before, after)]).await
}

/// Writes one change record for each of `targets`, all of one kind, given as the id and what was
/// there before and after. It is one statement, so locks the caller holds are not kept for long.
async fn record_changes(
    client: &Transaction<'_>,
    actor: &Actor,
    action: &str,
    kind: &str,
    targets: &[(&str, Option<&Value>, Option<&Value>)],
) -> Result<()> {
    let ids: Vec<&str> = targets.iter().map(|(id, _, _)| *id).collect();
    let before: Vec<_> = targets
        .iter()
        .map(|(_, before, _)| before.map(Value::to_string))
        .collect();
    let after: Vec<_> = targets
        .iter()
        .map(|(_, _, after)| after.map(Value::to_string))
        .collect();
    client
        .execute(
            "INSERT INTO admin_changes (admin, action, target_kind, target_id, before, after,
                                        actor_kind, interface, idempotency_key, mcp_call)
             SELECT $1, $2, $3, id, before::jsonb, after::jsonb, $7, $8, $9, $10
             FROM unnest($4::text[], $5::text[], $6::text[]) WITH ORDINALITY
                 AS target(id, before, after, position)
             ORDER BY position",
            &[
                &actor.id,
                &action,
                &kind,
                &ids,
                &before,
                &after,
                &actor.kind.name(),
                &actor.interface.name(),
                &actor.key.as_ref().map(|key| key.key.as_str()),
                &actor.call.as_ref().map(|call| call.id.as_str()),
            ],
        )
        .await?;
    Ok(())
}

/// The columns of a budget as [`budget_row`] reads them.
const BUDGET_COLUMNS: &str = "id, owner_kind, owner_id, period_kind, period_seconds,
    floor(extract(epoch FROM period_anchor))::bigint, limit_nanos, version";

/// A budget row of [`BUDGET_COLUMNS`] as JSON, with its limit and version.
fn budget_row(row: &tokio_postgres::Row, zone: &Zone) -> Result<(Value, i64, i64)> {
    let definition = crate::ledger::BudgetDefinition::from_row(row)?;
    let version: i64 = row.try_get(7)?;
    Ok((
        definition_json(
            definition.id,
            version,
            definition.owner_kind,
            Some(&definition.owner_id),
            definition.period,
            definition.limit_nanos,
            zone,
        ),
        definition.limit_nanos,
        version,
    ))
}

/// How a budget row is locked for a change. A limit change takes a lock that does not conflict
/// with charging (which takes `FOR KEY SHARE` on the budgets it adds to), so it never waits for
/// cost reports; a removal waits for a charge in progress, and a charge waits for a removal in
/// progress and then skips the removed budget.
#[derive(Clone, Copy)]
enum Lock {
    Change,
    Remove,
}

/// A budget's stored definition, locked for the rest of the transaction.
async fn locked_budget(
    client: &Transaction<'_>,
    id: i64,
    zone: &Zone,
    lock: Lock,
) -> Result<Option<(Value, i64, i64)>> {
    let mode = match lock {
        Lock::Change => "FOR NO KEY UPDATE",
        Lock::Remove => "FOR UPDATE",
    };
    // The columns and lock mode are fixed text chosen here, never request input.
    let row = client
        .query_opt(
            &format!("SELECT {BUDGET_COLUMNS} FROM budgets WHERE id = $1 {mode}"),
            &[&id],
        )
        .await?;
    row.map(|row| budget_row(&row, zone)).transpose()
}

/// Gives budget `id` the limit `limit` and returns it as written.
async fn set_limit(client: &Transaction<'_>, id: i64, limit: i64, zone: &Zone) -> Result<Value> {
    let row = client
        .query_one(
            &format!(
                "UPDATE budgets SET limit_nanos = $2, version = version + 1 WHERE id = $1
                 RETURNING {BUDGET_COLUMNS}"
            ),
            &[&id, &limit],
        )
        .await?;
    Ok(budget_row(&row, zone)?.0)
}

/// The target kind of a change record for an owner of `kind`.
fn owner_target(kind: OwnerKind) -> &'static str {
    match kind {
        OwnerKind::User => "user",
        OwnerKind::Team => "team",
        OwnerKind::Org => "organization",
    }
}

/// Creates the record of an owner first named by an admin, as if first seen in a request: with
/// the default budgets of its kind. Records the creation with the budgets given, and returns
/// them, or `None` if the record existed.
pub(super) async fn create_owner_seen_first(
    client: &Transaction<'_>,
    actor: &Actor,
    kind: OwnerKind,
    owner: &str,
    zone: &Zone,
) -> Result<Option<Vec<(Value, Period, i64)>>> {
    let Some(ids) = crate::callers::create_record(client, kind, owner).await? else {
        return Ok(None);
    };
    let rows = client
        .query(
            &format!("SELECT {BUDGET_COLUMNS} FROM budgets WHERE id = ANY($1) ORDER BY id"),
            &[&ids],
        )
        .await?;
    let mut given = Vec::with_capacity(rows.len());
    for row in &rows {
        let definition = crate::ledger::BudgetDefinition::from_row(row)?;
        let (value, _, _) = budget_row(row, zone)?;
        given.push((value, definition.period, definition.id));
    }
    let target = owner_target(kind);
    record_change(
        client,
        actor,
        &format!("{target}.create"),
        (target, owner),
        None,
        Some(&json!({
            "id": owner,
            "default_budgets": given.iter().map(|(value, _, _)| value.clone()).collect::<Vec<_>>(),
        })),
    )
    .await?;
    Ok(Some(given))
}

/// The budgets of one owner, by id, as the change records and answers show them, without
/// spending.
pub(super) async fn owner_budgets(
    client: &Transaction<'_>,
    kind: OwnerKind,
    owner: &str,
    zone: &Zone,
) -> Result<Vec<Value>> {
    let rows = client
        .query(
            &format!(
                "SELECT {BUDGET_COLUMNS} FROM budgets WHERE owner_kind = $1 AND owner_id = $2
                 ORDER BY id"
            ),
            &[&kind.stored(), &owner],
        )
        .await?;
    rows.iter()
        .map(|row| budget_row(row, zone).map(|(value, _, _)| value))
        .collect()
}

/// The refusal of a budget that names a key nobody created: only creating a key makes its record,
/// so that its name is free until then.
const NO_SUCH_KEY: &str = "no key has this id; create the key first";

/// Adds a budget for a named owner and returns it as written. An owner not seen yet is created
/// as if first seen in a request, with the default budgets of its kind; if one of those has the
/// same periods as the new budget, it is given the new budget's limit instead. Otherwise an owner
/// that already has a budget with the same periods is refused with a conflict.
pub async fn create_budget(
    transaction: &Transaction<'_>,
    zone: &Zone,
    actor: &Actor,
    entry: &BudgetEntry,
) -> Result<Value> {
    let spec =
        parse_entry(entry, zone, true).map_err(|error| StoreError::Invalid(error.to_string()))?;
    let owner = spec.owner_id.clone().unwrap_or_default();
    lock_budgets(transaction).await?;
    let given = create_owner_seen_first(transaction, actor, spec.owner_kind, &owner, zone).await?;
    if spec.owner_kind == OwnerKind::User && given.is_some() && is_key_id(&owner) {
        return Err(StoreError::NotFound(NO_SUCH_KEY));
    }
    let row = transaction
        .query_opt(
            ADD_BUDGET_UNLESS_SAME_PERIODS,
            &budget_parameters(&spec, &owner).as_params(),
        )
        .await?;
    let written = match row {
        Some(row) => {
            let (after, _, _) = budget_row(&row, zone)?;
            record_change(
                transaction,
                actor,
                "budget.create",
                ("budget", &after["id"].to_string()),
                None,
                Some(&after),
            )
            .await?;
            after
        }
        None => {
            let default = given
                .iter()
                .flatten()
                .find(|(_, period, _)| period.same_periods(spec.period));
            let Some((before, _, id)) = default else {
                return Err(StoreError::Conflict(
                    "the owner already has a budget with the same periods; change that one \
                     instead",
                    Value::Null,
                ));
            };
            let after = set_limit(transaction, *id, spec.limit_nanos, zone).await?;
            record_change(
                transaction,
                actor,
                "budget.change",
                ("budget", &id.to_string()),
                Some(before),
                Some(&after),
            )
            .await?;
            after
        }
    };
    Ok(written)
}

/// A change of a budget's or default budget's limit, made only at the version the admin read.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitChange {
    pub version: i64,
    /// The new limit in dollars, as text such as `"7.50"`.
    pub limit: String,
}

fn parse_new_limit(text: &str) -> Result<i64> {
    parse_limit(text).map_err(|_| {
        StoreError::Invalid(
            "limit must be dollars as text, such as \"5.00\", up to one billion".to_owned(),
        )
    })
}

/// Changes a budget's limit. Returns the budget as it is now, and whether anything changed.
pub async fn change_budget(
    transaction: &Transaction<'_>,
    zone: &Zone,
    actor: &Actor,
    id: i64,
    change: &LimitChange,
) -> Result<(Value, bool)> {
    let limit = parse_new_limit(&change.limit)?;
    lock_budgets(transaction).await?;
    let (before, old_limit, version) = locked_budget(transaction, id, zone, Lock::Change)
        .await?
        .ok_or(StoreError::NotFound("no budget has this id"))?;
    if version != change.version {
        return Err(StoreError::Conflict(
            "the budget has changed since it was read; read it again",
            before,
        ));
    }
    if old_limit == limit {
        return Ok((before, false));
    }
    let after = set_limit(transaction, id, limit, zone).await?;
    record_change(
        transaction,
        actor,
        "budget.change",
        ("budget", &id.to_string()),
        Some(&before),
        Some(&after),
    )
    .await?;
    Ok((after, true))
}

/// Removes a budget and its spending, at the version the admin read.
pub async fn remove_budget(
    transaction: &Transaction<'_>,
    zone: &Zone,
    actor: &Actor,
    id: i64,
    version: i64,
) -> Result<()> {
    lock_budgets(transaction).await?;
    let (before, _, current) = locked_budget(transaction, id, zone, Lock::Remove)
        .await?
        .ok_or(StoreError::NotFound("no budget has this id"))?;
    if current != version {
        return Err(StoreError::Conflict(
            "the budget has changed since it was read; read it again",
            before,
        ));
    }
    transaction
        .execute("DELETE FROM budgets WHERE id = $1", &[&id])
        .await?;
    record_change(
        transaction,
        actor,
        "budget.remove",
        ("budget", &id.to_string()),
        Some(&before),
        None,
    )
    .await?;
    Ok(())
}

/// The statement that adds one default budget at the end of the list unless one of the same
/// owner kind has the same periods: `$1` owner kind, `$2` period kind, `$3` custom length, `$4`
/// custom start, `$5` limit.
const ADD_DEFAULT_UNLESS_SAME_PERIODS: &str = "INSERT INTO default_budgets (owner_kind, period_kind, period_seconds, period_anchor, limit_nanos)
     SELECT $1::text, $2::text, $3::bigint, to_timestamp($4::bigint), $5::bigint
     WHERE NOT EXISTS (
         SELECT 1 FROM default_budgets
         WHERE owner_kind = $1::text AND period_kind = $2::text
           AND period_seconds IS NOT DISTINCT FROM $3::bigint
           AND ($3::bigint IS NULL OR mod(
               floor(extract(epoch FROM period_anchor))::bigint - $4::bigint,
               $3::bigint
           ) = 0)
     )
     RETURNING id, version, owner_kind, period_kind, period_seconds,
               floor(extract(epoch FROM period_anchor))::bigint, limit_nanos";

/// Adds a default budget, received by every record of its kind created from then on.
pub async fn create_default(
    transaction: &Transaction<'_>,
    zone: &Zone,
    actor: &Actor,
    entry: &BudgetEntry,
) -> Result<Value> {
    let spec =
        parse_entry(entry, zone, false).map_err(|error| StoreError::Invalid(error.to_string()))?;
    let (length, anchor) = spec.period.custom_parts();
    lock_budgets(transaction).await?;
    let row = transaction
        .query_opt(
            ADD_DEFAULT_UNLESS_SAME_PERIODS,
            &[
                &spec.owner_kind.stored(),
                &spec.period.name(),
                &length,
                &anchor,
                &spec.limit_nanos,
            ],
        )
        .await?;
    let Some(row) = row else {
        return Err(StoreError::Conflict(
            "a default budget of this owner kind has the same periods; change that one instead",
            Value::Null,
        ));
    };
    let (after, _) = default_from_row(&row, zone)?;
    record_change(
        transaction,
        actor,
        "default_budget.create",
        ("default_budget", &after["id"].to_string()),
        None,
        Some(&after),
    )
    .await?;
    Ok(after)
}

async fn locked_default(
    client: &Transaction<'_>,
    id: i64,
    zone: &Zone,
) -> Result<Option<(Value, BudgetSpec, i64)>> {
    let row = client
        .query_opt(
            "SELECT id, version, owner_kind, period_kind, period_seconds,
                    floor(extract(epoch FROM period_anchor))::bigint, limit_nanos
             FROM default_budgets WHERE id = $1 FOR UPDATE",
            &[&id],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let version: i64 = row.try_get(1)?;
    let (value, spec) = default_from_row(&row, zone)?;
    Ok(Some((value, spec, version)))
}

/// Changes a default budget's limit. Budgets already given to records keep theirs. Returns the
/// default budget as it is now, and whether anything changed.
pub async fn change_default(
    transaction: &Transaction<'_>,
    zone: &Zone,
    actor: &Actor,
    id: i64,
    change: &LimitChange,
) -> Result<(Value, bool)> {
    let limit = parse_new_limit(&change.limit)?;
    lock_budgets(transaction).await?;
    let (before, spec, version) = locked_default(transaction, id, zone)
        .await?
        .ok_or(StoreError::NotFound("no default budget has this id"))?;
    if version != change.version {
        return Err(StoreError::Conflict(
            "the default budget has changed since it was read; read it again",
            before,
        ));
    }
    if spec.limit_nanos == limit {
        return Ok((before, false));
    }
    let row = transaction
        .query_one(
            "UPDATE default_budgets SET limit_nanos = $2, version = version + 1 WHERE id = $1
             RETURNING id, version, owner_kind, period_kind, period_seconds,
                       floor(extract(epoch FROM period_anchor))::bigint, limit_nanos",
            &[&id, &limit],
        )
        .await?;
    let (after, _) = default_from_row(&row, zone)?;
    record_change(
        transaction,
        actor,
        "default_budget.change",
        ("default_budget", &id.to_string()),
        Some(&before),
        Some(&after),
    )
    .await?;
    Ok((after, true))
}

/// Removes a default budget, at the version the admin read. Budgets already given to records
/// stay.
pub async fn remove_default(
    transaction: &Transaction<'_>,
    zone: &Zone,
    actor: &Actor,
    id: i64,
    version: i64,
) -> Result<()> {
    lock_budgets(transaction).await?;
    let (before, _, current) = locked_default(transaction, id, zone)
        .await?
        .ok_or(StoreError::NotFound("no default budget has this id"))?;
    if current != version {
        return Err(StoreError::Conflict(
            "the default budget has changed since it was read; read it again",
            before,
        ));
    }
    transaction
        .execute("DELETE FROM default_budgets WHERE id = $1", &[&id])
        .await?;
    record_change(
        transaction,
        actor,
        "default_budget.remove",
        ("default_budget", &id.to_string()),
        Some(&before),
        None,
    )
    .await?;
    Ok(())
}

/// The kinds of record the admin interface lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Records {
    Users,
    Teams,
    Organizations,
}

impl Records {
    fn table(self) -> &'static str {
        match self {
            Self::Users => "users",
            Self::Teams => "teams",
            Self::Organizations => "organizations",
        }
    }

    pub fn owner_kind(self) -> OwnerKind {
        match self {
            Self::Users => OwnerKind::User,
            Self::Teams => OwnerKind::Team,
            Self::Organizations => OwnerKind::Org,
        }
    }

    /// The target kind of a change record, for the kinds that can be blocked.
    fn target(self) -> Option<&'static str> {
        match self {
            Self::Users => Some("user"),
            Self::Teams => Some("team"),
            Self::Organizations => None,
        }
    }
}

fn record_json(records: Records, row: &tokio_postgres::Row) -> Result<Value> {
    let id: String = row.try_get(0)?;
    let created: String = row.try_get(1)?;
    let mut value = json!({"id": id, "created_at": created});
    if records != Records::Organizations {
        value["blocked"] = row.try_get::<_, bool>(2)?.into();
        value["version"] = row.try_get::<_, i64>(3)?.into();
    }
    Ok(value)
}

/// Records whose id contains `search` (ignoring case) when given, with id after `after`, by id.
pub async fn records(
    pool: &Pool,
    records: Records,
    search: Option<&str>,
    after: Option<&str>,
    limit: i64,
) -> Result<Vec<Value>> {
    let blocked = if records == Records::Organizations {
        "false"
    } else {
        "blocked, block_version"
    };
    // The table and column names are fixed text chosen above, never request input.
    let statement = format!(
        "SELECT id, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
                {blocked}
         FROM {table}
         WHERE ($1::text IS NULL OR strpos(lower(id), lower($1::text)) > 0)
           AND ($2::text IS NULL OR id > $2::text)
         ORDER BY id
         LIMIT $3",
        table = records.table()
    );
    let client = pool.get().await?;
    let rows = client.query(&statement, &[&search, &after, &limit]).await?;
    rows.iter().map(|row| record_json(records, row)).collect()
}

/// One record, with its budgets and their spending.
pub async fn record(
    pool: &Pool,
    zone: &Zone,
    now: i64,
    records: Records,
    id: &str,
) -> Result<Value> {
    let blocked = if records == Records::Organizations {
        "false"
    } else {
        "blocked, block_version"
    };
    let statement = format!(
        "SELECT id, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
                {blocked}
         FROM {table} WHERE id = $1",
        table = records.table()
    );
    let row = {
        let client = pool.get().await?;
        client.query_opt(&statement, &[&id]).await?
    };
    let row = row.ok_or(StoreError::NotFound("no record has this id"))?;
    let mut value = record_json(records, &row)?;
    value["budgets"] = budgets(
        pool,
        zone,
        now,
        Some(records.owner_kind()),
        Some(id),
        None,
        0,
        MAX_PAGE,
    )
    .await?
    .into();
    Ok(value)
}

/// Blocks or unblocks a user or team. Returns whether anything changed: blocking a blocked one
/// changes nothing and records nothing.
pub async fn set_blocked(
    transaction: &Transaction<'_>,
    actor: &Actor,
    records: Records,
    id: &str,
    blocked: bool,
    version: i64,
) -> Result<bool> {
    let target = records
        .target()
        .ok_or_else(|| StoreError::Invalid("organizations cannot be blocked".to_owned()))?;
    // The table name is fixed text chosen above, never request input.
    let table = records.table();
    let row = transaction
        .query_opt(
            &format!("SELECT blocked, block_version FROM {table} WHERE id = $1 FOR UPDATE"),
            &[&id],
        )
        .await?
        .ok_or(StoreError::NotFound("no record has this id"))?;
    let was: bool = row.try_get(0)?;
    let current: i64 = row.try_get(1)?;
    if current != version {
        return Err(StoreError::Conflict(
            "The block status has changed. Refresh and try again.",
            json!({"id":id,"blocked":was,"version":current}),
        ));
    }
    if was == blocked {
        return Ok(false);
    }
    transaction
        .execute(
            &format!(
                "UPDATE {table} SET blocked = $2, block_version = block_version + 1 WHERE id = $1"
            ),
            &[&id, &blocked],
        )
        .await?;
    record_change(
        transaction,
        actor,
        &format!("{target}.{}", if blocked { "block" } else { "unblock" }),
        (target, id),
        Some(&json!({"id": id, "blocked": was,"version":version})),
        Some(&json!({"id": id, "blocked": blocked,"version":version + 1})),
    )
    .await?;
    Ok(true)
}

/// Whose requests or decisions to look up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Caller {
    User(String),
    Team(String),
}

/// The audit log columns every decision shows, from the table aliased `a`.
const DECISION_COLUMNS: &str = "a.id, a.decision_id::text,
    to_char(a.recorded_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'),
    a.request_id, a.point, a.server_label, a.caller_kind, a.user_id, a.team_id, a.org_id,
    a.model, a.model_group, a.action, a.allowed, a.status, a.reason, a.policy_version,
    a.policy_reason, a.roles::text, a.budget_ids, a.tool, a.tool_counts::text";

/// A JSON column read as text; null when empty.
pub(crate) fn json_column(row: &tokio_postgres::Row, index: usize) -> Result<Value> {
    match row.try_get::<_, Option<String>>(index)? {
        None => Ok(Value::Null),
        Some(text) => serde_json::from_str(&text)
            .map_err(|_| StoreError::Database("a stored JSON value is unreadable".into())),
    }
}

fn decision_json(row: &tokio_postgres::Row) -> Result<Value> {
    Ok(json!({
        "id": row.try_get::<_, i64>(0)?,
        "decision_id": row.try_get::<_, String>(1)?,
        "recorded_at": row.try_get::<_, String>(2)?,
        "request_id": row.try_get::<_, Option<String>>(3)?,
        "point": row.try_get::<_, String>(4)?,
        "server": row.try_get::<_, Option<String>>(5)?,
        "caller_kind": row.try_get::<_, Option<String>>(6)?,
        "user": row.try_get::<_, Option<String>>(7)?,
        "team": row.try_get::<_, Option<String>>(8)?,
        "organization": row.try_get::<_, Option<String>>(9)?,
        "model": row.try_get::<_, Option<String>>(10)?,
        "model_group": row.try_get::<_, Option<String>>(11)?,
        "action": row.try_get::<_, Option<String>>(12)?,
        "allowed": row.try_get::<_, bool>(13)?,
        "status": row.try_get::<_, i16>(14)?,
        "reason": row.try_get::<_, String>(15)?,
        "policy_version": row.try_get::<_, Option<String>>(16)?,
        "policy_reason": row.try_get::<_, Option<String>>(17)?,
        "roles": json_column(row, 18)?,
        "budget_ids": row.try_get::<_, Option<Vec<i64>>>(19)?,
        "tool": row.try_get::<_, Option<String>>(20)?,
        "tool_counts": json_column(row, 21)?,
    }))
}

/// Search decisions directly, including checks with no request id. A scoped read
/// always restricts the rows before counting refusals or applying the page limit.
pub async fn search_decisions(
    pool: &Pool,
    filters: &std::collections::HashMap<String, String>,
    teams: Option<Vec<String>>,
    from: Option<i64>,
    until: Option<i64>,
    before: i64,
    limit: i64,
) -> Result<Value> {
    let refusals = match filters.get("view").map(String::as_str) {
        Some("refusals") => true,
        Some("decisions") | None => false,
        _ => return Err(StoreError::Invalid("Choose decisions or refusals.".into())),
    };
    let allowed = match filters.get("outcome").map(String::as_str) {
        Some("allowed") if !refusals => Some(true),
        Some("refused") => Some(false),
        None => refusals.then_some(false),
        _ => {
            return Err(StoreError::Invalid(
                "Choose an outcome that matches the selected view.".into(),
            ));
        }
    };
    if from.zip(until).is_some_and(|(start, end)| start >= end) {
        return Err(StoreError::Invalid("The end must follow the start.".into()));
    }
    let category = "CASE
        WHEN a.reason LIKE 'budget % is used up' THEN 'budget'
        WHEN a.reason IN ('the user is blocked','the team is blocked') THEN 'blocked'
        WHEN a.reason = 'the model is pending approval' THEN 'model not approved'
        WHEN a.reason LIKE 'the tool is awaiting review%' OR a.reason='the current tool definition is not approved' THEN 'unreviewed tool'
        WHEN a.reason = 'the tool is rejected in review' THEN 'rejected tool'
        WHEN a.reason = 'the policy does not allow the request' THEN 'policy'
        WHEN a.reason LIKE 'the policy does not allow the call%' THEN 'policy'
        WHEN a.reason LIKE 'allowed; %' THEN 'allowed'
        ELSE a.reason END";
    let conditions = format!(
        "FROM audit_log a
        WHERE ($1::text[] IS NULL OR a.team_id = ANY($1::text[]))
        AND ($2::text IS NULL OR a.user_id=$2)
        AND ($3::text IS NULL OR a.team_id=$3)
        AND ($4::text IS NULL OR a.model=$4)
        AND ($5::text IS NULL OR a.server_label=$5
            OR a.tool_counts @> jsonb_build_array(jsonb_build_object('server', $5::text)))
        AND ($6::text IS NULL OR a.tool=$6)
        AND ($7::boolean IS NULL OR a.allowed=$7)
        AND ($8::text IS NULL OR a.reason=$8 OR {category}=$8)
        AND ($9::bigint IS NULL OR a.recorded_at >= to_timestamp($9::bigint))
        AND ($10::bigint IS NULL OR a.recorded_at < to_timestamp($10::bigint))
        AND a.id < $11"
    );
    let sql = if refusals {
        // Older versions recorded every tool left out of a list, with the status of the list.
        format!(
            "SELECT to_char(a.recorded_at AT TIME ZONE 'UTC','YYYY-MM-DD'), {category},count(*)
            {conditions} AND NOT (a.point='mcp_list' AND a.status=200) GROUP BY 1,2 ORDER BY 1 DESC,2 LIMIT $12"
        )
    } else {
        format!("SELECT {DECISION_COLUMNS} {conditions} ORDER BY a.id DESC LIMIT $12")
    };
    let rows = pool
        .get()
        .await?
        .query(
            &sql,
            &[
                &teams,
                &filters.get("user"),
                &filters.get("team"),
                &filters.get("model"),
                &filters.get("server"),
                &filters.get("tool"),
                &allowed,
                &filters.get("reason"),
                &from,
                &until,
                &before,
                &if refusals { None } else { Some(limit) },
            ],
        )
        .await?;
    if refusals {
        let counts = rows
            .iter()
            .map(|row| {
                Ok(json!({"day":row.try_get::<_,String>(0)?,
            "reason":row.try_get::<_,String>(1)?,"count":row.try_get::<_,i64>(2)?}))
            })
            .collect::<Result<Vec<_>>>()?;
        return Ok(json!({"items":[],"refusals":counts}));
    }
    let items = rows.iter().map(decision_json).collect::<Result<Vec<_>>>()?;
    let next = (items.len() as i64 == limit).then(|| &items[items.len() - 1]["id"]);
    Ok(json!({"items":items,"next_before":next}))
}

/// Charge details are available only while the individual charges are retained.
pub async fn request_charges(
    pool: &Pool,
    id: &str,
    teams: Option<Vec<String>>,
) -> Result<Vec<Value>> {
    let rows = pool
        .get()
        .await?
        .query(
            "SELECT request_id,price_version_id,cost_nanos FROM charges
         WHERE split_part(request_id, ':', 1)=$1 AND ($2::text[] IS NULL OR team_id=ANY($2))
         ORDER BY started_at,request_id",
            &[&id, &teams],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(json!({"request_id":row.try_get::<_,String>(0)?,
       "price_version":row.try_get::<_,Option<i64>>(1)?,"cost":dollars(row.try_get(2)?)}))
        })
        .collect()
}

/// Every decision recorded under a request id, oldest first.
pub async fn decisions_of_request(pool: &Pool, request_id: &str) -> Result<Vec<Value>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            &format!(
                "SELECT {DECISION_COLUMNS} FROM audit_log a WHERE a.request_id = $1 ORDER BY a.id"
            ),
            &[&request_id],
        )
        .await?;
    rows.iter().map(decision_json).collect()
}

/// Page by the first record of each request. An older tool list has one record per tool and no
/// gateway check, so only its first tool counts towards the page size. Only records of the
/// teams `$4` count when it is not null.
fn latest_requests_of(caller: &Caller) -> (String, &str) {
    let (column, id) = match caller {
        Caller::User(id) => ("user_id", id),
        Caller::Team(id) => ("team_id", id),
    };
    let statement = format!(
        "SELECT a.id, a.request_id FROM audit_log a
         WHERE a.{column} = $1 AND a.id < $2
           AND ($4::text[] IS NULL OR a.team_id = ANY($4::text[]))
           AND a.point IN ('gateway', 'mcp', 'mcp_list')
           AND (a.point <> 'mcp_list' OR NOT EXISTS (
               SELECT 1 FROM audit_log earlier
               WHERE earlier.request_id = a.request_id AND earlier.id < a.id
           ))
         ORDER BY a.id DESC LIMIT $3"
    );
    (statement, id)
}

/// Every decision of a caller's latest `limit` requests whose first record has an id below
/// `before`, newest request first, each request's decisions oldest first; only requests of the
/// teams `teams` when given.
pub async fn decisions_of_caller(
    pool: &Pool,
    caller: &Caller,
    teams: Option<&[String]>,
    before: i64,
    limit: i64,
) -> Result<Vec<Value>> {
    let (statement, id) = latest_requests_of(caller);
    let client = pool.get().await?;
    let rows = client
        .query(
            &format!(
                "WITH latest AS ({statement})
                 SELECT {DECISION_COLUMNS}
                 FROM latest l JOIN audit_log a
                   ON a.id = l.id OR (l.request_id IS NOT NULL AND a.request_id = l.request_id)
                 ORDER BY l.id DESC, a.id"
            ),
            &[&id, &before, &limit, &teams],
        )
        .await?;
    rows.iter().map(decision_json).collect()
}

/// A caller's latest requests, newest first; only requests of the teams `teams` when given. Each
/// model request starts with a gateway check. MCP decisions stand alone. Hiding a model or tool
/// leaves the list status at 200.
pub async fn requests_of_caller(
    pool: &Pool,
    caller: &Caller,
    teams: Option<&[String]>,
    before: i64,
    limit: i64,
) -> Result<Vec<Value>> {
    let (statement, id) = latest_requests_of(caller);
    let client = pool.get().await?;
    let rows = client
        .query(
            &format!(
                "WITH latest AS ({statement})
                 SELECT g.id, g.request_id,
                        to_char(g.recorded_at AT TIME ZONE 'UTC',
                                'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'),
                        g.model, g.allowed, g.status, g.reason,
                        s.allowed, s.status, s.reason, s.server_label, c.cost_nanos,
                        g.user_id, g.team_id, g.org_id, s.point, g.point,
                        s.tool, s.action, s.policy_version
                 FROM latest l
                 JOIN audit_log g ON g.id = l.id
                 LEFT JOIN LATERAL (
                     SELECT allowed, status, reason, server_label, point, tool, action, policy_version
                     FROM audit_log
                     WHERE point <> 'gateway'
                       AND (id = g.id OR (request_id = g.request_id AND id > g.id))
                     ORDER BY id DESC LIMIT 1
                 ) s ON true
                 LEFT JOIN LATERAL (
                     SELECT LEAST(sum(cost_nanos),9223372036854775807)::bigint AS cost_nanos
                     FROM charges WHERE g.point = 'gateway'
                       AND split_part(request_id, ':', 1) = g.request_id
                     HAVING count(*) > 0
                 ) c ON true
                 ORDER BY g.id DESC"
            ),
            &[&id, &before, &limit, &teams],
        )
        .await?;
    rows.iter()
        .map(|row| {
            let last_status: Option<i16> = row.try_get(8)?;
            let last = match row.try_get::<_, Option<bool>>(7)? {
                None => Value::Null,
                Some(allowed) => json!({
                    "point": row.try_get::<_, String>(15)?,
                    "allowed": allowed,
                    "status": last_status,
                    "reason": row.try_get::<_, String>(9)?,
                    "server": row.try_get::<_, Option<String>>(10)?,
                    "tool": row.try_get::<_, Option<String>>(17)?,
                    "action": row.try_get::<_, Option<String>>(18)?,
                    "policy_version": row.try_get::<_, Option<String>>(19)?,
                }),
            };
            let allowed: bool = row.try_get(4)?;
            let status: i16 = row.try_get(5)?;
            let gateway = row.try_get::<_, &str>(16)? == "gateway";
            let outcome = if (!gateway || allowed) && last_status.is_none_or(|status| status == 200)
            {
                "allowed"
            } else {
                "refused"
            };
            Ok(json!({
                "id": row.try_get::<_, i64>(0)?,
                "request_id": row.try_get::<_, Option<String>>(1)?,
                "started_at": row.try_get::<_, String>(2)?,
                "model": row.try_get::<_, Option<String>>(3)?,
                "user": row.try_get::<_, Option<String>>(12)?,
                "team": row.try_get::<_, Option<String>>(13)?,
                "organization": row.try_get::<_, Option<String>>(14)?,
                "outcome": outcome,
                "gateway": gateway.then_some(json!({
                    "allowed": allowed,
                    "status": status,
                    "reason": row.try_get::<_, String>(6)?,
                })),
                "last_decision": last,
                "cost": row.try_get::<_, Option<i64>>(11)?.map(dollars),
            }))
        })
        .collect()
}

/// The columns [`review_summary`] reads, of `mcp_tool_reviews`.
fn review_columns() -> String {
    format!(
        "id, server, tool, fingerprint, state,
         to_char(first_seen_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
         last_approved IS NULL, version, {}",
        Standing::COLUMNS
    )
}

/// A review as JSON: `mode` is the one of `modes` that applies to it, `change` says how a pending
/// definition differs from the approved one, and `withheld` why review keeps the tool from callers
/// in that mode, if it does.
fn review_summary(row: &tokio_postgres::Row, modes: &Modes) -> Result<Value> {
    let server: &str = row.try_get(1)?;
    let state: &str = row.try_get(4)?;
    let mode = modes.of(server);
    let standing = Standing::from_row(row, 8)?;
    let change = match standing {
        _ if state != "pending" => None,
        _ if row.try_get(6)? => Some("new"),
        Some(standing) if standing.wording_only => Some("wording"),
        _ => Some("behaviour"),
    };
    Ok(json!({
        "id": row.try_get::<_, i64>(0)?,
        "server": server,
        "mode": mode.name(),
        "tool": row.try_get::<_, &str>(2)?,
        "fingerprint": row.try_get::<_, &str>(3)?,
        "state": state,
        "version": row.try_get::<_, i64>(7)?,
        "first_seen_at": row.try_get::<_, Option<String>>(5)?,
        "change": change,
        "rejected_before": state == "pending" && standing.is_some_and(|s| s.rejected),
        "withheld": match Standing::withheld(standing, mode) {
            Some(Withheld::NotRecorded | Withheld::AwaitingReview) => json!("awaiting_review"),
            Some(Withheld::Rejected) => json!("rejected"),
            None => Value::Null,
        },
    }))
}

/// Which tool reviews to list.
#[derive(Clone, Debug, Default)]
pub struct ReviewFilter {
    pub state: ReviewState,
    pub server: Option<String>,
    pub before: Option<i64>,
    pub limit: Option<i64>,
}

/// A decision about a tool definition, or that none is made yet.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReviewState {
    #[default]
    Pending,
    Approved,
    Rejected,
}

impl ReviewState {
    fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
        }
    }

    pub fn named(name: &str) -> Option<Self> {
        [Self::Pending, Self::Approved, Self::Rejected]
            .into_iter()
            .find(|state| state.name() == name)
    }
}

/// Tool reviews matching `filter`, newest first. Rejected ones include every tool that stays
/// rejected although its server has changed the definition since. For the pending reviews of one
/// server, the answer names the whole set of them (see [`approve_pending`]).
pub async fn tool_reviews(
    pool: &Pool,
    settings: &ToolReviewSettings,
    filter: &ReviewFilter,
) -> Result<Value> {
    let limit = page_size(filter.limit)?;
    let mut client = pool.get().await?;
    // One snapshot, so the set is that of the reviews shown.
    let transaction = client
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await?;
    let modes = Modes::read(&*transaction, settings, None).await?;
    let rows = transaction
        .query(
            &format!(
                "SELECT {} FROM mcp_tool_reviews
                 WHERE (state = $1 OR ($1 = 'rejected' AND state = 'pending' AND rejected_before))
                   AND ($2::text IS NULL OR server = $2) AND id < $3
                 ORDER BY id DESC LIMIT $4",
                review_columns()
            ),
            &[
                &filter.state.name(),
                &filter.server,
                &filter.before.unwrap_or(i64::MAX),
                &limit,
            ],
        )
        .await?;
    let items = rows
        .iter()
        .map(|row| review_summary(row, &modes))
        .collect::<Result<Vec<Value>>>()?;
    let next = (items.len() as i64 == limit)
        .then(|| items.last().map(|item| item["id"].clone()))
        .flatten();
    let mut answer = json!({"items": items, "next_before": next});
    if let Some(server) = &filter.server
        && filter.state == ReviewState::Pending
    {
        let ids = pending_ids(&transaction, server).await?;
        answer["pending_count"] = json!(ids.len());
        answer["pending_set"] = json!(pending_set(&ids));
    }
    Ok(answer)
}

/// The ids of `server`'s pending reviews, in order.
async fn pending_ids(transaction: &Transaction<'_>, server: &str) -> Result<Vec<i64>> {
    let rows = transaction
        .query(
            "SELECT id FROM mcp_tool_reviews WHERE server = $1 AND state = 'pending' ORDER BY id",
            &[&server],
        )
        .await?;
    rows.iter().map(|row| Ok(row.try_get(0)?)).collect()
}

/// Names a set of reviews. Every definition to review has an id of its own, so another
/// definition, or one more or fewer, gives another name.
fn pending_set(ids: &[i64]) -> String {
    let ids: Vec<String> = ids.iter().map(i64::to_string).collect();
    digest(&ids.join(","))
}

pub async fn tool_review(pool: &Pool, settings: &ToolReviewSettings, id: i64) -> Result<Value> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            &format!(
                "SELECT {}, definition, last_approved FROM mcp_tool_reviews WHERE id = $1",
                review_columns()
            ),
            &[&id],
        )
        .await?
        .ok_or(StoreError::NotFound("no current tool review has this id"))?;
    let modes = Modes::read(&**client, settings, None).await?;
    let mut review = review_summary(&row, &modes)?;
    review["definition"] = json_column(&row, 8 + Standing::WIDTH)?;
    review["last_approved"] = json_column(&row, 9 + Standing::WIDTH)?;
    Ok(review)
}

/// Approves or rejects the reviews `ids` that are in the state `seen`, recording each decision,
/// and returns them as they are now.
async fn decide(
    transaction: &Transaction<'_>,
    settings: &ToolReviewSettings,
    actor: &Actor,
    ids: &[i64],
    approve: bool,
    seen: ReviewState,
) -> Result<Vec<Value>> {
    let (action, state) = if approve {
        ("mcp_tool.approve", ReviewState::Approved)
    } else {
        ("mcp_tool.reject", ReviewState::Rejected)
    };
    let modes = Modes::read(transaction, settings, None).await?;
    let rows = transaction
        .query(
            &format!(
                "UPDATE mcp_tool_reviews SET state = $2,
                     last_approved = CASE WHEN $2 = 'approved' THEN definition
                                          ELSE last_approved END
                 WHERE id = ANY($1) AND state = $3
                 RETURNING {}, (SELECT before.rejected_before FROM mcp_tool_reviews AS before
                                WHERE before.id = mcp_tool_reviews.id)",
                review_columns()
            ),
            &[&ids, &state.name(), &seen.name()],
        )
        .await?;
    let mut decided = Vec::with_capacity(rows.len());
    let mut changes = Vec::with_capacity(rows.len());
    for row in &rows {
        let after = review_summary(row, &modes)?;
        let id = row.try_get::<_, i64>(0)?.to_string();
        let rejected_before: bool = row.try_get(8 + Standing::WIDTH)?;
        let recorded = |state: ReviewState, rejected_before: bool| {
            json!({
                "id": after["id"],
                "server": after["server"],
                "tool": after["tool"],
                "fingerprint": after["fingerprint"],
                "state": state.name(),
                "rejected_before": rejected_before,
                "first_seen_at": after["first_seen_at"],
            })
        };
        changes.push((id, recorded(seen, rejected_before), recorded(state, false)));
        decided.push(after);
    }
    let changes: Vec<_> = changes
        .iter()
        .map(|(id, before, after)| (id.as_str(), Some(before), Some(after)))
        .collect();
    record_changes(transaction, actor, action, "mcp_tool", &changes).await?;
    Ok(decided)
}

/// Approves or rejects one review: a pending one or, to reverse a decision, the one at the
/// `version` the admin saw. So a mistake does not keep a tool out of use, and nobody undoes a
/// decision they have not seen.
pub async fn decide_tool(
    transaction: &Transaction<'_>,
    settings: &ToolReviewSettings,
    actor: &Actor,
    id: i64,
    approve: bool,
    version: Option<i64>,
) -> Result<Value> {
    let changed = |current| {
        StoreError::Conflict(
            "this review is not pending, or not at the version you saw",
            current,
        )
    };
    let row = transaction
        .query_opt(
            "SELECT state, version FROM mcp_tool_reviews WHERE id = $1 FOR UPDATE",
            &[&id],
        )
        .await?
        .ok_or_else(|| changed(Value::Null))?;
    let (state, current): (&str, i64) = (row.try_get(0)?, row.try_get(1)?);
    let state = ReviewState::named(state).ok_or("an unknown review state")?;
    if version.map_or(state != ReviewState::Pending, |version| version != current) {
        return Err(changed(json!({"state": state.name(), "version": current})));
    }
    if state
        == (if approve {
            ReviewState::Approved
        } else {
            ReviewState::Rejected
        })
    {
        return Err(StoreError::Invalid(
            "the version you saw has this decision already".into(),
        ));
    }
    let decided = decide(transaction, settings, actor, &[id], approve, state).await?;
    Ok(decided.into_iter().next().ok_or("the review is locked")?)
}

/// Approves every pending review of `server` at once, if they are still the ones `shown` names
/// (see [`tool_reviews`]).
pub async fn approve_pending(
    transaction: &Transaction<'_>,
    settings: &ToolReviewSettings,
    actor: &Actor,
    server: &str,
    shown: &str,
) -> Result<Value> {
    // Rows are locked in the order a tool list locks them, so neither waits for the other in a
    // circle. A list this waited for may have added a review, which only a new statement sees.
    transaction
        .execute(
            "SELECT id FROM mcp_tool_reviews WHERE server = $1 AND state = 'pending'
             ORDER BY server, tool FOR UPDATE",
            &[&server],
        )
        .await?;
    let ids = pending_ids(transaction, server).await?;
    let current = pending_set(&ids);
    if current != shown {
        return Err(StoreError::Conflict(
            "the pending reviews of this server have changed since they were shown",
            json!({"pending_count": ids.len(), "pending_set": current}),
        ));
    }
    let pending = ReviewState::Pending;
    let items = decide(transaction, settings, actor, &ids, true, pending).await?;
    Ok(json!({"server": server, "approved": items.len()}))
}

/// The review modes in force, with what each server has recorded.
pub async fn review_modes(pool: &Pool, settings: &ToolReviewSettings) -> Result<Value> {
    let mut client = pool.get().await?;
    // One snapshot, so the counts fit together.
    let transaction = client
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await?;
    let modes = Modes::read(&*transaction, settings, None).await?;
    let rows = transaction
        .query(
            "SELECT server, count(*) FILTER (WHERE state = 'pending'),
                 count(*) FILTER (WHERE state = 'approved'),
                 count(*) FILTER (WHERE rejected),
                 count(*) FILTER (WHERE state = 'pending' AND NOT rejected AND NOT wording),
                 coalesce(array_agg(id ORDER BY id) FILTER (WHERE state = 'pending'), '{}')
             FROM (
                 SELECT id, server, state,
                     state = 'rejected' OR (state = 'pending' AND rejected_before) AS rejected,
                     wording_only AND compared IS NOT DISTINCT FROM fingerprint AS wording
                 FROM mcp_tool_reviews
             ) AS review
             GROUP BY server",
            &[],
        )
        .await?;
    // Nobody has compared these yet, as after an upgrade. Those that differ in wording only are
    // counted above and need no approval.
    let not_compared = transaction
        .query(
            &format!(
                "SELECT server, {} FROM mcp_tool_reviews
                 WHERE state = 'pending' AND NOT rejected_before AND last_approved IS NOT NULL
                   AND compared IS DISTINCT FROM fingerprint",
                Standing::COLUMNS
            ),
            &[],
        )
        .await?;
    let mut usable: BTreeMap<&str, i64> = BTreeMap::new();
    for row in &not_compared {
        if Standing::from_row(row, 1)?.is_some_and(|standing| standing.wording_only) {
            *usable.entry(row.try_get(0)?).or_default() += 1;
        }
    }
    let mut servers: BTreeMap<&str, ([i64; 4], Vec<i64>)> = modes
        .servers()
        .map(|server| (server, Default::default()))
        .collect();
    for row in &rows {
        let server: &str = row.try_get(0)?;
        let counts = [
            row.try_get(1)?,
            row.try_get(2)?,
            row.try_get(3)?,
            row.try_get::<_, i64>(4)? - usable.get(server).copied().unwrap_or_default(),
        ];
        servers.insert(server, (counts, row.try_get(5)?));
    }
    let servers: Vec<Value> = servers
        .into_iter()
        .map(|(server, ([pending, approved, rejected, waiting], ids))| {
            let own = modes.own(server);
            json!({
                "server": server,
                "mode": modes.of(server).name(),
                "source": own.map_or("deployment", |(_, source)| source.name()),
                "pending": pending,
                "pending_set": pending_set(&ids),
                "approved": approved,
                "rejected": rejected,
                "needs_approval": waiting,
            })
        })
        .collect();
    let (mode, source) = modes.deployment();
    let version = modes_version(&transaction, &modes).await?;
    Ok(
        json!({"version": version, "mode": mode.name(), "source": source.name(),
              "servers": servers}),
    )
}

/// The mode that applies to `server`, or to every server without one of its own, and where it
/// comes from.
async fn current_mode(
    transaction: &Transaction<'_>,
    settings: &ToolReviewSettings,
    server: Option<&str>,
) -> Result<Value> {
    let modes = Modes::read(transaction, settings, None).await?;
    let (deployment, source) = modes.deployment();
    let (mode, source) = match server {
        Some(server) => modes
            .own(server)
            .map_or((deployment, "deployment"), |(mode, source)| {
                (mode, source.name())
            }),
        None => (deployment, source.name()),
    };
    Ok(json!({"server": server, "mode": mode.name(), "source": source}))
}

/// Names the review modes as they are. Any change of one gives another name, also a change back,
/// and so do other modes in the settings file.
async fn modes_version(transaction: &Transaction<'_>, modes: &Modes) -> Result<String> {
    let last: Option<i64> = transaction
        .query_one(
            "SELECT max(id) FROM admin_changes WHERE target_kind = 'mcp_review_mode'",
            &[],
        )
        .await?
        .try_get(0)?;
    Ok(digest(&format!("{last:?} {modes:?}")))
}

fn digest(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Sets the review mode of `server`, or of every server without one of its own. With no `mode`
/// the admin's choice is removed, and the settings file, or the deployment's mode, applies again.
/// The change is refused if any mode has changed since the admin saw them at `version`: returning
/// to the deployment's mode has another effect once that has changed.
pub async fn set_review_mode(
    transaction: &Transaction<'_>,
    settings: &ToolReviewSettings,
    actor: &Actor,
    server: Option<&str>,
    mode: Option<ReviewMode>,
    version: &str,
) -> Result<Value> {
    if server.is_some_and(|name| {
        name.is_empty() || name.len() > crate::mcp::MAX_NAME_BYTES || name.contains('\0')
    }) {
        return Err(StoreError::Invalid(
            "server must name one MCP server; leave it out for the whole deployment".into(),
        ));
    }
    // Changes of mode take turns, so each record says exactly what it replaced. Requests go on
    // reading the modes meanwhile.
    transaction
        .batch_execute("LOCK TABLE mcp_review_modes IN SHARE ROW EXCLUSIVE MODE")
        .await?;
    let before = current_mode(transaction, settings, server).await?;
    let modes = Modes::read(transaction, settings, None).await?;
    if version != modes_version(transaction, &modes).await? {
        return Err(StoreError::Conflict(
            "the review modes have changed since you saw them",
            before,
        ));
    }
    choose_mode(transaction, server, mode).await?;
    let after = current_mode(transaction, settings, server).await?;
    if after == before {
        return Ok(after);
    }
    // No server's name can be mistaken for the whole deployment.
    let target = server.map_or("deployment".to_owned(), |name| format!("server:{name}"));
    record_change(
        transaction,
        actor,
        "mcp_review_mode.change",
        ("mcp_review_mode", &target),
        Some(&before),
        Some(&after),
    )
    .await?;
    Ok(after)
}

/// Which change records to show.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeFilter {
    pub admin: Option<String>,
    pub actor_kind: Option<String>,
    pub action: Option<String>,
    pub from: Option<i64>,
    pub until: Option<i64>,
    pub target_kind: Option<String>,
    pub target_id: Option<String>,
    pub before: Option<i64>,
    pub limit: Option<i64>,
}

/// Change records matching `filter`, newest first.
pub async fn changes(pool: &Pool, filter: &ChangeFilter) -> Result<Vec<Value>> {
    let limit = page_size(filter.limit)?;
    let before = filter.before.unwrap_or(i64::MAX);
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT id, change_id::text,
                    to_char(recorded_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'),
                    admin, action, target_kind, target_id, before::text, after::text,
                    actor_kind, interface, idempotency_key, mcp_call
             FROM admin_changes
             WHERE ($1::text IS NULL OR admin = $1::text)
               AND ($6::text IS NULL OR actor_kind = $6::text)
               AND ($7::text IS NULL OR action = $7::text)
               AND ($8::bigint IS NULL OR recorded_at >= to_timestamp($8::bigint))
               AND ($9::bigint IS NULL OR recorded_at < to_timestamp($9::bigint))
               AND ($2::text IS NULL OR target_kind = $2::text)
               AND ($3::text IS NULL OR target_id = $3::text)
               AND id < $4
             ORDER BY id DESC
             LIMIT $5",
            &[
                &filter.admin,
                &filter.target_kind,
                &filter.target_id,
                &before,
                &limit,
                &filter.actor_kind,
                &filter.action,
                &filter.from,
                &filter.until,
            ],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(json!({
                "id": row.try_get::<_, i64>(0)?,
                "change_id": row.try_get::<_, String>(1)?,
                "recorded_at": row.try_get::<_, String>(2)?,
                "admin": row.try_get::<_, String>(3)?,
                "action": row.try_get::<_, String>(4)?,
                "target_kind": row.try_get::<_, String>(5)?,
                "target_id": row.try_get::<_, String>(6)?,
                "before": json_column(row, 7)?,
                "after": json_column(row, 8)?,
                "actor_kind": row.try_get::<_, String>(9)?,
                "interface": row.try_get::<_, String>(10)?,
                "idempotency_key": row.try_get::<_, Option<String>>(11)?,
                "mcp_call": row.try_get::<_, Option<String>>(12)?,
            }))
        })
        .collect()
}

/// A budget file, as exported and imported: the time zone its custom starts are written in, the
/// default budgets (left out of an import, the stored ones are kept), and the budgets of named
/// owners. Each budget is written as in the settings file.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetFile {
    pub format: String,
    pub time_zone: String,
    pub defaults: Option<Vec<BudgetEntry>>,
    #[serde(default)]
    pub budgets: Vec<BudgetEntry>,
}

/// A budget as an entry of a budget file.
fn entry_json(spec: &BudgetSpec, zone: &Zone) -> Value {
    let mut value = json!({
        "owner": spec.owner_kind.shown(),
        "period": spec.period.name(),
        "limit": dollars(spec.limit_nanos),
    });
    if let Some(owner) = &spec.owner_id {
        value["id"] = owner.as_str().into();
    }
    if let Period::Custom { length, anchor } = spec.period {
        // With the offset, so the start names one moment even in an hour the clocks repeat.
        value["length"] = format!("{length}s").into();
        value["start"] = zone.show(anchor).into();
    }
    value
}

/// Every default budget and budget as a budget file.
pub async fn export(pool: &Pool, zone: &Zone) -> Result<Value> {
    let mut client = pool.get().await?;
    // One snapshot, so the file is consistent even while budgets change.
    let transaction = client
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await?;
    // A file that could not be imported again is refused before anything is read.
    let count: i64 = transaction
        .query_one(
            "SELECT (SELECT count(*) FROM default_budgets) + (SELECT count(*) FROM budgets)",
            &[],
        )
        .await?
        .try_get(0)?;
    if usize::try_from(count).unwrap_or(usize::MAX) > MAX_FILE_ENTRIES {
        return Err(too_many());
    }
    let defaults = transaction
        .query(
            "SELECT id, version, owner_kind, period_kind, period_seconds,
                    floor(extract(epoch FROM period_anchor))::bigint, limit_nanos
             FROM default_budgets ORDER BY id",
            &[],
        )
        .await?;
    let budgets = transaction
        .query(
            "SELECT id, owner_kind, owner_id, period_kind, period_seconds,
                    floor(extract(epoch FROM period_anchor))::bigint, limit_nanos
             FROM budgets ORDER BY owner_kind, owner_id, id",
            &[],
        )
        .await?;
    transaction.commit().await?;
    let defaults: Vec<Value> = defaults
        .iter()
        .map(|row| default_from_row(row, zone).map(|(_, spec)| entry_json(&spec, zone)))
        .collect::<Result<_>>()?;
    let budgets: Vec<Value> = budgets
        .iter()
        .map(|row| {
            let definition = crate::ledger::BudgetDefinition::from_row(row)?;
            Ok(entry_json(
                &BudgetSpec {
                    owner_kind: definition.owner_kind,
                    owner_id: Some(definition.owner_id),
                    period: definition.period,
                    limit_nanos: definition.limit_nanos,
                },
                zone,
            ))
        })
        .collect::<Result<_>>()?;
    let file = json!({
        "format": EXPORT_FORMAT,
        "time_zone": zone.name(),
        "defaults": defaults,
        "budgets": budgets,
    });
    if file.to_string().len() > MAX_FILE_BYTES {
        return Err(too_many());
    }
    Ok(file)
}

/// The refusal of an export that could not be imported again.
fn too_many() -> StoreError {
    StoreError::TooLarge(format!(
        "there are more budgets than one budget file may hold ({MAX_FILE_ENTRIES} entries, \
         {MAX_FILE_BYTES} bytes), so an export could not be imported again; export by owner \
         with GET /budgets instead"
    ))
}

/// What an import changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Imported {
    pub budgets_created: usize,
    pub budgets_changed: usize,
    pub budgets_unchanged: usize,
    pub defaults_replaced: bool,
}

/// Checks a budget file: its format, its time zone, and every entry, refusing two entries of one
/// owner with the same periods.
pub fn check_file(file: &BudgetFile) -> Result<(Option<Vec<BudgetSpec>>, Vec<BudgetSpec>)> {
    if file.format != EXPORT_FORMAT {
        return Err(StoreError::Invalid(format!(
            "format must be \"{EXPORT_FORMAT}\""
        )));
    }
    let count = file.budgets.len() + file.defaults.as_ref().map_or(0, Vec::len);
    if count > MAX_FILE_ENTRIES {
        return Err(StoreError::Invalid(format!(
            "a file may hold at most {MAX_FILE_ENTRIES} budgets"
        )));
    }
    let zone = Zone::named(&file.time_zone)
        .map_err(|error| StoreError::Invalid(format!("time_zone: {error}")))?;
    let invalid = |error: crate::Error| StoreError::Invalid(error.to_string());
    let defaults = match &file.defaults {
        None => None,
        Some(entries) => {
            Some(crate::budgets::parse_all(entries, &zone, "defaults", false).map_err(invalid)?)
        }
    };
    let budgets =
        crate::budgets::parse_all(&file.budgets, &zone, "budgets", true).map_err(invalid)?;
    Ok((defaults, budgets))
}

/// Imports a budget file in one transaction: each budget of a named owner is added, or, if the
/// owner has a budget with the same periods, given the file's limit; budgets the file does not
/// name are kept. Defaults, if the file has them, replace the stored ones whole. Each change is
/// recorded like the same change made by hand.
pub async fn import(
    transaction: &Transaction<'_>,
    zone: &Zone,
    actor: &Actor,
    file: &BudgetFile,
) -> Result<Imported> {
    let (defaults, budgets) = check_file(file)?;
    let mut imported = Imported::default();
    lock_budgets(transaction).await?;

    if let Some(defaults) = defaults {
        let rows = transaction
            .query(
                "SELECT id, version, owner_kind, period_kind, period_seconds,
                        floor(extract(epoch FROM period_anchor))::bigint, limit_nanos
                 FROM default_budgets ORDER BY id FOR UPDATE",
                &[],
            )
            .await?;
        let mut before = Vec::with_capacity(rows.len());
        let mut stored = Vec::with_capacity(rows.len());
        for row in &rows {
            let (value, spec) = default_from_row(row, zone)?;
            before.push(value);
            stored.push(spec);
        }
        if stored != defaults {
            crate::budgets::replace_defaults(transaction, &defaults).await?;
            let after = default_budgets_in(transaction, zone).await?;
            record_change(
                transaction,
                actor,
                "default_budgets.import",
                ("default_budget", "all"),
                Some(&Value::Array(before)),
                Some(&Value::Array(after)),
            )
            .await?;
            imported.defaults_replaced = true;
        }
    }

    // Every owner first, in the order first requests create records (see
    // `create_owners_in_order`), so this cannot deadlock with them. A first request of an owner
    // in progress is waited for, so its default budgets are seen below, and one that starts later
    // finds the owner and adds none. An owner created here gets no default budgets, so the file
    // restores exactly the budgets it lists.
    let created = crate::budgets::create_owners_in_order(
        transaction,
        budgets
            .iter()
            .filter_map(|spec| Some((spec.owner_kind, spec.owner_id.clone()?))),
    )
    .await?;
    if created
        .iter()
        .any(|(kind, owner)| *kind == OwnerKind::User && is_key_id(owner))
    {
        return Err(StoreError::Invalid(
            "the file holds a budget of a key that does not exist; create its keys first"
                .to_owned(),
        ));
    }
    for (kind, owner) in &created {
        let target = owner_target(*kind);
        record_change(
            transaction,
            actor,
            &format!("{target}.create"),
            (target, owner),
            None,
            Some(&json!({"id": owner, "default_budgets": []})),
        )
        .await?;
    }
    for spec in &budgets {
        let owner = spec.owner_id.as_deref().unwrap_or_default();
        if import_into_existing(transaction, zone, actor, spec, owner, &mut imported).await? {
            continue;
        }
        let row = transaction
            .query_opt(
                ADD_BUDGET_UNLESS_SAME_PERIODS,
                &budget_parameters(spec, owner).as_params(),
            )
            .await?;
        match row {
            Some(row) => {
                let (after, _, _) = budget_row(&row, zone)?;
                record_change(
                    transaction,
                    actor,
                    "budget.import",
                    ("budget", &after["id"].to_string()),
                    None,
                    Some(&after),
                )
                .await?;
                imported.budgets_created += 1;
            }
            // A budget with the same periods appeared since the look above (committed by a
            // request in between): it takes the file's limit instead.
            None => {
                if !import_into_existing(transaction, zone, actor, spec, owner, &mut imported)
                    .await?
                {
                    return Err(StoreError::Conflict(
                        "a budget changed during the import; import the file again",
                        Value::Null,
                    ));
                }
            }
        }
    }
    Ok(imported)
}

/// Gives the owner's budget with the same periods as `spec` the file's limit, if there is one,
/// recording the change; says whether there was one.
async fn import_into_existing(
    transaction: &Transaction<'_>,
    zone: &Zone,
    actor: &Actor,
    spec: &BudgetSpec,
    owner: &str,
    imported: &mut Imported,
) -> Result<bool> {
    let (length, anchor) = spec.period.custom_parts();
    let existing = transaction
        .query_opt(
            "SELECT id FROM budgets
             WHERE owner_kind = $1::text AND owner_id = $2::text AND period_kind = $3::text
               AND period_seconds IS NOT DISTINCT FROM $4::bigint
               AND ($4::bigint IS NULL OR mod(
                   floor(extract(epoch FROM period_anchor))::bigint - $5::bigint,
                   $4::bigint
               ) = 0)
             ORDER BY id LIMIT 1",
            &[
                &spec.owner_kind.stored() as &(dyn ToSql + Sync),
                &owner,
                &spec.period.name(),
                &length,
                &anchor,
            ],
        )
        .await?;
    let Some(row) = existing else {
        return Ok(false);
    };
    let id: i64 = row.try_get(0)?;
    let Some((before, old_limit, _)) = locked_budget(transaction, id, zone, Lock::Change).await?
    else {
        return Ok(false);
    };
    if old_limit == spec.limit_nanos {
        imported.budgets_unchanged += 1;
        return Ok(true);
    }
    let after = set_limit(transaction, id, spec.limit_nanos, zone).await?;
    record_change(
        transaction,
        actor,
        "budget.import",
        ("budget", &id.to_string()),
        Some(&before),
        Some(&after),
    )
    .await?;
    imported.budgets_changed += 1;
    Ok(true)
}

async fn default_budgets_in(client: &Transaction<'_>, zone: &Zone) -> Result<Vec<Value>> {
    let rows = client
        .query(
            "SELECT id, version, owner_kind, period_kind, period_seconds,
                    floor(extract(epoch FROM period_anchor))::bigint, limit_nanos
             FROM default_budgets ORDER BY id",
            &[],
        )
        .await?;
    rows.iter()
        .map(|row| default_from_row(row, zone).map(|(value, _)| value))
        .collect()
}

/// The counts the overview shows: records of each kind and how many are blocked, budgets, and
/// default budgets.
pub async fn overview(pool: &Pool) -> Result<BTreeMap<&'static str, i64>> {
    let client = pool.get().await?;
    let row = client
        .query_one(
            "SELECT (SELECT count(*) FROM users), (SELECT count(*) FROM users WHERE blocked),
                    (SELECT count(*) FROM teams), (SELECT count(*) FROM teams WHERE blocked),
                    (SELECT count(*) FROM organizations), (SELECT count(*) FROM budgets),
                    (SELECT count(*) FROM default_budgets)",
            &[],
        )
        .await?;
    let names = [
        "users",
        "blocked_users",
        "teams",
        "blocked_teams",
        "organizations",
        "budgets",
        "default_budgets",
    ];
    let mut counts = BTreeMap::new();
    for (index, name) in names.into_iter().enumerate() {
        counts.insert(name, row.try_get(index)?);
    }
    Ok(counts)
}
