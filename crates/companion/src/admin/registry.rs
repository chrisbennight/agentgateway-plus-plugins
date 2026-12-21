//! The model registry through the admin API: model groups, models with their approval status,
//! provider routes, and the two lists that show where the registry and agentgateway's
//! configuration have drifted apart.
//!
//! - A model is proposed into an existing group and waits, pending, until an admin approves it;
//!   from then on every instance serves it within about a second, with no change to agentgateway's
//!   configuration as long as its group's route and providers already exist there. Disabling a
//!   model stops it being served the same way.
//! - A provider route says which server label of agentgateway's configuration serves a model, and
//!   by which upstream provider and model name. Routes do not decide what is served.
//! - Models callers asked for that the registry lacks come from the gateway check's refusals, and
//!   server labels with no route for the model they served from the server checks, both of the
//!   last [`DRIFT_DAYS`] days.
//!
//! - A model's reads show each route's price now and the model's completeness warnings (see
//!   [`super::prices`]). A route with prices cannot be removed, since its price history is kept.
//!
//! Every change runs in the transaction the caller opens (see [`super::change`]), records itself
//! in `admin_changes`, and is made only at the version the admin read. A change to which models
//! are served raises the registry's data revision in the same transaction (see
//! [`crate::revisions`]).

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::response::Response;
use deadpool_postgres::Pool;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::Transaction;

use super::store::{Actor, StoreError, json_column, page_size, record_change};
use super::{AdminState, Answer, body, change, error, failed, number, ok, query};
use crate::check::routing::NOT_REGISTERED_REASON;
use crate::config::{MAX_MODELS, is_model_name, is_plain_name};
use crate::groups::Status;
use crate::revisions::{Area, bump};

type Result<T> = std::result::Result<T, StoreError>;

/// How many days back the drift lists look.
pub const DRIFT_DAYS: i32 = 30;

/// The longest group description, in bytes.
const MAX_DESCRIPTION_BYTES: usize = 1_000;

/// The most usage kinds one model may name.
const MAX_USAGE_KINDS: usize = 32;

/// The key of the advisory lock proposals take turns under, so the registry never holds more
/// than [`MAX_MODELS`] models: "agwplus3" in ASCII.
const PROPOSAL_LOCK: i64 = 0x6167_7770_6c75_7333;

/// A short lowercase name, such as a usage kind or an upstream provider: 1 to 64 bytes of
/// lowercase letters, digits, `_` and `-`.
pub(super) fn is_short_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_-".contains(&byte))
}

fn checked_group(name: &str) -> Result<&str> {
    if is_plain_name(name) {
        Ok(name)
    } else {
        Err(StoreError::Invalid(
            "a group name must be 1 to 256 printable ASCII characters without spaces, quotes, \
             or backslashes"
                .to_owned(),
        ))
    }
}

fn checked_model(name: &str) -> Result<&str> {
    if is_model_name(name) {
        Ok(name)
    } else {
        Err(StoreError::Invalid(
            "a model name must be 1 to 256 bytes without control characters, quotes, or \
             backslashes"
                .to_owned(),
        ))
    }
}

/// The usage kinds, sorted and without repeats.
fn checked_kinds(kinds: &[String]) -> Result<Vec<String>> {
    if kinds.len() > MAX_USAGE_KINDS || !kinds.iter().all(|kind| is_short_name(kind)) {
        return Err(StoreError::Invalid(format!(
            "usage_kinds must list at most {MAX_USAGE_KINDS} names of 1 to 64 lowercase letters, \
             digits, underscores, or hyphens"
        )));
    }
    let mut kinds = kinds.to_vec();
    kinds.sort();
    kinds.dedup();
    Ok(kinds)
}

fn checked_description(description: &str) -> Result<&str> {
    if description.len() > MAX_DESCRIPTION_BYTES || description.contains('\0') {
        return Err(StoreError::Invalid(format!(
            "a description must be at most {MAX_DESCRIPTION_BYTES} bytes without NUL characters"
        )));
    }
    Ok(description)
}

// Groups.

/// The columns of a group as [`group_json`] reads them.
const GROUP_COLUMNS: &str = "name, description, version";

