//! Trusted price sources in the database: recording their settings, claiming a due run so that
//! exactly one instance runs it, applying what a run read, and reading the sources' health and
//! runs through the admin API. The schedule and the listing's mapping are in [`crate::sources`].
//!
//! A run is claimed by moving the source's next due time forward to the end of a lease, in the
//! statement that finds it due, with the run recorded in the same transaction: an instance that
//! finds nothing due does nothing. A run that is not finished when its lease ends is taken over
//! by the next claim, and marked `abandoned`; an instance still holding an abandoned run finds
//! when it finishes that the source has moved on, and applies nothing. Everything a run applies
//! is saved in one transaction with the run's record.

use std::collections::BTreeSet;
use std::time::Duration;

use axum::extract::{RawQuery, State};
use axum::response::Response;
use deadpool_postgres::Pool;
use serde_json::{Value, json};
use tokio_postgres::Transaction;

use super::prices::{Provenance, insert_version, latest_version, version_in};
use super::store::{Actor, StoreError, page_size};
use super::{AdminState, failed, number, ok, query};
use crate::prices::Version;
use crate::sources::{
    Listing, MappedRate, SourceSettings, UNREADABLE_PRICE, map_pricing, normalized,
};

type Result<T> = std::result::Result<T, StoreError>;

/// Times as the API writes them.
const TIME: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'";

/// Records source `name`'s settings. A new source is due at once. A known one keeps when it is
/// due, unless the new interval brings that closer and no run is under way.
pub async fn register(pool: &Pool, name: &str, settings: &SourceSettings) -> Result<()> {
    let client = pool.get().await?;
    let interval = i32::try_from(settings.interval_seconds)
        .map_err(|_| StoreError::Invalid("interval_seconds is too large".to_owned()))?;
    client
        .execute(
            "INSERT INTO price_sources (name, kind, provider, url, interval_seconds, next_run_at)
             VALUES ($1, $2, $3, $4, $5, now())
             ON CONFLICT (name) DO UPDATE
             SET active = true, kind = EXCLUDED.kind, provider = EXCLUDED.provider,
                 url = EXCLUDED.url,
                 interval_seconds = EXCLUDED.interval_seconds,
                 next_run_at = CASE
                     WHEN price_sources.current_run IS NULL
                     THEN LEAST(price_sources.next_run_at,
                                now() + make_interval(secs => EXCLUDED.interval_seconds))
                     ELSE price_sources.next_run_at END",
            &[
                &name,
                &settings.kind.name(),
                &settings.kind.provider(),
                &settings.url,
                &interval,
            ],
        )
        .await?;
    Ok(())
}

/// Marks every source the settings no longer name as inactive, so it is neither run nor shown as
/// healthy, and ends its run under way, if any, as abandoned. Its record and runs are kept.
pub async fn retire_others(pool: &Pool, names: &[String]) -> Result<()> {
    let mut client = pool.get().await?;
    let transaction = client.transaction().await?;
    // The sources are locked first, as a claim and a finishing run lock them before their runs,
    // so a run claimed meanwhile is either seen here or not claimed at all.
    transaction
        .execute(
            "SELECT name FROM price_sources WHERE active AND NOT (name = ANY($1))
             ORDER BY name FOR UPDATE",
            &[&names],
        )
        .await?;
    transaction
        .execute(
            "UPDATE price_source_runs
             SET status = 'abandoned', finished_at = now(),
                 error = 'the source was removed from the settings'
             WHERE status = 'running' AND NOT (source = ANY($1))",
            &[&names],
        )
        .await?;
    transaction
        .execute(
            "UPDATE price_sources SET active = false, current_run = NULL
             WHERE active AND NOT (name = ANY($1))",
            &[&names],
        )
        .await?;
    transaction.commit().await?;
    Ok(())
}

/// A run this instance claimed.
#[derive(Debug)]
pub struct Claimed {
    pub run: i64,
    pub url: String,
}

