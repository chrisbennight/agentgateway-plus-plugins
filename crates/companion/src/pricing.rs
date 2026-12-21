//! Pricing one request from its usage counts.
//!
//! The counts come from the request's usage report and from its gateway check (see
//! [`crate::charging`] and [`crate::ledger::charge`]). They overlap: input tokens include cache
//! reads, cache writes, audio and image tokens, and output tokens include reasoning and audio
//! tokens. So they are first split into parts that do not overlap, each a kind of usage with a
//! rate kind of the same name:
//!
//! | Part | Quantity |
//! |---|---|
//! | `cache_read`, `cache_write`, `input_audio`, `input_image` | as reported |
//! | `input_text` | input − cache read − cache write − input audio − input image |
//! | `reasoning` | as reported, only when the price has a reasoning rate for the request; otherwise it stays in output, as providers bill it |
//! | `output_audio` | as reported |
//! | `output` | output − reasoning (when split off) − output audio |
//! | `audio_seconds` | as reported, to the thousandth of a second |
//! | `images`, `characters` | from the gateway check, when the request succeeded |
//! | `requests` | one, when the request succeeded and used a model (not a KServe model's metadata) |
//!
//! A part whose remainder is negative (counts that contradict each other) is not charged and is
//! recorded as unpriced usage with the reason `inconsistent_counts`; the other parts are charged.
//!
//! Each part is priced at the rate for its kind in the route's price version in effect when the
//! request was allowed. A rate with a condition applies only to a request that matches it: the
//! service tier (the one the report gives, else the one the request asked for), the fewest input
//! tokens, and for image generation the image size and quality the request asked for (as the
//! gateway check read them; `auto` when the request gives none). Of the rates that match, the
//! most specific wins: the one with the most conditions, then the one with the highest input
//! token threshold. A part with no route, no
//! price or no matching rate is recorded as unpriced usage and never charged. The per-request
//! count is the exception: most prices have no per-request rate, so a request is unpriced for it
//! only when it is the request's only usage, as for a KServe inference call.
//!
//! Amounts are exact: rates have at most twelve decimal places and quantities at most three, so
//! every amount is a whole number of billionths of a nano-dollar. A charge's cost is the sum of
//! its amounts, rounded once to whole nano-dollars, halves up.

use serde_json::{Map, Value, json};

use crate::prices::{Rate, Version};

/// Thousandths in one unit of quantity.
const MILLIS: i128 = 1_000;

/// Billionths of a nano-dollar (10⁻¹⁸ dollars) in one nano-dollar.
const ATTOS_PER_NANO: i128 = 1_000_000_000;

/// The decimal places a rate may have (see `admin::prices`).
const RATE_DECIMALS: u32 = 12;

/// Everything known about one request's usage.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Input tokens, including cache reads and writes, audio and images.
    pub input_tokens: Option<i64>,
    /// Uncached input tokens with no reliable split between text, audio and images.
    pub unsplit_input: i64,
    pub cache_read: Option<i64>,
    pub cache_write: Option<i64>,
    pub input_audio: Option<i64>,
    pub input_image: Option<i64>,
    /// Output tokens, including reasoning and audio.
    pub output_tokens: Option<i64>,
    pub reasoning: Option<i64>,
    pub output_audio: Option<i64>,
    /// Seconds of audio transcribed, in thousandths of a second.
    pub audio_millis: Option<i64>,
    /// Images generated, from the gateway check.
    pub images: Option<i64>,
    /// Characters turned into speech, from the gateway check.
    pub characters: Option<i64>,
    /// Whether the request succeeded: the counts from the gateway check, and the request
    /// itself, are charged only then.
    pub succeeded: bool,
    /// Whether the request used a model, rather than reading a KServe model's metadata: only
    /// then is the request itself counted.
    pub model_call: bool,
    /// The service tier rates are matched on.
    pub service_tier: Option<String>,
    /// The image size and quality the request asked for, from the gateway check.
    pub image_size: Option<String>,
    pub image_quality: Option<String>,
}

/// Why usage could not be priced.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reason {
    /// No provider route for the request's model and server label.
    NoRoute,
    /// The route had no price version in effect when the request was allowed.
    NoPrice,
    /// The price has no rate for the usage kind that matches the request.
    NoRate,
    /// Counts conflict or do not establish the split between input rates.
    InconsistentCounts,
}

