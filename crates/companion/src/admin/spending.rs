//! Spending reports: totals by user, team, organization, model, provider route and model group
//! over time, read from the roll-ups (see [`crate::rollups`]); the requests behind a figure,
//! read from the charges kept for the detail window; and the CSV export of each report, from
//! the same query as the report itself, so the file and the screen hold the same totals.
//!
//! Every report applies the caller's scope (see [`super::operations::Scope`]): a team lead's
//! report holds only its teams, and naming another team is refused with 403. The "my" reports
//! hold only the signed-in person's own usage.
//!
//! Periods are those of the roll-ups: hours, days, weeks starting on Monday, and calendar
//! months, in the budgets' time zone. Partial periods use finer totals while retained. Amounts are exact: whole nano-dollars, also written as dollars with every digit,
//! and usage quantities as exact decimal text.

use std::collections::{BTreeMap, BTreeSet};

use axum::extract::{RawQuery, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64ct::Encoding;
use serde_json::{Map, Value, json};
use tokio_postgres::types::ToSql;

use super::auth::Admin;
use super::operations::Scope;
use super::store::{self, StoreError};
use super::{AdminState, error, failed, now, number, ok, query};
use crate::money::format_dollars;
use crate::period::{Period, Zone};

const MICROS: i64 = 1_000_000;

/// The most rows one CSV export holds; a larger report is refused, to be narrowed.
pub const MAX_EXPORT_ROWS: usize = 100_000;

/// What a report can be grouped by and filtered on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Dimension {
    User,
    Team,
    Organization,
    Model,
    Route,
    Group,
}

impl Dimension {
    const ALL: [Self; 6] = [
        Self::User,
        Self::Team,
        Self::Organization,
        Self::Model,
        Self::Route,
        Self::Group,
    ];

    /// The name a request and an answer use.
    fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Team => "team",
            Self::Organization => "organization",
            Self::Model => "model",
            Self::Route => "route",
            Self::Group => "group",
        }
    }

    fn named(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|dimension| dimension.name() == name)
    }

    /// The column of `spend_rollups` and `charges` that holds it: fixed text, never from a
    /// request.
    fn column(self) -> &'static str {
        match self {
            Self::User => "user_id",
            Self::Team => "team_id",
            Self::Organization => "org_id",
            Self::Model => "model",
            Self::Route => "route_id",
            Self::Group => "model_group",
        }
    }

    /// The column with empty values replaced by a value no real one takes (ids are never empty
    /// and routes are numbered from 1), so rows can be ordered and paged by it.
    fn ordered(self) -> String {
        match self {
            Self::Route => format!("coalesce({}, 0)", self.column()),
            _ => format!("coalesce({}, '')", self.column()),
        }
    }
}

/// A filter value: text, or a provider route's number.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Filter {
    Text(String),
    Route(i64),
    Missing,
}

impl Filter {
    fn parameter(&self) -> Box<dyn ToSql + Sync + Send> {
        match self {
            Self::Text(text) => Box::new(text.clone()),
            Self::Route(id) => Box::new(*id),
            Self::Missing => unreachable!("IS NULL takes no parameter"),
        }
    }
}

/// The filters of a report or a list of requests, by dimension.
type Filters = BTreeMap<Dimension, Filter>;

/// A spending report, as a request asks for it.
#[derive(Clone, Debug)]
struct Report {
    parts: Vec<Part>,
    level: &'static str,
    by: Vec<Dimension>,
    filters: Filters,
    /// The teams the caller may read, when not every team.
    teams: Option<Vec<String>>,
    /// Half-open report bounds in microseconds since 1970.
    from: i64,
    to: i64,
    usage: bool,
}

/// The query parameters a spending report takes.
const REPORT_PARAMETERS: [&str; 11] = [
    "period",
    "by",
    "from",
    "to",
    "usage",
    "user",
    "team",
    "organization",
    "model",
    "route",
    "group",
];

/// A time parameter in RFC 3339 with an offset, in microseconds since 1970.
fn time_parameter(
    parameters: &std::collections::HashMap<String, String>,
    name: &str,
) -> Result<Option<i64>, Response> {
    parameters
        .get(name)
        .map(|text| {
            super::prices::checked_time(text, name)
                .map(|time| time.as_microsecond())
                .map_err(failed)
        })
        .transpose()
}

fn invalid(message: &str) -> Response {
    error(StatusCode::BAD_REQUEST, "invalid", message)
}

/// The refusal of a report naming a team outside the caller's scope (TL-4: a refusal, not empty
/// data).
fn outside_scope() -> Response {
    error(
        StatusCode::FORBIDDEN,
        "forbidden",
        "This names a team outside the teams your roles let you read.",
    )
}

/// The filters of `parameters`, each a user, team, organization, model, route or group. With a
/// team scope, a team filter must be one of its teams, and without one the report holds only
/// those teams.
fn filters(
    parameters: &std::collections::HashMap<String, String>,
    scope: &Scope,
) -> Result<(Filters, Option<Vec<String>>), Response> {
    let mut filters = BTreeMap::new();
    for dimension in Dimension::ALL {
        let Some(value) = parameters.get(dimension.name()) else {
            continue;
        };
        let filter = match dimension {
            Dimension::Route => Filter::Route(
                value
                    .parse()
                    .map_err(|_| invalid("route must be a provider route's number"))?,
            ),
            _ => Filter::Text(store::checked_id(value).map_err(failed)?.to_owned()),
        };
        filters.insert(dimension, filter);
    }
    let teams = match scope {
        Scope::All => None,
        Scope::Teams(teams) => match filters.get(&Dimension::Team) {
            Some(Filter::Text(team)) if scope.covers(team) => None,
            Some(_) => return Err(outside_scope()),
            None => Some(teams.iter().cloned().collect()),
        },
    };
    Ok((filters, teams))
}