/// Claims source `name`'s run if it is due, holding it for `lease`; `None` when it is not due or
/// another instance holds it.
pub async fn claim(pool: &Pool, name: &str, lease: Duration) -> Result<Option<Claimed>> {
    let mut client = pool.get().await?;
    let transaction = client.transaction().await?;
    let due = transaction
        .query_opt(
            "SELECT next_run_at, url, current_run FROM price_sources
             WHERE name = $1 AND active AND next_run_at <= now()
             FOR UPDATE SKIP LOCKED",
            &[&name],
        )
        .await?;
    let Some(due) = due else {
        return Ok(None);
    };
    let scheduled_for: std::time::SystemTime = due.try_get(0)?;
    let url: String = due.try_get(1)?;
    let earlier: Option<i64> = due.try_get(2)?;
    // A run still under way when its lease ended is taken over.
    if let Some(earlier) = earlier {
        transaction
            .execute(
                "UPDATE price_source_runs
                 SET status = 'abandoned', finished_at = now(),
                     error = 'the run did not finish within its lease'
                 WHERE id = $1 AND status = 'running'",
                &[&earlier],
            )
            .await?;
    }
    let run: i64 = transaction
        .query_one(
            "INSERT INTO price_source_runs (source, scheduled_for, url) VALUES ($1, $2, $3)
             RETURNING id",
            &[&name, &scheduled_for, &url],
        )
        .await?
        .try_get(0)?;
    transaction
        .execute(
            "UPDATE price_sources
             SET current_run = $2, next_run_at = now() + make_interval(secs => $3)
             WHERE name = $1",
            &[&name, &run, &lease.as_secs_f64()],
        )
        .await?;
    transaction.commit().await?;
    Ok(Some(Claimed { run, url }))
}

/// A provider route a source prices.
struct Route {
    id: i64,
    model: String,
    server_label: String,
    upstream_model: String,
    approved: bool,
}

impl Route {
    fn json(&self) -> Value {
        json!({
            "route_id": self.id,
            "model": self.model,
            "server_label": self.server_label,
            "upstream_model": self.upstream_model,
        })
    }
}

/// Whether `version` has exactly the rates `mapped`.
fn same_rates(version: &Version, mapped: &[MappedRate]) -> bool {
    let held: BTreeSet<(String, String, String)> = version
        .rates
        .iter()
        .map(|rate| {
            (
                rate.kind.clone(),
                rate.condition.to_string(),
                normalized(&rate.rate),
            )
        })
        .collect();
    let read: BTreeSet<(String, String, String)> = mapped
        .iter()
        .map(|rate| {
            (
                rate.kind.to_owned(),
                rate.condition.to_string(),
                rate.rate.clone(),
            )
        })
        .collect();
    held.len() == version.rates.len() && held == read
}

/// What a run did, for its record.
#[derive(Default)]
struct Outcome {
    changed: Vec<Value>,
    unchanged: i32,
    not_mapped: Vec<Value>,
    dropped: Vec<Value>,
}

/// The id of the version of `route` that will be in effect at `effective_at`, when the run's
/// versions take effect: of those effective by then, the latest effective, and of those the one
/// saved last. A version scheduled for later is not compared, so it cannot hide a
/// difference from the listing.
async fn version_compared(
    transaction: &Transaction<'_>,
    route: i64,
    effective_at: &str,
) -> Result<Option<i64>> {
    Ok(transaction
        .query_opt(
            "SELECT id FROM price_versions
             WHERE route_id = $1 AND effective_at <= $2::text::timestamptz
             ORDER BY effective_at DESC, id DESC LIMIT 1",
            &[&route, &effective_at],
        )
        .await?
        .map(|row| row.try_get(0))
        .transpose()?)
}