impl Reason {
    /// The name stored and used as a metric label.
    pub fn name(self) -> &'static str {
        match self {
            Self::NoRoute => "no_route",
            Self::NoPrice => "no_price",
            Self::NoRate => "no_rate",
            Self::InconsistentCounts => "inconsistent_counts",
        }
    }
}

/// One priced part of a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// The usage kind, which is also the rate kind.
    pub kind: &'static str,
    /// The quantity, in thousandths.
    pub quantity: i128,
    /// The rate as stored, in US dollars per the kind's unit.
    pub rate: String,
    pub condition: Value,
    /// The exact amount, in billionths of a nano-dollar.
    pub amount: i128,
}

/// One part that could not be priced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unpriced {
    pub kind: &'static str,
    /// The quantity, in thousandths: for inconsistent counts, how far the parts exceed the
    /// reported total.
    pub quantity: i128,
    pub reason: Reason,
}

/// What a request is charged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Priced {
    pub items: Vec<Item>,
    pub unpriced: Vec<Unpriced>,
    /// The sum of the items, rounded once to whole nano-dollars.
    pub cost_nanos: i64,
    /// The split counts and the values rate conditions were matched on, as recorded on the
    /// charge.
    pub counts: Value,
}

/// The price a request's route had when the request was allowed.
#[derive(Clone, Copy, Debug)]
pub enum PriceAt<'a> {
    /// The model and server label have no provider route.
    NoRoute,
    /// The route had no version in effect.
    NoPrice,
    Version(&'a Version),
}

/// Prices `counts` at `price`.
pub fn price(counts: &Counts, price: PriceAt<'_>) -> Priced {
    let input = counts.input_tokens.unwrap_or(0);
    let tier = counts.service_tier.as_deref();
    let request = Matched {
        tier,
        input,
        image_size: counts.image_size.as_deref(),
        image_quality: counts.image_quality.as_deref(),
    };
    let rate_for = |kind: &str| match price {
        PriceAt::Version(version) => matching_rate(version, kind, &request),
        PriceAt::NoRoute | PriceAt::NoPrice => None,
    };
    // Reasoning is split off whenever the price has a reasoning rate, even one whose conditions
    // this request misses (its reasoning is then unpriced); with no reasoning rate at all it stays
    // in output, as providers bill it.
    let reasoning_apart = matches!(
        price,
        PriceAt::Version(version) if version.rates.iter().any(|rate| rate.kind == "reasoning")
    );
    let (parts, inconsistent) = split(counts, reasoning_apart);
    let mut unpriced: Vec<Unpriced> = inconsistent
        .into_iter()
        .map(|(kind, quantity)| Unpriced {
            kind,
            quantity,
            reason: Reason::InconsistentCounts,
        })
        .collect();
    // A request that also used tokens, images, characters or seconds is
    // charged through that usage when its price has no per-request fee, so
    // the missing fee is not recorded as unpriced usage. When the price does
    // have a per-request fee that this request's conditions miss, the request
    // is recorded as unpriced.
    let others = parts
        .iter()
        .any(|(kind, quantity)| *kind != "requests" && *quantity > 0);
    let has_request_fee = matches!(
        price,
        PriceAt::Version(version) if version.rates.iter().any(|rate| rate.kind == "requests")
    );
    let mut items = Vec::new();
    for (kind, quantity) in &parts {
        let (kind, quantity) = (*kind, *quantity);
        if quantity <= 0 {
            continue;
        }
        let reason = match price {
            PriceAt::NoRoute => Reason::NoRoute,
            PriceAt::NoPrice => Reason::NoPrice,
            PriceAt::Version(_) => match rate_for(kind).and_then(|rate| item(kind, quantity, rate))
            {
                Some(item) => {
                    items.push(item);
                    continue;
                }
                None => Reason::NoRate,
            },
        };
        if kind == "requests" && others && !has_request_fee {
            continue;
        }
        // There is one unpriced row per usage kind. An uncertain cache
        // split and a missing text rate can both leave input unpriced.
        if let Some(part) = unpriced.iter_mut().find(|part| part.kind == kind) {
            part.quantity += quantity;
        } else {
            unpriced.push(Unpriced {
                kind,
                quantity,
                reason,
            });
        }
    }
    let total: i128 = items
        .iter()
        .fold(0_i128, |total, item| total.saturating_add(item.amount));
    let nanos = total / ATTOS_PER_NANO + i128::from(total % ATTOS_PER_NANO >= ATTOS_PER_NANO / 2);
    let mut split_counts = Map::new();
    for (kind, quantity) in &parts {
        if *quantity > 0 {
            split_counts.insert((*kind).to_owned(), quantity_text(*quantity).into());
        }
    }
    let mut recorded = json!({"parts": split_counts, "input_tokens": input});
    if let Some(tier) = tier {
        recorded["service_tier"] = tier.into();
    }
    if let Some(size) = &counts.image_size {
        recorded["image_size"] = size.as_str().into();
    }
    if let Some(quality) = &counts.image_quality {
        recorded["image_quality"] = quality.as_str().into();
    }
    Priced {
        items,
        unpriced,
        cost_nanos: i64::try_from(nanos).unwrap_or(i64::MAX),
        counts: recorded,
    }
}