/// The report `parameters` ask for, within `scope`, at `now` in `zone`.
fn report(
    parameters: &std::collections::HashMap<String, String>,
    scope: &Scope,
    zone: &Zone,
    now: i64,
) -> Result<Report, Response> {
    let level = match parameters.get("period").map(String::as_str) {
        None | Some("day") => "day",
        Some("hour") => "hour",
        Some("week") => "week",
        Some("month") => "month",
        Some(_) => return Err(invalid("period must be hour, day, week or month")),
    };
    let mut by = Vec::new();
    if let Some(list) = parameters.get("by").filter(|list| !list.is_empty()) {
        for name in list.split(',') {
            let dimension = Dimension::named(name).ok_or_else(|| {
                invalid("by lists user, team, organization, model, route or group, comma-separated")
            })?;
            if by.contains(&dimension) {
                return Err(invalid("by names a dimension twice"));
            }
            by.push(dimension);
        }
    }
    let usage = match parameters.get("usage").map(String::as_str) {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => return Err(invalid("usage must be true or false")),
    };
    let (filters, teams) = filters(parameters, scope)?;
    let from = match time_parameter(parameters, "from")? {
        Some(from) => from,
        None => {
            Period::Month
                .start(now, zone)
                .map_err(|cause| failed(StoreError::Database(cause)))?
                * MICROS
        }
    };
    let to = time_parameter(parameters, "to")?.unwrap_or((now + 1) * MICROS);
    if from >= to {
        return Err(invalid("from must be before to"));
    }
    Ok(Report {
        parts: Vec::new(),
        level,
        by,
        filters,
        teams,
        from,
        to,
        usage,
    })
}

/// An interval read at one retained level. A boundary piece contributes to
/// the same output bucket as the rest of the requested period.
#[derive(Clone, Debug)]
struct Part {
    level: Option<Period>,
    from: i64,
    to: i64,
    bucket: Option<i64>,
}

fn planned_report(
    parameters: &std::collections::HashMap<String, String>,
    scope: &Scope,
    state: &AdminState,
) -> Result<Report, Response> {
    let time = now();
    let mut report = report(parameters, scope, &state.zone, time)?;
    let level = Period::from_parts(report.level, None, None).expect("a report level");
    // Do not count late arrivals from buckets already outside the requested
    // level's retention. Report the actual lower bound when the request starts earlier.
    let zone = &state.zone;
    let keep = state.retention;
    let oldest = match level {
        Period::Hour => Ok(time - i64::from(keep.detail_days) * 86400),
        Period::Day => zone.months_ago(time, keep.daily_months),
        Period::Week => zone.months_ago(time, keep.weekly_months),
        Period::Month => zone.months_ago(time, keep.monthly_months),
        Period::Custom { .. } => unreachable!("only calendar periods are reported"),
    }
    .and_then(|start| level.start(start, zone))
    .map_err(|cause| failed(StoreError::Database(cause)))?;
    report.from = report.from.max(oldest * MICROS);
    if report.from >= report.to {
        return Err(invalid(&format!(
            "No {} totals are retained before {}. Choose a later date or a coarser period.",
            level.name(),
            zone.show(oldest)
        )));
    }
    let range = Part {
        level: Some(level),
        from: report.from,
        to: report.to,
        bucket: None,
    };
    range.split(&mut report.parts, state, time)?;
    Ok(report)
}

impl Part {
    /// Use complete periods in the middle and split only incomplete edges.
    /// The current period is already complete up to the present instant.
    fn split(
        mut self,
        parts: &mut Vec<Self>,
        state: &AdminState,
        time: i64,
    ) -> Result<(), Response> {
        let zone = &state.zone;
        let unavailable = |cause| failed(StoreError::Database(cause));
        let Some(level) = self.level else {
            parts.push(self);
            return Ok(());
        };
        let detail_start = time - i64::from(state.retention.detail_days) * 86400;
        let (child, oldest) = match level {
            Period::Week | Period::Month => (
                Some(Period::Day),
                Period::Day
                    .start(
                        zone.months_ago(time, state.retention.daily_months)
                            .map_err(unavailable)?,
                        zone,
                    )
                    .map_err(unavailable)?,
            ),
            // Retention keeps the whole boundary hour, but only the unexpired requests within it.
            Period::Day => (
                Some(Period::Hour),
                Period::Hour
                    .start(detail_start, zone)
                    .map_err(unavailable)?,
            ),
            Period::Hour => (None, detail_start),
            Period::Custom { .. } => unreachable!("only calendar periods are reported"),
        };
        let start = level
            .start(self.from.div_euclid(MICROS), zone)
            .map_err(unavailable)?;
        let align = |name: &str| {
            invalid(&format!(
                "Cannot split this historical {} because finer totals have expired. Align {name} to the start of a {} in {}.",
                level.name(),
                level.name(),
                zone.name()
            ))
        };
        if self.from > start * MICROS {
            if self.from < oldest * MICROS {
                return Err(align("from"));
            }
            let end = (level.end(start, zone).map_err(unavailable)? * MICROS).min(self.to);
            Self {
                level: child,
                from: self.from,
                to: end,
                bucket: self.bucket.or(Some(start)),
            }
            .split(parts, state, time)?;
            self.from = end;
            if self.from == self.to {
                return Ok(());
            }
        }
        if self.to <= time * MICROS {
            let last = level
                .start(self.to.div_euclid(MICROS), zone)
                .map_err(unavailable)?;
            if self.to > last * MICROS && last * MICROS >= self.from {
                if last < oldest {
                    return Err(align("to"));
                }
                Self {
                    level: child,
                    from: last * MICROS,
                    to: self.to,
                    bucket: self.bucket.or(Some(last)),
                }
                .split(parts, state, time)?;
                self.to = last * MICROS;
            }
        }
        if self.from < self.to {
            parts.push(self)
        }
        Ok(())
    }
}