fn group_json(row: &tokio_postgres::Row) -> Result<Value> {
    Ok(json!({
        "name": row.try_get::<_, String>(0)?,
        "description": row.try_get::<_, String>(1)?,
        "version": row.try_get::<_, i64>(2)?,
    }))
}

/// Every group, sorted by name.
pub async fn groups(pool: &Pool) -> Result<Vec<Value>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            &format!("SELECT {GROUP_COLUMNS} FROM model_groups ORDER BY name"),
            &[],
        )
        .await?;
    rows.iter().map(group_json).collect()
}

/// A group, locked for the rest of the transaction: for an update to change or remove it, or
/// shared, so it cannot be removed while a model joins it.
async fn locked_group(
    transaction: &Transaction<'_>,
    name: &str,
    for_update: bool,
) -> Result<Option<Value>> {
    let lock = if for_update { "UPDATE" } else { "SHARE" };
    let row = transaction
        .query_opt(
            &format!("SELECT {GROUP_COLUMNS} FROM model_groups WHERE name = $1 FOR {lock}"),
            &[&name],
        )
        .await?;
    row.as_ref().map(group_json).transpose()
}

/// A new group.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewGroup {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

/// Adds a group.
pub async fn create_group(
    transaction: &Transaction<'_>,
    actor: &Actor,
    group: &NewGroup,
) -> Result<Value> {
    let name = checked_group(&group.name)?;
    let description = checked_description(&group.description)?;
    let row = transaction
        .query_opt(
            &format!(
                "INSERT INTO model_groups (name, description) VALUES ($1, $2)
                 ON CONFLICT (name) DO NOTHING RETURNING {GROUP_COLUMNS}"
            ),
            &[&name, &description],
        )
        .await?;
    let Some(row) = row else {
        let current = locked_group(transaction, name, false).await?;
        return Err(StoreError::Conflict(
            "a group with this name exists",
            current.unwrap_or(Value::Null),
        ));
    };
    let after = group_json(&row)?;
    record_change(
        transaction,
        actor,
        "model_group.create",
        ("model_group", name),
        None,
        Some(&after),
    )
    .await?;
    Ok(after)
}

/// A change to a group's description, at the version read.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupChange {
    pub version: i64,
    pub description: String,
}

/// Changes a group's description. Returns the group as it is now, and whether anything changed.
pub async fn change_group(
    transaction: &Transaction<'_>,
    actor: &Actor,
    name: &str,
    change: &GroupChange,
) -> Result<(Value, bool)> {
    let description = checked_description(&change.description)?;
    let before = locked_group(transaction, name, true)
        .await?
        .ok_or(StoreError::NotFound("no group has this name"))?;
    if before["version"] != change.version {
        return Err(StoreError::Conflict(
            "the group has changed since it was read; read it again",
            before,
        ));
    }
    if before["description"] == description {
        return Ok((before, false));
    }
    let row = transaction
        .query_one(
            &format!(
                "UPDATE model_groups SET description = $2, version = version + 1
                 WHERE name = $1 RETURNING {GROUP_COLUMNS}"
            ),
            &[&name, &description],
        )
        .await?;
    let after = group_json(&row)?;
    record_change(
        transaction,
        actor,
        "model_group.change",
        ("model_group", name),
        Some(&before),
        Some(&after),
    )
    .await?;
    Ok((after, true))
}

/// Removes a group that serves no model, at the version read.
pub async fn remove_group(
    transaction: &Transaction<'_>,
    actor: &Actor,
    name: &str,
    version: i64,
) -> Result<()> {
    let before = locked_group(transaction, name, true)
        .await?
        .ok_or(StoreError::NotFound("no group has this name"))?;
    if before["version"] != version {
        return Err(StoreError::Conflict(
            "the group has changed since it was read; read it again",
            before,
        ));
    }
    let used = transaction
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM models WHERE group_name = $1)",
            &[&name],
        )
        .await?
        .try_get::<_, bool>(0)?;
    if used {
        return Err(StoreError::Conflict(
            "the group still has models; move or leave them first",
            before,
        ));
    }
    transaction
        .execute("DELETE FROM model_groups WHERE name = $1", &[&name])
        .await?;
    record_change(
        transaction,
        actor,
        "model_group.remove",
        ("model_group", name),
        Some(&before),
        None,
    )
    .await?;
    Ok(())
}