/// Usage kinds with their quantities, in thousandths.
type Parts = Vec<(&'static str, i128)>;

/// The non-overlapping parts of `counts` and any negative or ambiguous remainders, in thousandths.
fn split(counts: &Counts, reasoning_apart: bool) -> (Parts, Parts) {
    let whole = |count: Option<i64>| i128::from(count.unwrap_or(0)) * MILLIS;
    let reasoning = if reasoning_apart {
        whole(counts.reasoning)
    } else {
        0
    };
    let unsplit = whole(Some(counts.unsplit_input));
    let input_text = whole(counts.input_tokens)
        - unsplit
        - whole(counts.cache_read)
        - whole(counts.cache_write)
        - whole(counts.input_audio)
        - whole(counts.input_image);
    let output = whole(counts.output_tokens) - reasoning - whole(counts.output_audio);
    let succeeded = |count: Option<i64>| if counts.succeeded { whole(count) } else { 0 };
    let mut parts = vec![
        ("input_text", input_text),
        ("cache_read", whole(counts.cache_read)),
        ("cache_write", whole(counts.cache_write)),
        ("input_audio", whole(counts.input_audio)),
        ("input_image", whole(counts.input_image)),
        ("output", output),
        ("reasoning", reasoning),
        ("output_audio", whole(counts.output_audio)),
        (
            "audio_seconds",
            i128::from(counts.audio_millis.unwrap_or(0)),
        ),
        ("images", succeeded(counts.images)),
        ("characters", succeeded(counts.characters)),
        (
            "requests",
            if counts.model_call {
                succeeded(Some(1))
            } else {
                0
            },
        ),
    ];
    let mut inconsistent: Parts = parts
        .iter()
        .filter(|(_, quantity)| *quantity < 0)
        .map(|(kind, quantity)| (*kind, -quantity))
        .collect();
    if unsplit > 0 {
        inconsistent.push(("input_text", unsplit));
    }
    parts.retain(|(_, quantity)| *quantity > 0);
    (parts, inconsistent)
}

/// What rate conditions are matched on.
struct Matched<'a> {
    tier: Option<&'a str>,
    input: i64,
    image_size: Option<&'a str>,
    image_quality: Option<&'a str>,
}

/// The rate for `kind` in `version` that matches `request`; the most specific when several match.
fn matching_rate<'a>(version: &'a Version, kind: &str, request: &Matched<'_>) -> Option<&'a Rate> {
    version
        .rates
        .iter()
        .filter(|rate| rate.kind == kind)
        .filter_map(|rate| {
            let condition = rate.condition.as_object()?;
            let mut threshold = 0;
            for (key, value) in condition {
                let equals =
                    |given: Option<&str>| value.as_str().is_some() && value.as_str() == given;
                match key.as_str() {
                    "service_tier" if equals(request.tier) => {}
                    "image_size" if equals(request.image_size) => {}
                    "image_quality" if equals(request.image_quality) => {}
                    "min_input_tokens" => {
                        let least = value.as_i64()?;
                        if request.input < least {
                            return None;
                        }
                        threshold = least;
                    }
                    // A condition this release does not know never matches.
                    _ => return None,
                }
            }
            // Resolve otherwise equal image matches independently of database collation.
            let image = (
                condition.contains_key("image_size"),
                condition.contains_key("image_quality"),
            );
            Some(((condition.len(), threshold, image), rate))
        })
        .max_by_key(|(specificity, _)| *specificity)
        .map(|(_, rate)| rate)
}