/// The statement of `report` and its parameters: one row per period and combination of its
/// dimensions, in order, after the row `after` names (period start, then the ordered value of
/// each dimension), at most `limit` rows. Every name in the statement is fixed text; every value
/// is a parameter.
fn rows_statement(
    report: &Report,
    after: Option<&[Value]>,
    limit: i64,
) -> (String, Vec<Box<dyn ToSql + Sync + Send>>) {
    let mut parameters = Vec::new();
    let source = report_source(report, &mut parameters);
    let grouped: Vec<String> = report
        .by
        .iter()
        .map(|dimension| dimension.column().to_owned())
        .collect();
    let ordered: Vec<String> = std::iter::once("period_start".to_owned())
        .chain(report.by.iter().map(|dimension| dimension.ordered()))
        .collect();
    let mut statement = format!(
        "SELECT floor(extract(epoch FROM period_start))::bigint{columns},
                sum(cost_nanos)::bigint, sum(requests)::bigint{usage}
         FROM {source}
         GROUP BY period_start{group}",
        columns = grouped
            .iter()
            .map(|column| format!(", {column}"))
            .collect::<String>(),
        usage = usage_columns(report),
        group = grouped
            .iter()
            .map(|column| format!(", {column}"))
            .collect::<String>(),
    );
    if let Some(after) = after {
        let mut placeholders = Vec::new();
        for (index, value) in after.iter().enumerate() {
            parameters.push(match (index, value) {
                (0, value) => Box::new(value.as_i64().unwrap_or(i64::MIN)),
                (_, Value::String(text)) => Box::new(text.clone()),
                (_, value) => Box::new(value.as_i64().unwrap_or(0)),
            });
            let placeholder = format!("${}", parameters.len());
            placeholders.push(if index == 0 {
                format!("to_timestamp({placeholder}::bigint)")
            } else {
                placeholder
            });
        }
        statement.push_str(&format!(
            " HAVING ({}) > ({})",
            ordered.join(", "),
            placeholders.join(", ")
        ));
    }
    parameters.push(Box::new(limit));
    statement.push_str(&format!(
        " ORDER BY {} LIMIT ${}",
        ordered.join(", "),
        parameters.len()
    ));
    (statement, parameters)
}

