//! Trusted price sources: upstream price lists read on a schedule, whose prices are saved as new
//! price versions of their own provider's routes without review.
//!
//! Version 1 has one kind, OpenRouter's model listing (`GET /api/v1/models`, public, no
//! credential), trusted only for provider routes whose upstream provider is `openrouter`. Each
//! source is named in the settings (`[price_sources.<name>]`); every instance runs the same loop,
//! and a run is claimed in the database, so exactly one instance runs each due time (see
//! [`crate::admin::sources`]). An instance that stops mid-run leaves a lease that expires, after
//! which another instance runs it again.
//!
//! A run reads the listing, maps each route's entry (by the route's upstream model name) to rates,
//! and saves a new version when the rates differ from the route's latest version. A listing that
//! cannot be read fails the run; a route of an approved model missing from the listing is
//! flagged as dropped. Either way, routes keep their last price.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use deadpool_postgres::Pool;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::Error;
use crate::admin::auth::{HttpsClient, https_client};
use crate::metrics::{Metrics, SourceLabels};

/// OpenRouter's model listing.
pub const OPENROUTER_LISTING: &str = "https://openrouter.ai/api/v1/models";

/// How often each instance looks for a due run.
const TICK: Duration = Duration::from_secs(1);

/// How long a claimed run may take before another instance may take it over.
pub const LEASE: Duration = Duration::from_secs(300);

/// The longest reading the listing may take, answer included.
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);

/// The largest listing read, in bytes. OpenRouter's is several hundred kilobytes.
const MAX_LISTING_BYTES: usize = 64 * 1024 * 1024;

/// The longest interval between runs: one week.
const MAX_INTERVAL_SECONDS: u64 = 7 * 86_400;

/// The most digits a rate may have before and after its decimal point, as for a price saved
/// through the admin API.
const MAX_WHOLE_DIGITS: usize = 9;
const MAX_FRACTION_DIGITS: usize = 12;

/// The kinds of trusted list.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    /// OpenRouter's model listing, for routes whose upstream provider is `openrouter`.
    Openrouter,
}

impl SourceKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Openrouter => "openrouter",
        }
    }

    /// The upstream provider whose routes the list prices.
    pub fn provider(self) -> &'static str {
        match self {
            Self::Openrouter => "openrouter",
        }
    }
}

/// One `[price_sources.<name>]` entry of the settings.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SourceSettings {
    pub kind: SourceKind,
    /// The listing's address; OpenRouter's own by default.
    #[serde(default = "default_url")]
    pub url: String,
    /// How often to read it, in seconds; hourly by default.
    #[serde(default = "default_interval")]
    pub interval_seconds: u64,
}

fn default_url() -> String {
    OPENROUTER_LISTING.to_owned()
}

fn default_interval() -> u64 {
    3_600
}

/// A source's name: 1 to 64 lowercase letters, digits, underscores, or hyphens. It is recorded
/// as who set each version the source saves.
fn is_source_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_-".contains(&byte))
}

impl SourceSettings {
    /// Refuses a bad name, address or interval.
    pub fn checked(&self, name: &str) -> Result<(), Error> {
        if !is_source_name(name) {
            return Err(
                "the name must be 1 to 64 lowercase letters, digits, underscores, or hyphens"
                    .into(),
            );
        }
        // The parser's message can quote the URL, so it is not passed on.
        let valid = reqwest::Url::parse(&self.url).ok().is_some_and(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.host_str().is_some_and(|host| !host.is_empty())
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none()
        }) && self.url.len() <= 2_048
            && self.url.bytes().all(|byte| byte.is_ascii_graphic());
        if !valid {
            return Err(
                "url must be an http or https address with a host, and without a user \
                        name, password, or fragment"
                    .into(),
            );
        }
        if !(1..=MAX_INTERVAL_SECONDS).contains(&self.interval_seconds) {
            return Err(
                format!("interval_seconds must be from 1 to {MAX_INTERVAL_SECONDS}").into(),
            );
        }
        Ok(())
    }
}

/// A rate a listing entry maps to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappedRate {
    pub kind: &'static str,
    /// `{}`, or `{"min_input_tokens": n}` for a long-prompt tier.
    pub condition: Value,
    /// US dollars per the kind's unit, as a plain decimal without needless zeros.
    pub rate: String,
}

/// What a listing entry's prices map to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mapped {
    pub rates: Vec<MappedRate>,
    /// The fields with a price the mapping does not know, which are not applied.
    pub not_applied: Vec<String>,
}

