//! The system health view and the list of unpriced usage.
//!
//! **System health** shows every companion instance seen in the last day, each as it last wrote
//! itself (see [`crate::health`]): whether it is up, how late the usage reports it charged
//! arrived, its reconciliation of report counts against agentgateway's counters (see
//! [`crate::reconcile`]), and how its background jobs last went. Any instance answers for all of
//! them.
//!
//! **Unpriced usage** lists the usage that could not be priced (see [`crate::pricing`]), newest
//! first, with its reason, route and model, one page at a time. Each page ends with an opaque
//! cursor that gives the next page; rows recorded meanwhile never shift a page.

use axum::extract::{RawQuery, State};
use axum::response::Response;
use deadpool_postgres::Pool;
use serde_json::{Map, Value, json};

use super::registry::is_short_name;
use super::store::{StoreError, json_column, page_size};
use super::{AdminState, failed, number, ok, query};
use crate::health::UP_WITHIN_SECONDS;
use crate::prices::TIME;

type Result<T> = std::result::Result<T, StoreError>;

/// Every instance seen in the last day, oldest first, and when the newest charge was recorded.
pub async fn system_health(pool: &Pool) -> Result<Value> {
    let client = pool.get().await?;
    let rows = client
        .query(
            &format!(
                "SELECT id, host, version,
                        to_char(started_at AT TIME ZONE 'UTC', {TIME}),
                        to_char(seen_at AT TIME ZONE 'UTC', {TIME}),
                        seen_at > now() - make_interval(secs => $1),
                        state::text
                 FROM companion_instances
                 WHERE seen_at > now() - interval '1 day'
                 ORDER BY started_at, id"
            ),
            &[&(UP_WITHIN_SECONDS as f64)],
        )
        .await?;
    let mut instances = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut instance = Map::new();
        instance.insert("id".to_owned(), row.try_get::<_, String>(0)?.into());
        instance.insert("host".to_owned(), row.try_get::<_, String>(1)?.into());
        instance.insert("version".to_owned(), row.try_get::<_, String>(2)?.into());
        instance.insert("started_at".to_owned(), row.try_get::<_, String>(3)?.into());
        instance.insert("seen_at".to_owned(), row.try_get::<_, String>(4)?.into());
        instance.insert("up".to_owned(), row.try_get::<_, bool>(5)?.into());
        // What the instance wrote about itself: its usage reports, reconciliation and jobs.
        let state = json_column(row, 6)?;
        for key in ["usage_reports", "reconciliation", "jobs"] {
            instance.insert(
                key.to_owned(),
                state.get(key).cloned().unwrap_or(Value::Null),
            );
        }
        instances.push(Value::Object(instance));
    }
    let activity = client
        .query_one(
            &format!("SELECT to_char(max(charged_at) AT TIME ZONE 'UTC', {TIME}), (SELECT greatest(0, floor(extract(epoch FROM now() - min(queued_at))))::bigint FROM rollup_queue) FROM charges"),
            &[],
        )
        .await?;
    let last_charged: Option<String> = activity.try_get(0)?;
    let lag: i64 = activity.try_get(1)?;
    drop(client);
    let price_sources: Vec<_> = super::sources::sources(pool)
        .await?
        .into_iter()
        .map(|source| {
            json!({
                "name": source["name"],
                "standing": source["standing"],
                "running": source["running"],
            })
        })
        .collect();
    Ok(json!({
        "price_sources": price_sources,
        "instances": instances,
        "up_within_seconds": UP_WITHIN_SECONDS,
        "last_charged_at": last_charged,
        "rollup_lag_seconds": lag,
    }))
}

pub(super) async fn show_health(State(state): State<AdminState>) -> Response {
    match system_health(&state.pool).await {
        Ok(health) => ok(health),
        Err(error) => failed(error),
    }
}

/// The reasons usage is unpriced.
const REASONS: [&str; 4] = ["no_route", "no_price", "no_rate", "inconsistent_counts"];

/// Which unpriced usage to list, and from where.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct UnpricedFilter {
    pub reason: Option<String>,
    pub model: Option<String>,
    pub route_id: Option<i64>,
    pub usage_kind: Option<String>,
    /// Only rows after this one in the order listed: its time in microseconds since 1970, its
    /// request id and its usage kind.
    pub after: Option<(i64, String, String)>,
    pub limit: i64,
}

/// A cursor as the list writes it: the last row's time, request id and usage kind.
fn cursor_text(micros: i64, request_id: &str, usage_kind: &str) -> String {
    format!("{micros}:{request_id}:{usage_kind}")
}

/// A cursor the list wrote, read back.
fn read_cursor(text: &str) -> Result<(i64, String, String)> {
    let invalid = || StoreError::Invalid("cursor must be a next_cursor this list gave".to_owned());
    let mut parts = text.splitn(3, ':');
    let micros = parts
        .next()
        .and_then(|micros| micros.parse::<i64>().ok())
        .ok_or_else(invalid)?;
    let request_id = parts
        .next()
        .filter(|id| crate::is_request_id(id))
        .ok_or_else(invalid)?;
    let usage_kind = parts
        .next()
        .filter(|kind| is_short_name(kind))
        .ok_or_else(invalid)?;
    Ok((micros, request_id.to_owned(), usage_kind.to_owned()))
}