/// `quantity` thousandths of `kind` priced at `rate`; `None` when the stored rate or unit cannot
/// be read.
fn item(kind: &'static str, quantity: i128, rate: &Rate) -> Option<Item> {
    let picos = rate_picos(&rate.rate)?;
    // A rate per million tokens: each token costs `picos` billionths of a nano-dollar. Any
    // other unit: each unit costs `picos` millionths of a dollar's millionth, a million times
    // as much.
    let amount = match rate.unit.as_str() {
        "per_million_tokens" => quantity.saturating_mul(picos) / MILLIS,
        "per_image" | "per_request" | "per_character" | "per_second" | "per_search" => {
            quantity.saturating_mul(picos).saturating_mul(MILLIS)
        }
        _ => return None,
    };
    Some(Item {
        kind,
        quantity,
        rate: rate.rate.clone(),
        condition: rate.condition.clone(),
        amount,
    })
}

/// A rate in dollars, such as `3.00`, in millionths of a millionth of a dollar.
fn rate_picos(text: &str) -> Option<i128> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    if whole.is_empty() || !digits(whole) || !digits(fraction) || fraction.len() > 12 {
        return None;
    }
    let scale = 10_i128.pow(RATE_DECIMALS);
    let fraction_value: i128 = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<i128>().ok()? * 10_i128.pow(RATE_DECIMALS - fraction.len() as u32)
    };
    whole
        .parse::<i128>()
        .ok()?
        .checked_mul(scale)?
        .checked_add(fraction_value)
}

/// A quantity in thousandths as decimal text, such as `693` or `90.5`.
pub fn quantity_text(quantity: i128) -> String {
    decimal_text(quantity, 3)
}

/// An amount in billionths of a nano-dollar as dollars in decimal text, such as `0.000255`.
pub fn amount_text(amount: i128) -> String {
    decimal_text(amount, 18)
}

