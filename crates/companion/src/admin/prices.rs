//! The price catalog through the admin API: the rate kinds, every provider route's price at a
//! moment, a route's history, the scheduled versions, and saving a new version directly.
//!
//! Reads come from the catalog this instance holds in memory (see [`crate::prices`]), which
//! follows every saved version within about a second. A new version is saved in the transaction
//! the caller opens (see [`super::change`]), records itself in `admin_changes`, raises the
//! catalog's data revision, and takes effect no earlier than two seconds after it is saved.
//! A model's reads also show each route's price now and the model's completeness warnings.

use std::collections::BTreeSet;
use std::time::SystemTime;

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::response::Response;
use deadpool_postgres::Pool;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_postgres::Transaction;

use super::proposals::proposal_in;
use super::registry::is_short_name;
use super::store::{Actor, StoreError, page_size, record_change};
use super::{AdminState, Answer, body, change, error, failed, number, ok, query};
use crate::prices::{Catalog, Standing, Version, micros, version_columns};
use crate::revisions::{Area, bump};

type Result<T> = std::result::Result<T, StoreError>;

/// The most rates one version may have.
const MAX_RATES: usize = 1_000;

/// The longest source address, in bytes.
const MAX_URL_BYTES: usize = 2_048;

/// The most digits a rate may have before and after its decimal point.
const MAX_WHOLE_DIGITS: usize = 9;
const MAX_FRACTION_DIGITS: usize = 12;

/// A rate in US dollars: a plain non-negative decimal such as `3`, `0.15` or `0.000015`, with at
/// most [`MAX_WHOLE_DIGITS`] digits before the point and [`MAX_FRACTION_DIGITS`] after it.
fn is_rate(text: &str) -> bool {
    let (whole, fraction) = match text.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (text, None),
    };
    let digits = |part: &str, most: usize| {
        !part.is_empty() && part.len() <= most && part.bytes().all(|byte| byte.is_ascii_digit())
    };
    digits(whole, MAX_WHOLE_DIGITS) && fraction.is_none_or(|part| digits(part, MAX_FRACTION_DIGITS))
}

/// A time written in RFC 3339 with an offset, such as `2027-01-01T00:00:00Z`.
pub(super) fn checked_time(text: &str, field: &str) -> Result<jiff::Timestamp> {
    text.parse().map_err(|_| {
        StoreError::Invalid(format!(
            "{field} must be a time in RFC 3339 with an offset, such as 2027-01-01T00:00:00Z"
        ))
    })
}

/// A condition a rate is narrowed to.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    /// The service tier the request was served at, such as `priority`.
    pub service_tier: Option<String>,
    /// The fewest input tokens a request must have.
    pub min_input_tokens: Option<i64>,
    /// The image size an image generation request asked for, such as `1024x1024`.
    pub image_size: Option<String>,
    /// The image quality an image generation request asked for, such as `hd`.
    pub image_quality: Option<String>,
}

/// An image size or quality as a request writes it, such as `1024x1024` or `hd`: 1 to 64 ASCII
/// letters, digits, underscores, hyphens, dots or colons.
fn is_image_option(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte))
}

impl Condition {
    /// The condition as stored: `{}` for every request.
    fn checked(&self) -> Result<Value> {
        let mut condition = Map::new();
        if let Some(tier) = &self.service_tier {
            if !is_short_name(tier) {
                return Err(StoreError::Invalid(
                    "service_tier must be 1 to 64 lowercase letters, digits, underscores, or \
                     hyphens, such as priority"
                        .to_owned(),
                ));
            }
            condition.insert("service_tier".to_owned(), tier.as_str().into());
        }
        if let Some(tokens) = self.min_input_tokens {
            if tokens < 1 {
                return Err(StoreError::Invalid(
                    "min_input_tokens must be a whole number of at least 1".to_owned(),
                ));
            }
            condition.insert("min_input_tokens".to_owned(), tokens.into());
        }
        for (name, value) in [
            ("image_size", &self.image_size),
            ("image_quality", &self.image_quality),
        ] {
            if let Some(value) = value {
                if !is_image_option(value) {
                    return Err(StoreError::Invalid(format!(
                        "{name} must be 1 to 64 ASCII letters, digits, underscores, hyphens, \
                         dots, or colons, as the request writes it, such as 1024x1024 or hd"
                    )));
                }
                condition.insert(name.to_owned(), value.as_str().into());
            }
        }
        Ok(Value::Object(condition))
    }
}