/// Saves a version for each of source `name`'s routes whose listed prices differ from the
/// version in effect, as done by the source. Returns `Err` with the run's failure, applying
/// nothing, when the listing has an entry for a route whose prices cannot be read: the listing
/// is then malformed, and every route keeps its last price.
async fn apply(
    transaction: &Transaction<'_>,
    name: &str,
    url: &str,
    listing: &Listing,
) -> Result<std::result::Result<Outcome, String>> {
    let actor = Actor::source(name);
    // Every route of the source is locked first, in order, before the prices' revision is
    // raised: an admin saving one of them meanwhile locks its route before the revision too, so
    // neither waits for the other in turn.
    let rows = transaction
        .query(
            "SELECT r.id, r.model, r.server_label, r.upstream_model, m.status = 'approved'
             FROM provider_routes r
             JOIN models m ON m.name = r.model
             JOIN price_sources s ON s.provider = r.upstream_provider
             WHERE s.name = $1
             ORDER BY r.id
             FOR UPDATE OF r",
            &[&name],
        )
        .await?;
    // Every version the run saves takes effect at one time: the two-second lead plus a quarter
    // of a second for each of the source's routes, time enough to save each, so the run commits
    // before they apply. The routes are compared with the versions in effect then, so a later
    // run, whose time is later, sees the versions this one saved.
    let routes = i32::try_from(rows.len()).unwrap_or(i32::MAX);
    let effective_at: String = transaction
        .query_one(
            "SELECT (clock_timestamp() + interval '2 seconds'
                     + $1::int4 * interval '250 milliseconds')::text",
            &[&routes],
        )
        .await?
        .try_get(0)?;
    let mut outcome = Outcome::default();
    let mut changes = Vec::new();
    let mut unreadable = Vec::new();
    for row in rows {
        let route = Route {
            id: row.try_get(0)?,
            model: row.try_get(1)?,
            server_label: row.try_get(2)?,
            upstream_model: row.try_get(3)?,
            approved: row.try_get(4)?,
        };
        let Some(entry) = listing.entries.get(&route.upstream_model) else {
            // A route of a model not yet served is not flagged.
            if route.approved {
                outcome.dropped.push(route.json());
            }
            continue;
        };
        let mapped = match map_pricing(&entry["pricing"]) {
            Ok(mapped) => mapped,
            Err(reason) => {
                if reason == UNREADABLE_PRICE {
                    unreadable.push(format!("{} ({})", route.model, route.upstream_model));
                }
                let mut item = route.json();
                item["reason"] = reason.into();
                outcome.not_mapped.push(item);
                continue;
            }
        };
        if !mapped.not_applied.is_empty() {
            let mut item = route.json();
            item["fields"] = json!(mapped.not_applied);
            outcome.not_mapped.push(item);
        }
        if let Some(compared) = version_compared(transaction, route.id, &effective_at).await?
            && same_rates(&version_in(transaction, compared).await?, &mapped.rates)
        {
            outcome.unchanged += 1;
            continue;
        }
        changes.push((route, entry, mapped));
    }
    if !unreadable.is_empty() {
        return Ok(Err(format!(
            "the listing's prices cannot be read for {} of the source's routes ({}); nothing \
             was applied",
            unreadable.len(),
            unreadable.join(", ")
        )));
    }
    for (route, entry, mapped) in changes {
        let evidence = entry.to_string();
        let digest = crate::sources::sha256_hex(evidence.as_bytes());
        let rates = (
            mapped
                .rates
                .iter()
                .map(|rate| rate.kind.to_owned())
                .collect(),
            mapped
                .rates
                .iter()
                .map(|rate| rate.condition.to_string())
                .collect(),
            mapped.rates.iter().map(|rate| rate.rate.clone()).collect(),
        );
        let saved = insert_version(
            transaction,
            &actor,
            route.id,
            latest_version(transaction, route.id).await?,
            Some(&effective_at),
            &rates,
            &Provenance {
                set_by: name,
                set_by_kind: "source",
                source: (
                    "provider_list".to_owned(),
                    Some(url.to_owned()),
                    Some(listing.read_at.clone()),
                    Some(digest),
                ),
                approval: None,
            },
        )
        .await?;
        let mut item = route.json();
        item["price_version_id"] = saved["id"].clone();
        item["evidence"] = evidence.into();
        outcome.changed.push(item);
    }
    // A run slower than the time it allowed itself must not commit versions that already apply.
    let saved: Vec<i64> = outcome
        .changed
        .iter()
        .filter_map(|item| item["price_version_id"].as_i64())
        .collect();
    let late: bool = transaction
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM price_versions WHERE id = ANY($1)
                            AND effective_at < clock_timestamp() + interval '1 second')",
            &[&saved],
        )
        .await?
        .try_get(0)?;
    if late {
        return Ok(Err(
            "saving the prices took too long for every price to reach each instance before it \
             applies; nothing was applied"
                .to_owned(),
        ));
    }
    Ok(Ok(outcome))
}

