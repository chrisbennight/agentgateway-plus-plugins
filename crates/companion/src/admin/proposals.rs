//! Price proposals through the admin API: a price for a provider route that someone proposes and
//! someone else approves or rejects.
//!
//! - **Proposing** (`propose_prices`): a person or an agent submits a complete price for a route,
//!   with its source and evidence, compared with the route's latest version. A proposal is never
//!   in effect: only approval saves it as a price version.
//! - **Deciding** (`approve_prices`): approving saves the proposal as a price version, in the
//!   same transaction, effective at the time the approver or the proposal gives, or two seconds
//!   from now; the version records who proposed it, who approved it and the proposal. Several
//!   proposals can be approved at once, all or none. Nobody approves or rejects their own
//!   proposal: the service refuses it, and a check in the database too. Any new version of a
//!   route marks its other pending proposals superseded, since they were compared with an older
//!   price.
//! - **Importing**: agentgateway's built-in price list of the pinned release (kept compressed in
//!   `catalog/agentgateway-model-catalog.json.gz`, its checksum pinned in `deploy/`) and the
//!   deployment's own `modelCatalog` entries become proposals for the routes that have no price
//!   and no pending proposal, matched by the route's upstream provider and upstream model. The
//!   deployment's entries come first. Proposals from the built-in list are proposed by the list
//!   itself, so whoever imports them may approve them; those from the deployment's entries are
//!   proposed by whoever sent them.

use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_postgres::Transaction;

use super::prices::{
    CheckedRates, CheckedSource, NewRate, Provenance, Source, check_kinds, checked_effective_at,
    checked_rates, insert_version, latest_version, version_in,
};
use super::store::{Actor, StoreError, page_size, record_change};
use super::{AdminState, Answer, body, change, error, failed, number, ok, query};
use crate::prices::{Standing, TIME, micros};

type Result<T> = std::result::Result<T, StoreError>;

/// The agentgateway release whose built-in price list is kept in [`BUILT_IN_CATALOG`]: the one
/// pinned in `deploy/agentgateway.image`. A unit test checks the two agree, and the list's
/// checksum against `deploy/agentgateway-model-catalog.sha256`.
pub const BUILT_IN_RELEASE: &str = "v1.8.1";

/// agentgateway's built-in price list (`catalog/model-catalog.json` at [`BUILT_IN_RELEASE`]),
/// compressed with gzip.
const BUILT_IN_CATALOG: &[u8] = include_bytes!("../../catalog/agentgateway-model-catalog.json.gz");

/// The built-in price list's text, as published.
fn built_in_text() -> Result<Vec<u8>> {
    let mut text = Vec::new();
    std::io::Read::read_to_end(
        &mut flate2::read::GzDecoder::new(BUILT_IN_CATALOG),
        &mut text,
    )
    .map_err(|_| StoreError::Database("agentgateway's built-in price list is unreadable".into()))?;
    Ok(text)
}

/// The longest evidence text a proposal may carry, in bytes.
const MAX_EVIDENCE_BYTES: usize = 16 * 1024;

/// The most proposals approved in one request.
const MAX_BULK: usize = 100;

/// The statuses a proposal can have.
const STATUSES: [&str; 4] = ["pending", "approved", "rejected", "superseded"];

/// The columns of a proposal as [`proposal_json`] reads them, from `price_proposals p` joined
/// with `provider_routes r`.
fn proposal_columns() -> String {
    format!(
        "p.id, p.route_id, r.model, r.server_label, r.upstream_provider, r.upstream_model,
         p.rates::text, to_char(p.effective_at AT TIME ZONE 'UTC', {TIME}), p.based_on,
         p.proposed_by, p.proposed_by_kind, to_char(p.proposed_at AT TIME ZONE 'UTC', {TIME}),
         p.source_kind, p.source_url, to_char(p.source_read_at AT TIME ZONE 'UTC', {TIME}),
         p.evidence_sha256, p.evidence, p.status, p.decided_by, p.decided_by_kind,
         to_char(p.decided_at AT TIME ZONE 'UTC', {TIME}), p.price_version_id, p.version"
    )
}

/// A proposal as the admin API writes it.
fn proposal_json(row: &tokio_postgres::Row) -> Result<Value> {
    let rates: String = row.try_get(6)?;
    let rates: Value = serde_json::from_str(&rates)
        .map_err(|_| "a price proposal's stored rates are unreadable")?;
    Ok(json!({
        "id": row.try_get::<_, i64>(0)?,
        "route_id": row.try_get::<_, i64>(1)?,
        "model": row.try_get::<_, String>(2)?,
        "server_label": row.try_get::<_, String>(3)?,
        "upstream_provider": row.try_get::<_, String>(4)?,
        "upstream_model": row.try_get::<_, String>(5)?,
        "rates": rates,
        "effective_at": row.try_get::<_, Option<String>>(7)?,
        "based_on": row.try_get::<_, Option<i64>>(8)?,
        "proposed_by": row.try_get::<_, String>(9)?,
        "proposed_by_kind": row.try_get::<_, String>(10)?,
        "proposed_at": row.try_get::<_, String>(11)?,
        "source": {
            "kind": row.try_get::<_, String>(12)?,
            "url": row.try_get::<_, Option<String>>(13)?,
            "read_at": row.try_get::<_, Option<String>>(14)?,
            "evidence_sha256": row.try_get::<_, Option<String>>(15)?,
        },
        "evidence": row.try_get::<_, Option<String>>(16)?,
        "status": row.try_get::<_, String>(17)?,
        "decided_by": row.try_get::<_, Option<String>>(18)?,
        "decided_by_kind": row.try_get::<_, Option<String>>(19)?,
        "decided_at": row.try_get::<_, Option<String>>(20)?,
        "price_version_id": row.try_get::<_, Option<i64>>(21)?,
        "version": row.try_get::<_, i64>(22)?,
    }))
}