/// One rate of a new version.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewRate {
    pub kind: String,
    /// US dollars per the kind's unit, as a decimal in a string, such as `"3.00"`.
    pub rate: String,
    #[serde(default)]
    pub condition: Condition,
}

/// Where a new version's price came from.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    /// `person`, `pricing_page` or `provider_list`.
    pub kind: String,
    pub url: Option<String>,
    pub read_at: Option<String>,
    pub evidence_sha256: Option<String>,
}

/// An http or https address with a host and without a user name or password, which would be
/// shown to everyone who may read prices.
fn is_source_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    url.len() <= MAX_URL_BYTES
        && url.bytes().all(|byte| byte.is_ascii_graphic())
        && !authority.is_empty()
        && !authority.contains('@')
}

/// A source checked: its kind, address, when read (in RFC 3339) and evidence digest.
pub(super) type CheckedSource = (String, Option<String>, Option<String>, Option<String>);

impl Source {
    pub(super) fn checked(&self) -> Result<CheckedSource> {
        if !["person", "pricing_page", "provider_list"].contains(&self.kind.as_str()) {
            return Err(StoreError::Invalid(
                "source.kind must be person, pricing_page, or provider_list".to_owned(),
            ));
        }
        if let Some(url) = &self.url
            && !is_source_url(url)
        {
            return Err(StoreError::Invalid(format!(
                "source.url must be an http or https address with a host and no user name or \
                 password, of at most {MAX_URL_BYTES} printable ASCII characters without spaces"
            )));
        }
        if self.kind != "person"
            && (self.url.is_none() || self.read_at.is_none() || self.evidence_sha256.is_none())
        {
            return Err(StoreError::Invalid(
                "a pricing page or a price list needs source.url, source.read_at and \
                 source.evidence_sha256"
                    .to_owned(),
            ));
        }
        let read_at = self
            .read_at
            .as_deref()
            .map(|text| checked_time(text, "source.read_at").map(|time| time.to_string()))
            .transpose()?;
        if let Some(digest) = &self.evidence_sha256
            && !(digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
        {
            return Err(StoreError::Invalid(
                "source.evidence_sha256 must be 64 lowercase hexadecimal digits".to_owned(),
            ));
        }
        Ok((
            self.kind.clone(),
            self.url.clone(),
            read_at,
            self.evidence_sha256.clone(),
        ))
    }
}

/// A new price version of a route, saved directly.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewPrice {
    /// The id of the route's most recently saved version, as read; none if it had none.
    pub based_on: Option<i64>,
    /// When it takes effect; two seconds from now when left out. It may not be earlier.
    pub effective_at: Option<String>,
    pub rates: Vec<NewRate>,
    pub source: Option<Source>,
}

/// Rates as stored: kinds, conditions (JSON text) and rates, in the same order.
pub(super) type CheckedRates = (Vec<String>, Vec<String>, Vec<String>);

/// The rates as stored: kind, condition (JSON text) and rate, each kind and condition once.
pub(super) fn checked_rates(rates: &[NewRate]) -> Result<CheckedRates> {
    if rates.is_empty() || rates.len() > MAX_RATES {
        return Err(StoreError::Invalid(format!(
            "rates must list 1 to {MAX_RATES} rates"
        )));
    }
    let mut seen = BTreeSet::new();
    let (mut kinds, mut conditions, mut amounts) = (Vec::new(), Vec::new(), Vec::new());
    for rate in rates {
        if !is_short_name(&rate.kind) {
            return Err(StoreError::Invalid(
                "a rate's kind must be one of the rate kinds (GET /rate-kinds)".to_owned(),
            ));
        }
        if !is_rate(&rate.rate) {
            return Err(StoreError::Invalid(format!(
                "a rate must be a non-negative decimal in a string, such as \"3.00\", with at \
                 most {MAX_WHOLE_DIGITS} digits before the point and {MAX_FRACTION_DIGITS} after"
            )));
        }
        let condition = rate.condition.checked()?.to_string();
        if !seen.insert((rate.kind.clone(), condition.clone())) {
            return Err(StoreError::Invalid(
                "a version may have one rate per kind and condition".to_owned(),
            ));
        }
        kinds.push(rate.kind.clone());
        conditions.push(condition);
        amounts.push(rate.rate.clone());
    }
    Ok((kinds, conditions, amounts))
}