/// `value` with `places` implied decimal places, as plain decimal text without trailing zeros.
fn decimal_text(value: i128, places: u32) -> String {
    let scale = 10_i128.pow(places);
    let (whole, fraction) = (value / scale, (value % scale).abs());
    if fraction == 0 {
        return whole.to_string();
    }
    let fraction = format!("{fraction:0width$}", width = places as usize);
    format!("{whole}.{}", fraction.trim_end_matches('0'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rate(kind: &str, unit: &str, condition: Value, rate: &str) -> Rate {
        Rate {
            kind: kind.to_owned(),
            unit: unit.to_owned(),
            condition,
            rate: rate.to_owned(),
        }
    }

    fn version(rates: Vec<Rate>) -> Version {
        Version {
            id: 9,
            route_id: 3,
            model: "model-a".to_owned(),
            server_label: "a-primary".to_owned(),
            upstream_provider: "openai".to_owned(),
            effective: 0,
            effective_at: String::new(),
            saved_at: String::new(),
            set_by: "ada".to_owned(),
            set_by_kind: "person".to_owned(),
            approved_by: None,
            proposal_id: None,
            source: json!({"kind": "person"}),
            rates,
        }
    }

    fn tokens(kind: &str, rate_text: &str) -> Rate {
        rate(kind, "per_million_tokens", json!({}), rate_text)
    }

    /// The usage of a chat completion: 1,000 input tokens of which 300 were cache reads and 7
    /// audio, and 200 output tokens of which 50 were reasoning and 9 audio.
    fn chat() -> Counts {
        Counts {
            input_tokens: Some(1_000),
            cache_read: Some(300),
            input_audio: Some(7),
            output_tokens: Some(200),
            reasoning: Some(50),
            output_audio: Some(9),
            succeeded: true,
            model_call: true,
            ..Counts::default()
        }
    }

    fn charged(priced: &Priced) -> Vec<(&'static str, String, String)> {
        priced
            .items
            .iter()
            .map(|item| {
                (
                    item.kind,
                    quantity_text(item.quantity),
                    amount_text(item.amount),
                )
            })
            .collect()
    }

    fn unpriced(priced: &Priced) -> Vec<(&'static str, String, &'static str)> {
        priced
            .unpriced
            .iter()
            .map(|part| (part.kind, quantity_text(part.quantity), part.reason.name()))
            .collect()
    }

    #[test]
    fn ambiguous_input_and_missing_text_rate_share_one_unpriced_row() {
        let price = version(vec![
            tokens("cache_read", "0.1"),
            tokens("input_audio", "40"),
        ]);
        let counts = Counts {
            input_tokens: Some(20),
            cache_read: Some(4),
            input_audio: Some(8),
            unsplit_input: 4,
            ..Counts::default()
        };
        let priced = super::price(&counts, PriceAt::Version(&price));
        assert_eq!(
            unpriced(&priced),
            [("input_text", "8".to_owned(), "inconsistent_counts")]
        );
        assert_eq!(priced.items.len(), 2);
    }

    #[test]
    fn every_token_kind_is_split_without_overlap_and_priced_at_its_rate() {
        let price = version(vec![
            tokens("input_text", "1"),
            tokens("cache_read", "0.1"),
            tokens("cache_write", "1.25"),
            tokens("input_audio", "40"),
            tokens("input_image", "10"),
            tokens("output", "4"),
            tokens("reasoning", "8"),
            tokens("output_audio", "80"),
        ]);
        let counts = Counts {
            cache_write: Some(40),
            input_image: Some(3),
            input_tokens: Some(1_043),
            ..chat()
        };
        let priced = super::price(&counts, PriceAt::Version(&price));
        assert_eq!(
            charged(&priced),
            [
                ("input_text", "693".to_owned(), "0.000693".to_owned()),
                ("cache_read", "300".to_owned(), "0.00003".to_owned()),
                ("cache_write", "40".to_owned(), "0.00005".to_owned()),
                ("input_audio", "7".to_owned(), "0.00028".to_owned()),
                ("input_image", "3".to_owned(), "0.00003".to_owned()),
                ("output", "141".to_owned(), "0.000564".to_owned()),
                ("reasoning", "50".to_owned(), "0.0004".to_owned()),
                ("output_audio", "9".to_owned(), "0.00072".to_owned()),
            ]
        );
        // The request itself has no rate, and is not unpriced because other usage was charged.
        assert!(priced.unpriced.is_empty());
        assert_eq!(priced.cost_nanos, 2_767_000);
        assert_eq!(priced.counts["parts"]["input_text"], "693");
        assert_eq!(priced.counts["input_tokens"], 1_043);
    }

    #[test]
    fn reasoning_stays_in_output_without_a_reasoning_rate() {
        let price = version(vec![tokens("input_text", "1"), tokens("output", "4")]);
        let priced = super::price(&chat(), PriceAt::Version(&price));
        let output = priced.items.iter().find(|item| item.kind == "output");
        assert_eq!(output.map(|item| item.quantity), Some(191_000));
        assert!(priced.items.iter().all(|item| item.kind != "reasoning"));
        // Cache reads and audio have no rate here.
        assert_eq!(
            unpriced(&priced),
            [
                ("cache_read", "300".to_owned(), "no_rate"),
                ("input_audio", "7".to_owned(), "no_rate"),
                ("output_audio", "9".to_owned(), "no_rate"),
            ]
        );
        // A reasoning rate for another tier still splits reasoning off, as unpriced.
        let priority_reasoning = version(vec![
            tokens("input_text", "1"),
            tokens("output", "4"),
            rate(
                "reasoning",
                "per_million_tokens",
                json!({"service_tier": "priority"}),
                "8",
            ),
        ]);
        let priced = super::price(&chat(), PriceAt::Version(&priority_reasoning));
        let output = priced.items.iter().find(|item| item.kind == "output");
        assert_eq!(output.map(|item| item.quantity), Some(141_000));
        assert!(
            unpriced(&priced).contains(&("reasoning", "50".to_owned(), "no_rate")),
            "{:?}",
            unpriced(&priced)
        );
    }

    #[test]
    fn counts_from_the_check_and_per_unit_kinds_are_charged_only_on_success() {
        let price = version(vec![
            rate("images", "per_image", json!({}), "0.04"),
            rate("characters", "per_character", json!({}), "0.000015"),
            rate("audio_seconds", "per_second", json!({}), "0.0001"),
            rate("requests", "per_request", json!({}), "0.002"),
        ]);
        let counts = Counts {
            images: Some(2),
            characters: Some(1_000),
            audio_millis: Some(90_500),
            succeeded: true,
            model_call: true,
            ..Counts::default()
        };
        let priced = super::price(&counts, PriceAt::Version(&price));
        assert_eq!(
            charged(&priced),
            [
                ("audio_seconds", "90.5".to_owned(), "0.00905".to_owned()),
                ("images", "2".to_owned(), "0.08".to_owned()),
                ("characters", "1000".to_owned(), "0.015".to_owned()),
                ("requests", "1".to_owned(), "0.002".to_owned()),
            ]
        );
        assert_eq!(priced.cost_nanos, 106_050_000);
        let failed = super::price(
            &Counts {
                succeeded: false,
                ..counts
            },
            PriceAt::Version(&price),
        );
        assert_eq!(
            charged(&failed),
            [("audio_seconds", "90.5".to_owned(), "0.00905".to_owned())]
        );
    }

    #[test]
    fn a_request_without_a_fee_is_unpriced_only_when_it_is_the_only_usage() {
        let kserve = Counts {
            succeeded: true,
            model_call: true,
            ..Counts::default()
        };
        let empty = version(Vec::new());
        assert_eq!(
            unpriced(&super::price(&kserve, PriceAt::Version(&empty))),
            [("requests", "1".to_owned(), "no_rate")]
        );
        assert_eq!(
            unpriced(&super::price(&kserve, PriceAt::NoRoute)),
            [("requests", "1".to_owned(), "no_route")]
        );
        let priced = super::price(&chat(), PriceAt::NoPrice);
        assert!(priced.items.is_empty());
        assert_eq!(priced.cost_nanos, 0);
        assert!(priced.unpriced.iter().all(|part| part.kind != "requests"));
        assert!(
            priced
                .unpriced
                .iter()
                .all(|part| part.reason == Reason::NoPrice)
        );
        // Without a price, reasoning is not split off.
        assert!(
            priced
                .unpriced
                .iter()
                .any(|part| part.kind == "output" && part.quantity == 191_000)
        );
        // A per-request fee whose condition this request misses leaves the
        // request unpriced even though its tokens are charged.
        let priority_fee = version(vec![
            tokens("input_text", "1"),
            rate(
                "requests",
                "per_request",
                json!({"service_tier": "priority"}),
                "0.002",
            ),
        ]);
        let embedding = Counts {
            input_tokens: Some(1_000),
            succeeded: true,
            model_call: true,
            ..Counts::default()
        };
        let priced = super::price(&embedding, PriceAt::Version(&priority_fee));
        assert_eq!(priced.cost_nanos, 1_000_000);
        assert_eq!(unpriced(&priced), [("requests", "1".to_owned(), "no_rate")]);
    }

    #[test]
    fn the_most_specific_matching_rate_wins() {
        let price = version(vec![
            tokens("input_text", "1"),
            rate(
                "input_text",
                "per_million_tokens",
                json!({"min_input_tokens": 500}),
                "2",
            ),
            rate(
                "input_text",
                "per_million_tokens",
                json!({"min_input_tokens": 900}),
                "3",
            ),
            rate(
                "input_text",
                "per_million_tokens",
                json!({"service_tier": "priority"}),
                "5",
            ),
            rate(
                "input_text",
                "per_million_tokens",
                json!({"service_tier": "priority", "min_input_tokens": 900}),
                "7",
            ),
            rate(
                "input_text",
                "per_million_tokens",
                json!({"unknown": 1}),
                "100",
            ),
        ]);
        let rate_at = |tier: Option<&str>, input: i64| {
            let counts = Counts {
                input_tokens: Some(input),
                service_tier: tier.map(str::to_owned),
                ..Counts::default()
            };
            let priced = super::price(&counts, PriceAt::Version(&price));
            priced.items[0].rate.clone()
        };
        assert_eq!(rate_at(None, 100), "1");
        assert_eq!(rate_at(None, 500), "2");
        assert_eq!(rate_at(None, 1_000), "3");
        assert_eq!(rate_at(Some("flex"), 1_000), "3");
        assert_eq!(rate_at(Some("priority"), 100), "5");
        assert_eq!(rate_at(Some("priority"), 1_000), "7");
    }

    #[test]
    fn images_are_priced_by_the_size_and_quality_requested() {
        let per_image =
            |condition: Value, rate_text: &str| rate("images", "per_image", condition, rate_text);
        let price = version(vec![
            per_image(json!({}), "0.04"),
            per_image(json!({"image_size": "1024x1024"}), "0.05"),
            per_image(json!({"image_quality": "hd"}), "0.07"),
            per_image(
                json!({"image_size": "1792x1024", "image_quality": "hd"}),
                "0.12",
            ),
        ]);
        let priced_at = |size: &str, quality: &str| {
            let counts = Counts {
                images: Some(2),
                image_size: Some(size.to_owned()),
                image_quality: Some(quality.to_owned()),
                succeeded: true,
                model_call: true,
                ..Counts::default()
            };
            super::price(&counts, PriceAt::Version(&price))
        };
        let rate_of = |priced: &Priced| priced.items[0].rate.clone();
        assert_eq!(rate_of(&priced_at("auto", "auto")), "0.04");
        assert_eq!(rate_of(&priced_at("1024x1024", "standard")), "0.05");
        assert_eq!(rate_of(&priced_at("1024x1536", "hd")), "0.07");
        assert_eq!(rate_of(&priced_at("1024x1024", "hd")), "0.05");
        let wide_hd = priced_at("1792x1024", "hd");
        assert_eq!(rate_of(&wide_hd), "0.12");
        assert_eq!(wide_hd.cost_nanos, 240_000_000);
        assert_eq!(wide_hd.counts["image_size"], "1792x1024");
        assert_eq!(wide_hd.counts["image_quality"], "hd");
        // Only a rate for one size and quality: other requests are unpriced.
        let only_hd = version(vec![per_image(json!({"image_quality": "hd"}), "0.08")]);
        let counts = Counts {
            images: Some(1),
            image_size: Some("1024x1024".to_owned()),
            image_quality: Some("standard".to_owned()),
            succeeded: true,
            model_call: true,
            ..Counts::default()
        };
        let priced = super::price(&counts, PriceAt::Version(&only_hd));
        assert!(priced.items.is_empty());
        assert_eq!(unpriced(&priced), [("images", "1".to_owned(), "no_rate")]);
    }

    #[test]
    fn contradicting_counts_are_unpriced_and_the_rest_is_charged() {
        let price = version(vec![tokens("input_text", "1"), tokens("cache_read", "1")]);
        let counts = Counts {
            input_tokens: Some(100),
            cache_read: Some(150),
            succeeded: true,
            model_call: true,
            ..Counts::default()
        };
        let priced = super::price(&counts, PriceAt::Version(&price));
        assert_eq!(
            charged(&priced),
            [("cache_read", "150".to_owned(), "0.00015".to_owned())]
        );
        assert_eq!(
            unpriced(&priced),
            [("input_text", "50".to_owned(), "inconsistent_counts")]
        );
    }

    #[test]
    fn the_total_is_rounded_once_halves_up() {
        // 1 token at $0.0005 per million is half a nano-dollar; three of them in separate parts
        // add up to one and a half, charged as two.
        let price = version(vec![
            tokens("input_text", "0.0005"),
            tokens("cache_read", "0.0005"),
            tokens("cache_write", "0.0005"),
        ]);
        let counts = Counts {
            input_tokens: Some(3),
            cache_read: Some(1),
            cache_write: Some(1),
            ..Counts::default()
        };
        let priced = super::price(&counts, PriceAt::Version(&price));
        assert_eq!(amount_text(priced.items[0].amount), "0.0000000005");
        assert_eq!(priced.cost_nanos, 2);
    }

    #[test]
    fn rates_are_read_exactly() {
        assert_eq!(rate_picos("3"), Some(3_000_000_000_000));
        assert_eq!(rate_picos("0.000000000001"), Some(1));
        assert_eq!(
            rate_picos("999999999.999999999999"),
            Some(999_999_999_999_999_999_999)
        );
        for bad in ["", ".5", "1.0000000000001", "-1", "1e3", "1.2.3"] {
            assert_eq!(rate_picos(bad), None, "{bad}");
        }
        assert_eq!(quantity_text(90_500), "90.5");
        assert_eq!(amount_text(1), "0.000000000000000001");
    }
}