/// A proposal as it is now, within the transaction.
pub(super) async fn proposal_in(transaction: &Transaction<'_>, id: i64) -> Result<Value> {
    let row = transaction
        .query_opt(
            &format!(
                "SELECT {} FROM price_proposals p JOIN provider_routes r ON r.id = p.route_id
                 WHERE p.id = $1",
                proposal_columns()
            ),
            &[&id],
        )
        .await?
        .ok_or(StoreError::NotFound("no price proposal has this id"))?;
    proposal_json(&row)
}

/// A new proposal.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewProposal {
    pub route_id: i64,
    /// The id of the route's most recently saved version, as read; none if it had none.
    pub based_on: Option<i64>,
    /// When it is to take effect; when it is approved, if left out.
    pub effective_at: Option<String>,
    pub rates: Vec<NewRate>,
    pub source: Option<Source>,
    /// The evidence as text, such as the lines of a pricing page the rates come from.
    pub evidence: Option<String>,
}

/// What a new proposal holds, checked.
struct Proposed<'a> {
    route: i64,
    based_on: Option<i64>,
    effective_at: Option<String>,
    rates: CheckedRates,
    source: CheckedSource,
    evidence: Option<String>,
    proposed_by: &'a str,
    proposed_by_kind: &'a str,
}

/// Evidence text: at most [`MAX_EVIDENCE_BYTES`], without NUL characters, which the database
/// cannot store.
fn checked_evidence(evidence: Option<&str>) -> Result<Option<String>> {
    match evidence {
        Some(text) if text.len() > MAX_EVIDENCE_BYTES || text.contains('\0') => {
            Err(StoreError::Invalid(format!(
                "evidence must be text of at most {MAX_EVIDENCE_BYTES} bytes without NUL \
                 characters"
            )))
        }
        other => Ok(other.map(str::to_owned)),
    }
}

/// Saves a proposal, if the route's latest version is still the one it was compared with, and
/// records the change. Returns the proposal as saved.
async fn insert_proposal(
    transaction: &Transaction<'_>,
    actor: &Actor,
    proposed: &Proposed<'_>,
) -> Result<Value> {
    // Locked against removal; a version saved meanwhile waits, or is waited for.
    let found = transaction
        .query_opt(
            "SELECT 1 FROM provider_routes WHERE id = $1 FOR KEY SHARE",
            &[&proposed.route],
        )
        .await?;
    if found.is_none() {
        return Err(StoreError::NotFound("no provider route has this id"));
    }
    let latest = latest_version(transaction, proposed.route).await?;
    if latest != proposed.based_on {
        let mut current = match latest {
            Some(id) => version_in(transaction, id)
                .await?
                .json(Standing::Superseded),
            None => Value::Null,
        };
        if let Some(object) = current.as_object_mut() {
            object.remove("standing");
        }
        return Err(StoreError::Conflict(
            "the route's price has changed since it was read; read it again and give the latest \
             version's id as based_on",
            current,
        ));
    }
    let (kinds, conditions, amounts) = &proposed.rates;
    check_kinds(transaction, kinds).await?;
    let (source_kind, url, read_at, digest) = &proposed.source;
    let id: i64 = transaction
        .query_one(
            "INSERT INTO price_proposals (route_id, rates, effective_at, based_on, proposed_by,
                                          proposed_by_kind, source_kind, source_url,
                                          source_read_at, evidence_sha256, evidence)
             SELECT $1,
                    (SELECT jsonb_agg(jsonb_build_object('kind', kind,
                                                         'condition', condition::jsonb,
                                                         'rate', rate) ORDER BY place)
                     FROM unnest($2::text[], $3::text[], $4::text[])
                          WITH ORDINALITY AS given (kind, condition, rate, place)),
                    $5::text::timestamptz, $6, $7, $8, $9, $10, $11::text::timestamptz, $12, $13
             RETURNING id",
            &[
                &proposed.route,
                kinds,
                conditions,
                amounts,
                &proposed.effective_at,
                &proposed.based_on,
                &proposed.proposed_by,
                &proposed.proposed_by_kind,
                source_kind,
                url,
                read_at,
                digest,
                &proposed.evidence,
            ],
        )
        .await?
        .try_get(0)?;
    let after = proposal_in(transaction, id).await?;
    record_change(
        transaction,
        actor,
        "price_proposal.create",
        ("price_proposal", &id.to_string()),
        None,
        Some(&after),
    )
    .await?;
    Ok(after)
}