/// How a listing's price field maps to a rate kind.
struct Field {
    name: &'static str,
    kind: &'static str,
    /// The listing gives US dollars per token, stored per million tokens.
    per_token: bool,
}

/// The listing's price fields the mapping knows. OpenRouter gives every price in US dollars, per
/// token, per request, or per web search.
const FIELDS: [Field; 10] = [
    Field {
        name: "prompt",
        kind: "input_text",
        per_token: true,
    },
    Field {
        name: "completion",
        kind: "output",
        per_token: true,
    },
    Field {
        name: "input_cache_read",
        kind: "cache_read",
        per_token: true,
    },
    Field {
        name: "input_cache_write",
        kind: "cache_write",
        per_token: true,
    },
    Field {
        name: "internal_reasoning",
        kind: "reasoning",
        per_token: true,
    },
    Field {
        name: "audio",
        kind: "input_audio",
        per_token: true,
    },
    Field {
        name: "audio_output",
        kind: "output_audio",
        per_token: true,
    },
    Field {
        name: "image_output",
        kind: "output_image",
        per_token: true,
    },
    Field {
        name: "request",
        kind: "requests",
        per_token: false,
    },
    Field {
        name: "web_search",
        kind: "web_searches",
        per_token: false,
    },
];

/// Why an entry's prices could not be mapped at all.
pub const NO_FIXED_PRICE: &str = "no_fixed_price";
pub const UNREADABLE_PRICE: &str = "unreadable_price";

/// A price as plain text: a JSON string, or a number as written.
fn price_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// A non-negative plain decimal (`3`, `0.15`) moved `shift` places to the left of the point
/// (multiplied by ten to the `shift`), written without needless zeros; `None` for anything else,
/// including a negative number or an exponent.
pub fn shifted(text: &str, shift: usize) -> Option<String> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty()
        || !whole.bytes().all(|byte| byte.is_ascii_digit())
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        || (text.contains('.') && fraction.is_empty())
    {
        return None;
    }
    let mut digits = format!("{whole}{fraction}");
    let point = whole.len() + shift;
    if digits.len() < point {
        digits.push_str(&"0".repeat(point - digits.len()));
    }
    let (whole, fraction) = digits.split_at(point);
    let whole = whole.trim_start_matches('0');
    let fraction = fraction.trim_end_matches('0');
    Some(match (whole.is_empty(), fraction.is_empty()) {
        (true, true) => "0".to_owned(),
        (true, false) => format!("0.{fraction}"),
        (false, true) => whole.to_owned(),
        (false, false) => format!("{whole}.{fraction}"),
    })
}

/// A rate as [`shifted`] writes it, from a decimal as the database writes it (`3.000000`).
pub fn normalized(text: &str) -> String {
    shifted(text, 0).unwrap_or_else(|| text.to_owned())
}

/// Whether a normalized rate fits the digits a rate may have.
fn fits(rate: &str) -> bool {
    let (whole, fraction) = rate.split_once('.').unwrap_or((rate, ""));
    whole.len() <= MAX_WHOLE_DIGITS && fraction.len() <= MAX_FRACTION_DIGITS
}

/// The rate of `field` from the listing's `value`; `Err` when it cannot be read or is out of
/// range.
fn field_rate(field: &Field, value: &Value) -> Result<String, &'static str> {
    let text = price_text(value).ok_or(UNREADABLE_PRICE)?;
    if text == "-1" && field.per_token && ["prompt", "completion"].contains(&field.name) {
        // Routers such as openrouter/auto list -1: they bill at the prices of the models they
        // call, so they have no price of their own.
        return Err(NO_FIXED_PRICE);
    }
    let rate = shifted(&text, if field.per_token { 6 } else { 0 }).ok_or(UNREADABLE_PRICE)?;
    if !fits(&rate) {
        return Err(UNREADABLE_PRICE);
    }
    Ok(rate)
}

/// Whether a price value is zero, so leaving it out loses nothing.
fn is_zero(value: &Value) -> bool {
    price_text(value)
        .and_then(|text| shifted(&text, 0))
        .is_some_and(|rate| rate == "0")
}