// Models.

/// The columns of a model as [`model_json`] reads them, with its routes, from `models m`.
const MODEL_COLUMNS: &str = "m.name, m.group_name, m.status, m.usage_kinds, m.proposed_by,
    m.version,
    COALESCE((SELECT json_agg(json_build_object(
                  'id', r.id, 'server_label', r.server_label,
                  'upstream_provider', r.upstream_provider, 'upstream_model', r.upstream_model,
                  'version', r.version) ORDER BY r.server_label)
              FROM provider_routes r WHERE r.model = m.name), '[]')::text";

fn model_json(row: &tokio_postgres::Row) -> Result<Value> {
    Ok(json!({
        "name": row.try_get::<_, String>(0)?,
        "group": row.try_get::<_, String>(1)?,
        "status": row.try_get::<_, String>(2)?,
        "usage_kinds": row.try_get::<_, Vec<String>>(3)?,
        "proposed_by": row.try_get::<_, String>(4)?,
        "version": row.try_get::<_, i64>(5)?,
        "routes": json_column(row, 6)?,
    }))
}

/// Models sorted by name, after `after`, with `status` if given.
pub async fn models(
    pool: &Pool,
    status: Option<Status>,
    after: Option<&str>,
    limit: i64,
) -> Result<Vec<Value>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            &format!(
                "SELECT {MODEL_COLUMNS} FROM models m
                 WHERE ($1::text IS NULL OR m.status = $1::text)
                   AND ($2::text IS NULL OR m.name > $2::text)
                 ORDER BY m.name LIMIT $3"
            ),
            &[&status.map(Status::name), &after, &limit],
        )
        .await?;
    rows.iter().map(model_json).collect()
}

/// One model.
pub async fn model(pool: &Pool, name: &str) -> Result<Value> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            &format!("SELECT {MODEL_COLUMNS} FROM models m WHERE m.name = $1"),
            &[&name],
        )
        .await?
        .ok_or(StoreError::NotFound("no model has this name"))?;
    model_json(&row)
}

/// A model, locked for an update for the rest of the transaction.
async fn locked_model(transaction: &Transaction<'_>, name: &str) -> Result<Option<Value>> {
    // The lock is taken first and the model read after it, by a separate statement: a statement
    // that waits for the lock would otherwise read the routes as they were before the change it
    // waited for.
    let locked = transaction
        .query_opt("SELECT 1 FROM models WHERE name = $1 FOR UPDATE", &[&name])
        .await?;
    if locked.is_none() {
        return Ok(None);
    }
    model_in(transaction, name).await.map(Some)
}

/// A model as it is now, within the transaction.
async fn model_in(transaction: &Transaction<'_>, name: &str) -> Result<Value> {
    let row = transaction
        .query_one(
            &format!("SELECT {MODEL_COLUMNS} FROM models m WHERE m.name = $1"),
            &[&name],
        )
        .await?;
    model_json(&row)
}

/// A proposed model.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewModel {
    pub name: String,
    pub group: String,
    #[serde(default)]
    pub usage_kinds: Vec<String>,
}

/// Inserts a model pending approval into an existing group, unless one of its name exists.
/// Returns the model, or `None` if one of its name exists.
async fn insert_pending(
    transaction: &Transaction<'_>,
    actor: &Actor,
    name: &str,
    group: &str,
    kinds: &[String],
) -> Result<Option<Value>> {
    let inserted = transaction
        .query_opt(
            "INSERT INTO models (name, group_name, status, usage_kinds, proposed_by)
             VALUES ($1, $2, 'pending', $3, $4)
             ON CONFLICT (name) DO NOTHING RETURNING name",
            &[&name, &group, &kinds, &actor.id],
        )
        .await?;
    if inserted.is_none() {
        return Ok(None);
    }
    let after = model_in(transaction, name).await?;
    record_change(
        transaction,
        actor,
        "model.propose",
        ("model", name),
        None,
        Some(&after),
    )
    .await?;
    bump(transaction, Area::Registry).await?;
    Ok(Some(after))
}