/// Submits a proposal by `actor`.
pub async fn propose(
    transaction: &Transaction<'_>,
    actor: &Actor,
    proposal: &NewProposal,
) -> Result<Value> {
    let proposed = Proposed {
        route: proposal.route_id,
        based_on: proposal.based_on,
        effective_at: checked_effective_at(proposal.effective_at.as_deref())?,
        rates: checked_rates(&proposal.rates)?,
        source: match &proposal.source {
            Some(source) => source.checked()?,
            None => ("person".to_owned(), None, None, None),
        },
        evidence: checked_evidence(proposal.evidence.as_deref())?,
        proposed_by: &actor.id,
        proposed_by_kind: actor.kind.name(),
    };
    insert_proposal(transaction, actor, &proposed).await
}

/// A decision on one proposal.
enum Decision<'a> {
    /// Approve it, effective at this time if given, else at the proposal's, else two seconds
    /// from now.
    Approve(Option<&'a str>),
    Reject,
}

/// One proposal's rates as stored.
#[derive(Deserialize)]
struct StoredRate {
    kind: String,
    condition: Value,
    rate: String,
}

/// Decides proposal `id`, if it is still at `version` and pending, and was not proposed by
/// `actor`. Returns the proposal as decided and, when approved, the version it saved.
async fn decide(
    transaction: &Transaction<'_>,
    actor: &Actor,
    id: i64,
    version: i64,
    decision: &Decision<'_>,
) -> Result<Value> {
    // The route is locked before the proposal, in the same order as saving a version, so two
    // decisions on one route wait for each other instead of deadlocking.
    let route: Option<i64> = transaction
        .query_opt("SELECT route_id FROM price_proposals WHERE id = $1", &[&id])
        .await?
        .map(|row| row.try_get(0))
        .transpose()?;
    if let Some(route) = route {
        transaction
            .execute(
                "SELECT 1 FROM provider_routes WHERE id = $1 FOR UPDATE",
                &[&route],
            )
            .await?;
    }
    let row = transaction
        .query_opt(
            &format!(
                "SELECT {} FROM price_proposals p JOIN provider_routes r ON r.id = p.route_id
                 WHERE p.id = $1 FOR UPDATE OF p",
                proposal_columns()
            ),
            &[&id],
        )
        .await?
        .ok_or(StoreError::NotFound("no price proposal has this id"))?;
    let before = proposal_json(&row)?;
    if before["version"] != version {
        return Err(StoreError::Conflict(
            "the price proposal has changed since it was read; read it again",
            before,
        ));
    }
    if before["status"] != "pending" {
        return Err(StoreError::Conflict(
            "the price proposal has already been decided or superseded",
            before,
        ));
    }
    let proposed_by: String = row.try_get(9)?;
    if proposed_by == actor.id {
        return Err(StoreError::Refused(
            "own_proposal",
            "Nobody approves or rejects their own price proposal: another platform admin, or \
             an agent with the approve_prices permission, must decide it.",
        ));
    }
    let (action, version_json) = match decision {
        Decision::Approve(effective_at) => {
            let stored: Vec<StoredRate> = serde_json::from_value(before["rates"].clone())
                .map_err(|_| "a price proposal's stored rates are unreadable")?;
            let rates: CheckedRates = (
                stored.iter().map(|rate| rate.kind.clone()).collect(),
                stored
                    .iter()
                    .map(|rate| rate.condition.to_string())
                    .collect(),
                stored.iter().map(|rate| rate.rate.clone()).collect(),
            );
            let effective_at = match effective_at {
                Some(text) => checked_effective_at(Some(text))?,
                None => before["effective_at"].as_str().map(str::to_owned),
            };
            let proposed_by_kind: String = row.try_get(10)?;
            let saved = insert_version(
                transaction,
                actor,
                row.try_get(1)?,
                row.try_get(8)?,
                effective_at.as_deref(),
                &rates,
                &Provenance {
                    set_by: &proposed_by,
                    set_by_kind: &proposed_by_kind,
                    source: (
                        row.try_get(12)?,
                        row.try_get(13)?,
                        before["source"]["read_at"].as_str().map(str::to_owned),
                        row.try_get(15)?,
                    ),
                    approval: Some((&actor.id, id)),
                },
            )
            .await?;
            let version_id = saved["id"].as_i64();
            transaction
                .execute(
                    "UPDATE price_proposals
                     SET status = 'approved', decided_by = $2, decided_by_kind = $3,
                         decided_at = now(), price_version_id = $4, version = version + 1
                     WHERE id = $1",
                    &[&id, &actor.id, &actor.kind.name(), &version_id],
                )
                .await?;
            ("price_proposal.approve", saved)
        }
        Decision::Reject => {
            transaction
                .execute(
                    "UPDATE price_proposals
                     SET status = 'rejected', decided_by = $2, decided_by_kind = $3,
                         decided_at = now(), version = version + 1
                     WHERE id = $1",
                    &[&id, &actor.id, &actor.kind.name()],
                )
                .await?;
            ("price_proposal.reject", Value::Null)
        }
    };
    let after = proposal_in(transaction, id).await?;
    record_change(
        transaction,
        actor,
        action,
        ("price_proposal", &id.to_string()),
        Some(&before),
        Some(&after),
    )
    .await?;
    Ok(json!({"proposal": after, "price_version": version_json}))
}