/// Maps a listing entry's `pricing` object to rates.
///
/// `prompt` and `completion` must be given. Every known field given is applied, zero included
/// (free), except a zero `internal_reasoning`: OpenRouter writes that for models that bill
/// reasoning tokens as output, and a zero reasoning rate would make them free. Each `overrides` entry whose only
/// condition is `min_prompt_tokens` becomes rates for requests with more prompt tokens than that;
/// an entry with any other condition (such as a time window), or a price field the mapping does
/// not know, is not applied. Fields with a non-zero price the mapping does not know, and a
/// discount, are listed in [`Mapped::not_applied`].
pub fn map_pricing(pricing: &Value) -> Result<Mapped, &'static str> {
    let pricing = pricing.as_object().ok_or(UNREADABLE_PRICE)?;
    let mut mapped = Mapped::default();
    for field in &FIELDS {
        let Some(value) = pricing.get(field.name) else {
            if ["prompt", "completion"].contains(&field.name) {
                return Err(UNREADABLE_PRICE);
            }
            continue;
        };
        let rate = field_rate(field, value)?;
        // OpenRouter writes zero reasoning for models that bill reasoning tokens as output; a
        // zero reasoning rate would make them free.
        if field.name != "internal_reasoning" || rate != "0" {
            mapped.rates.push(MappedRate {
                kind: field.kind,
                condition: json!({}),
                rate,
            });
        }
    }
    for (name, value) in pricing {
        if name == "overrides" || FIELDS.iter().any(|field| field.name == name) {
            continue;
        }
        let ignorable = match name.as_str() {
            "discount" => value.as_f64() == Some(0.0) || value.is_null(),
            _ => is_zero(value) || value.is_null(),
        };
        if !ignorable {
            mapped.not_applied.push(name.clone());
        }
    }
    let overrides = match pricing.get("overrides") {
        None | Some(Value::Null) => &Vec::new(),
        Some(Value::Array(overrides)) => overrides,
        Some(_) => return Err(UNREADABLE_PRICE),
    };
    // Several entries may give different prices above one threshold; an entry that prices a
    // kind already priced above the same threshold is not applied.
    let mut priced = BTreeSet::new();
    for (index, entry) in overrides.iter().enumerate() {
        match override_rates(entry)? {
            Some((threshold, rates))
                if rates
                    .iter()
                    .all(|rate| !priced.contains(&(threshold, rate.kind))) =>
            {
                priced.extend(rates.iter().map(|rate| (threshold, rate.kind)));
                mapped.rates.extend(rates);
            }
            _ => mapped.not_applied.push(format!("overrides[{index}]")),
        }
    }
    mapped
        .rates
        .sort_by_cached_key(|rate| (rate.kind, rate.condition.to_string()));
    mapped.not_applied.sort();
    Ok(mapped)
}

/// The rates of one `overrides` entry and its threshold, if its only condition is
/// `min_prompt_tokens` and every other field is a price the mapping knows; `Err` when such an
/// entry has a price that cannot be read, as for the base prices. OpenRouter applies an entry to
/// requests with strictly more prompt tokens than the threshold; a rate's `min_input_tokens` is
/// the fewest a request must have, so it is one more. A zero `internal_reasoning` is left out,
/// as it is from the base prices.
fn override_rates(entry: &Value) -> Result<Option<(i64, Vec<MappedRate>)>, &'static str> {
    let Some(entry) = entry.as_object() else {
        return Ok(None);
    };
    let Some(threshold) = entry.get("min_prompt_tokens") else {
        return Ok(None);
    };
    // A threshold that is given but is not a token count makes the entry unreadable.
    let Some((threshold, least)) = threshold
        .as_i64()
        .and_then(|threshold| Some((threshold, threshold.checked_add(1)?)))
        .filter(|(_, least)| *least >= 1)
    else {
        return Err(UNREADABLE_PRICE);
    };
    let mut rates = Vec::new();
    for (name, value) in entry {
        if name == "min_prompt_tokens" {
            continue;
        }
        let Some(field) = FIELDS.iter().find(|field| field.name == name) else {
            return Ok(None);
        };
        let rate = match field_rate(field, value) {
            Ok(rate) => rate,
            Err(UNREADABLE_PRICE) => return Err(UNREADABLE_PRICE),
            Err(_) => return Ok(None),
        };
        if field.name == "internal_reasoning" && rate == "0" {
            continue;
        }
        rates.push(MappedRate {
            kind: field.kind,
            condition: json!({"min_input_tokens": least}),
            rate,
        });
    }
    Ok((!rates.is_empty()).then_some((threshold, rates)))
}