/// Proposes a model in an existing group. It is not served until an admin approves it.
pub async fn propose_model(
    transaction: &Transaction<'_>,
    actor: &Actor,
    model: &NewModel,
) -> Result<Value> {
    let name = checked_model(&model.name)?;
    let group = checked_group(&model.group)?;
    let kinds = checked_kinds(&model.usage_kinds)?;
    transaction
        .execute("SELECT pg_advisory_xact_lock($1)", &[&PROPOSAL_LOCK])
        .await?;
    if locked_group(transaction, group, false).await?.is_none() {
        return Err(StoreError::Invalid(
            "the group does not exist; add it first".to_owned(),
        ));
    }
    // Disabled models do not count, so disabling models makes room for new proposals.
    let count = transaction
        .query_one(
            "SELECT count(*) FROM models WHERE status <> 'disabled'",
            &[],
        )
        .await?
        .try_get::<_, i64>(0)?;
    if count >= MAX_MODELS as i64 {
        return Err(StoreError::Conflict(
            "the registry holds as many pending and approved models as it may (1000); disable \
             some first",
            Value::Null,
        ));
    }
    match insert_pending(transaction, actor, name, group, &kinds).await? {
        Some(after) => Ok(after),
        None => Err(StoreError::Conflict(
            "a model with this name exists",
            model_in(transaction, name).await?,
        )),
    }
}

/// A change to a model's group or usage kinds, at the version read.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelChange {
    pub version: i64,
    pub group: Option<String>,
    pub usage_kinds: Option<Vec<String>>,
}

/// Changes a model's group or usage kinds. Returns the model as it is now, and whether anything
/// changed.
pub async fn change_model(
    transaction: &Transaction<'_>,
    actor: &Actor,
    name: &str,
    change: &ModelChange,
) -> Result<(Value, bool)> {
    let group = change.group.as_deref().map(checked_group).transpose()?;
    let kinds = change
        .usage_kinds
        .as_deref()
        .map(checked_kinds)
        .transpose()?;
    let before = locked_model(transaction, name)
        .await?
        .ok_or(StoreError::NotFound("no model has this name"))?;
    if before["version"] != change.version {
        return Err(StoreError::Conflict(
            "the model has changed since it was read; read it again",
            before,
        ));
    }
    let group = group.filter(|group| before["group"] != *group);
    let kinds = kinds.filter(|kinds| before["usage_kinds"] != json!(kinds));
    if group.is_none() && kinds.is_none() {
        return Ok((before, false));
    }
    if let Some(group) = group
        && locked_group(transaction, group, false).await?.is_none()
    {
        return Err(StoreError::Invalid(
            "the group does not exist; add it first".to_owned(),
        ));
    }
    transaction
        .execute(
            "UPDATE models SET group_name = COALESCE($2, group_name),
                               usage_kinds = COALESCE($3, usage_kinds),
                               version = version + 1
             WHERE name = $1",
            &[&name, &group, &kinds],
        )
        .await?;
    let after = model_in(transaction, name).await?;
    record_change(
        transaction,
        actor,
        "model.change",
        ("model", name),
        Some(&before),
        Some(&after),
    )
    .await?;
    if group.is_some() {
        bump(transaction, Area::Registry).await?;
    }
    Ok((after, true))
}

/// Approves a model, so it is served, or disables it, at the version read. Returns the model as
/// it is now, and whether anything changed.
pub async fn set_status(
    transaction: &Transaction<'_>,
    actor: &Actor,
    name: &str,
    version: i64,
    approve: bool,
) -> Result<(Value, bool)> {
    let (status, action) = if approve {
        (Status::Approved, "model.approve")
    } else {
        (Status::Disabled, "model.disable")
    };
    let before = locked_model(transaction, name)
        .await?
        .ok_or(StoreError::NotFound("no model has this name"))?;
    if before["version"] != version {
        return Err(StoreError::Conflict(
            "the model has changed since it was read; read it again",
            before,
        ));
    }
    if before["status"] == status.name() {
        return Ok((before, false));
    }
    // No approval may take the served models past the policy service's limit, whether the model
    // was pending or disabled; the lock keeps two approvals from both passing the count.
    if approve {
        transaction
            .execute("SELECT pg_advisory_xact_lock($1)", &[&PROPOSAL_LOCK])
            .await?;
        let count = transaction
            .query_one("SELECT count(*) FROM models WHERE status = 'approved'", &[])
            .await?
            .try_get::<_, i64>(0)?;
        if count >= MAX_MODELS as i64 {
            return Err(StoreError::Conflict(
                "the registry serves as many models as it may (1000); disable some first",
                before,
            ));
        }
    }
    transaction
        .execute(
            "UPDATE models SET status = $2, version = version + 1 WHERE name = $1",
            &[&name, &status.name()],
        )
        .await?;
    let after = model_in(transaction, name).await?;
    record_change(
        transaction,
        actor,
        action,
        ("model", name),
        Some(&before),
        Some(&after),
    )
    .await?;
    bump(transaction, Area::Registry).await?;
    Ok((after, true))
}