/// A rate as written in a decimal string, with trailing zeros after the point and leading zeros
/// before it removed, so `3.00` and `3` compare equal.
fn normalized(rate: &str) -> String {
    let (whole, fraction) = rate.split_once('.').unwrap_or((rate, ""));
    let whole = whole.trim_start_matches('0');
    let fraction = fraction.trim_end_matches('0');
    match (whole.is_empty(), fraction.is_empty()) {
        (true, true) => "0".to_owned(),
        (_, true) => whole.to_owned(),
        (true, false) => format!("0.{fraction}"),
        (false, false) => format!("{whole}.{fraction}"),
    }
}

/// The proposed rates against the current ones, rate by rate: each kind and condition in
/// either, with its current and proposed rate and whether it is added, removed, changed or
/// unchanged.
fn differences(current: &Value, proposed: &Value) -> Value {
    let rates = |value: &Value| -> Vec<(Value, Value, String)> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .map(|rate| {
                (
                    rate["kind"].clone(),
                    rate["condition"].clone(),
                    rate["rate"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect()
    };
    let (current, proposed) = (rates(current), rates(proposed));
    let find = |list: &[(Value, Value, String)], kind: &Value, condition: &Value| {
        list.iter()
            .find(|(other_kind, other_condition, _)| {
                other_kind == kind && other_condition == condition
            })
            .map(|(_, _, rate)| rate.clone())
    };
    let mut found = Vec::new();
    for (kind, condition, rate) in &proposed {
        let now = find(&current, kind, condition);
        let change = match &now {
            None => "added",
            Some(now) if normalized(now) == normalized(rate) => "unchanged",
            Some(_) => "changed",
        };
        found.push(json!({
            "kind": kind, "condition": condition, "current": now, "proposed": rate,
            "change": change,
        }));
    }
    for (kind, condition, rate) in &current {
        if find(&proposed, kind, condition).is_none() {
            found.push(json!({
                "kind": kind, "condition": condition, "current": rate, "proposed": null,
                "change": "removed",
            }));
        }
    }
    found.into()
}

// Importing agentgateway's price lists.

/// A price list in agentgateway's format: `{"providers": {provider: {"models": {model:
/// entry}}}}`, each entry with `rates` and optional `tiers`.
#[derive(Debug, Default, Deserialize)]
struct GatewayCatalog {
    #[serde(default)]
    metadata: Value,
    #[serde(default)]
    providers: BTreeMap<String, GatewayProvider>,
}

#[derive(Debug, Default, Deserialize)]
struct GatewayProvider {
    #[serde(default)]
    models: BTreeMap<String, Value>,
}

impl GatewayCatalog {
    fn entry(&self, provider: &str, model: &str) -> Option<&Value> {
        self.providers.get(provider)?.models.get(model)
    }
}

/// agentgateway's per-million-token rate fields and the rate kinds they become.
const TOKEN_RATES: [(&str, &str); 7] = [
    ("input", "input_text"),
    ("output", "output"),
    ("cacheRead", "cache_read"),
    ("cacheWrite", "cache_write"),
    ("reasoning", "reasoning"),
    ("inputAudio", "input_audio"),
    ("outputAudio", "output_audio"),
];

/// A rate written as agentgateway writes it: a decimal string, or a number in a deployment's
/// own entries.
fn rate_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// A rate per minute as a rate per second: divided by 60 and rounded, halves up, to the twelve
/// decimal places a rate may have. None if `text` is not a plain decimal of at most twelve.
fn per_second(text: &str) -> Option<String> {
    const PLACES: usize = 12;
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty()
        || whole.len() > 9
        || fraction.len() > PLACES
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let scaled: u128 = format!("{whole}{fraction:0<PLACES$}").parse().ok()?;
    let per_second = (scaled + 30) / 60;
    let digits = format!("{per_second:0>13}");
    let (whole, fraction) = digits.split_at(digits.len() - PLACES);
    let fraction = fraction.trim_end_matches('0');
    Some(if fraction.is_empty() {
        whole.to_owned()
    } else {
        format!("{whole}.{fraction}")
    })
}

/// The rates of one agentgateway entry with the condition they apply under, later ones
/// replacing earlier ones of the same kind and condition. Fields with no rate kind (such as the
/// 1-hour cache write rate or a per-page rate) are left out.
fn rates_of(rates: &Value, condition: &Value, into: &mut BTreeMap<(String, String), NewRate>) {
    let mut add = |kind: &str, rate: String| {
        let checked = super::prices::Condition {
            service_tier: condition["service_tier"].as_str().map(str::to_owned),
            min_input_tokens: condition["min_input_tokens"].as_i64(),
            image_size: None,
            image_quality: None,
        };
        into.insert(
            (kind.to_owned(), condition.to_string()),
            NewRate {
                kind: kind.to_owned(),
                rate,
                condition: checked,
            },
        );
    };
    for (field, kind) in TOKEN_RATES {
        if let Some(rate) = rate_text(&rates[field]) {
            add(kind, rate);
        }
    }
    if let Some(rate) = rate_text(&rates["perAudioMinute"]).and_then(|rate| per_second(&rate)) {
        add("audio_seconds", rate);
    }
}

/// The price several agentgateway entries for one model give together, each laid over the ones
/// before it as agentgateway lays a deployment's entry over its built-in one: base rates field by
/// field, and tiers by service tier, an entry's tiers for a service tier replacing every earlier
/// tier for it. Base rates apply to every request, and each tier's rates under its service tier
/// and, for `contextOver: n`, at least n + 1 input tokens. `Ok(None)` if they give no rate this
/// service knows; an error if a tier's condition is unreadable, since leaving it out would apply
/// the tier's rates to more requests.
fn merged_rates(entries: &[&Value]) -> std::result::Result<Option<Vec<NewRate>>, ()> {
    let mut found = BTreeMap::new();
    let mut tiers: Vec<&Value> = Vec::new();
    for entry in entries {
        rates_of(&entry["rates"], &json!({}), &mut found);
        let given: Vec<&Value> = match &entry["tiers"] {
            Value::Null => Vec::new(),
            Value::Array(given) => given.iter().collect(),
            _ => return Err(()),
        };
        tiers.retain(|tier| {
            given
                .iter()
                .all(|other| other["serviceTier"] != tier["serviceTier"])
        });
        tiers.extend(given);
    }
    for tier in tiers {
        let mut condition = serde_json::Map::new();
        match &tier["serviceTier"] {
            Value::Null => {}
            Value::String(service_tier) => {
                condition.insert("service_tier".to_owned(), service_tier.as_str().into());
            }
            _ => return Err(()),
        }
        match &tier["contextOver"] {
            Value::Null => {}
            over => match over.as_i64() {
                Some(over) if over > 0 => {
                    condition.insert("min_input_tokens".to_owned(), (over + 1).into());
                }
                Some(0) => {}
                _ => return Err(()),
            },
        }
        rates_of(&tier["rates"], &Value::Object(condition), &mut found);
    }
    Ok((!found.is_empty()).then(|| found.into_values().collect()))
}

/// What to import from: the deployment's own `modelCatalog` entries, in agentgateway's format.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Import {
    pub deployment_catalog: Option<Value>,
}

/// The built-in price list as the service holds it.
fn built_in() -> Result<GatewayCatalog> {
    serde_json::from_slice(&built_in_text()?).map_err(|_| {
        StoreError::Database("agentgateway's built-in price list is unreadable".into())
    })
}

/// The name the built-in price list proposes under.
fn built_in_name() -> String {
    format!("agentgateway {BUILT_IN_RELEASE} built-in price list")
}

/// Imports both price lists as proposals for every route with no price and no pending
/// proposal. Returns the proposals made and, for each other route, why none was made.
pub async fn import(
    transaction: &Transaction<'_>,
    actor: &Actor,
    import: &Import,
) -> Result<Value> {
    let deployment: GatewayCatalog = match &import.deployment_catalog {
        Some(catalog) => serde_json::from_value(catalog.clone()).map_err(|_| {
            StoreError::Invalid(
                "deployment_catalog must be agentgateway's model catalog format: {\"providers\": \
                 {provider: {\"models\": {model: {\"rates\": {...}, \"tiers\": [...]}}}}}"
                    .to_owned(),
            )
        })?,
        None => GatewayCatalog::default(),
    };
    let built_in = built_in()?;
    let built_in_name = built_in_name();
    let built_in_url = format!(
        "https://github.com/agentgateway/agentgateway/blob/{BUILT_IN_RELEASE}/catalog/model-catalog.json"
    );
    let built_in_read_at = built_in.metadata["generatedAt"]
        .as_str()
        .and_then(|text| text.parse::<jiff::Timestamp>().ok())
        .map(|time| time.to_string());
    // Locked against a version saved and against another import meanwhile, so each route gets
    // at most one imported proposal.
    let routes = transaction
        .query(
            "SELECT r.id, r.upstream_provider, r.upstream_model,
                    EXISTS (SELECT 1 FROM price_versions v WHERE v.route_id = r.id),
                    EXISTS (SELECT 1 FROM price_proposals p
                            WHERE p.route_id = r.id AND p.status = 'pending')
             FROM provider_routes r ORDER BY r.id FOR NO KEY UPDATE OF r",
            &[],
        )
        .await?;
    let (mut created, mut skipped) = (Vec::new(), Vec::new());
    for route in &routes {
        let id: i64 = route.try_get(0)?;
        let provider: String = route.try_get(1)?;
        let model: String = route.try_get(2)?;
        let skip = |reason: &str| json!({"route_id": id, "reason": reason});
        if route.try_get::<_, bool>(3)? {
            skipped.push(skip("priced"));
            continue;
        }
        if route.try_get::<_, bool>(4)? {
            skipped.push(skip("proposal_pending"));
            continue;
        }
        let from_built_in = built_in.entry(&provider, &model);
        let from_deployment = deployment.entry(&provider, &model);
        let entries: Vec<&Value> = from_built_in
            .iter()
            .chain(&from_deployment)
            .copied()
            .collect();
        if entries.is_empty() {
            skipped.push(skip("not_in_catalog"));
            continue;
        }
        let rates = match merged_rates(&entries) {
            Ok(Some(rates)) => rates,
            Ok(None) => {
                skipped.push(skip("no_rates"));
                continue;
            }
            Err(()) => {
                skipped.push(skip("unreadable_rates"));
                continue;
            }
        };
        let Ok(rates) = checked_rates(&rates) else {
            skipped.push(skip("unreadable_rates"));
            continue;
        };
        let evidence =
            json!({"built_in": from_built_in, "deployment": from_deployment}).to_string();
        let digest: String = Sha256::digest(evidence.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let Ok(evidence) = checked_evidence(Some(&evidence)) else {
            skipped.push(skip("unreadable_rates"));
            continue;
        };
        // Whoever gave the deployment's entry proposes the result; the built-in list alone
        // proposes under its own name.
        let (proposed_by, proposed_by_kind) = if from_deployment.is_some() {
            (actor.id.as_str(), actor.kind.name())
        } else {
            (built_in_name.as_str(), "source")
        };
        let (url, read_at) = if from_built_in.is_some() {
            (Some(built_in_url.clone()), built_in_read_at.clone())
        } else {
            (None, None)
        };
        let proposed = Proposed {
            route: id,
            based_on: None,
            effective_at: None,
            rates,
            source: ("gateway_catalog".to_owned(), url, read_at, Some(digest)),
            evidence,
            proposed_by,
            proposed_by_kind,
        };
        created.push(insert_proposal(transaction, actor, &proposed).await?);
    }
    Ok(json!({"created": created, "skipped": skipped}))
}

// Handlers.

/// A proposal id from the path.
fn proposal_id(text: &str) -> std::result::Result<i64, Response> {
    text.parse().map_err(|_| {
        error(
            StatusCode::NOT_FOUND,
            "not_found",
            "no price proposal has this id",
        )
    })
}

pub(super) async fn list_proposals(
    State(state): State<AdminState>,
    RawQuery(raw): RawQuery,
) -> Response {
    let parameters = answer!(query(raw, &["status", "route_id", "after", "limit"]));
    let limit = answer!(page_size(answer!(number(&parameters, "limit"))).map_err(failed));
    let after = answer!(number(&parameters, "after")).unwrap_or(0);
    let route = answer!(number(&parameters, "route_id"));
    let status = parameters.get("status").map(String::as_str);
    if status.is_some_and(|status| !STATUSES.contains(&status)) {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid",
            "status must be pending, approved, rejected, or superseded",
        );
    }
    let listed = async {
        let client = state.pool.get().await?;
        let rows = client
            .query(
                &format!(
                    "SELECT {} FROM price_proposals p JOIN provider_routes r ON r.id = p.route_id
                     WHERE p.id > $1 AND ($2::text IS NULL OR p.status = $2::text)
                       AND ($3::bigint IS NULL OR p.route_id = $3::bigint)
                     ORDER BY p.id LIMIT $4",
                    proposal_columns()
                ),
                &[&after, &status, &route, &limit],
            )
            .await?;
        rows.iter().map(proposal_json).collect::<Result<Vec<_>>>()
    };
    match listed.await {
        Ok(items) => {
            let next = (items.len() as i64 == limit)
                .then(|| items.last().map(|item| item["id"].clone()))
                .flatten();
            ok(json!({"items": items, "next_after": next}))
        }
        Err(error) => failed(error),
    }
}

pub(super) async fn show_proposal(
    State(state): State<AdminState>,
    Path(id): Path<String>,
) -> Response {
    let id = answer!(proposal_id(&id));
    let shown = async {
        let mut client = state.pool.get().await?;
        let transaction = client.transaction().await?;
        let mut proposal = proposal_in(&transaction, id).await?;
        // Compared with the price charged now, which may differ from the version the proposal
        // followed when that one is still scheduled or another has taken effect since.
        let route = proposal["route_id"].as_i64().unwrap_or_default();
        let current = state
            .prices
            .current()
            .in_effect(route, micros(SystemTime::now()))
            .map_or(Value::Null, |version| version.json(Standing::InEffect));
        proposal["differences"] = differences(&current["rates"], &proposal["rates"]);
        proposal["current"] = current;
        Ok::<_, StoreError>(proposal)
    };
    match shown.await {
        Ok(proposal) => ok(proposal),
        Err(error) => failed(error),
    }
}

pub(super) async fn propose_handler(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    bytes: Bytes,
) -> Response {
    let proposal: NewProposal = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        Ok(Answer::with(
            StatusCode::CREATED,
            propose(transaction, &actor, &proposal).await?,
        ))
    })
    .await
}