/// A listing as read: its digest, and each listed model's id with the part of its entry the
/// prices come from, as evidence text.
#[derive(Debug)]
pub struct Listing {
    pub sha256: String,
    /// When it was read, in RFC 3339.
    pub read_at: String,
    /// Each model's `{"id", "pricing"}`, by id; the first entry of an id that is listed twice.
    pub entries: BTreeMap<String, Value>,
}

/// SHA-256 of `bytes`, in lowercase hexadecimal.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Reads a listing's body: a JSON object whose `data` lists models, each with an `id`. The
/// errors are fixed text, never quoting the body.
pub fn read_listing(body: &[u8], read_at: String) -> Result<Listing, String> {
    let document: Value =
        serde_json::from_slice(body).map_err(|_| "the listing is not JSON".to_owned())?;
    let data = document
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| "the listing has no data array".to_owned())?;
    let mut entries = BTreeMap::new();
    for model in data {
        let Some(id) = model.get("id").and_then(Value::as_str) else {
            continue;
        };
        entries
            .entry(id.to_owned())
            .or_insert_with(|| json!({"id": id, "pricing": model.get("pricing").cloned()}));
    }
    Ok(Listing {
        sha256: sha256_hex(body),
        read_at,
        entries,
    })
}

/// Runs every configured source on its schedule.
pub struct Runner {
    pool: Pool,
    metrics: Arc<Metrics>,
    sources: Vec<(String, SourceSettings)>,
    http: HttpsClient,
}

impl Runner {
    /// A runner of `sources`; [`Runner::register`] must have recorded them.
    pub fn new(
        pool: Pool,
        sources: &BTreeMap<String, SourceSettings>,
        metrics: Arc<Metrics>,
    ) -> Result<Self, Error> {
        Ok(Self {
            pool,
            metrics,
            sources: sources
                .iter()
                .map(|(name, settings)| (name.clone(), settings.clone()))
                .collect(),
            http: https_client()?,
        })
    }

    /// Records each source's settings, keeping when its next run is due unless the new interval
    /// brings it closer.
    pub async fn register(&self) -> Result<(), Error> {
        for (name, settings) in &self.sources {
            crate::admin::sources::register(&self.pool, name, settings)
                .await
                .map_err(|error| format!("price source {name} could not be recorded: {error:?}"))?;
        }
        Ok(())
    }

    /// Looks for due runs every second until `stop` completes.
    pub async fn run(self, stop: impl std::future::Future<Output = ()>) {
        tokio::pin!(stop);
        loop {
            tokio::select! {
                () = &mut stop => return,
                () = tokio::time::sleep(TICK) => {}
            }
            for (name, _) in &self.sources {
                tokio::select! {
                    () = &mut stop => return,
                    () = self.run_if_due(name) => {}
                }
            }
            match crate::admin::sources::last_successes(&self.pool).await {
                Ok(successes) => {
                    // A source retired since the last reading is no longer exported.
                    self.metrics.price_source_last_success.clear();
                    for (source, seconds) in successes {
                        self.metrics
                            .price_source_last_success
                            .get_or_create(&SourceLabels { source })
                            .set(seconds);
                    }
                }
                Err(error) => {
                    tracing::warn!(error = ?error, "the price sources' last successes could not be read");
                }
            }
        }
    }