/// The summary of a run that another instance took over.
const TAKEN_OVER: &str = "taken over by another instance; nothing applied";

/// Whether source `name`'s run under way is still `run`, locking the source until the
/// transaction ends.
async fn holds(transaction: &Transaction<'_>, name: &str, run: i64) -> Result<bool> {
    let current: Option<i64> = match transaction
        .query_opt(
            "SELECT current_run FROM price_sources WHERE name = $1 FOR UPDATE",
            &[&name],
        )
        .await?
    {
        Some(row) => row.try_get(0)?,
        None => None,
    };
    Ok(current == Some(run))
}

/// Finishes run `run` of source `name` with what it read: applies a listing and records the run
/// as succeeded, or records it as failed with `read`'s error. Nothing is applied if the run was
/// taken over meanwhile. Everything a run applies is saved in one transaction with its record;
/// if that fails, nothing is applied and the run is recorded as failed. Returns a short summary
/// for the log.
pub async fn finish(
    pool: &Pool,
    name: &str,
    run: i64,
    read: std::result::Result<Listing, String>,
) -> Result<String> {
    let error = match read {
        Ok(listing) => match succeed(pool, name, run, &listing).await {
            Ok(Ok(summary)) => return Ok(summary),
            Ok(Err(failure)) => failure,
            Err(error) => {
                tracing::warn!(
                    source = name,
                    run,
                    error = ?error,
                    "a price source's prices could not be saved"
                );
                "the listing was read, but its prices could not be saved".to_owned()
            }
        },
        Err(error) => error,
    };
    let mut client = pool.get().await?;
    let transaction = client.transaction().await?;
    if !holds(&transaction, name, run).await? {
        return Ok(TAKEN_OVER.to_owned());
    }
    failed_run(&transaction, name, run, &error).await?;
    transaction.commit().await?;
    Ok(format!("failed: {error}"))
}

/// Applies `listing` for run `run` of source `name` and records the run as succeeded; `Err`
/// with the run's failure when the listing cannot be applied, with nothing saved.
async fn succeed(
    pool: &Pool,
    name: &str,
    run: i64,
    listing: &Listing,
) -> Result<std::result::Result<String, String>> {
    let mut client = pool.get().await?;
    let transaction = client.transaction().await?;
    if !holds(&transaction, name, run).await? {
        return Ok(Ok(TAKEN_OVER.to_owned()));
    }
    let url: String = transaction
        .query_one("SELECT url FROM price_source_runs WHERE id = $1", &[&run])
        .await?
        .try_get(0)?;
    let outcome = match apply(&transaction, name, &url, listing).await? {
        Ok(outcome) => outcome,
        // Dropping the transaction rolls back everything the run saved.
        Err(failure) => return Ok(Err(failure)),
    };
    let listed = i32::try_from(listing.entries.len()).unwrap_or(i32::MAX);
    transaction
        .execute(
            "UPDATE price_source_runs
             SET status = 'succeeded', finished_at = now(), read_at = $2::text::timestamptz,
                 listing_sha256 = $3, models_listed = $4, changed = $5::text::jsonb,
                 unchanged = $6, not_mapped = $7::text::jsonb, dropped = $8::text::jsonb
             WHERE id = $1",
            &[
                &run,
                &listing.read_at,
                &listing.sha256,
                &listed,
                &Value::from(outcome.changed.clone()).to_string(),
                &outcome.unchanged,
                &Value::from(outcome.not_mapped.clone()).to_string(),
                &Value::from(outcome.dropped.clone()).to_string(),
            ],
        )
        .await?;
    // A run that no longer finds a served route is not a success for the source's health: its
    // last success, and the metric read from it, stay where they were until every served route
    // is listed again.
    transaction
        .execute(
            "UPDATE price_sources s
             SET current_run = NULL,
                 last_success_at = CASE WHEN $3 THEN now() ELSE s.last_success_at END,
                 next_run_at = GREATEST(r.started_at + make_interval(secs => s.interval_seconds),
                                        now())
             FROM price_source_runs r
             WHERE s.name = $1 AND r.id = $2",
            &[&name, &run, &outcome.dropped.is_empty()],
        )
        .await?;
    transaction.commit().await?;
    Ok(Ok(format!(
        "succeeded: {} changed, {} unchanged, {} not fully mapped, {} dropped",
        outcome.changed.len(),
        outcome.unchanged,
        outcome.not_mapped.len(),
        outcome.dropped.len()
    )))
}

