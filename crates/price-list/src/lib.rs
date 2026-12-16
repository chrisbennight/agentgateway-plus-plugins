//! The project's own price list: a TOML file kept under version control, read by the companion
//! service and by the agentgateway configuration check.
//!
//! ```toml
//! # US dollars per million tokens, written as decimal text, keyed by provider and model name.
//! [tokens.custom.general-chat]
//! input = "0.15"
//! output = "0.60"
//!
//! [tokens.openai."gpt-4.1"]
//! input = "2"
//! output = "8"
//! cache_read = "0.5"
//! ```
//!
//! **Token and audio prices** (`[tokens.<provider>.<model>]`) are prices agentgateway applies. The provider
//! is the name agentgateway looks prices up under: `custom` for a `custom` provider, `openai` for
//! `openAI`, and so on. Each entry must be copied into the agentgateway configuration as a
//! `config.modelCatalog` entry for that provider and model; the configuration check
//! (`crates/gateway-config-check`) refuses a configuration whose `modelCatalog` does not hold
//! exactly these entries. agentgateway then reports costs at these prices, so the cost it reports
//! and its cost metric already use them.
//!
//! An entry must give `input` and `output` (write `"0"` for a model that has no output tokens,
//! such as an embedding model). `cache_read`, `cache_write`, and `reasoning` are optional, and so
//! is `per_audio_minute`: US dollars per minute of input audio, for transcription models that
//! report the audio's length rather than tokens (such as `whisper-1`), which agentgateway applies
//! as `rates.perAudioMinute`. A transcription request needs it: the companion service refuses a
//! transcription request for a model without one, because agentgateway reports a cost of zero,
//! not a missing cost, for audio it has no minute rate for.
//!
//! ```toml
//! [tokens.openai.whisper-1]
//! input = "0"
//! output = "0"
//! per_audio_minute = "0.006"
//! ```
//!
//! Each rate given replaces agentgateway's built-in rate for that model; a rate left out keeps the
//! built-in one, if agentgateway has one, so write every rate the model is billed for.
//!
//! agentgateway also keeps a built-in model's price tiers (other rates above a context length,
//! or for a service tier such as `priority`; 326 of the 1,141 built-in models in 1.8.1 have
//! some) unless the entry replaces them. So each entry in agentgateway's configuration also
//! carries one tier with empty rates for any service tier and one for each of
//! [`SERVICE_TIERS`], which replace the built-in tiers and change no rate; the configuration
//! check requires them. The price list itself has no tiers: a model is charged its list rates
//! whatever the context length or service tier.
//!
//! **Images** use dollars per image. For example, in a table named
//! [images.art."1024x1024"], standard = "0.04" sets the price for standard quality.
//! Both omitted fields use the key auto. Models without an image table need token rates and a reported cost.
//!
//! **Speech** uses a separate table in dollars per Unicode scalar value. The companion
//! charges the input count after a successful response.
//!
//! ```toml
//! [speech.voice]
//! per_character = "0.000015"
//! ```
//!
//! **Prices per request** (`[inference.<model>]`) are for KServe inference calls, which carry no
//! token counts, so agentgateway reports no cost for them. The companion service charges these
//! itself, once for every inference call a model server answered successfully. The configuration
//! check does not copy them into agentgateway.
//!
//! ```toml
//! # US dollars per inference call, written as decimal text.
//! [inference.fraud-detector]
//! per_request = "0.000001"
//! ```
//!
//! A price per request has at most [`MAX_REQUEST_PRICE_DECIMALS`] decimal places (a billionth of
//! a dollar, the ledger's unit) and is at most [`MAX_REQUEST_PRICE_DOLLARS`], the maximum
//! per inference call. A speech charge multiplies a unit rate by the number of characters
//! and can exceed that limit. A model is priced either by tokens or per request, never both, so its
//! charge has one meaning.
//!
//! **The version** of a price list is the SHA-256 digest of the file's bytes, written
//! `sha256:<hex>`. Any change to the file, even to a comment, gives a new version. The companion
//! service records it with every decision and every charge.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use serde::Deserialize;
use sha2::{Digest, Sha256};

