//! What the admin interface reads and changes in Postgres.
//!
//! Every change runs in one transaction that also writes its record to `admin_changes`, with the
//! admin, the time, and the target before and after the change; so a change is never committed
//! without its record. Changes to budgets and default budgets take the budget settings' advisory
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
use tokio_postgres::Transaction;
use tokio_postgres::types::ToSql;

use crate::budgets::{
    ADD_BUDGET_UNLESS_SAME_PERIODS, BudgetSpec, MAX_ID_BYTES, SETTINGS_LOCK, budget_parameters,
    parse_entry,
};
use crate::config::BudgetEntry;
use crate::ledger::{BUDGET_LIST, BudgetState, OwnerKind, budget_state, current_starts};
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
    /// The change conflicts with the current state, which is given.
    Conflict(&'static str, Value),
    /// The request is not valid; the message names the rule, never a value.
    Invalid(String),
    /// The answer would be larger than the API allows.
    TooLarge(String),
    /// The database failed.
    Database(crate::Error),
}

impl<E: Into<crate::Error>> From<E> for StoreError {
    fn from(error: E) -> Self {
        Self::Database(error.into())
    }
}

type Result<T> = std::result::Result<T, StoreError>;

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

/// Budgets with their spending, by id: of owner kind `kind` and owner `owner` when given, with id
/// above `after`, at most `limit`.
pub async fn budgets(
    pool: &Pool,
    zone: &Zone,
    now: i64,
    kind: Option<OwnerKind>,
    owner: Option<&str>,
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

/// One budget with its spending.
pub async fn budget(pool: &Pool, zone: &Zone, now: i64, id: i64) -> Result<Value> {
    let found = budgets(pool, zone, now, None, None, id.saturating_sub(1), 1).await?;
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

/// Starts a transaction for a budget change: read committed, holding the budget settings' lock.
async fn budget_transaction(
    client: &mut deadpool_postgres::Object,
) -> Result<deadpool_postgres::Transaction<'_>> {
    let transaction = client.transaction().await?;
    transaction
        .execute("SELECT pg_advisory_xact_lock($1)", &[&SETTINGS_LOCK])
        .await?;
    Ok(transaction)
}

/// Writes one change record.
async fn record_change(
    client: &Transaction<'_>,
    admin: &str,
    action: &str,
    target: (&str, &str),
    before: Option<&Value>,
    after: Option<&Value>,
) -> Result<()> {
    client
        .execute(
            "INSERT INTO admin_changes (admin, action, target_kind, target_id, before, after)
             VALUES ($1, $2, $3, $4, $5::text::jsonb, $6::text::jsonb)",
            &[
                &admin,
                &action,
                &target.0,
                &target.1,
                &before.map(Value::to_string),
                &after.map(Value::to_string),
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
async fn create_owner_seen_first(
    client: &Transaction<'_>,
    admin: &str,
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
        admin,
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

/// Adds a budget for a named owner and returns it as written. An owner not seen yet is created
/// as if first seen in a request, with the default budgets of its kind; if one of those has the
/// same periods as the new budget, it is given the new budget's limit instead. Otherwise an owner
/// that already has a budget with the same periods is refused with a conflict.
pub async fn create_budget(
    pool: &Pool,
    zone: &Zone,
    admin: &str,
    entry: &BudgetEntry,
) -> Result<Value> {
    let spec =
        parse_entry(entry, zone, true).map_err(|error| StoreError::Invalid(error.to_string()))?;
    let owner = spec.owner_id.clone().unwrap_or_default();
    let mut client = pool.get().await?;
    let transaction = budget_transaction(&mut client).await?;
    let given = create_owner_seen_first(&transaction, admin, spec.owner_kind, &owner, zone).await?;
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
                &transaction,
                admin,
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
            let after = set_limit(&transaction, *id, spec.limit_nanos, zone).await?;
            record_change(
                &transaction,
                admin,
                "budget.change",
                ("budget", &id.to_string()),
                Some(before),
                Some(&after),
            )
            .await?;
            after
        }
    };
    transaction.commit().await?;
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
    pool: &Pool,
    zone: &Zone,
    admin: &str,
    id: i64,
    change: &LimitChange,
) -> Result<(Value, bool)> {
    let limit = parse_new_limit(&change.limit)?;
    let mut client = pool.get().await?;
    let transaction = budget_transaction(&mut client).await?;
    let (before, old_limit, version) = locked_budget(&transaction, id, zone, Lock::Change)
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
    let after = set_limit(&transaction, id, limit, zone).await?;
    record_change(
        &transaction,
        admin,
        "budget.change",
        ("budget", &id.to_string()),
        Some(&before),
        Some(&after),
    )
    .await?;
    transaction.commit().await?;
    Ok((after, true))
}

/// Removes a budget and its spending, at the version the admin read.
pub async fn remove_budget(
    pool: &Pool,
    zone: &Zone,
    admin: &str,
    id: i64,
    version: i64,
) -> Result<()> {
    let mut client = pool.get().await?;
    let transaction = budget_transaction(&mut client).await?;
    let (before, _, current) = locked_budget(&transaction, id, zone, Lock::Remove)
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
        &transaction,
        admin,
        "budget.remove",
        ("budget", &id.to_string()),
        Some(&before),
        None,
    )
    .await?;
    transaction.commit().await?;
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
    pool: &Pool,
    zone: &Zone,
    admin: &str,
    entry: &BudgetEntry,
) -> Result<Value> {
    let spec =
        parse_entry(entry, zone, false).map_err(|error| StoreError::Invalid(error.to_string()))?;
    let (length, anchor) = spec.period.custom_parts();
    let mut client = pool.get().await?;
    let transaction = budget_transaction(&mut client).await?;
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
        &transaction,
        admin,
        "default_budget.create",
        ("default_budget", &after["id"].to_string()),
        None,
        Some(&after),
    )
    .await?;
    transaction.commit().await?;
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
    pool: &Pool,
    zone: &Zone,
    admin: &str,
    id: i64,
    change: &LimitChange,
) -> Result<(Value, bool)> {
    let limit = parse_new_limit(&change.limit)?;
    let mut client = pool.get().await?;
    let transaction = budget_transaction(&mut client).await?;
    let (before, spec, version) = locked_default(&transaction, id, zone)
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
        &transaction,
        admin,
        "default_budget.change",
        ("default_budget", &id.to_string()),
        Some(&before),
        Some(&after),
    )
    .await?;
    transaction.commit().await?;
    Ok((after, true))
}