/// A version as it is now, within the transaction.
pub(super) async fn version_in(transaction: &Transaction<'_>, id: i64) -> Result<Version> {
    let row = transaction
        .query_one(
            &format!(
                "SELECT {} FROM price_versions v JOIN provider_routes r ON r.id = v.route_id
                 WHERE v.id = $1",
                version_columns()
            ),
            &[&id],
        )
        .await?;
    Ok(Version::from_row(&row)?)
}

/// Saves a new price version of a route, if the route's latest version is still the one read.
/// Returns the version as saved: scheduled, since it takes effect at least two seconds later.
pub async fn save_price(
    transaction: &Transaction<'_>,
    actor: &Actor,
    route: i64,
    price: &NewPrice,
) -> Result<Value> {
    let rates = checked_rates(&price.rates)?;
    let source = match &price.source {
        Some(source) => source.checked()?,
        None => ("person".to_owned(), None, None, None),
    };
    let effective_at = checked_effective_at(price.effective_at.as_deref())?;
    insert_version(
        transaction,
        actor,
        route,
        price.based_on,
        effective_at.as_deref(),
        &rates,
        &Provenance {
            set_by: &actor.id,
            set_by_kind: actor.kind.name(),
            source,
            approval: None,
        },
    )
    .await
}

/// An effective time given in RFC 3339, as the database reads it.
pub(super) fn checked_effective_at(text: Option<&str>) -> Result<Option<String>> {
    text.map(|text| checked_time(text, "effective_at").map(|time| time.to_string()))
        .transpose()
}

/// Who or what set a new version, where its price came from, and, for a version saved by
/// approving a proposal, who approved it and the proposal's id.
pub(super) struct Provenance<'a> {
    pub set_by: &'a str,
    pub set_by_kind: &'a str,
    pub source: CheckedSource,
    pub approval: Option<(&'a str, i64)>,
}