/// Combine the non-overlapping ranges before grouping and paging.
fn report_source(report: &Report, parameters: &mut Vec<Box<dyn ToSql + Sync + Send>>) -> String {
    let default = [Part {
        level: Period::from_parts(report.level, None, None),
        from: report.from,
        to: report.to,
        bucket: None,
    }];
    let parts = if report.parts.is_empty() {
        &default[..]
    } else {
        &report.parts
    };
    let mut queries = Vec::new();
    for part in parts {
        let n = parameters.len();
        let Some(level) = part.level else {
            // A roll-up cannot distinguish requests in an incomplete hour.
            // Read only the two possible edges and exclude unprocessed charges.
            parameters.push(Box::new(
                part.bucket.expect("a partial hour belongs to one period"),
            ));
            parameters.push(Box::new(part.from));
            parameters.push(Box::new(part.to));
            queries.push(format!(
                "SELECT to_timestamp(${}::bigint) AS period_start, c.user_id,c.team_id,c.org_id,
                        c.model,c.route_id,c.model_group,c.cost_nanos,1::bigint AS requests,
                        coalesce((SELECT jsonb_object_agg(i.part,i.quantity) FROM charge_items i
                                  WHERE i.request_id=c.request_id), '{{}}') AS priced,
                        coalesce((SELECT jsonb_object_agg(u.usage_kind,u.quantity) FROM unpriced_usage u
                                  WHERE u.request_id=c.request_id), '{{}}') AS unpriced
                 FROM charges c WHERE c.started_at >= timestamptz 'epoch' + ${}::bigint * interval '1 microsecond'
                   AND c.started_at < timestamptz 'epoch' + ${}::bigint * interval '1 microsecond'
                   AND NOT EXISTS (SELECT FROM rollup_queue q WHERE q.request_id=c.request_id)",
                n+1,n+2,n+3));
            continue;
        };
        parameters.push(Box::new(level.name().to_owned()));
        parameters.push(Box::new(part.from));
        parameters.push(Box::new(part.to));
        let period = if let Some(bucket) = part.bucket {
            parameters.push(Box::new(bucket));
            format!("to_timestamp(${}::bigint)", parameters.len())
        } else {
            "period_start".to_owned()
        };
        queries.push(format!("SELECT {period} AS period_start,user_id,team_id,org_id,model,route_id,model_group,cost_nanos,requests,priced,unpriced
            FROM spend_rollups WHERE level = ${} AND period_start >= timestamptz 'epoch' + ${}::bigint * interval '1 microsecond'
                AND period_start < timestamptz 'epoch' + ${}::bigint * interval '1 microsecond'",n+1,n+2,n+3));
    }
    let mut conditions = Vec::new();
    for (dimension, filter) in &report.filters {
        parameters.push(filter.parameter());
        conditions.push(format!("{} = ${}", dimension.column(), parameters.len()));
    }
    if let Some(teams) = &report.teams {
        parameters.push(Box::new(teams.clone()));
        conditions.push(format!("team_id = ANY(${}::text[])", parameters.len()));
    }
    let mut source = format!("({}) AS report_rows", queries.join(" UNION ALL "));
    if !conditions.is_empty() {
        source.push_str(" WHERE ");
        source.push_str(&conditions.join(" AND "));
    }
    source
}

/// The statement of `report`'s totals over every row it holds.
fn totals_statement(report: &Report) -> (String, Vec<Box<dyn ToSql + Sync + Send>>) {
    let mut parameters = Vec::new();
    let source = report_source(report, &mut parameters);
    let statement = format!(
        "SELECT coalesce(sum(cost_nanos), 0)::bigint, coalesce(sum(requests), 0)::bigint{usage}
         FROM {source}",
        usage = usage_columns(report),
    );
    (statement, parameters)
}

/// The columns of a report's priced and unpriced quantities, if it has usage: each the sum of
/// the rows' quantities as JSON text whose quantities are strings, so no digit is lost on the
/// way to the answer.
fn usage_columns(report: &Report) -> String {
    if !report.usage {
        return String::new();
    }
    ["priced", "unpriced"]
        .map(|column| {
            format!(
                ", (SELECT coalesce(jsonb_object_agg(kind, quantity), '{{}}')::text
                    FROM (SELECT kind, sum(amount::numeric)::text AS quantity
                          FROM unnest(array_agg({column})) AS entries(parts)
                          CROSS JOIN LATERAL jsonb_each_text(parts) AS items(kind, amount)
                          GROUP BY kind) AS sums)"
            )
        })
        .concat()
}

/// A row of a report, as read.
struct Row {
    period_start: i64,
    values: Vec<Value>,
    cost_nanos: i64,
    requests: i64,
    priced: Option<Map<String, Value>>,
    unpriced: Option<Map<String, Value>>,
}

fn quantities(text: Option<String>) -> Result<Option<Map<String, Value>>, StoreError> {
    text.map(|text| {
        serde_json::from_str(&text)
            .map_err(|_| StoreError::Database("a roll-up's quantities are unreadable".into()))
    })
    .transpose()
}

/// Runs `report`'s rows statement.
async fn read_rows(
    client: &tokio_postgres::Client,
    report: &Report,
    after: Option<&[Value]>,
    limit: i64,
) -> Result<Vec<Row>, StoreError> {
    let (statement, parameters) = rows_statement(report, after, limit);
    let parameters: Vec<&(dyn ToSql + Sync)> = parameters
        .iter()
        .map(|parameter| parameter.as_ref() as &(dyn ToSql + Sync))
        .collect();
    let rows = client.query(&statement, &parameters).await?;
    rows.iter()
        .map(|row| {
            let mut values = Vec::with_capacity(report.by.len());
            for (index, dimension) in report.by.iter().enumerate() {
                values.push(match dimension {
                    Dimension::Route => json!(row.try_get::<_, Option<i64>>(index + 1)?),
                    _ => json!(row.try_get::<_, Option<String>>(index + 1)?),
                });
            }
            let next = report.by.len() + 1;
            Ok(Row {
                period_start: row.try_get(0)?,
                values,
                cost_nanos: row.try_get(next)?,
                requests: row.try_get(next + 1)?,
                priced: quantities(if report.usage {
                    row.try_get(next + 2)?
                } else {
                    None
                })?,
                unpriced: quantities(if report.usage {
                    row.try_get(next + 3)?
                } else {
                    None
                })?,
            })
        })
        .collect()
}

/// Dollars with every digit, without the dollar sign, such as `0.000001234`.
fn dollars(nanos: i64) -> String {
    format_dollars(nanos).replacen('$', "", 1)
}

fn row_json(report: &Report, row: &Row, zone: &Zone) -> Value {
    let mut item = json!({"period_start": zone.show(row.period_start)});
    // Calendar boundaries belong to the deployment's time zone. The browser
    // cannot assume that a day is 24 hours, even within a single report.
    let level = Period::from_parts(report.level, None, None).expect("a report level");
    if let Ok(end) = level.end(row.period_start, zone) {
        item["period_end"] = zone.show(end).into();
    }
    for (dimension, value) in report.by.iter().zip(&row.values) {
        item[dimension.name()] = value.clone();
    }
    item["cost"] = json!(dollars(row.cost_nanos));
    item["cost_nanos"] = json!(row.cost_nanos);
    item["requests"] = json!(row.requests);
    if let (Some(priced), Some(unpriced)) = (&row.priced, &row.unpriced) {
        item["priced"] = Value::Object(priced.clone());
        item["unpriced"] = Value::Object(unpriced.clone());
    }
    item
}

/// The cursor of the row after `row`: its period start, then the ordered value of each
/// dimension, as base64url of JSON.
fn cursor(row: &Row, report: &Report) -> String {
    let mut key = vec![json!(row.period_start)];
    for (dimension, value) in report.by.iter().zip(&row.values) {
        key.push(match (dimension, value) {
            (Dimension::Route, Value::Null) => json!(0),
            (_, Value::Null) => json!(""),
            (_, value) => value.clone(),
        });
    }
    base64ct::Base64UrlUnpadded::encode_string(Value::Array(key).to_string().as_bytes())
}

/// The key a cursor holds, checked against `report`'s dimensions.
fn decoded_cursor(text: &str, report: &Report) -> Result<Vec<Value>, Response> {
    let wrong = || invalid("after must be a next_after value of the same report");
    let bytes = base64ct::Base64UrlUnpadded::decode_vec(text).map_err(|_| wrong())?;
    let Ok(Value::Array(key)) = serde_json::from_slice::<Value>(&bytes) else {
        return Err(wrong());
    };
    if key.len() != report.by.len() + 1 || !key[0].is_i64() {
        return Err(wrong());
    }
    for (dimension, value) in report.by.iter().zip(&key[1..]) {
        let fits = match dimension {
            Dimension::Route => value.is_i64(),
            _ => value.is_string(),
        };
        if !fits {
            return Err(wrong());
        }
    }
    Ok(key)
}

/// Answers a spending report for `scope`, with `forced` filters added (the signed-in person for
/// the "my" reports).
async fn answer_report(
    state: &AdminState,
    raw: Option<String>,
    scope: &Scope,
    me: Option<&str>,
) -> Response {
    let mut allowed: Vec<&str> = REPORT_PARAMETERS.to_vec();
    allowed.extend(["after", "limit"]);
    if me.is_some() {
        allowed.retain(|name| !matches!(*name, "user" | "team" | "organization"));
    }
    let parameters = match query(raw, &allowed) {
        Ok(parameters) => parameters,
        Err(response) => return response,
    };
    if let Err(response) =
        super::check_user(state, scope, parameters.get("user").map(String::as_str)).await
    {
        return response;
    }
    let mut report = match planned_report(&parameters, scope, state) {
        Ok(report) => report,
        Err(response) => return response,
    };
    if let Some(me) = me {
        report
            .filters
            .insert(Dimension::User, Filter::Text(me.to_owned()));
    }
    let limit = match number(&parameters, "limit")
        .and_then(|limit| store::page_size(limit).map_err(failed))
    {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    let after = match parameters.get("after") {
        Some(text) => match decoded_cursor(text, &report) {
            Ok(key) => Some(key),
            Err(response) => return response,
        },
        None => None,
    };
    // One snapshot keeps the totals consistent with the page during a roll-up.
    let (rows, totals) = match async {
        let mut client = state.pool.get().await?;
        let transaction = client
            .build_transaction()
            .read_only(true)
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .start()
            .await?;
        let rows = read_rows(transaction.client(), &report, after.as_deref(), limit).await?;
        let totals = totals(transaction.client(), &report).await?;
        transaction.commit().await?;
        Ok::<_, StoreError>((rows, totals))
    }
    .await
    {
        Ok(found) => found,
        Err(cause) => return failed(cause),
    };
    let next = (rows.len() as i64 == limit)
        .then(|| rows.last().map(|row| cursor(row, &report)))
        .flatten();
    ok(json!({
        "period": report.level,
        "from": if report.from % MICROS == 0 { state.zone.show(report.from / MICROS) } else { parameters["from"].clone() },
        "to": parameters.get("to").cloned().unwrap_or_else(|| state.zone.show(report.to / MICROS)),
        "time_zone": state.zone.name(),
        "detail_from": state.zone.show(super::now() - i64::from(state.retention.detail_days) * 86400),
        "by": report.by.iter().map(|dimension| dimension.name()).collect::<Vec<_>>(),
        "items": rows.iter().map(|row| row_json(&report, row, &state.zone)).collect::<Vec<_>>(),
        "totals": totals,
        "next_after": next,
    }))
}

async fn totals(client: &tokio_postgres::Client, report: &Report) -> Result<Value, StoreError> {
    let (statement, parameters) = totals_statement(report);
    let parameters: Vec<&(dyn ToSql + Sync)> = parameters
        .iter()
        .map(|parameter| parameter.as_ref() as &(dyn ToSql + Sync))
        .collect();
    let row = client.query_one(&statement, &parameters).await?;
    let cost: i64 = row.try_get(0)?;
    let mut totals = json!({
        "cost": dollars(cost),
        "cost_nanos": cost,
        "requests": row.try_get::<_, i64>(1)?,
    });
    if report.usage {
        totals["priced"] = Value::Object(quantities(row.try_get(2)?)?.unwrap_or_default());
        totals["unpriced"] = Value::Object(quantities(row.try_get(3)?)?.unwrap_or_default());
    }
    Ok(totals)
}

/// A CSV field: quoted when it holds a comma, a quote or a line break; text that a spreadsheet
/// would read as a formula (starting with `=`, `+`, `-`, `@`, a tab or a carriage return) is
/// prefixed with an apostrophe, so opening the file runs nothing.
fn csv_field(text: &str) -> String {
    let text = if text.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{text}")
    } else {
        text.to_owned()
    };
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text
    }
}