/// One page of unpriced usage, newest first, and the cursor of the next page, if there may be
/// one.
pub async fn unpriced_usage(
    pool: &Pool,
    filter: &UnpricedFilter,
) -> Result<(Vec<Value>, Option<String>)> {
    let (after_micros, after_request, after_kind) = match &filter.after {
        Some((micros, request, kind)) => {
            (Some(*micros), Some(request.as_str()), Some(kind.as_str()))
        }
        None => (None, None, None),
    };
    let client = pool.get().await?;
    let rows = client
        .query(
            &format!(
                "SELECT u.request_id, to_char(u.recorded_at AT TIME ZONE 'UTC', {TIME}),
                        (extract(epoch FROM u.recorded_at) * 1000000)::bigint,
                        u.model, u.server_label, u.route_id, u.usage_kind, u.quantity::text,
                        u.reason
                 FROM unpriced_usage u
                 WHERE ($1::text IS NULL OR u.reason = $1)
                   AND ($2::text IS NULL OR u.model = $2)
                   AND ($3::bigint IS NULL OR u.route_id = $3)
                   AND ($4::text IS NULL OR u.usage_kind = $4)
                   AND ($5::bigint IS NULL
                        OR (u.recorded_at, u.request_id, u.usage_kind)
                           < (timestamptz 'epoch' + $5::bigint * interval '1 microsecond',
                              $6::text, $7::text))
                 ORDER BY u.recorded_at DESC, u.request_id DESC, u.usage_kind DESC
                 LIMIT ($8::bigint + 1)"
            ),
            &[
                &filter.reason,
                &filter.model,
                &filter.route_id,
                &filter.usage_kind,
                &after_micros,
                &after_request,
                &after_kind,
                &filter.limit,
            ],
        )
        .await?;
    let mut items = Vec::with_capacity(rows.len());
    let mut last = None;
    for row in rows.iter().take(filter.limit as usize) {
        let request_id: String = row.try_get(0)?;
        let usage_kind: String = row.try_get(6)?;
        last = Some(cursor_text(row.try_get(2)?, &request_id, &usage_kind));
        items.push(json!({
            "request_id": request_id,
            "recorded_at": row.try_get::<_, String>(1)?,
            "model": row.try_get::<_, Option<String>>(3)?,
            "server_label": row.try_get::<_, Option<String>>(4)?,
            "route_id": row.try_get::<_, Option<i64>>(5)?,
            "usage_kind": usage_kind,
            "quantity": row.try_get::<_, String>(7)?,
            "reason": row.try_get::<_, String>(8)?,
        }));
    }
    let next = (rows.len() as i64 > filter.limit).then_some(last).flatten();
    Ok((items, next))
}

/// The filter a query string gives.
fn unpriced_filter(raw: Option<String>) -> std::result::Result<UnpricedFilter, Response> {
    let parameters = query(
        raw,
        &[
            "reason",
            "model",
            "route_id",
            "usage_kind",
            "cursor",
            "limit",
        ],
    )?;
    if let Some(reason) = parameters.get("reason")
        && !REASONS.contains(&reason.as_str())
    {
        return Err(failed(StoreError::Invalid(format!(
            "reason must be one of {}",
            REASONS.join(", ")
        ))));
    }
    Ok(UnpricedFilter {
        reason: parameters.get("reason").cloned(),
        model: parameters.get("model").cloned(),
        route_id: number(&parameters, "route_id")?,
        usage_kind: parameters.get("usage_kind").cloned(),
        after: parameters
            .get("cursor")
            .map(|cursor| read_cursor(cursor))
            .transpose()
            .map_err(failed)?,
        limit: page_size(number(&parameters, "limit")?.or(Some(50))).map_err(failed)?,
    })
}

pub(super) async fn list_unpriced(
    State(state): State<AdminState>,
    RawQuery(raw): RawQuery,
) -> Response {
    let filter = match unpriced_filter(raw) {
        Ok(filter) => filter,
        Err(response) => return response,
    };
    match unpriced_usage(&state.pool, &filter).await {
        Ok((items, next)) => ok(json!({"items": items, "next_cursor": next})),
        Err(error) => failed(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_reads_back_what_the_list_wrote() {
        let id = "0123456789abcdef0123456789abcdef";
        let text = cursor_text(1_800_000_000_123_456, id, "input_text");
        assert_eq!(
            read_cursor(&text).expect("readable"),
            (
                1_800_000_000_123_456,
                id.to_owned(),
                "input_text".to_owned()
            )
        );
        for bad in [
            "",
            "x:0123456789abcdef0123456789abcdef:input_text",
            "1:not-an-id:input_text",
            "1:0123456789abcdef0123456789abcdef:Input",
            "1:0123456789abcdef0123456789abcdef",
        ] {
            assert!(read_cursor(bad).is_err(), "{bad:?}");
        }
    }
}