/// Saves a version of `route` with `rates` (as [`checked_rates`] gives them), if the route's
/// latest version is still `based_on`, taking effect at `effective_at` or, when none is given,
/// two seconds from now. The route's other pending proposals are marked superseded. `actor` made
/// the change and is recorded.
pub(super) async fn insert_version(
    transaction: &Transaction<'_>,
    actor: &Actor,
    route: i64,
    based_on: Option<i64>,
    effective_at: Option<&str>,
    rates: &CheckedRates,
    provenance: &Provenance<'_>,
) -> Result<Value> {
    let (kinds, conditions, amounts) = rates;
    let (source_kind, url, read_at, digest) = &provenance.source;
    // The route is locked, so it cannot be removed meanwhile and versions of one route are saved
    // one at a time.
    let found = transaction
        .query_opt(
            "SELECT 1 FROM provider_routes WHERE id = $1 FOR UPDATE",
            &[&route],
        )
        .await?;
    if found.is_none() {
        return Err(StoreError::NotFound("no provider route has this id"));
    }
    let latest = latest_version(transaction, route).await?;
    if latest != based_on {
        let mut current = match latest {
            Some(id) => version_in(transaction, id)
                .await?
                .json(Standing::Superseded),
            None => Value::Null,
        };
        if let Some(object) = current.as_object_mut() {
            // Where it stands depends on the moment; only its content matters here.
            object.remove("standing");
        }
        return Err(StoreError::Conflict(
            "the route's price has changed since it was read; read it again and give the latest \
             version's id as based_on",
            current,
        ));
    }
    check_kinds(transaction, kinds).await?;
    let (approved_by, proposal) = provenance.approval.unzip();
    // The route's other pending proposals were compared with the version this one follows, so
    // they are superseded, each recorded in the change history.
    let pending = transaction
        .query(
            "SELECT id FROM price_proposals
             WHERE route_id = $1 AND status = 'pending' AND id IS DISTINCT FROM $2
             ORDER BY id FOR UPDATE",
            &[&route, &proposal],
        )
        .await?;
    for row in pending {
        let superseded: i64 = row.try_get(0)?;
        let before = proposal_in(transaction, superseded).await?;
        transaction
            .execute(
                "UPDATE price_proposals
                 SET status = 'superseded', decided_at = now(), version = version + 1
                 WHERE id = $1",
                &[&superseded],
            )
            .await?;
        let after = proposal_in(transaction, superseded).await?;
        record_change(
            transaction,
            actor,
            "price_proposal.supersede",
            ("price_proposal", &superseded.to_string()),
            Some(&before),
            Some(&after),
        )
        .await?;
    }
    // The revision is raised first, so its row lock is held before the clock is read and the
    // rest of the transaction only inserts rows: the version commits well within its two-second
    // lead.
    bump(transaction, Area::Prices).await?;
    // One clock reading is both the time saved and, unless given, the base of the effective
    // time, so the two-second lead holds exactly.
    let inserted = transaction
        .query_opt(
            "WITH saved AS (SELECT clock_timestamp() AS at)
             INSERT INTO price_versions (route_id, effective_at, saved_at, set_by, set_by_kind,
                                         source_kind, source_url, source_read_at, evidence_sha256,
                                         approved_by, proposal_id)
             SELECT $1, COALESCE($2::text::timestamptz, saved.at + interval '2 seconds'),
                    saved.at, $3, $4, $5, $6, $7::text::timestamptz, $8, $9, $10
             FROM saved
             WHERE COALESCE($2::text::timestamptz, saved.at + interval '2 seconds')
                   >= saved.at + interval '2 seconds'
             RETURNING id",
            &[
                &route,
                &effective_at,
                &provenance.set_by,
                &provenance.set_by_kind,
                source_kind,
                url,
                read_at,
                digest,
                &approved_by,
                &proposal,
            ],
        )
        .await?;
    let Some(inserted) = inserted else {
        return Err(StoreError::Invalid(
            "effective_at must be at least two seconds from now, so every instance holds the \
             price before it applies; leave it out to apply in two seconds"
                .to_owned(),
        ));
    };
    let id: i64 = inserted.try_get(0)?;
    transaction
        .execute(
            "INSERT INTO price_rates (version_id, rate_kind, condition, rate)
             SELECT $1, kind, condition::jsonb, rate::numeric
             FROM unnest($2::text[], $3::text[], $4::text[]) AS given (kind, condition, rate)",
            &[&id, kinds, conditions, amounts],
        )
        .await?;
    let after = version_in(transaction, id).await?.json(Standing::Scheduled);
    record_change(
        transaction,
        actor,
        "price_version.create",
        ("price_version", &id.to_string()),
        None,
        Some(&after),
    )
    .await?;
    Ok(after)
}

/// The id of the route's most recently saved version, if it has one.
pub(super) async fn latest_version(
    transaction: &Transaction<'_>,
    route: i64,
) -> Result<Option<i64>> {
    Ok(transaction
        .query_one(
            "SELECT max(id) FROM price_versions WHERE route_id = $1",
            &[&route],
        )
        .await?
        .try_get(0)?)
}

/// Refuses rates of a kind that is not a rate kind.
pub(super) async fn check_kinds(transaction: &Transaction<'_>, kinds: &[String]) -> Result<()> {
    let known: i64 = transaction
        .query_one(
            "SELECT count(DISTINCT name) FROM rate_kinds WHERE name = ANY($1)",
            &[&kinds],
        )
        .await?
        .try_get(0)?;
    if known != kinds.iter().collect::<BTreeSet<_>>().len() as i64 {
        return Err(StoreError::Invalid(
            "a rate's kind must be one of the rate kinds (GET /rate-kinds)".to_owned(),
        ));
    }
    Ok(())
}

/// Every rate kind, by name.
pub async fn rate_kinds(pool: &Pool) -> Result<Vec<Value>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT name, unit, description FROM rate_kinds ORDER BY name",
            &[],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(json!({
                "name": row.try_get::<_, String>(0)?,
                "unit": row.try_get::<_, String>(1)?,
                "description": row.try_get::<_, String>(2)?,
            }))
        })
        .collect()
}