/// What the team column of an export says of a team, or of none. Spending without a team is
/// labelled "Personal", which is no team's id. So that the label never merges with a team that an
/// identity provider or an admin calls that, such a team is written with " (team)" added, and so is
/// one already ending in it, so no two teams are written the same. The dashboard writes teams the
/// same way.
fn team_label(team: Option<&str>) -> String {
    let Some(team) = team else {
        return "Personal".to_owned();
    };
    let mut base = team.to_ascii_lowercase();
    while let Some(shorter) = base.strip_suffix(" (team)") {
        base.truncate(shorter.len());
    }
    if base == "personal" {
        format!("{team} (team)")
    } else {
        team.to_owned()
    }
}

/// `rows` of `report` as CSV: a header, then one line per row, with each usage kind's priced and
/// unpriced quantities in columns of their own when the report has usage. The team column names
/// teams as [`team_label`] does.
fn csv(report: &Report, rows: &[Row], zone: &Zone) -> String {
    let kinds: BTreeSet<&String> = rows
        .iter()
        .flat_map(|row| row.priced.iter().chain(row.unpriced.iter()))
        .flat_map(Map::keys)
        .collect();
    let mut header: Vec<String> = vec!["period_start".to_owned()];
    header.extend(
        report
            .by
            .iter()
            .map(|dimension| dimension.name().to_owned()),
    );
    header.extend([
        "cost".to_owned(),
        "cost_nanos".to_owned(),
        "requests".to_owned(),
    ]);
    for kind in &kinds {
        header.push(format!("priced_{kind}"));
    }
    for kind in &kinds {
        header.push(format!("unpriced_{kind}"));
    }
    let mut out = header
        .iter()
        .map(|name| csv_field(name))
        .collect::<Vec<_>>()
        .join(",");
    out.push_str("\r\n");
    for row in rows {
        let mut fields = vec![zone.show(row.period_start)];
        for (dimension, value) in report.by.iter().zip(&row.values) {
            fields.push(match value {
                _ if *dimension == Dimension::Team => team_label(value.as_str()),
                Value::Null => String::new(),
                Value::String(text) => text.clone(),
                other => other.to_string(),
            });
        }
        fields.extend([
            dollars(row.cost_nanos),
            row.cost_nanos.to_string(),
            row.requests.to_string(),
        ]);
        for quantities in [&row.priced, &row.unpriced] {
            for kind in &kinds {
                fields.push(
                    quantities
                        .as_ref()
                        .and_then(|quantities| quantities.get(*kind))
                        .and_then(Value::as_str)
                        .unwrap_or("0")
                        .to_owned(),
                );
            }
        }
        out.push_str(
            &fields
                .iter()
                .map(|field| csv_field(field))
                .collect::<Vec<_>>()
                .join(","),
        );
        out.push_str("\r\n");
    }
    out
}