/// A decision's body: the proposal's version as read, and for an approval, optionally, when it
/// takes effect instead of the proposal's time.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionBody {
    pub version: i64,
    pub effective_at: Option<String>,
}

pub(super) async fn approve_handler(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Response {
    let id = answer!(proposal_id(&id));
    let decision: DecisionBody = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        Ok(Answer::ok(
            decide(
                transaction,
                &actor,
                id,
                decision.version,
                &Decision::Approve(decision.effective_at.as_deref()),
            )
            .await?,
        ))
    })
    .await
}

/// A rejection's body: the proposal's version as read.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RejectBody {
    pub version: i64,
}

pub(super) async fn reject_handler(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Response {
    let id = answer!(proposal_id(&id));
    let decision: RejectBody = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        Ok(Answer::ok(
            decide(transaction, &actor, id, decision.version, &Decision::Reject).await?,
        ))
    })
    .await
}

/// One proposal to approve, at the version read.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposalRead {
    pub id: i64,
    pub version: i64,
}

/// Proposals to approve together, optionally all taking effect at one time.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BulkApproval {
    pub proposals: Vec<ProposalRead>,
    pub effective_at: Option<String>,
}

/// Approves every proposal of `approval`, in id order, or none.
async fn approve_all(
    transaction: &Transaction<'_>,
    actor: &Actor,
    approval: &BulkApproval,
) -> Result<Value> {
    if approval.proposals.is_empty() || approval.proposals.len() > MAX_BULK {
        return Err(StoreError::Invalid(format!(
            "proposals must list 1 to {MAX_BULK} proposals"
        )));
    }
    let mut by_id: Vec<&ProposalRead> = approval.proposals.iter().collect();
    by_id.sort_by_key(|proposal| proposal.id);
    let distinct: BTreeSet<i64> = by_id.iter().map(|proposal| proposal.id).collect();
    if distinct.len() != by_id.len() {
        return Err(StoreError::Invalid(
            "proposals must list each proposal once".to_owned(),
        ));
    }
    let mut items = Vec::new();
    for proposal in by_id {
        items.push(
            decide(
                transaction,
                actor,
                proposal.id,
                proposal.version,
                &Decision::Approve(approval.effective_at.as_deref()),
            )
            .await?,
        );
    }
    // Each version was given its lead when it was saved; a long batch must not use up the lead
    // of its first versions before it commits.
    let saved: Vec<i64> = items
        .iter()
        .filter_map(|item| item["price_version"]["id"].as_i64())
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
        return Err(StoreError::Invalid(
            "approving these proposals took too long for every price to reach each instance \
             before it applies; approve fewer at once, or give a later effective_at"
                .to_owned(),
        ));
    }
    Ok(json!({"items": items}))
}