/// The columns of a route as [`route_json`] reads them.
const ROUTE_COLUMNS: &str = "id, model, server_label, upstream_provider, upstream_model";

fn route_json(row: &tokio_postgres::Row) -> Result<Value> {
    Ok(json!({
        "route_id": row.try_get::<_, i64>(0)?,
        "model": row.try_get::<_, String>(1)?,
        "server_label": row.try_get::<_, String>(2)?,
        "upstream_provider": row.try_get::<_, String>(3)?,
        "upstream_model": row.try_get::<_, String>(4)?,
    }))
}

/// Provider routes by id, after `after`, of `model` if given, each with its price in effect at
/// `at` (microseconds since 1970), or null.
pub async fn prices_at(
    pool: &Pool,
    catalog: &Catalog,
    at: i64,
    model: Option<&str>,
    after: i64,
    limit: i64,
) -> Result<Vec<Value>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            &format!(
                "SELECT {ROUTE_COLUMNS} FROM provider_routes
                 WHERE id > $1 AND ($2::text IS NULL OR model = $2::text)
                 ORDER BY id LIMIT $3"
            ),
            &[&after, &model, &limit],
        )
        .await?;
    rows.iter()
        .map(|row| {
            let mut route = route_json(row)?;
            let id = route["route_id"].as_i64().unwrap_or_default();
            route["price"] = catalog
                .in_effect(id, at)
                .map_or(Value::Null, |version| version.json(Standing::InEffect));
            Ok(route)
        })
        .collect()
}