/// Answers a report's CSV export: every row of the report, in its order.
async fn answer_export(
    state: &AdminState,
    raw: Option<String>,
    scope: &Scope,
    me: Option<&str>,
) -> Response {
    let mut allowed: Vec<&str> = REPORT_PARAMETERS.to_vec();
    allowed.extend(["after", "limit"]);
    if me.is_some() {
        allowed.retain(|name| !matches!(*name, "user" | "team" | "organization"));
    }
    let parameters = match query(raw, &allowed) {
        Ok(parameters) => parameters,
        Err(response) => return response,
    };
    if let Err(response) =
        super::check_user(state, scope, parameters.get("user").map(String::as_str)).await
    {
        return response;
    }
    let mut report = match planned_report(&parameters, scope, state) {
        Ok(report) => report,
        Err(response) => return response,
    };
    if let Some(me) = me {
        report
            .filters
            .insert(Dimension::User, Filter::Text(me.to_owned()));
    }
    let after = match parameters
        .get("after")
        .map(|text| decoded_cursor(text, &report))
        .transpose()
    {
        Ok(key) => key,
        Err(response) => return response,
    };
    let limit = match number(&parameters, "limit") {
        Ok(Some(n)) => match store::page_size(Some(n)) {
            Ok(size) => size,
            Err(cause) => return failed(cause),
        },
        Ok(None) => MAX_EXPORT_ROWS as i64 + 1,
        Err(response) => return response,
    };
    let rows = match async {
        let client = state.pool.get().await?;
        read_rows(&client, &report, after.as_deref(), limit).await
    }
    .await
    {
        Ok(rows) => rows,
        Err(cause) => return failed(cause),
    };
    if rows.len() > MAX_EXPORT_ROWS {
        return failed(StoreError::TooLarge(format!(
            "the report has more than {MAX_EXPORT_ROWS} rows; use the report pages with limit and \
             after"
        )));
    }
    (
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"spending.csv\"",
            ),
        ],
        csv(&report, &rows, &state.zone),
    )
        .into_response()
}

/// `GET /spending`: totals by period and the dimensions asked for, within the caller's scope.
pub async fn spending(
    State(state): State<AdminState>,
    axum::Extension(scope): axum::Extension<Scope>,
    RawQuery(raw): RawQuery,
) -> Response {
    answer_report(&state, raw, &scope, None).await
}

/// `GET /spending/export`: the same report as CSV.
pub async fn export_spending(
    State(state): State<AdminState>,
    axum::Extension(scope): axum::Extension<Scope>,
    RawQuery(raw): RawQuery,
) -> Response {
    answer_export(&state, raw, &scope, None).await
}

/// `GET /my/spending`: the signed-in person's own totals.
pub async fn my_spending(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    RawQuery(raw): RawQuery,
) -> Response {
    answer_report(&state, raw, &Scope::All, Some(&admin.id)).await
}

/// `GET /my/spending/export`: the signed-in person's own totals as CSV.
pub async fn export_my_spending(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    RawQuery(raw): RawQuery,
) -> Response {
    answer_export(&state, raw, &Scope::All, Some(&admin.id)).await
}

/// The parameters the list of requests behind a figure takes.
const REQUEST_PARAMETERS: [&str; 11] = [
    "missing",
    "from",
    "to",
    "user",
    "team",
    "organization",
    "model",
    "route",
    "group",
    "before",
    "limit",
];

/// `GET /spending/requests`: the charged requests behind a figure, newest first, from the
/// charges kept for the detail window, within the caller's scope; each with its priced items and
/// unpriced usage.
pub async fn spending_requests(
    State(state): State<AdminState>,
    axum::Extension(scope): axum::Extension<Scope>,
    RawQuery(raw): RawQuery,
) -> Response {
    answer_requests(state, scope, raw, None).await
}

pub async fn my_spending_requests(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    RawQuery(raw): RawQuery,
) -> Response {
    answer_requests(state, Scope::All, raw, Some(admin.id)).await
}