/// The most a token rate may be: one million dollars per million tokens. Far above any real
/// price, so a larger one is a mistake.
pub const MAX_RATE_DOLLARS: u64 = 1_000_000;

/// The most decimal places a rate may have; agentgateway refuses more.
pub const MAX_RATE_DECIMALS: usize = 6;

/// The service tiers agentgateway 1.8.1 prices separately (`serviceTier` in its catalog).
pub const SERVICE_TIERS: [&str; 6] = [
    "standard",
    "flex",
    "priority",
    "reserved",
    "ultrafast",
    "fast",
];

/// The longest provider or model name accepted, in bytes.
pub const MAX_NAME_BYTES: usize = 256;

/// The most decimal places a price per request may have: nine, a billionth of a dollar, the
/// unit the ledger counts in.
pub const MAX_REQUEST_PRICE_DECIMALS: usize = 9;

/// The most a price per request may be: $10,000, the most the companion service charges for one
/// request.
pub const MAX_REQUEST_PRICE_DOLLARS: u64 = 10_000;

/// Why a price list cannot be used. The message names the entry and the rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceListError(String);

impl fmt::Display for PriceListError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for PriceListError {}

/// A rate in US dollars per million tokens (or, for [`RateKind::AudioMinute`], per minute of
/// audio), counted in millionths of a dollar, so that
/// two rates written differently (`"0.6"` and `"0.60"`) compare equal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Rate {
    micros: u64,
}

impl Rate {
    /// Reads a rate written as agentgateway accepts it: a non-negative decimal with at most
    /// [`MAX_RATE_DECIMALS`] decimal places, without a sign or an exponent, and at most
    /// [`MAX_RATE_DOLLARS`].
    pub fn parse(text: &str) -> Option<Self> {
        let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
        let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
        if whole.is_empty()
            || !digits(whole)
            || !digits(fraction)
            || (text.contains('.') && fraction.is_empty())
            || fraction.len() > MAX_RATE_DECIMALS
            || whole.len() > 7
        {
            return None;
        }
        let whole: u64 = whole.parse().ok()?;
        if whole > MAX_RATE_DOLLARS {
            return None;
        }
        let mut micros = whole * 1_000_000;
        let mut scale = 100_000;
        for byte in fraction.bytes() {
            micros += u64::from(byte - b'0') * scale;
            scale /= 10;
        }
        if micros > MAX_RATE_DOLLARS * 1_000_000 {
            return None;
        }
        Some(Self { micros })
    }

    /// Millionths of a dollar per million tokens, which is also millionths of a millionth of a
    /// dollar (picodollars) per token.
    pub fn micros(self) -> u64 {
        self.micros
    }
}

impl fmt::Display for Rate {
    /// The rate as plain decimal text, without trailing zeros, such as `0.6`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let whole = self.micros / 1_000_000;
        let fraction = self.micros % 1_000_000;
        if fraction == 0 {
            return write!(formatter, "{whole}");
        }
        let digits = format!("{fraction:06}");
        write!(formatter, "{whole}.{}", digits.trim_end_matches('0'))
    }
}

/// What a rate applies to: a kind of token (in dollars per million tokens), or a minute of input
/// audio (in dollars per minute).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RateKind {
    Input,
    Output,
    CacheRead,
    CacheWrite,
    Reasoning,
    /// Dollars per minute of input audio, for models billed by duration, such as `whisper-1`.
    AudioMinute,
}

impl RateKind {
    pub const ALL: [Self; 6] = [
        Self::Input,
        Self::Output,
        Self::CacheRead,
        Self::CacheWrite,
        Self::Reasoning,
        Self::AudioMinute,
    ];