/// Removes a default budget, at the version the admin read. Budgets already given to records
/// stay.
pub async fn remove_default(
    pool: &Pool,
    zone: &Zone,
    admin: &str,
    id: i64,
    version: i64,
) -> Result<()> {
    let mut client = pool.get().await?;
    let transaction = budget_transaction(&mut client).await?;
    let (before, _, current) = locked_default(&transaction, id, zone)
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
        &transaction,
        admin,
        "default_budget.remove",
        ("default_budget", &id.to_string()),
        Some(&before),
        None,
    )
    .await?;
    transaction.commit().await?;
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
        "blocked"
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
        "blocked"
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
    pool: &Pool,
    admin: &str,
    records: Records,
    id: &str,
    blocked: bool,
) -> Result<bool> {
    let target = records
        .target()
        .ok_or_else(|| StoreError::Invalid("organizations cannot be blocked".to_owned()))?;
    let mut client = pool.get().await?;
    let transaction = client.transaction().await?;
    // The table name is fixed text chosen above, never request input.
    let table = records.table();
    let row = transaction
        .query_opt(
            &format!("SELECT blocked FROM {table} WHERE id = $1 FOR UPDATE"),
            &[&id],
        )
        .await?
        .ok_or(StoreError::NotFound("no record has this id"))?;
    let was: bool = row.try_get(0)?;
    if was == blocked {
        return Ok(false);
    }
    transaction
        .execute(
            &format!("UPDATE {table} SET blocked = $2 WHERE id = $1"),
            &[&id, &blocked],
        )
        .await?;
    record_change(
        &transaction,
        admin,
        &format!("{target}.{}", if blocked { "block" } else { "unblock" }),
        (target, id),
        Some(&json!({"id": id, "blocked": was})),
        Some(&json!({"id": id, "blocked": blocked})),
    )
    .await?;
    transaction.commit().await?;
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
    a.policy_reason, a.roles::text, a.budget_ids, a.tool";

/// A JSON column read as text; null when empty.
fn json_column(row: &tokio_postgres::Row, index: usize) -> Result<Value> {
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
    }))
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