/// Imports one of the settings file's groups and its models, each pending approval, leaving a
/// group or model already in the registry as it is (see [`crate::groups::seed`]).
pub async fn seed_group(
    transaction: &Transaction<'_>,
    actor: &Actor,
    group: &str,
    models: &[String],
) -> std::result::Result<(), crate::Error> {
    let created = transaction
        .query_opt(
            &format!(
                "INSERT INTO model_groups (name) VALUES ($1)
                 ON CONFLICT (name) DO NOTHING RETURNING {GROUP_COLUMNS}"
            ),
            &[&group],
        )
        .await?;
    let seeded = async {
        if let Some(row) = created {
            let after = group_json(&row)?;
            record_change(
                transaction,
                actor,
                "model_group.create",
                ("model_group", group),
                None,
                Some(&after),
            )
            .await?;
        }
        for model in models {
            insert_pending(transaction, actor, model, group, &[]).await?;
        }
        Ok::<_, StoreError>(())
    };
    seeded.await.map_err(|error| match error {
        StoreError::Database(cause) => cause,
        other => format!("could not import the settings' model groups: {other:?}").into(),
    })
}

// Provider routes.

/// A new provider route of a model.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewRoute {
    pub server_label: String,
    pub upstream_provider: String,
    /// The model's name at the upstream provider; the model's own name when left out.
    pub upstream_model: Option<String>,
}

fn route_json(row: &tokio_postgres::Row) -> Result<Value> {
    Ok(json!({
        "id": row.try_get::<_, i64>(0)?,
        "model": row.try_get::<_, String>(1)?,
        "server_label": row.try_get::<_, String>(2)?,
        "upstream_provider": row.try_get::<_, String>(3)?,
        "upstream_model": row.try_get::<_, String>(4)?,
        "version": row.try_get::<_, i64>(5)?,
    }))
}

/// The columns of a route as [`route_json`] reads them.
const ROUTE_COLUMNS: &str = "id, model, server_label, upstream_provider, upstream_model, version";

/// Adds a provider route to a model.
pub async fn add_route(
    transaction: &Transaction<'_>,
    actor: &Actor,
    model: &str,
    route: &NewRoute,
) -> Result<Value> {
    if !is_model_name(&route.server_label) {
        return Err(StoreError::Invalid(
            "a server label must be 1 to 256 bytes without control characters, quotes, or \
             backslashes"
                .to_owned(),
        ));
    }
    if !is_short_name(&route.upstream_provider) {
        return Err(StoreError::Invalid(
            "upstream_provider must be 1 to 64 lowercase letters, digits, underscores, or \
             hyphens, such as openai or custom"
                .to_owned(),
        ));
    }
    let upstream_model = checked_model(route.upstream_model.as_deref().unwrap_or(model))?;
    // The model is locked so it cannot be removed meanwhile.
    if locked_model(transaction, model).await?.is_none() {
        return Err(StoreError::NotFound("no model has this name"));
    }
    let row = transaction
        .query_opt(
            &format!(
                "INSERT INTO provider_routes (model, server_label, upstream_provider,
                                              upstream_model)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (model, server_label) DO NOTHING RETURNING {ROUTE_COLUMNS}"
            ),
            &[
                &model,
                &route.server_label,
                &route.upstream_provider,
                &upstream_model,
            ],
        )
        .await?;
    let Some(row) = row else {
        let current = transaction
            .query_one(
                &format!(
                    "SELECT {ROUTE_COLUMNS} FROM provider_routes
                     WHERE model = $1 AND server_label = $2"
                ),
                &[&model, &route.server_label],
            )
            .await?;
        return Err(StoreError::Conflict(
            "this model already has a route with this server label",
            route_json(&current)?,
        ));
    };
    let after = route_json(&row)?;
    record_change(
        transaction,
        actor,
        "provider_route.create",
        ("provider_route", &after["id"].to_string()),
        None,
        Some(&after),
    )
    .await?;
    Ok(after)
}