    /// The name in the price list file.
    pub fn file_name(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Output => "output",
            Self::CacheRead => "cache_read",
            Self::CacheWrite => "cache_write",
            Self::Reasoning => "reasoning",
            Self::AudioMinute => "per_audio_minute",
        }
    }

    /// The name of the same rate in agentgateway's `modelCatalog` (`rates`).
    pub fn catalog_name(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Output => "output",
            Self::CacheRead => "cacheRead",
            Self::CacheWrite => "cacheWrite",
            Self::Reasoning => "reasoning",
            Self::AudioMinute => "perAudioMinute",
        }
    }

    /// The kind whose agentgateway name is `name`.
    pub fn from_catalog_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.catalog_name() == name)
    }
}

/// A provider and a model name, as agentgateway looks prices up.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModelKey {
    pub provider: String,
    pub model: String,
}

/// A price per request in US dollars, counted in nano-dollars (billionths of a dollar).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RequestPrice {
    nanos: u64,
}

impl RequestPrice {
    /// Reads a price per request: a non-negative decimal with at most
    /// [`MAX_REQUEST_PRICE_DECIMALS`] decimal places, without a sign or an exponent, and at most
    /// [`MAX_REQUEST_PRICE_DOLLARS`].
    pub fn parse(text: &str) -> Option<Self> {
        let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
        let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
        if whole.is_empty()
            || !digits(whole)
            || !digits(fraction)
            || (text.contains('.') && fraction.is_empty())
            || fraction.len() > MAX_REQUEST_PRICE_DECIMALS
            || whole.len() > 6
        {
            return None;
        }
        let whole: u64 = whole.parse().ok()?;
        let mut nanos = whole * 1_000_000_000;
        let mut scale = 100_000_000;
        for byte in fraction.bytes() {
            nanos += u64::from(byte - b'0') * scale;
            scale /= 10;
        }
        if nanos > MAX_REQUEST_PRICE_DOLLARS * 1_000_000_000 {
            return None;
        }
        Some(Self { nanos })
    }

    /// The price in nano-dollars.
    pub fn nanos(self) -> u64 {
        self.nanos
    }
}

/// A checked price list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PriceList {
    version: String,
    tokens: BTreeMap<ModelKey, BTreeMap<RateKind, Rate>>,
    inference: BTreeMap<String, RequestPrice>,
    speech: BTreeMap<String, RequestPrice>,
    images: BTreeMap<String, BTreeMap<String, BTreeMap<String, RequestPrice>>>,
}