/// Adds to a model as the registry reads it each route's price in effect at `at`, and its
/// completeness warnings: an approved model with no route, a route with no price, or a price
/// without a rate for every request of a usage kind the model is expected to report. Warnings
/// never stop a model being served.
pub fn add_prices(catalog: &Catalog, model: &mut Value, at: i64) {
    let approved = model["status"] == "approved";
    let kinds: Vec<String> = model["usage_kinds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|kind| kind.as_str().map(str::to_owned))
        .collect();
    let mut warnings = Vec::new();
    let routes = model["routes"].as_array_mut();
    if approved && routes.as_ref().is_none_or(|routes| routes.is_empty()) {
        warnings.push(json!({"reason": "no_route"}));
    }
    for route in routes.into_iter().flatten() {
        let id = route["id"].as_i64().unwrap_or_default();
        let label = route["server_label"].clone();
        match catalog.in_effect(id, at) {
            Some(version) => {
                route["price"] = version.json(Standing::InEffect);
                for kind in kinds.iter().filter(|kind| !version.has_base_rate(kind)) {
                    if approved {
                        warnings.push(json!({
                            "reason": "no_rate", "route_id": id, "server_label": label,
                            "usage_kind": kind,
                        }));
                    }
                }
            }
            None => {
                route["price"] = Value::Null;
                if approved {
                    warnings
                        .push(json!({"reason": "no_price", "route_id": id, "server_label": label}));
                }
            }
        }
    }
    model["price_warnings"] = warnings.into();
}

// Handlers.

/// The time to read prices at: `at` if given, else now; in microseconds since 1970, and as
/// written back.
fn moment(parameters: &std::collections::HashMap<String, String>) -> Result<(i64, String)> {
    match parameters.get("at") {
        Some(text) => {
            let time = checked_time(text, "at")?;
            Ok((time.as_microsecond(), time.to_string()))
        }
        None => {
            let now = SystemTime::now();
            let written = jiff::Timestamp::try_from(now)
                .map(|time| time.to_string())
                .unwrap_or_default();
            Ok((micros(now), written))
        }
    }
}

pub(super) async fn list_rate_kinds(State(state): State<AdminState>) -> Response {
    match rate_kinds(&state.pool).await {
        Ok(items) => ok(json!({"items": items})),
        Err(error) => failed(error),
    }
}

pub(super) async fn list_prices(
    State(state): State<AdminState>,
    RawQuery(raw): RawQuery,
) -> Response {
    let parameters = answer!(query(raw, &["at", "model", "after", "limit"]));
    let (at, written) = answer!(moment(&parameters).map_err(failed));
    let limit = answer!(page_size(answer!(number(&parameters, "limit"))).map_err(failed));
    let after = answer!(number(&parameters, "after")).unwrap_or(0);
    let model = parameters.get("model").map(String::as_str);
    let catalog = state.prices.current();
    match prices_at(&state.pool, &catalog, at, model, after, limit).await {
        Ok(items) => {
            let next = (items.len() as i64 == limit)
                .then(|| items.last().map(|item| item["route_id"].clone()))
                .flatten();
            ok(json!({"at": written, "items": items, "next_after": next}))
        }
        Err(error) => failed(error),
    }
}

pub(super) async fn list_scheduled_prices(State(state): State<AdminState>) -> Response {
    let now = micros(SystemTime::now());
    let catalog = state.prices.current();
    let items: Vec<Value> = catalog
        .scheduled(now)
        .into_iter()
        .map(|version| version.json(Standing::Scheduled))
        .collect();
    ok(json!({"items": items}))
}

/// A provider route's id from the path.
fn route_id(text: &str) -> std::result::Result<i64, Response> {
    text.parse().map_err(|_| {
        error(
            StatusCode::NOT_FOUND,
            "not_found",
            "no provider route has this id",
        )
    })
}

pub(super) async fn show_route_prices(
    State(state): State<AdminState>,
    Path(id): Path<String>,
) -> Response {
    let id = answer!(route_id(&id));
    let route = async {
        let client = state.pool.get().await?;
        let row = client
            .query_opt(
                &format!("SELECT {ROUTE_COLUMNS} FROM provider_routes WHERE id = $1"),
                &[&id],
            )
            .await?
            .ok_or(StoreError::NotFound("no provider route has this id"))?;
        route_json(&row)
    };
    let mut route = match route.await {
        Ok(route) => route,
        Err(error) => return failed(error),
    };
    let now = micros(SystemTime::now());
    let catalog = state.prices.current();
    let items: Vec<Value> = catalog
        .history(id)
        .iter()
        .rev()
        .map(|version| version.json(catalog.standing(version, now)))
        .collect();
    route["versions"] = items.into();
    ok(route)
}

pub(super) async fn save_price_handler(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Response {
    let id = answer!(route_id(&id));
    let price: NewPrice = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        Ok(Answer::with(
            StatusCode::CREATED,
            save_price(transaction, &actor, id, &price).await?,
        ))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_are_plain_non_negative_decimals() {
        for good in ["0", "3", "3.00", "0.000015", "999999999.999999999999"] {
            assert!(is_rate(good), "{good}");
        }
        for bad in [
            "",
            ".5",
            "5.",
            "-1",
            "+1",
            "1e3",
            "1,5",
            " 1",
            "NaN",
            "1000000000",
            "0.0000000000001",
        ] {
            assert!(!is_rate(bad), "{bad:?}");
        }
    }

    fn rate(kind: &str, condition: Condition) -> NewRate {
        NewRate {
            kind: kind.to_owned(),
            rate: "1".to_owned(),
            condition,
        }
    }

    #[test]
    fn each_kind_and_condition_appears_once_and_conditions_are_checked() {
        let tier = || Condition {
            service_tier: Some("priority".to_owned()),
            ..Condition::default()
        };
        let (kinds, conditions, _) = checked_rates(&[
            rate("input_text", Condition::default()),
            rate("input_text", tier()),
            rate(
                "input_text",
                Condition {
                    min_input_tokens: Some(272_000),
                    ..Condition::default()
                },
            ),
            rate(
                "images",
                Condition {
                    image_size: Some("1024x1024".to_owned()),
                    image_quality: Some("hd".to_owned()),
                    ..Condition::default()
                },
            ),
        ])
        .expect("valid");
        assert_eq!(kinds, ["input_text", "input_text", "input_text", "images"]);
        // Key order in the text depends on how serde_json is built, so the
        // conditions are compared as JSON values.
        let parsed: Vec<serde_json::Value> = conditions
            .iter()
            .map(|text| serde_json::from_str(text).expect("JSON"))
            .collect();
        assert_eq!(
            parsed,
            [
                serde_json::json!({}),
                serde_json::json!({"service_tier": "priority"}),
                serde_json::json!({"min_input_tokens": 272000}),
                serde_json::json!({"image_quality": "hd", "image_size": "1024x1024"}),
            ]
        );
        assert!(checked_rates(&[rate("output", tier()), rate("output", tier())]).is_err());
        assert!(checked_rates(&[]).is_err());
        assert!(checked_rates(&[rate("Output", Condition::default())]).is_err());
        let zero = Condition {
            min_input_tokens: Some(0),
            ..Condition::default()
        };
        assert!(checked_rates(&[rate("output", zero)]).is_err());
        for bad in ["", "1024 x 1024", "hd\n", &"x".repeat(65)] {
            let size = Condition {
                image_size: Some(bad.to_owned()),
                ..Condition::default()
            };
            assert!(checked_rates(&[rate("images", size)]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn sources_name_their_kind_and_an_address_unless_a_person() {
        let source = |kind: &str, url: Option<&str>| Source {
            kind: kind.to_owned(),
            url: url.map(str::to_owned),
            read_at: Some("2026-12-01T10:00:00+01:00".to_owned()),
            evidence_sha256: Some("a".repeat(64)),
        };
        let (_, _, read_at, _) = source("person", None).checked().expect("valid");
        assert_eq!(read_at.as_deref(), Some("2026-12-01T09:00:00Z"));
        assert!(
            source("pricing_page", Some("https://example.com/pricing"))
                .checked()
                .is_ok()
        );
        assert!(source("pricing_page", None).checked().is_err());
        let mut unread = source("pricing_page", Some("https://example.com/pricing"));
        unread.read_at = None;
        assert!(unread.checked().is_err());
        for bad in [
            "https://",
            "https:///pricing",
            "https://user:secret@example.com/pricing",
            "https://example.com/a b",
        ] {
            assert!(source("person", Some(bad)).checked().is_err(), "{bad}");
        }
        assert!(source("rumour", None).checked().is_err());
        assert!(
            source("person", Some("ftp://example.com"))
                .checked()
                .is_err()
        );
        let mut bad_digest = source("person", None);
        bad_digest.evidence_sha256 = Some("A".repeat(64));
        assert!(bad_digest.checked().is_err());
    }

    #[test]
    fn approved_models_warn_of_missing_routes_prices_and_rates() {
        let catalog = Catalog::new([Version {
            id: 1,
            route_id: 7,
            model: "m".to_owned(),
            server_label: "primary".to_owned(),
            upstream_provider: "openai".to_owned(),
            effective: 0,
            effective_at: String::new(),
            saved_at: String::new(),
            set_by: "ada".to_owned(),
            set_by_kind: "person".to_owned(),
            source: json!({"kind": "person"}),
            rates: vec![crate::prices::Rate {
                kind: "input_text".to_owned(),
                unit: "per_million_tokens".to_owned(),
                condition: json!({}),
                rate: "1".to_owned(),
            }],
            approved_by: None,
            proposal_id: None,
        }]);
        let mut model = json!({
            "status": "approved",
            "usage_kinds": ["input_text", "output"],
            "routes": [{"id": 7, "server_label": "primary"}, {"id": 8, "server_label": "spare"}],
        });
        add_prices(&catalog, &mut model, 10);
        assert_eq!(model["routes"][0]["price"]["id"], 1);
        assert_eq!(model["routes"][1]["price"], Value::Null);
        assert_eq!(
            model["price_warnings"],
            json!([
                {"reason": "no_rate", "route_id": 7, "server_label": "primary", "usage_kind": "output"},
                {"reason": "no_price", "route_id": 8, "server_label": "spare"},
            ])
        );
        let mut pending = json!({"status": "pending", "usage_kinds": ["output"], "routes": []});
        add_prices(&catalog, &mut pending, 10);
        assert_eq!(pending["price_warnings"], json!([]));
        let mut unrouted = json!({"status": "approved", "usage_kinds": [], "routes": []});
        add_prices(&catalog, &mut unrouted, 10);
        assert_eq!(unrouted["price_warnings"], json!([{"reason": "no_route"}]));
    }
}