/// Removes a provider route, at the version read.
pub async fn remove_route(
    transaction: &Transaction<'_>,
    actor: &Actor,
    id: i64,
    version: i64,
) -> Result<()> {
    let row = transaction
        .query_opt(
            // The route's model is locked too, as other changes to the model lock it, so a
            // change that reads the model's routes twice sees the same routes both times.
            "SELECT r.id, r.model, r.server_label, r.upstream_provider, r.upstream_model,
                    r.version
             FROM provider_routes r JOIN models m ON m.name = r.model
             WHERE r.id = $1 FOR UPDATE",
            &[&id],
        )
        .await?
        .ok_or(StoreError::NotFound("no provider route has this id"))?;
    let before = route_json(&row)?;
    if before["version"] != version {
        return Err(StoreError::Conflict(
            "the provider route has changed since it was read; read it again",
            before,
        ));
    }
    // Price versions are kept, and each names its route, so a priced route stays.
    let priced = transaction
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM price_versions WHERE route_id = $1)",
            &[&id],
        )
        .await?
        .try_get::<_, bool>(0)?;
    if priced {
        return Err(StoreError::Conflict(
            "the provider route has prices, whose history is kept, so it cannot be removed",
            before,
        ));
    }
    // An unpriced route has no approved proposal, so its proposals only ever proposed a price
    // for it and go with it; the change history still records them.
    transaction
        .execute("DELETE FROM price_proposals WHERE route_id = $1", &[&id])
        .await?;
    transaction
        .execute("DELETE FROM provider_routes WHERE id = $1", &[&id])
        .await?;
    record_change(
        transaction,
        actor,
        "provider_route.remove",
        ("provider_route", &id.to_string()),
        Some(&before),
        None,
    )
    .await?;
    Ok(())
}

// Drift between the registry and agentgateway's configuration.

/// Time as the API writes it.
const TIME: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'";

/// Models callers asked for in the last [`DRIFT_DAYS`] days that the registry still lacks, most
/// recently asked for first, each with how often and when last. The names are what callers
/// sent: untrusted text.
pub async fn unregistered_models(pool: &Pool, limit: i64) -> Result<Vec<Value>> {
    let client = pool.get().await?;
    // The reason is written into the statement, not passed as a parameter, so the database can
    // see that the partial index on these refusals applies.
    let rows = client
        .query(
            &format!(
                "SELECT model, count(*),
                        to_char(max(recorded_at) AT TIME ZONE 'UTC', {TIME})
                 FROM audit_log a
                 WHERE point = 'gateway' AND NOT allowed AND reason = '{NOT_REGISTERED_REASON}'
                   AND recorded_at > now() - make_interval(days => $1)
                   AND model IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM models m WHERE m.name = a.model)
                 GROUP BY model
                 ORDER BY max(recorded_at) DESC, model
                 LIMIT $2"
            ),
            &[&DRIFT_DAYS, &limit],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(json!({
                "model": row.try_get::<_, String>(0)?,
                "requests": row.try_get::<_, i64>(1)?,
                "last_seen": row.try_get::<_, String>(2)?,
            }))
        })
        .collect()
}