/// The file as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    tokens: BTreeMap<String, BTreeMap<String, TokenEntry>>,
    #[serde(default)]
    inference: BTreeMap<String, InferenceEntry>,
    #[serde(default)]
    speech: BTreeMap<String, SpeechEntry>,
    #[serde(default)]
    images: BTreeMap<String, BTreeMap<String, BTreeMap<String, String>>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeechEntry {
    per_character: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InferenceEntry {
    per_request: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenEntry {
    input: Option<String>,
    output: Option<String>,
    cache_read: Option<String>,
    cache_write: Option<String>,
    reasoning: Option<String>,
    per_audio_minute: Option<String>,
}

impl TokenEntry {
    fn get(&self, kind: RateKind) -> Option<&str> {
        match kind {
            RateKind::Input => self.input.as_deref(),
            RateKind::Output => self.output.as_deref(),
            RateKind::CacheRead => self.cache_read.as_deref(),
            RateKind::CacheWrite => self.cache_write.as_deref(),
            RateKind::Reasoning => self.reasoning.as_deref(),
            RateKind::AudioMinute => self.per_audio_minute.as_deref(),
        }
    }
}

impl PriceList {
    /// Reads and checks the price list file at `path`.
    pub fn load(path: &Path) -> Result<Self, PriceListError> {
        let bytes = std::fs::read(path).map_err(|error| {
            PriceListError(format!(
                "cannot read the price list {}: {error}",
                path.display()
            ))
        })?;
        Self::parse(&bytes)
            .map_err(|error| PriceListError(format!("the price list {}: {error}", path.display())))
    }

    /// Reads and checks a price list from the bytes of its file.
    pub fn parse(bytes: &[u8]) -> Result<Self, PriceListError> {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| PriceListError("is not UTF-8 text".to_owned()))?;
        let file: File = toml::from_str(text).map_err(|error| {
            // The parser's own message names the line and the problem; prices are not secret.
            PriceListError(format!("is not a valid price list: {error}"))
        })?;
        let mut tokens = BTreeMap::new();
        for (provider, models) in file.tokens {
            if !is_name(&provider) || provider.contains(char::is_whitespace) {
                return Err(PriceListError(format!(
                    "tokens: a provider name must be 1 to {MAX_NAME_BYTES} bytes without spaces, \
                     control characters, quotes, or backslashes"
                )));
            }
            for (model, entry) in models {
                if !is_name(&model) {
                    return Err(PriceListError(format!(
                        "tokens.{provider}: a model name must be 1 to {MAX_NAME_BYTES} bytes \
                         without control characters, quotes, or backslashes"
                    )));
                }
                let place = format!("tokens.{provider}.{model}");
                let mut rates = BTreeMap::new();
                for kind in RateKind::ALL {
                    let Some(text) = entry.get(kind) else {
                        continue;
                    };
                    let rate = Rate::parse(text).ok_or_else(|| {
                        PriceListError(format!(
                            "{place}.{}: a rate must be a non-negative decimal such as \"0.15\", \
                             with at most {MAX_RATE_DECIMALS} decimal places, of at most \
                             {MAX_RATE_DOLLARS} dollars per {}",
                            kind.file_name(),
                            match kind {
                                RateKind::AudioMinute => "minute of audio",
                                _ => "million tokens",
                            }
                        ))
                    })?;
                    rates.insert(kind, rate);
                }
                for required in [RateKind::Input, RateKind::Output] {
                    if !rates.contains_key(&required) {
                        return Err(PriceListError(format!(
                            "{place}: {} is required (write \"0\" if the model has no such \
                             tokens), because a rate left out keeps agentgateway's built-in one",
                            required.file_name()
                        )));
                    }
                }
                tokens.insert(
                    ModelKey {
                        provider: provider.clone(),
                        model,
                    },
                    rates,
                );
            }
        }
        let mut inference = BTreeMap::new();
        for (model, entry) in file.inference {
            if !is_name(&model) {
                return Err(PriceListError(format!(
                    "inference: a model name must be 1 to {MAX_NAME_BYTES} bytes without \
                     control characters, quotes, or backslashes"
                )));
            }
            if tokens.keys().any(|key: &ModelKey| key.model == model) {
                return Err(PriceListError(format!(
                    "inference.{model}: the model also has token prices; a model is priced by \
                     tokens or per request, not both"
                )));
            }
            let price = RequestPrice::parse(&entry.per_request).ok_or_else(|| {
                PriceListError(format!(
                    "inference.{model}.per_request: a price must be a non-negative decimal such \
                     as \"0.0001\", with at most {MAX_REQUEST_PRICE_DECIMALS} decimal places, of \
                     at most {MAX_REQUEST_PRICE_DOLLARS} dollars"
                ))
            })?;
            inference.insert(model, price);
        }
        let mut speech = BTreeMap::new();
        for (model, entry) in file.speech {
            if !is_name(&model) {
                return Err(PriceListError("invalid speech model name".into()));
            }
            let rate = RequestPrice::parse(&entry.per_character).ok_or_else(|| {
                PriceListError(format!(
                    "speech.{model}.per_character must be a non-negative price in dollars"
                ))
            })?;
            speech.insert(model, rate);
        }
        let mut images = BTreeMap::new();
        for (model, sizes) in file.images {
            if !is_name(&model) || sizes.is_empty() {
                return Err(PriceListError(
                    "image prices need a model and at least one size".into(),
                ));
            }
            let mut by_size = BTreeMap::new();
            for (size, qualities) in sizes {
                if !is_name(&size) || size.len() > 128 || qualities.is_empty() {
                    return Err(PriceListError(
                        "image prices need a size and at least one quality".into(),
                    ));
                }
                let mut by_quality = BTreeMap::new();
                for (quality, text) in qualities {
                    if !is_name(&quality) || quality.len() > 128 {
                        return Err(PriceListError("invalid image quality".into()));
                    }
                    let price = RequestPrice::parse(&text)
                        .ok_or_else(|| PriceListError("invalid per-image price".into()))?;
                    by_quality.insert(quality, price);
                }
                by_size.insert(size, by_quality);
            }
            images.insert(model, by_size);
        }
        Ok(Self {
            images,
            speech,
            version: version_of(bytes),
            tokens,
            inference,
        })
    }

    pub fn prices_images(&self, model: &str) -> bool {
        self.images.contains_key(model)
    }

    pub fn per_image(&self, model: &str, size: &str, quality: &str) -> Option<RequestPrice> {
        self.images.get(model)?.get(size)?.get(quality).copied()
    }

    /// Dollars per Unicode scalar value of speech input.
    pub fn per_character(&self, model: &str) -> Option<RequestPrice> {
        self.speech.get(model).copied()
    }

    /// The version: `sha256:` and the SHA-256 digest of the file, in lowercase hexadecimal.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Every token price, by provider and model, with its rates.
    pub fn tokens(&self) -> &BTreeMap<ModelKey, BTreeMap<RateKind, Rate>> {
        &self.tokens
    }

    /// Every price per request, by model.
    pub fn inference(&self) -> &BTreeMap<String, RequestPrice> {
        &self.inference
    }

    /// The price per request of `model`, if the list prices it per request.
    pub fn per_request(&self, model: &str) -> Option<RequestPrice> {
        self.inference.get(model).copied()
    }

    /// True if the list has token prices for `model`, for any provider.
    pub fn prices_tokens(&self, model: &str) -> bool {
        self.tokens.keys().any(|key| key.model == model)
    }

    /// True if the list has a per-audio-minute rate for `model` under every provider that names
    /// it. Requests are matched to prices by model name alone, so a model one provider prices by
    /// the minute and another by tokens only counts as without a minute rate: under the second,
    /// agentgateway would report a transcription at a cost of zero.
    pub fn prices_audio_minutes(&self, model: &str) -> bool {
        let mut entries = self
            .tokens
            .iter()
            .filter(|(key, _)| key.model == model)
            .peekable();
        entries.peek().is_some()
            && entries.all(|(_, rates)| rates.contains_key(&RateKind::AudioMinute))
    }

    /// True if the list prices `model`: by tokens for any provider, or per request.
    pub fn prices_model(&self, model: &str) -> bool {
        self.prices_images(model)
            || self.speech.contains_key(model)
            || self.inference.contains_key(model)
            || self.tokens.keys().any(|key| key.model == model)
    }

    /// Every model name the list prices, by tokens for any provider or per request, sorted, each
    /// once.
    pub fn models(&self) -> impl Iterator<Item = &str> {
        self.tokens
            .keys()
            .map(|key| key.model.as_str())
            .chain(self.images.keys().map(String::as_str))
            .chain(self.speech.keys().map(String::as_str))
            .chain(self.inference.keys().map(String::as_str))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
    }
}

/// The version of a price list file: `sha256:<hex digest of its bytes>`.
pub fn version_of(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut version = String::with_capacity(7 + 64);
    version.push_str("sha256:");
    for byte in digest {
        version.push_str(&format!("{byte:02x}"));
    }
    version
}

/// A name agentgateway can look up and a TOML key or YAML key can hold plainly: 1 to
/// [`MAX_NAME_BYTES`] bytes, without control characters, quotes, or backslashes.
fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '"' | '\'' | '\\'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"
        # A comment.
        [tokens.custom.general-chat]
        input = "0.15"
        output = "0.60"

        [tokens.openai."gpt-4.1"]
        input = "2"
        output = "8"
        cache_read = "0.5"
    "#;

    #[test]
    fn reads_token_prices_by_provider_and_model() {
        let list = PriceList::parse(EXAMPLE.as_bytes()).expect("valid");
        let chat = &list.tokens()[&ModelKey {
            provider: "custom".to_owned(),
            model: "general-chat".to_owned(),
        }];
        assert_eq!(chat[&RateKind::Input].micros(), 150_000);
        assert_eq!(chat[&RateKind::Output].to_string(), "0.6");
        assert_eq!(chat.len(), 2);
        let gpt = &list.tokens()[&ModelKey {
            provider: "openai".to_owned(),
            model: "gpt-4.1".to_owned(),
        }];
        assert_eq!(
            gpt[&RateKind::CacheRead],
            Rate::parse("0.50").expect("rate")
        );
        assert!(list.prices_model("gpt-4.1"));
        assert!(!list.prices_model("custom"));
        assert_eq!(
            list.models().collect::<Vec<_>>(),
            ["general-chat", "gpt-4.1"]
        );
    }

    #[test]
    fn reads_a_per_audio_minute_rate() {
        let list = PriceList::parse(
            br#"
            [tokens.openai.whisper-1]
            input = "0"
            output = "0"
            per_audio_minute = "0.006"
            "#,
        )
        .expect("valid");
        let rates = &list.tokens()[&ModelKey {
            provider: "openai".to_owned(),
            model: "whisper-1".to_owned(),
        }];
        assert_eq!(rates[&RateKind::AudioMinute].to_string(), "0.006");
        assert!(list.prices_audio_minutes("whisper-1"));
        assert!(list.prices_tokens("whisper-1"));
        let without = PriceList::parse(EXAMPLE.as_bytes()).expect("valid");
        assert!(!without.prices_audio_minutes("general-chat"));
        // One provider by the minute, another by tokens only: not priced by the minute.
        let mixed = PriceList::parse(
            br#"
            [tokens.openai.whisper-1]
            input = "0"
            output = "0"
            per_audio_minute = "0.006"

            [tokens.custom.whisper-1]
            input = "1"
            output = "1"
            "#,
        )
        .expect("valid");
        assert!(!mixed.prices_audio_minutes("whisper-1"));
        let bad = PriceList::parse(
            br#"
            [tokens.openai.whisper-1]
            input = "0"
            output = "0"
            per_audio_minute = "-1"
            "#,
        )
        .expect_err("a negative rate");
        assert!(bad.to_string().contains("per minute of audio"), "{bad}");
    }

    #[test]
    fn the_version_is_the_digest_of_the_file_and_changes_with_any_edit() {
        let list = PriceList::parse(EXAMPLE.as_bytes()).expect("valid");
        assert_eq!(list.version(), version_of(EXAMPLE.as_bytes()));
        assert!(list.version().starts_with("sha256:"));
        assert_eq!(list.version().len(), 7 + 64);
        let edited = EXAMPLE.replace("A comment", "Another comment");
        let other = PriceList::parse(edited.as_bytes()).expect("valid");
        assert_ne!(other.version(), list.version());
        assert_eq!(other.tokens(), list.tokens());
        assert_eq!(
            version_of(b""),
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn an_empty_list_prices_nothing() {
        let list = PriceList::parse(b"").expect("valid");
        assert!(list.tokens().is_empty());
        assert!(!list.prices_model("general-chat"));
    }

    #[test]
    fn rates_are_plain_decimals_within_agentgateways_limits() {
        for (text, micros) in [
            ("0", 0),
            ("0.000001", 1),
            ("15", 15_000_000),
            ("1000000", 1_000_000_000_000),
            ("007.5", 7_500_000),
        ] {
            assert_eq!(Rate::parse(text).map(Rate::micros), Some(micros), "{text}");
        }
        for text in [
            "",
            ".5",
            "5.",
            "-1",
            "+1",
            "1e3",
            "0.0000001",
            "1000000.1",
            "10000000",
            "1,5",
            " 1",
            "NaN",
        ] {
            assert_eq!(Rate::parse(text), None, "{text:?}");
        }
        assert_eq!(
            Rate::parse("0.000010").expect("rate").to_string(),
            "0.00001"
        );
        assert_eq!(Rate::parse("75").expect("rate").to_string(), "75");
    }

    #[test]
    fn mistakes_are_refused_naming_the_entry() {
        for (text, expected) in [
            (
                "[tokens.custom.m]\ninput = \"1\"\n",
                "tokens.custom.m: output is required",
            ),
            (
                "[tokens.custom.m]\ninput = \"-1\"\noutput = \"1\"\n",
                "tokens.custom.m.input: a rate must be",
            ),
            (
                "[tokens.custom.m]\ninput = 1\noutput = \"1\"\n",
                "not a valid price list",
            ),
            (
                "[tokens.custom.m]\ninput = \"1\"\noutput = \"1\"\nper_page = \"1\"\n",
                "not a valid price list",
            ),
            (
                "[prices.custom.m]\ninput = \"1\"\n",
                "not a valid price list",
            ),
            (
                "[tokens.\"cus tom\".m]\ninput = \"1\"\noutput = \"1\"\n",
                "a provider name",
            ),
            (
                "[tokens.custom.\"m\\\"\"]\ninput = \"1\"\noutput = \"1\"\n",
                "tokens.custom: a model name",
            ),
        ] {
            let error = PriceList::parse(text.as_bytes())
                .expect_err(text)
                .to_string();
            assert!(error.contains(expected), "{text}: {error}");
        }
        assert!(PriceList::parse(&[0xff, 0xfe]).is_err());
    }

    #[test]
    fn reads_prices_per_request_for_inference_models() {
        let text = format!("{EXAMPLE}\n[inference.fraud-detector]\nper_request = \"0.000001\"\n");
        let list = PriceList::parse(text.as_bytes()).expect("valid");
        assert_eq!(
            list.per_request("fraud-detector").map(RequestPrice::nanos),
            Some(1_000)
        );
        assert_eq!(list.per_request("general-chat"), None);
        assert!(list.prices_model("fraud-detector"));
        assert_eq!(
            list.models().collect::<Vec<_>>(),
            ["fraud-detector", "general-chat", "gpt-4.1"]
        );
        // Token prices alone are what the configuration check copies into agentgateway.
        assert_eq!(list.tokens().len(), 2);
    }

    #[test]
    fn prices_per_request_are_plain_decimals_up_to_the_ceiling() {
        for (text, nanos) in [
            ("0", 0),
            ("0.000000001", 1),
            ("0.0001", 100_000),
            ("2.5", 2_500_000_000),
            ("10000", 10_000_000_000_000),
        ] {
            assert_eq!(
                RequestPrice::parse(text).map(RequestPrice::nanos),
                Some(nanos),
                "{text}"
            );
        }
        for text in [
            "",
            ".5",
            "5.",
            "-1",
            "+1",
            "1e3",
            "0.0000000001",
            "10000.000000001",
            "1000000",
            " 1",
        ] {
            assert_eq!(RequestPrice::parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn inference_mistakes_are_refused_naming_the_entry() {
        for (text, expected) in [
            (
                "[inference.m]\nper_request = \"-1\"\n",
                "inference.m.per_request: a price must be",
            ),
            ("[inference.m]\nper_request = 1\n", "not a valid price list"),
            ("[inference.m]\n", "not a valid price list"),
            (
                "[inference.m]\nper_request = \"1\"\nper_token = \"1\"\n",
                "not a valid price list",
            ),
            (
                "[tokens.custom.m]\ninput = \"1\"\noutput = \"1\"\n\
                 [inference.m]\nper_request = \"1\"\n",
                "inference.m: the model also has token prices",
            ),
            (
                "[inference.\"m\\\"\"]\nper_request = \"1\"\n",
                "inference: a model name",
            ),
        ] {
            let error = PriceList::parse(text.as_bytes())
                .expect_err(text)
                .to_string();
            assert!(error.contains(expected), "{text}: {error}");
        }
    }

    #[test]
    fn catalog_names_match_agentgateways() {
        assert_eq!(RateKind::CacheRead.catalog_name(), "cacheRead");
        assert_eq!(
            RateKind::from_catalog_name("cacheWrite"),
            Some(RateKind::CacheWrite)
        );
        assert_eq!(RateKind::from_catalog_name("cache_write"), None);
    }
}