pub(super) async fn approve_all_handler(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    bytes: Bytes,
) -> Response {
    let approval: BulkApproval = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        Ok(Answer::ok(
            approve_all(transaction, &actor, &approval).await?,
        ))
    })
    .await
}

pub(super) async fn import_handler(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    bytes: Bytes,
) -> Response {
    let request: Import = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        Ok(Answer::ok(import(transaction, &actor, &request).await?))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_built_in_price_list_is_the_pinned_releases() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let pinned =
            std::fs::read_to_string(format!("{root}/deploy/agentgateway-model-catalog.sha256"))
                .expect("the pinned checksum");
        let (digest, release) = pinned.trim().split_once("  ").expect("digest and release");
        let actual: String = Sha256::digest(built_in_text().expect("readable"))
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(actual, digest, "the list's checksum");
        assert_eq!(release, BUILT_IN_RELEASE);
        let image = std::fs::read_to_string(format!("{root}/deploy/agentgateway.image"))
            .expect("the pinned image");
        assert!(
            image.contains(&format!(":{BUILT_IN_RELEASE}@")),
            "the price list is of the pinned agentgateway release: {image}"
        );
        let catalog = built_in().expect("readable");
        let entry = catalog.entry("openai", "gpt-4o-mini").expect("an entry");
        let rates = merged_rates(&[entry]).expect("readable").expect("rates");
        let checked = checked_rates(&rates).expect("valid rates");
        assert!(checked.0.contains(&"input_text".to_owned()));
        // Every entry's rates are valid rates.
        for provider in catalog.providers.values() {
            for entry in provider.models.values() {
                if let Some(rates) = merged_rates(&[entry]).expect("readable") {
                    checked_rates(&rates).expect("valid rates");
                }
            }
        }
    }

    #[test]
    fn entries_become_rates_with_conditions() {
        let entry = json!({
            "rates": {"input": "0.15", "output": "0.6", "cacheRead": "0.075",
                      "cacheWriteDetails": {"1h": "1"}, "perPage": "1",
                      "perAudioMinute": "0.006"},
            "tiers": [
                {"serviceTier": "priority", "rates": {"input": "0.25"}},
                {"contextOver": 200000, "rates": {"input": 0.3}},
            ],
        });
        let rates = checked_rates(&merged_rates(&[&entry]).expect("readable").expect("rates"))
            .expect("valid");
        let found: Vec<(String, String, String)> = rates
            .0
            .into_iter()
            .zip(rates.1)
            .zip(rates.2)
            .map(|((kind, condition), rate)| (kind, condition, rate))
            .collect();
        let expected = |kind: &str, condition: &str, rate: &str| {
            (kind.to_owned(), condition.to_owned(), rate.to_owned())
        };
        assert_eq!(
            found,
            [
                expected("audio_seconds", "{}", "0.0001"),
                expected("cache_read", "{}", "0.075"),
                expected("input_text", r#"{"min_input_tokens":200001}"#, "0.3"),
                expected("input_text", r#"{"service_tier":"priority"}"#, "0.25"),
                expected("input_text", "{}", "0.15"),
                expected("output", "{}", "0.6"),
            ]
        );
        assert!(matches!(
            merged_rates(&[&json!({"rates": {"perPage": "1"}})]),
            Ok(None)
        ));
        // A condition that cannot be read is refused, not left out.
        for tier in [
            json!({"contextOver": "200000", "rates": {"input": "5"}}),
            json!({"serviceTier": 1, "rates": {"input": "5"}}),
        ] {
            let entry = json!({"rates": {"input": "1"}, "tiers": [tier]});
            assert!(merged_rates(&[&entry]).is_err(), "{entry}");
        }
    }

    #[test]
    fn a_deployment_entry_is_laid_over_the_built_in_one() {
        let built_in = json!({
            "rates": {"input": "1", "output": "2"},
            "tiers": [
                {"serviceTier": "priority", "rates": {"input": "3"}},
                {"serviceTier": "flex", "rates": {"input": "0.5", "output": "1"}},
                {"serviceTier": "flex", "contextOver": 1000, "rates": {"input": "0.7"}},
            ],
        });
        // A tier for flex with no rates replaces both built-in flex tiers: flex requests pay the
        // base rates.
        let deployment = json!({
            "rates": {"input": "0.5"},
            "tiers": [{"serviceTier": "flex", "rates": {}}],
        });
        let rates = checked_rates(
            &merged_rates(&[&built_in, &deployment])
                .expect("readable")
                .expect("rates"),
        )
        .expect("valid");
        let found: Vec<(String, String, String)> = rates
            .0
            .into_iter()
            .zip(rates.1)
            .zip(rates.2)
            .map(|((kind, condition), rate)| (kind, condition, rate))
            .collect();
        let expected = |kind: &str, condition: &str, rate: &str| {
            (kind.to_owned(), condition.to_owned(), rate.to_owned())
        };
        assert_eq!(
            found,
            [
                expected("input_text", r#"{"service_tier":"priority"}"#, "3"),
                expected("input_text", "{}", "0.5"),
                expected("output", "{}", "2"),
            ]
        );
    }

    #[test]
    fn rates_per_minute_become_rates_per_second() {
        assert_eq!(per_second("0.006").as_deref(), Some("0.0001"));
        assert_eq!(per_second("60").as_deref(), Some("1"));
        assert_eq!(per_second("0").as_deref(), Some("0"));
        // One sixtieth of a millionth, rounded to twelve places.
        assert_eq!(per_second("0.000001").as_deref(), Some("0.000000016667"));
        for bad in ["", ".5", "1e3", "-1", "0.0000000000001"] {
            assert_eq!(per_second(bad), None, "{bad}");
        }
    }

    #[test]
    fn differences_compare_rate_by_rate() {
        let current = json!([
            {"kind": "input_text", "unit": "per_million_tokens", "condition": {}, "rate": "3.00"},
            {"kind": "output", "unit": "per_million_tokens", "condition": {}, "rate": "15"},
            {"kind": "cache_read", "unit": "per_million_tokens", "condition": {}, "rate": "0.3"},
        ]);
        let proposed = json!([
            {"kind": "input_text", "condition": {}, "rate": "3"},
            {"kind": "output", "condition": {}, "rate": "12"},
            {"kind": "output", "condition": {"service_tier": "priority"}, "rate": "20"},
        ]);
        let changes: Vec<(String, Value)> = differences(&current, &proposed)
            .as_array()
            .expect("a list")
            .iter()
            .map(|item| {
                (
                    item["change"].as_str().expect("text").to_owned(),
                    item["kind"].clone(),
                )
            })
            .collect();
        assert_eq!(
            changes,
            [
                ("unchanged".to_owned(), json!("input_text")),
                ("changed".to_owned(), json!("output")),
                ("added".to_owned(), json!("output")),
                ("removed".to_owned(), json!("cache_read")),
            ]
        );
        assert_eq!(normalized("003.1200"), "3.12");
        assert_eq!(normalized("0.000"), "0");
    }

    #[test]
    fn evidence_is_bounded_text() {
        assert!(checked_evidence(Some("a page")).is_ok());
        assert!(checked_evidence(Some("a\0b")).is_err());
        assert!(checked_evidence(Some(&"x".repeat(MAX_EVIDENCE_BYTES + 1))).is_err());
    }
}