/// Server labels seen at a server check, allowed or refused, in the last [`DRIFT_DAYS`] days for a model they have
/// no provider route for, most recently seen first. Each distinct label and model is found by
/// stepping through the partial index on server checks, so the work grows with the number of
/// labels and models, not of requests.
pub async fn unrouted_labels(pool: &Pool, limit: i64) -> Result<Vec<Value>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            &format!(
                "WITH RECURSIVE seen AS (
                     (SELECT server_label, model FROM audit_log
                      WHERE point = 'server'
                        AND server_label IS NOT NULL AND model IS NOT NULL
                      ORDER BY server_label, model LIMIT 1)
                     UNION ALL
                     SELECT next.server_label, next.model FROM seen
                     CROSS JOIN LATERAL (
                         SELECT server_label, model FROM audit_log
                         WHERE point = 'server'
                           AND server_label IS NOT NULL AND model IS NOT NULL
                           AND (server_label, model) > (seen.server_label, seen.model)
                         ORDER BY server_label, model LIMIT 1
                     ) next
                 )
                 SELECT seen.server_label, seen.model,
                        to_char(last.at AT TIME ZONE 'UTC', {TIME})
                 FROM seen
                 CROSS JOIN LATERAL (
                     SELECT max(recorded_at) AS at FROM audit_log
                     WHERE point = 'server'
                       AND server_label = seen.server_label AND model = seen.model
                 ) last
                 WHERE last.at > now() - make_interval(days => $1)
                   AND NOT EXISTS (
                       SELECT 1 FROM provider_routes r
                       WHERE r.model = seen.model AND r.server_label = seen.server_label
                   )
                 ORDER BY last.at DESC, seen.server_label, seen.model
                 LIMIT $2"
            ),
            &[&DRIFT_DAYS, &limit],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(json!({
                "server_label": row.try_get::<_, String>(0)?,
                "model": row.try_get::<_, String>(1)?,
                "last_seen": row.try_get::<_, String>(2)?,
            }))
        })
        .collect()
}

// Handlers.

/// A `version` the admin read, required in a request body.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Version {
    pub version: i64,
}

/// The `version` query parameter a removal needs.
fn version_query(raw: Option<String>, what: &str) -> std::result::Result<i64, Response> {
    let parameters = query(raw, &["version"])?;
    number(&parameters, "version")?.ok_or_else(|| {
        error(
            StatusCode::BAD_REQUEST,
            "invalid",
            &format!("version is needed: the version of the {what} as read"),
        )
    })
}

pub(super) async fn list_groups(State(state): State<AdminState>) -> Response {
    match groups(&state.pool).await {
        Ok(items) => ok(json!({"items": items})),
        Err(error) => failed(error),
    }
}

pub(super) async fn create_group_handler(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    bytes: Bytes,
) -> Response {
    let group: NewGroup = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        Ok(Answer::with(
            StatusCode::CREATED,
            create_group(transaction, &actor, &group).await?,
        ))
    })
    .await
}

pub(super) async fn change_group_handler(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(name): Path<String>,
    bytes: Bytes,
) -> Response {
    let group: GroupChange = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        let (mut written, changed) = change_group(transaction, &actor, &name, &group).await?;
        written["changed"] = changed.into();
        Ok(Answer::ok(written))
    })
    .await
}

pub(super) async fn remove_group_handler(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(name): Path<String>,
    RawQuery(raw): RawQuery,
) -> Response {
    let version = answer!(version_query(raw, "group"));
    change(&state, &actor, async |transaction| {
        remove_group(transaction, &actor, &name, version).await?;
        Ok(Answer::no_content())
    })
    .await
}

pub(super) async fn list_models(
    State(state): State<AdminState>,
    RawQuery(raw): RawQuery,
) -> Response {
    let parameters = answer!(query(raw, &["status", "after", "limit"]));
    let status = match parameters.get("status") {
        None => None,
        Some(text) => match Status::parse(text) {
            Some(status) => Some(status),
            None => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "invalid",
                    "status must be pending, approved, or disabled",
                );
            }
        },
    };
    let limit = answer!(page_size(answer!(number(&parameters, "limit"))).map_err(failed));
    let after = parameters.get("after").map(String::as_str);
    match models(&state.pool, status, after, limit).await {
        Ok(mut items) => {
            let catalog = state.prices.current();
            let now = crate::prices::micros(std::time::SystemTime::now());
            for item in &mut items {
                super::prices::add_prices(&catalog, item, now);
            }
            let next = (items.len() as i64 == limit)
                .then(|| items.last().map(|item| item["name"].clone()))
                .flatten();
            ok(json!({"items": items, "next_after": next}))
        }
        Err(error) => failed(error),
    }
}

pub(super) async fn show_model(
    State(state): State<AdminState>,
    Path(name): Path<String>,
) -> Response {
    match model(&state.pool, &name).await {
        Ok(mut value) => {
            let now = crate::prices::micros(std::time::SystemTime::now());
            super::prices::add_prices(&state.prices.current(), &mut value, now);
            ok(value)
        }
        Err(error) => failed(error),
    }
}