async fn answer_requests(
    state: AdminState,
    scope: Scope,
    raw: Option<String>,
    me: Option<String>,
) -> Response {
    let mut allowed = REQUEST_PARAMETERS.to_vec();
    if me.is_some() {
        allowed.retain(|name| !matches!(*name, "user" | "team" | "organization"));
    }
    let parameters = match query(raw, &allowed) {
        Ok(parameters) => parameters,
        Err(response) => return response,
    };
    if let Err(response) =
        super::check_user(&state, &scope, parameters.get("user").map(String::as_str)).await
    {
        return response;
    }
    let (mut filters, teams) = match filters(&parameters, &scope) {
        Ok(found) => found,
        Err(response) => return response,
    };
    if let Some(me) = me {
        filters.insert(Dimension::User, Filter::Text(me));
    }
    if let Some(names) = parameters.get("missing") {
        for name in names.split(',') {
            let Some(dimension) = Dimension::named(name) else {
                return invalid("missing lists dimension names");
            };
            if filters.insert(dimension, Filter::Missing).is_some() {
                return invalid("a missing dimension cannot have another filter");
            }
            if dimension == Dimension::Team && matches!(scope, Scope::Teams(_)) {
                return outside_scope();
            }
        }
    }
    let (from, to) = match (
        time_parameter(&parameters, "from"),
        time_parameter(&parameters, "to"),
    ) {
        (Ok(from), Ok(to)) => (from.unwrap_or(0), to),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    let limit = match number(&parameters, "limit")
        .and_then(|limit| store::page_size(limit).map_err(failed))
    {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    let before = match parameters.get("before") {
        None => None,
        Some(text) => match decoded_request_cursor(text) {
            Some(key) => Some(key),
            None => return invalid("before must be a next_before value of this list"),
        },
    };
    match read_requests(&state, &filters, teams, (from, to), before, limit).await {
        Ok((items, next)) => ok(json!({"items": items, "next_before": next})),
        Err(cause) => failed(cause),
    }
}

/// The key of a request cursor: the request's start in microseconds since 1970, and its id.
fn decoded_request_cursor(text: &str) -> Option<(i64, String)> {
    let bytes = base64ct::Base64UrlUnpadded::decode_vec(text).ok()?;
    let (micros, id): (i64, String) = serde_json::from_slice(&bytes).ok()?;
    crate::is_charge_id(&id).then_some((micros, id))
}

/// Reads the charges of the requests within `range` (seconds since 1970, start included, no end
/// when it has none) that
/// `filters` and `teams` select, newest first, after `before`; returns them and the cursor of
/// the next page.
async fn read_requests(
    state: &AdminState,
    filters: &Filters,
    teams: Option<Vec<String>>,
    range: (i64, Option<i64>),
    before: Option<(i64, String)>,
    limit: i64,
) -> Result<(Vec<Value>, Option<String>), StoreError> {
    let mut parameters: Vec<Box<dyn ToSql + Sync + Send>> = vec![Box::new(range.0)];
    let mut conditions = vec![
        "c.started_at >= timestamptz 'epoch' + $1::bigint * interval '1 microsecond'".to_owned(),
        "NOT EXISTS (SELECT FROM rollup_queue q WHERE q.request_id = c.request_id)".to_owned(),
    ];
    if let Some(to) = range.1 {
        parameters.push(Box::new(to));
        conditions.push(format!(
            "c.started_at < timestamptz 'epoch' + ${}::bigint * interval '1 microsecond'",
            parameters.len()
        ));
    }
    for (dimension, filter) in filters {
        if matches!(filter, Filter::Missing) {
            conditions.push(format!("c.{} IS NULL", dimension.column()));
            continue;
        }
        parameters.push(filter.parameter());
        conditions.push(format!("c.{} = ${}", dimension.column(), parameters.len()));
    }
    if let Some(teams) = teams {
        parameters.push(Box::new(teams));
        conditions.push(format!("c.team_id = ANY(${}::text[])", parameters.len()));
    }
    if let Some((micros, id)) = before {
        parameters.push(Box::new(micros));
        parameters.push(Box::new(id));
        conditions.push(format!(
            "(c.started_at, c.request_id) < \
             (timestamptz 'epoch' + ${}::bigint * interval '1 microsecond', ${})",
            parameters.len() - 1,
            parameters.len()
        ));
    }
    parameters.push(Box::new(limit));
    let statement = format!(
        "SELECT c.request_id,
                (extract(epoch FROM c.started_at) * 1000000)::bigint,
                to_char(c.started_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'),
                c.user_id, c.team_id, c.org_id, c.model, c.route_id, c.model_group,
                c.served_model, c.price_version_id, c.cost_nanos,
                coalesce((SELECT jsonb_agg(jsonb_build_object(
                              'part', i.part, 'quantity', i.quantity::text,
                              'rate', i.rate::text, 'condition', i.condition,
                              'amount', i.amount::text) ORDER BY i.part)
                          FROM charge_items i WHERE i.request_id = c.request_id), '[]')::text,
                coalesce((SELECT jsonb_agg(jsonb_build_object(
                              'usage_kind', u.usage_kind, 'quantity', u.quantity::text,
                              'reason', u.reason) ORDER BY u.usage_kind)
                          FROM unpriced_usage u WHERE u.request_id = c.request_id), '[]')::text
         FROM charges c
         WHERE {}
         ORDER BY c.started_at DESC, c.request_id DESC
         LIMIT ${}",
        conditions.join(" AND "),
        parameters.len()
    );
    let client = state.pool.get().await?;
    let parameters: Vec<&(dyn ToSql + Sync)> = parameters
        .iter()
        .map(|parameter| parameter.as_ref() as &(dyn ToSql + Sync))
        .collect();
    let rows = client.query(&statement, &parameters).await?;
    let unreadable = || StoreError::Database("a charge's parts are unreadable".into());
    let mut items = Vec::with_capacity(rows.len());
    let mut last = None;
    for row in &rows {
        let id: String = row.try_get(0)?;
        let micros: i64 = row.try_get(1)?;
        let cost: i64 = row.try_get(11)?;
        let parts: Value =
            serde_json::from_str(row.try_get::<_, &str>(12)?).map_err(|_| unreadable())?;
        let unpriced: Value =
            serde_json::from_str(row.try_get::<_, &str>(13)?).map_err(|_| unreadable())?;
        items.push(json!({
            "request_id": id,
            "started_at": row.try_get::<_, String>(2)?,
            "user": row.try_get::<_, Option<String>>(3)?,
            "team": row.try_get::<_, Option<String>>(4)?,
            "organization": row.try_get::<_, Option<String>>(5)?,
            "model": row.try_get::<_, Option<String>>(6)?,
            "route": row.try_get::<_, Option<i64>>(7)?,
            "group": row.try_get::<_, Option<String>>(8)?,
            "served_model": row.try_get::<_, Option<String>>(9)?,
            "price_version": row.try_get::<_, Option<i64>>(10)?,
            "cost": dollars(cost),
            "cost_nanos": cost,
            "items": parts,
            "unpriced": unpriced,
        }));
        last = Some((micros, id));
    }
    let next = (rows.len() as i64 == limit)
        .then(|| {
            last.map(|key| {
                base64ct::Base64UrlUnpadded::encode_string(
                    json!([key.0, key.1]).to_string().as_bytes(),
                )
            })
        })
        .flatten();
    Ok((items, next))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parameters(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn teams(names: &[&str]) -> Scope {
        Scope::Teams(names.iter().map(|name| (*name).to_owned()).collect())
    }

    #[test]
    fn a_team_scope_limits_the_report_and_refuses_other_teams() {
        let zone = Zone::utc();
        let read = |pairs: &[(&str, &str)], scope: &Scope| {
            report(&parameters(pairs), scope, &zone, 1_000_000)
        };
        let scoped = read(&[], &teams(&["blue", "green"])).expect("a report");
        assert_eq!(
            scoped.teams,
            Some(vec!["blue".to_owned(), "green".to_owned()])
        );
        let one = read(&[("team", "blue")], &teams(&["blue"])).expect("a report");
        assert_eq!(one.teams, None);
        assert_eq!(
            one.filters.get(&Dimension::Team),
            Some(&Filter::Text("blue".to_owned()))
        );
        let refused = read(&[("team", "red")], &teams(&["blue"])).expect_err("refused");
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let everything = read(&[("team", "red")], &Scope::All).expect("a report");
        assert_eq!(everything.teams, None);
    }

    #[test]
    fn reports_check_their_parameters() {
        let zone = Zone::utc();
        let read =
            |pairs: &[(&str, &str)]| report(&parameters(pairs), &Scope::All, &zone, 1_000_000);
        let report = read(&[("by", "team,model"), ("period", "week")]).expect("a report");
        assert_eq!(report.by, [Dimension::Team, Dimension::Model]);
        assert_eq!(report.level, "week");
        for broken in [
            vec![("by", "team,team")],
            vec![("by", "colour")],
            vec![("period", "year")],
            vec![("usage", "yes")],
            vec![("route", "first")],
            vec![
                ("from", "2027-01-02T00:00:00Z"),
                ("to", "2027-01-01T00:00:00Z"),
            ],
            vec![("from", "yesterday")],
        ] {
            assert_eq!(
                read(&broken).expect_err("refused").status(),
                StatusCode::BAD_REQUEST,
                "{broken:?}"
            );
        }
    }

    #[test]
    fn statements_name_only_fixed_columns_and_pass_every_value() {
        let zone = Zone::utc();
        let report = report(
            &parameters(&[("by", "user,route"), ("team", "x'; DROP TABLE charges; --")]),
            &Scope::All,
            &zone,
            1_000_000,
        )
        .expect("a report");
        let (statement, parameters) = rows_statement(&report, None, 10);
        assert!(!statement.contains("DROP"), "{statement}");
        assert!(statement.contains("team_id = $4"), "{statement}");
        assert_eq!(parameters.len(), 5);
        let key = [json!(5), json!("alice"), json!(3)];
        let (paged, parameters) = rows_statement(&report, Some(&key), 10);
        assert!(
            paged.contains(
                "HAVING (period_start, coalesce(user_id, ''), coalesce(route_id, 0)) > \
                 (to_timestamp($5::bigint), $6, $7)"
            ),
            "{paged}"
        );
        assert_eq!(parameters.len(), 8);
    }

    #[test]
    fn cursors_round_trip_and_must_fit_the_report() {
        let zone = Zone::utc();
        let report = report(
            &parameters(&[("by", "team,route")]),
            &Scope::All,
            &zone,
            1_000_000,
        )
        .expect("a report");
        let row = Row {
            period_start: 86_400,
            values: vec![Value::Null, json!(4)],
            cost_nanos: 0,
            requests: 0,
            priced: None,
            unpriced: None,
        };
        let text = cursor(&row, &report);
        assert_eq!(
            decoded_cursor(&text, &report).expect("decoded"),
            [json!(86_400), json!(""), json!(4)]
        );
        let other = super::report(
            &parameters(&[("by", "team")]),
            &Scope::All,
            &zone,
            1_000_000,
        )
        .expect("a report");
        assert!(decoded_cursor(&text, &other).is_err());
        assert!(decoded_cursor("not a cursor", &report).is_err());
    }

    #[test]
    fn csv_fields_are_quoted_and_formulas_are_neutralised() {
        assert_eq!(csv_field("blue"), "blue");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_field("=SUM(A1)"), "'=SUM(A1)");
        assert_eq!(csv_field("@x,y"), "\"'@x,y\"");
        assert_eq!(csv_field("0.000000001"), "0.000000001");
    }

    #[test]
    fn the_csv_has_a_column_per_dimension_and_per_usage_kind() {
        let zone = Zone::utc();
        let report = report(
            &parameters(&[("by", "team"), ("usage", "true")]),
            &Scope::All,
            &zone,
            1_000_000,
        )
        .expect("a report");
        let priced: Map<String, Value> =
            serde_json::from_value(json!({"input_text": "10"})).expect("a map");
        let rows = [Row {
            period_start: 0,
            values: vec![json!("blue")],
            cost_nanos: 1_500_000_000,
            requests: 3,
            priced: Some(priced),
            unpriced: Some(Map::new()),
        }];
        assert_eq!(
            csv(&report, &rows, &zone),
            "period_start,team,cost,cost_nanos,requests,priced_input_text,unpriced_input_text\r\n\
             1970-01-01T00:00:00Z,blue,1.50,1500000000,3,10,0\r\n"
        );
    }

    #[test]
    fn no_team_is_labelled_personal_and_no_team_is_written_as_that() {
        let written = [
            None,
            Some("Personal"),
            Some("personal (team)"),
            Some("Personal (team)"),
            Some("Personal projects"),
            Some("blue (team)"),
        ]
        .map(team_label);
        assert_eq!(
            written,
            [
                "Personal",
                "Personal (team)",
                "personal (team) (team)",
                "Personal (team) (team)",
                "Personal projects",
                "blue (team)",
            ]
        );
    }
}