/// Page by the first record of each request. A tool list has one record per tool and
/// no gateway check, so only the first tool counts towards the page size.
fn latest_requests_of(caller: &Caller) -> (String, &str) {
    let (column, id) = match caller {
        Caller::User(id) => ("user_id", id),
        Caller::Team(id) => ("team_id", id),
    };
    let statement = format!(
        "SELECT a.id, a.request_id FROM audit_log a
         WHERE a.{column} = $1 AND a.id < $2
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
/// `before`, newest request first, each request's decisions oldest first.
pub async fn decisions_of_caller(
    pool: &Pool,
    caller: &Caller,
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
            &[&id, &before, &limit],
        )
        .await?;
    rows.iter().map(decision_json).collect()
}

/// A caller's latest requests, newest first. Each model request starts with a gateway
/// check. MCP decisions stand alone. Hiding a model or tool leaves the list status at 200.
pub async fn requests_of_caller(
    pool: &Pool,
    caller: &Caller,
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
            &[&id, &before, &limit],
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

fn review_summary(row: &tokio_postgres::Row) -> Result<Value> {
    Ok(json!({
        "id": row.try_get::<_, i64>(0)?,
        "server": row.try_get::<_, &str>(1)?,
        "tool": row.try_get::<_, &str>(2)?,
        "fingerprint": row.try_get::<_, &str>(3)?,
        "state": row.try_get::<_, &str>(4)?,
    }))
}

pub async fn pending_tools(pool: &Pool, before: i64, limit: i64) -> Result<Vec<Value>> {
    let rows = pool
        .get()
        .await?
        .query(
            "SELECT id, server, tool, fingerprint, state FROM mcp_tool_reviews
             WHERE state = 'pending' AND id < $1 ORDER BY id DESC LIMIT $2",
            &[&before, &limit],
        )
        .await?;
    rows.iter().map(review_summary).collect()
}

pub async fn tool_review(pool: &Pool, id: i64) -> Result<Value> {
    let row = pool
        .get()
        .await?
        .query_opt(
            "SELECT id, server, tool, fingerprint, state, definition, last_approved
             FROM mcp_tool_reviews WHERE id = $1",
            &[&id],
        )
        .await?
        .ok_or(StoreError::NotFound("no current tool review has this id"))?;
    let mut review = review_summary(&row)?;
    review["definition"] = json_column(&row, 5)?;
    review["last_approved"] = json_column(&row, 6)?;
    Ok(review)
}

pub async fn decide_tool(pool: &Pool, admin: &str, id: i64, approve: bool) -> Result<Value> {
    let (action, state) = if approve {
        ("mcp_tool.approve", "approved")
    } else {
        ("mcp_tool.reject", "rejected")
    };
    let mut client = pool.get().await?;
    let transaction = client.transaction().await?;
    let row = transaction
        .query_opt(
            "UPDATE mcp_tool_reviews SET state = $2,
                 last_approved = CASE WHEN $2 = 'approved' THEN definition ELSE last_approved END
             WHERE id = $1 AND state = 'pending'
             RETURNING id, server, tool, fingerprint, state",
            &[&id, &state],
        )
        .await?
        .ok_or(StoreError::Conflict(
            "this review is no longer pending",
            Value::Null,
        ))?;
    let after = review_summary(&row)?;
    let mut before = after.clone();
    before["state"] = json!("pending");
    record_change(
        &transaction,
        admin,
        action,
        ("mcp_tool", &id.to_string()),
        Some(&before),
        Some(&after),
    )
    .await?;
    transaction.commit().await?;
    Ok(after)
}

/// Which change records to show.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeFilter {
    pub admin: Option<String>,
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
                    admin, action, target_kind, target_id, before::text, after::text
             FROM admin_changes
             WHERE ($1::text IS NULL OR admin = $1::text)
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
pub async fn import(pool: &Pool, zone: &Zone, admin: &str, file: &BudgetFile) -> Result<Imported> {
    let (defaults, budgets) = check_file(file)?;
    let mut imported = Imported::default();
    let mut client = pool.get().await?;
    let transaction = budget_transaction(&mut client).await?;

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
            crate::budgets::replace_defaults(&transaction, &defaults).await?;
            let after = default_budgets_in(&transaction, zone).await?;
            record_change(
                &transaction,
                admin,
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
        &transaction,
        budgets
            .iter()
            .filter_map(|spec| Some((spec.owner_kind, spec.owner_id.clone()?))),
    )
    .await?;
    for (kind, owner) in &created {
        let target = owner_target(*kind);
        record_change(
            &transaction,
            admin,
            &format!("{target}.create"),
            (target, owner),
            None,
            Some(&json!({"id": owner, "default_budgets": []})),
        )
        .await?;
    }
    for spec in &budgets {
        let owner = spec.owner_id.as_deref().unwrap_or_default();
        if import_into_existing(&transaction, zone, admin, spec, owner, &mut imported).await? {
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
                    &transaction,
                    admin,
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
                if !import_into_existing(&transaction, zone, admin, spec, owner, &mut imported)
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
    transaction.commit().await?;
    Ok(imported)
}

/// Gives the owner's budget with the same periods as `spec` the file's limit, if there is one,
/// recording the change; says whether there was one.
async fn import_into_existing(
    transaction: &Transaction<'_>,
    zone: &Zone,
    admin: &str,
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
        admin,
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

/// A model group as written in the API: its name, version, and models, sorted.
fn group_json(name: &str, version: i64, models: &[String]) -> Value {
    json!({"name": name, "version": version, "models": models})
}

/// Every model group with its version and models, sorted by name, read in `client`.
async fn read_groups<C: tokio_postgres::GenericClient>(
    client: &C,
) -> Result<BTreeMap<String, (i64, Vec<String>)>> {
    let rows = client
        .query(
            "SELECT g.name, g.version, m.model FROM model_groups g
             LEFT JOIN model_group_models m ON m.group_name = g.name
             ORDER BY g.name",
            &[],
        )
        .await?;
    let mut groups: BTreeMap<String, (i64, Vec<String>)> = BTreeMap::new();
    for row in &rows {
        let entry = groups
            .entry(row.try_get(0)?)
            .or_insert((row.try_get(1)?, Vec::new()));
        if let Some(model) = row.try_get::<_, Option<String>>(2)? {
            entry.1.push(model);
        }
    }
    // Sorted here, not by the database, so the order matches the one requests are compared in
    // whatever the database's collation.
    for (_, models) in groups.values_mut() {
        models.sort();
    }
    Ok(groups)
}

/// Every model group, sorted by name.
pub async fn model_groups(pool: &Pool) -> Result<Vec<Value>> {
    let client = pool.get().await?;
    let groups = read_groups(&**client).await?;
    Ok(groups
        .iter()
        .map(|(name, (version, models))| group_json(name, *version, models))
        .collect())
}

/// A change to one model group: the models it serves from now on, and the version the admin
/// read (left out to create the group).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupChange {
    pub models: Vec<String>,
    pub version: Option<i64>,
    /// The version read of each other group a listed model moves from. A move from a group not
    /// named here, or changed since, is refused, so a stale edit cannot take a model from a group
    /// another admin has just changed.
    #[serde(default)]
    pub from: BTreeMap<String, i64>,
}

/// Sets the models of group `name`, creating it if `change` names no version. A model listed
/// here that another group serves moves to this group in the same transaction, so it is never
/// left without a group, if `change.from` names that group at its current version; that group
/// gets a new version too, and its own change record. Returns the group as it is now, the names of the groups models moved from, and
/// whether anything changed.
pub async fn set_model_group(
    pool: &Pool,
    admin: &str,
    name: &str,
    change: &GroupChange,
) -> Result<(Value, Vec<String>, bool)> {
    let invalid = |error: crate::Error| StoreError::Invalid(error.to_string());
    crate::groups::check_group_name(name, "name").map_err(invalid)?;
    let mut wanted: Vec<String> = change.models.clone();
    for model in &wanted {
        crate::groups::check_model_name(model, "models").map_err(invalid)?;
    }
    wanted.sort();
    if wanted.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(StoreError::Invalid(
            "models: a model is listed twice".to_owned(),
        ));
    }
    let mut client = pool.get().await?;
    let transaction = client.transaction().await?;
    transaction
        .execute(
            "SELECT pg_advisory_xact_lock($1)",
            &[&crate::groups::GROUPS_LOCK],
        )
        .await?;
    let groups = read_groups(&*transaction).await?;
    let current = groups.get(name);
    let before = current.map(|(version, models)| group_json(name, *version, models));
    match (current, change.version) {
        (Some((version, _)), Some(read)) if *version == read => {}
        (Some(_), _) => {
            return Err(StoreError::Conflict(
                "the group has changed since it was read, or exists already; read it again",
                before.unwrap_or(Value::Null),
            ));
        }
        (None, None) => {}
        (None, Some(_)) => return Err(StoreError::NotFound("no model group has this name")),
    }
    // The groups that lose a model to this one.
    let mut losing: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (other, (_, models)) in &groups {
        if other != name {
            for model in models {
                if wanted.binary_search(model).is_ok() {
                    losing
                        .entry(other.as_str())
                        .or_default()
                        .push(model.clone());
                }
            }
        }
    }
    // Every group a listed model is in must be named in `from`, and every group named there must
    // still be at the version read: a group changed since may no longer hold the model, or hold
    // it for a reason the admin did not see.
    for other in losing.keys() {
        let (current, models) = &groups[*other];
        if change.from.get(*other) != Some(current) {
            return Err(StoreError::Conflict(
                "a listed model is in another group: name that group and the version read in \
                 `from`, or read it again if it has changed",
                group_json(other, *current, models),
            ));
        }
    }
    for (other, read) in &change.from {
        match groups.get(other) {
            Some((current, _)) if current == read => {}
            found => {
                return Err(StoreError::Conflict(
                    "a group named in `from` has changed since it was read, or is gone; read \
                     it again",
                    found.map_or(Value::Null, |(current, models)| {
                        group_json(other, *current, models)
                    }),
                ));
            }
        }
    }
    if current.is_some_and(|(_, models)| *models == wanted) {
        return Ok((before.unwrap_or(Value::Null), Vec::new(), false));
    }
    let total: usize = groups
        .iter()
        .filter(|(other, _)| other.as_str() != name)
        .map(|(_, (_, models))| models.len())
        .sum::<usize>()
        - losing.values().map(Vec::len).sum::<usize>()
        + wanted.len();
    if total > crate::config::MAX_MODELS {
        return Err(StoreError::Invalid(format!(
            "at most {} models may be listed in all groups together",
            crate::config::MAX_MODELS
        )));
    }
    let version: i64 = transaction
        .query_one(
            "INSERT INTO model_groups (name) VALUES ($1)
             ON CONFLICT (name) DO UPDATE SET version = nextval('model_group_versions')
             RETURNING version",
            &[&name],
        )
        .await?
        .try_get(0)?;
    for (other, moved) in &losing {
        let (old_version, old_models) = &groups[*other];
        let remaining: Vec<String> = old_models
            .iter()
            .filter(|model| !moved.contains(model))
            .cloned()
            .collect();
        let new_version: i64 = transaction
            .query_one(
                "UPDATE model_groups SET version = nextval('model_group_versions')
                 WHERE name = $1 RETURNING version",
                &[other],
            )
            .await?
            .try_get(0)?;
        record_change(
            &transaction,
            admin,
            "model_group.change",
            ("model_group", other),
            Some(&group_json(other, *old_version, old_models)),
            Some(&group_json(other, new_version, &remaining)),
        )
        .await?;
    }
    transaction
        .execute(
            "DELETE FROM model_group_models WHERE group_name = $1 OR model = ANY($2::text[])",
            &[&name, &wanted],
        )
        .await?;
    let groups_column: Vec<&str> = wanted.iter().map(|_| name).collect();
    transaction
        .execute(
            "INSERT INTO model_group_models (model, group_name)
             SELECT * FROM unnest($1::text[], $2::text[])",
            &[&wanted, &groups_column],
        )
        .await?;
    let after = group_json(name, version, &wanted);
    record_change(
        &transaction,
        admin,
        if before.is_some() {
            "model_group.change"
        } else {
            "model_group.create"
        },
        ("model_group", name),
        before.as_ref(),
        Some(&after),
    )
    .await?;
    transaction.commit().await?;
    Ok((
        after,
        losing.keys().map(|other| (*other).to_owned()).collect(),
        true,
    ))
}

/// Removes model group `name` at the version the admin read; its models are then served by no
/// group, so they are refused.
pub async fn remove_model_group(pool: &Pool, admin: &str, name: &str, version: i64) -> Result<()> {
    let mut client = pool.get().await?;
    let transaction = client.transaction().await?;
    transaction
        .execute(
            "SELECT pg_advisory_xact_lock($1)",
            &[&crate::groups::GROUPS_LOCK],
        )
        .await?;
    let groups = read_groups(&*transaction).await?;
    let (current, models) = groups
        .get(name)
        .ok_or(StoreError::NotFound("no model group has this name"))?;
    let before = group_json(name, *current, models);
    if *current != version {
        return Err(StoreError::Conflict(
            "the group has changed since it was read; read it again",
            before,
        ));
    }
    transaction
        .execute("DELETE FROM model_groups WHERE name = $1", &[&name])
        .await?;
    record_change(
        &transaction,
        admin,
        "model_group.remove",
        ("model_group", name),
        Some(&before),
        None,
    )
    .await?;
    transaction.commit().await?;
    Ok(())
}

/// Every model refused for having no price, with when and for which request it was found, sorted
/// by model.
pub async fn unpriced_models(pool: &Pool) -> Result<Vec<Value>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT DISTINCT ON (model) model,
                    to_char(found_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'),
                    request_id
             FROM unpriced_models ORDER BY model, found_at",
            &[],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(json!({
                "model": row.try_get::<_, String>(0)?,
                "found_at": row.try_get::<_, String>(1)?,
                "request_id": row.try_get::<_, String>(2)?,
            }))
        })
        .collect()
}

/// Lifts the refusal of `model` that the admin read, named by the request it was found for, once
/// agentgateway's configuration gives the model a price: every instance serves it again within
/// about a second. A refusal found again since (for another request) is not lifted: the admin
/// has not seen it. Records the newest audit log record now, so a report still queued from a
/// request checked before the lift cannot refuse the model again (see [`crate::unpriced`]).
pub async fn lift_unpriced(
    pool: &Pool,
    admin: &str,
    model: &str,
    request_id: &str,
) -> Result<Value> {
    let mut client = pool.get().await?;
    let transaction = client.transaction().await?;
    crate::unpriced::lock_models(&transaction, &[model].into_iter().collect())
        .await
        .map_err(StoreError::Database)?;
    let current = transaction
        .query(
            "SELECT to_char(found_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'),
                    request_id
             FROM unpriced_models WHERE model = $1 ORDER BY found_at",
            &[&model],
        )
        .await?;
    let Some(found) = current.first() else {
        return Err(StoreError::NotFound("this model is not refused"));
    };
    if !current
        .iter()
        .any(|row| row.try_get::<_, &str>(1).is_ok_and(|id| id == request_id))
    {
        return Err(StoreError::Conflict(
            "the model's refusal has been found again since it was read; read it again",
            json!({
                "model": model,
                "found_at": found.try_get::<_, String>(0)?,
                "request_id": found.try_get::<_, String>(1)?,
            }),
        ));
    }
    transaction
        .execute("DELETE FROM unpriced_models WHERE model = $1", &[&model])
        .await?;
    let before = json!({
        "model": model,
        "found_at": found.try_get::<_, String>(0)?,
        "request_id": found.try_get::<_, String>(1)?,
    });
    let row = transaction
        .query_one(
            "INSERT INTO unpriced_model_lifts (model, lifted_at, last_audit_id)
             VALUES ($1, now(), COALESCE((SELECT max(id) FROM audit_log), 0))
             ON CONFLICT (model) DO UPDATE
                 SET lifted_at = excluded.lifted_at, last_audit_id = excluded.last_audit_id
             RETURNING to_char(lifted_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')",
            &[&model],
        )
        .await?;
    let after = json!({"model": model, "lifted_at": row.try_get::<_, String>(0)?});
    record_change(
        &transaction,
        admin,
        "unpriced_model.lift",
        ("unpriced_model", model),
        Some(&before),
        Some(&after),
    )
    .await?;
    transaction.commit().await?;
    Ok(after)
}