    /// Runs source `name` if it is due and no other instance claimed it first.
    async fn run_if_due(&self, name: &str) {
        let claimed = match crate::admin::sources::claim(&self.pool, name, LEASE).await {
            Ok(Some(claimed)) => claimed,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(source = name, error = ?error, "a price source's run could not be claimed");
                return;
            }
        };
        let read = self
            .fetch(&claimed.url)
            .await
            .and_then(|body| read_listing(&body, jiff::Timestamp::now().to_string()));
        match crate::admin::sources::finish(&self.pool, name, claimed.run, read).await {
            Ok(summary) => {
                tracing::info!(source = name, run = claimed.run, %summary, "price source run finished")
            }
            Err(error) => tracing::warn!(
                source = name,
                run = claimed.run,
                error = ?error,
                "a price source's run could not be recorded; it runs again once its lease ends"
            ),
        }
    }

    /// Reads the listing at `url`. Redirects are not followed. The errors are fixed text, never
    /// quoting the answer.
    async fn fetch(&self, url: &str) -> Result<Bytes, String> {
        use http_body_util::BodyExt;
        let uri: axum::http::Uri = url
            .parse()
            .map_err(|_| "the listing's address is not valid".to_owned())?;
        let request = axum::http::Request::get(uri)
            .header(axum::http::header::ACCEPT, "application/json")
            .header(
                axum::http::header::USER_AGENT,
                "agentgateway-plus-companion",
            )
            .body(http_body_util::Full::default())
            .map_err(|_| "the request could not be built".to_owned())?;
        let read = async {
            let response = self
                .http
                .request(request)
                .await
                .map_err(|_| "the listing could not be reached".to_owned())?;
            let status = response.status();
            if !status.is_success() {
                return Err(format!("the listing answered {}", status.as_u16()));
            }
            let body = http_body_util::Limited::new(response.into_body(), MAX_LISTING_BYTES);
            Ok(body
                .collect()
                .await
                .map_err(|_| "the listing could not be read, or is too large".to_owned())?
                .to_bytes())
        };
        tokio::time::timeout(FETCH_TIMEOUT, read)
            .await
            .map_err(|_| "reading the listing timed out".to_owned())?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rate(kind: &'static str, condition: Value, rate: &str) -> MappedRate {
        MappedRate {
            kind,
            condition,
            rate: rate.to_owned(),
        }
    }

    /// `rates` in the order [`map_pricing`] gives them.
    fn sorted(mut rates: Vec<MappedRate>) -> Vec<MappedRate> {
        rates.sort_by_cached_key(|rate| (rate.kind, rate.condition.to_string()));
        rates
    }

    #[test]
    fn decimals_move_exactly() {
        assert_eq!(shifted("0.000003", 6).as_deref(), Some("3"));
        assert_eq!(shifted("0.00000015", 6).as_deref(), Some("0.15"));
        assert_eq!(
            shifted("0.0000000000000001", 6).as_deref(),
            Some("0.0000000001")
        );
        assert_eq!(shifted("2", 6).as_deref(), Some("2000000"));
        assert_eq!(shifted("0", 6).as_deref(), Some("0"));
        assert_eq!(shifted("0.010", 0).as_deref(), Some("0.01"));
        assert_eq!(shifted("007.500", 0).as_deref(), Some("7.5"));
        assert_eq!(normalized("3.000000"), "3");
        for bad in ["", "-1", "1e-7", ".5", "5.", "1.2.3", "abc", " 1"] {
            assert_eq!(shifted(bad, 6), None, "{bad:?}");
        }
    }

    #[test]
    fn known_fields_map_to_rate_kinds_and_zero_reasoning_is_left_out() {
        let mapped = map_pricing(&json!({
            "prompt": "0.000003",
            "completion": "0.000015",
            "input_cache_read": "0.0000003",
            "input_cache_write": "0.00000375",
            "internal_reasoning": "0",
            "audio": "0.00004",
            "audio_output": "0.00008",
            "image_output": "0.00003",
            "request": "0.001",
            "web_search": "0.01",
            "image": "0",
            "discount": 0,
        }))
        .expect("maps");
        let condition = json!({});
        assert_eq!(
            mapped.rates,
            sorted(vec![
                rate("input_text", condition.clone(), "3"),
                rate("output", condition.clone(), "15"),
                rate("cache_read", condition.clone(), "0.3"),
                rate("cache_write", condition.clone(), "3.75"),
                rate("input_audio", condition.clone(), "40"),
                rate("output_audio", condition.clone(), "80"),
                rate("output_image", condition.clone(), "30"),
                rate("requests", condition.clone(), "0.001"),
                rate("web_searches", condition, "0.01"),
            ])
        );
        assert!(mapped.not_applied.is_empty(), "{:?}", mapped.not_applied);
    }

    #[test]
    fn zero_prices_are_kept_as_free_rates() {
        let mapped = map_pricing(&json!({
            "prompt": "0", "completion": "0", "request": "0", "input_cache_read": "0",
        }))
        .expect("maps");
        assert_eq!(
            mapped.rates,
            sorted(vec![
                rate("input_text", json!({}), "0"),
                rate("output", json!({}), "0"),
                rate("requests", json!({}), "0"),
                rate("cache_read", json!({}), "0"),
            ])
        );
    }

    #[test]
    fn unknown_prices_and_discounts_are_listed_and_not_applied() {
        let mapped = map_pricing(&json!({
            "prompt": "0.000001",
            "completion": "0.000002",
            "image": "0.0012",
            "input_cache_write_1h": "0.000006",
            "discount": 0.1,
        }))
        .expect("maps");
        assert_eq!(mapped.rates.len(), 2);
        assert_eq!(
            mapped.not_applied,
            vec!["discount", "image", "input_cache_write_1h"]
        );
    }

    #[test]
    fn long_prompt_overrides_become_tiers_and_others_are_not_applied() {
        let mapped = map_pricing(&json!({
            "prompt": "0.0000025",
            "completion": "0.00001",
            "overrides": [
                {"min_prompt_tokens": 200000, "prompt": "0.000005", "completion": "0.00002"},
                {"utc_start": 1630, "utc_end": 30, "prompt": "0.000001"},
                {"min_prompt_tokens": 500000, "prompt": "0.00001", "image_token": "0.1"},
                {"min_prompt_tokens": 200000, "prompt": "0.000007"},
                {"min_prompt_tokens": 200000, "input_cache_read": "0.000001",
                 "internal_reasoning": "0"},
            ],
        }))
        .expect("maps");
        assert_eq!(
            mapped.rates,
            sorted(vec![
                rate("input_text", json!({}), "2.5"),
                rate("output", json!({}), "10"),
                rate("output", json!({"min_input_tokens": 200001}), "20"),
                rate("input_text", json!({"min_input_tokens": 200001}), "5"),
                rate("cache_read", json!({"min_input_tokens": 200001}), "1"),
            ])
        );
        assert_eq!(
            mapped.not_applied,
            vec!["overrides[1]", "overrides[2]", "overrides[3]"]
        );
    }

    #[test]
    fn entries_without_a_fixed_or_readable_price_are_not_mapped() {
        assert_eq!(
            map_pricing(&json!({"prompt": "-1", "completion": "-1"})),
            Err(NO_FIXED_PRICE)
        );
        for pricing in [
            json!(null),
            json!({"completion": "0.000001"}),
            json!({"prompt": "free", "completion": "0"}),
            json!({"prompt": "0.000001", "completion": "0", "request": "-0.5"}),
            json!({"prompt": "1e-6", "completion": "0"}),
            json!({"prompt": "0.0000000000000000001", "completion": "0"}),
            json!({"prompt": "0", "completion": "0", "overrides": {}}),
            json!({"prompt": "-bad", "completion": "0"}),
            json!({"prompt": "0", "completion": "0",
                   "overrides": [{"min_prompt_tokens": 200000, "prompt": "cheap"}]}),
            json!({"prompt": "0", "completion": "0",
                   "overrides": [{"min_prompt_tokens": -5, "prompt": "0.000001"}]}),
        ] {
            assert_eq!(map_pricing(&pricing), Err(UNREADABLE_PRICE), "{pricing}");
        }
    }

    #[test]
    fn a_listing_is_read_by_id_with_only_its_prices_as_evidence() {
        let body = br#"{"data": [
            {"id": "acme/chat", "name": "Chat", "description": "long", "pricing": {"prompt": "0"}},
            {"name": "no id"},
            {"id": "acme/chat", "pricing": {"prompt": "1"}}
        ]}"#;
        let listing = read_listing(body, "2027-01-01T00:00:00Z".to_owned()).expect("reads");
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(
            listing.entries["acme/chat"],
            json!({"id": "acme/chat", "pricing": {"prompt": "0"}})
        );
        assert_eq!(listing.sha256, sha256_hex(body));
        for bad in [&b"<html>"[..], br#"{"models": []}"#, br#"{"data": {}}"#] {
            assert!(read_listing(bad, String::new()).is_err());
        }
    }

    #[test]
    fn settings_are_checked() {
        let settings = |url: &str, interval| SourceSettings {
            kind: SourceKind::Openrouter,
            url: url.to_owned(),
            interval_seconds: interval,
        };
        assert!(
            settings(OPENROUTER_LISTING, 3_600)
                .checked("openrouter")
                .is_ok()
        );
        assert!(
            settings("http://fake:8080/api/v1/models?x=1", 1)
                .checked("or-test")
                .is_ok()
        );
        assert!(
            settings(OPENROUTER_LISTING, 3_600)
                .checked("OpenRouter")
                .is_err()
        );
        assert!(
            settings(OPENROUTER_LISTING, 0)
                .checked("openrouter")
                .is_err()
        );
        assert!(
            settings(OPENROUTER_LISTING, 8 * 86_400)
                .checked("openrouter")
                .is_err()
        );
        for url in [
            "ftp://openrouter.ai/models",
            "https://user:secret@openrouter.ai/api/v1/models",
            "https://",
            "https://openrouter.ai/api#x",
            "not a url",
        ] {
            assert!(settings(url, 60).checked("openrouter").is_err(), "{url}");
        }
    }
}