/// Records run `run` of source `name` as failed with `error`.
async fn failed_run(
    transaction: &Transaction<'_>,
    name: &str,
    run: i64,
    error: &str,
) -> Result<()> {
    transaction
        .execute(
            "UPDATE price_source_runs SET status = 'failed', finished_at = now(), error = $2
             WHERE id = $1",
            &[&run, &error],
        )
        .await?;
    transaction
        .execute(
            "UPDATE price_sources s
             SET current_run = NULL, last_failure_at = now(), last_error = $3,
                 next_run_at = GREATEST(r.started_at + make_interval(secs => s.interval_seconds),
                                        now())
             FROM price_source_runs r
             WHERE s.name = $1 AND r.id = $2",
            &[&name, &run, &error],
        )
        .await?;
    Ok(())
}

/// Each active source with when it last succeeded, in whole seconds since 1970; zero if it never
/// has.
pub async fn last_successes(pool: &Pool) -> Result<Vec<(String, i64)>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT name, COALESCE(floor(extract(epoch FROM last_success_at))::bigint, 0)
             FROM price_sources WHERE active",
            &[],
        )
        .await?;
    rows.iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect()
}

/// The columns of a run as [`run_json`] reads them.
fn run_columns() -> String {
    format!(
        "id, source, to_char(scheduled_for AT TIME ZONE 'UTC', {TIME}),
         to_char(started_at AT TIME ZONE 'UTC', {TIME}),
         to_char(finished_at AT TIME ZONE 'UTC', {TIME}), status, url,
         to_char(read_at AT TIME ZONE 'UTC', {TIME}), listing_sha256, models_listed,
         changed::text, unchanged, not_mapped::text, dropped::text, error"
    )
}

fn run_json(row: &tokio_postgres::Row) -> Result<Value> {
    let parsed = |index: usize| -> Result<Value> {
        let text: String = row.try_get(index)?;
        Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
    };
    Ok(json!({
        "id": row.try_get::<_, i64>(0)?,
        "source": row.try_get::<_, String>(1)?,
        "scheduled_for": row.try_get::<_, String>(2)?,
        "started_at": row.try_get::<_, String>(3)?,
        "finished_at": row.try_get::<_, Option<String>>(4)?,
        "status": row.try_get::<_, String>(5)?,
        "url": row.try_get::<_, String>(6)?,
        "read_at": row.try_get::<_, Option<String>>(7)?,
        "listing_sha256": row.try_get::<_, Option<String>>(8)?,
        "models_listed": row.try_get::<_, Option<i32>>(9)?,
        "changed": parsed(10)?,
        "unchanged": row.try_get::<_, i32>(11)?,
        "not_mapped": parsed(12)?,
        "dropped": parsed(13)?,
        "error": row.try_get::<_, Option<String>>(14)?,
    }))
}