pub(super) async fn propose_model_handler(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    bytes: Bytes,
) -> Response {
    let model: NewModel = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        Ok(Answer::with(
            StatusCode::CREATED,
            propose_model(transaction, &actor, &model).await?,
        ))
    })
    .await
}

pub(super) async fn change_model_handler(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(name): Path<String>,
    bytes: Bytes,
) -> Response {
    let model: ModelChange = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        let (mut written, changed) = change_model(transaction, &actor, &name, &model).await?;
        written["changed"] = changed.into();
        Ok(Answer::ok(written))
    })
    .await
}

async fn set_status_handler(
    state: &AdminState,
    actor: &Actor,
    name: &str,
    bytes: &Bytes,
    approve: bool,
) -> Response {
    let version: Version = answer!(body(bytes));
    change(state, actor, async |transaction| {
        let (mut written, changed) =
            set_status(transaction, actor, name, version.version, approve).await?;
        written["changed"] = changed.into();
        Ok(Answer::ok(written))
    })
    .await
}

pub(super) async fn approve_model(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(name): Path<String>,
    bytes: Bytes,
) -> Response {
    set_status_handler(&state, &actor, &name, &bytes, true).await
}

pub(super) async fn disable_model(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(name): Path<String>,
    bytes: Bytes,
) -> Response {
    set_status_handler(&state, &actor, &name, &bytes, false).await
}

pub(super) async fn add_route_handler(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(name): Path<String>,
    bytes: Bytes,
) -> Response {
    let route: NewRoute = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        Ok(Answer::with(
            StatusCode::CREATED,
            add_route(transaction, &actor, &name, &route).await?,
        ))
    })
    .await
}

pub(super) async fn remove_route_handler(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Response {
    let Ok(id) = id.parse::<i64>() else {
        return error(
            StatusCode::NOT_FOUND,
            "not_found",
            "no provider route has this id",
        );
    };
    let version = answer!(version_query(raw, "provider route"));
    change(&state, &actor, async |transaction| {
        remove_route(transaction, &actor, id, version).await?;
        Ok(Answer::no_content())
    })
    .await
}

/// The `limit` of a drift list.
fn drift_limit(raw: Option<String>) -> std::result::Result<i64, Response> {
    let parameters = query(raw, &["limit"])?;
    page_size(number(&parameters, "limit")?).map_err(failed)
}

pub(super) async fn list_unregistered(
    State(state): State<AdminState>,
    RawQuery(raw): RawQuery,
) -> Response {
    let limit = answer!(drift_limit(raw));
    match unregistered_models(&state.pool, limit).await {
        Ok(items) => ok(json!({"items": items, "days": DRIFT_DAYS})),
        Err(error) => failed(error),
    }
}

pub(super) async fn list_unrouted(
    State(state): State<AdminState>,
    RawQuery(raw): RawQuery,
) -> Response {
    let limit = answer!(drift_limit(raw));
    match unrouted_labels(&state.pool, limit).await {
        Ok(items) => ok(json!({"items": items, "days": DRIFT_DAYS})),
        Err(error) => failed(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_kinds_are_short_lowercase_names_sorted_without_repeats() {
        let kinds = |list: &[&str]| {
            checked_kinds(
                &list
                    .iter()
                    .map(|kind| (*kind).to_owned())
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(
            kinds(&["output", "input_text", "output"]).expect("valid"),
            ["input_text", "output"]
        );
        assert!(kinds(&[]).expect("valid").is_empty());
        for bad in ["", "Input", "input text", "a\0"] {
            assert!(kinds(&[bad]).is_err(), "{bad:?}");
        }
        assert!(kinds(&["a"; MAX_USAGE_KINDS + 1]).is_err());
    }

    #[test]
    fn upstream_providers_are_short_lowercase_names() {
        for good in [
            "openai",
            "anthropic",
            "openrouter",
            "custom",
            "azure-openai",
        ] {
            assert!(is_short_name(good), "{good}");
        }
        for bad in ["", "OpenAI", "open ai", &"a".repeat(65)] {
            assert!(!is_short_name(bad), "{bad:?}");
        }
    }
}