/// Each source with its settings and health: when it last succeeded and failed, its last
/// finished run, and its standing: `inactive` when the settings no longer name it, `failing`
/// when that run failed, `routes_dropped` when it succeeded but no longer lists a route of an
/// approved model, `not_run_yet`, or `ok`.
pub(super) async fn sources(pool: &Pool) -> Result<Vec<Value>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            &format!(
                "SELECT s.name, s.kind, s.provider, s.url, s.interval_seconds,
                        to_char(s.next_run_at AT TIME ZONE 'UTC', {TIME}),
                        s.current_run IS NOT NULL,
                        to_char(s.last_success_at AT TIME ZONE 'UTC', {TIME}),
                        to_char(s.last_failure_at AT TIME ZONE 'UTC', {TIME}), s.last_error,
                        (SELECT count(*) FROM provider_routes r
                         WHERE r.upstream_provider = s.provider),
                        (SELECT r.id FROM price_source_runs r
                         WHERE r.source = s.name AND r.status IN ('succeeded', 'failed')
                         ORDER BY r.id DESC LIMIT 1),
                        s.active
                 FROM price_sources s ORDER BY s.name"
            ),
            &[],
        )
        .await?;
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let last_run: Option<i64> = row.try_get(11)?;
        let last_run = match last_run {
            Some(id) => run_json(
                &client
                    .query_one(
                        &format!(
                            "SELECT {} FROM price_source_runs WHERE id = $1",
                            run_columns()
                        ),
                        &[&id],
                    )
                    .await?,
            )?,
            None => Value::Null,
        };
        let active: bool = row.try_get(12)?;
        let standing = if !active {
            "inactive"
        } else if last_run.is_null() {
            "not_run_yet"
        } else if last_run["status"] == "failed" {
            "failing"
        } else if last_run["dropped"]
            .as_array()
            .is_some_and(|dropped| !dropped.is_empty())
        {
            "routes_dropped"
        } else {
            "ok"
        };
        items.push(json!({
            "name": row.try_get::<_, String>(0)?,
            "active": active,
            "kind": row.try_get::<_, String>(1)?,
            "provider": row.try_get::<_, String>(2)?,
            "url": row.try_get::<_, String>(3)?,
            "interval_seconds": row.try_get::<_, i32>(4)?,
            "next_run_at": row.try_get::<_, String>(5)?,
            "running": row.try_get::<_, bool>(6)?,
            "last_success_at": row.try_get::<_, Option<String>>(7)?,
            "last_failure_at": row.try_get::<_, Option<String>>(8)?,
            "last_error": row.try_get::<_, Option<String>>(9)?,
            "routes": row.try_get::<_, i64>(10)?,
            "standing": standing,
            "last_run": last_run,
        }));
    }
    Ok(items)
}

pub(super) async fn list_sources(State(state): State<AdminState>) -> Response {
    match sources(&state.pool).await {
        Ok(items) => ok(json!({"items": items})),
        Err(error) => failed(error),
    }
}

pub(super) async fn list_runs(
    State(state): State<AdminState>,
    RawQuery(raw): RawQuery,
) -> Response {
    let parameters = answer!(query(raw, &["source", "before", "limit"]));
    let limit = answer!(page_size(answer!(number(&parameters, "limit"))).map_err(failed));
    let before = answer!(number(&parameters, "before")).unwrap_or(i64::MAX);
    let source = parameters.get("source").map(String::as_str);
    let listed = async {
        let client = state.pool.get().await?;
        let rows = client
            .query(
                &format!(
                    "SELECT {} FROM price_source_runs
                     WHERE id < $1 AND ($2::text IS NULL OR source = $2::text)
                     ORDER BY id DESC LIMIT $3",
                    run_columns()
                ),
                &[&before, &source, &limit],
            )
            .await?;
        rows.iter().map(run_json).collect::<Result<Vec<_>>>()
    };
    match listed.await {
        Ok(items) => {
            let next = (items.len() as i64 == limit)
                .then(|| items.last().map(|item| item["id"].clone()))
                .flatten();
            ok(json!({"items": items, "next_before": next}))
        }
        Err(error) => failed(error),
    }
}
