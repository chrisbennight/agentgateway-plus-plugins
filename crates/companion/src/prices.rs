//! Our price list in the companion service, and the models refused for having no price.
//!
//! The price list (`crates/price-list`) holds the prices agentgateway's configuration repeats.
//! The service reads it at startup and uses it as follows:
//!
//! - **Its version** is recorded with every decision in the audit log and on every charge.
//!   Local audio and image charges use the list in effect when the report arrives.
//! - **Prices per request.** KServe inference calls carry no token counts, so agentgateway
//!   reports them without a cost. The service charges the model's price per request from the
//!   list for every inference call a model server answered successfully (see
//!   [`crate::charging`]).
//! - **Models without a price.** agentgateway charges nothing for a model it has no price for: it
//!   reports the request's token counts but no cost. A successful KServe inference call of a model
//!   the list has no price per request for cannot be charged either. When a report shows either,
//!   the model is recorded in the `unpriced_models` table with the kind of price it lacks
//!   ([`PriceKind`]), an error is logged and counted (`companion_unpriced_model_reports_total`),
//!   and every check refuses the model, for requests that need that kind of price, from then on.
//!   Only a request checked under the price list now in force can do this: a report of a request
//!   checked under an earlier list (delivered late, after the model was priced) is only logged
//!   and counted. Each instance reads the table every second, so all of them refuse it. The
//!   refusal is lifted by stopping the stack, adding the missing price to the price list (a token
//!   price also to agentgateway's configuration; a price per request to the list only), and
//!   starting it again, so agentgateway and the service start on the same prices: at startup, every refusal whose kind of price
//!   the list now gives the model is removed, unless it was recorded under this same version of
//!   the list, which already priced the model and still left it without a price. An administrator
//!   can also delete a model's rows; each instance stops refusing it once restarted.
//! - **Transcriptions** need a per-audio-minute rate (`per_audio_minute`), and are refused from
//!   the first request for a model without one, because agentgateway reports a cost
//!   of zero, not a missing cost, for audio it has no minute rate for, so no report can show the
//!   rate is missing.
//! - **A configured price list** refuses, from its first request, every request whose model
//!   the price list does not price the way the request needs: a KServe path (under `/v2/`) needs
//!   a price per request, transcription a minute rate and the remaining model APIs a token price.
//!
//! At authorization time the service sees only the model. A completion report can also identify
//! the provider agentgateway used to price the request.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::RwLock;
use std::time::Duration;

use deadpool_postgres::Pool;
use price_list::PriceList;
use serde::Deserialize;

use crate::Error;
use crate::check::pipeline::Refusal;
use crate::metrics::{Metrics, ModelLabels};

/// The `[prices]` settings.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PriceSettings {
    /// Our price list, whose token prices agentgateway's `modelCatalog` repeats.
    pub file: PathBuf,
}

/// The kind of price a request needs, by its path: KServe calls (any path under `/v2/` naming a
/// model) are charged a price per request, transcriptions per minute of input audio, and every
/// other model API by tokens. A model the price list prices one way only is refused for requests
/// that need another: a KServe model listed only with token prices would otherwise be accepted
/// and its inference never charged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PriceKind {
    Tokens,
    PerRequest,
    /// A per-audio-minute rate (`per_audio_minute`). agentgateway reports a cost of zero, not a
    /// missing cost, for audio it has no minute rate for, so no report can show the price is
    /// missing: a model without one is refused from its first request.
    AudioMinutes,
    Characters,
    Images,
}

/// The path of transcription requests, which are priced per minute of input audio.
pub const TRANSCRIPTION_PATH: &str = "/v1/audio/transcriptions";

impl PriceKind {
    /// The kind of price a request to `path` needs.
    pub fn for_path(path: &str) -> Self {
        if path.starts_with("/v2/") {
            Self::PerRequest
        } else if path == "/v1/audio/speech" {
            Self::Characters
        } else if path == TRANSCRIPTION_PATH {
            Self::AudioMinutes
        } else {
            Self::Tokens
        }
    }

    /// The name stored in `unpriced_models.price_kind`.
    pub fn stored(self) -> &'static str {
        match self {
            Self::Tokens => "tokens",
            Self::PerRequest => "per_request",
            Self::AudioMinutes => "audio_minutes",
            Self::Characters => "characters",
            Self::Images => "images",
        }
    }

    fn from_stored(text: &str) -> Option<Self> {
        match text {
            "tokens" => Some(Self::Tokens),
            "images" => Some(Self::Images),
            "per_request" => Some(Self::PerRequest),
            _ => None,
        }
    }
}

/// How often each instance reads the models refused for having no price.
pub const REFRESH_EVERY: Duration = Duration::from_secs(1);

/// The price list and the models refused for having no price.
#[derive(Debug, Default)]
pub struct Prices {
    list: Option<PriceList>,
    /// Models a cost report showed have no price of a kind. Only ever grows while the service
    /// runs: a refusal is lifted at startup.
    unpriced: RwLock<BTreeSet<(String, PriceKind)>>,
}

impl Prices {
    /// Without a list, audio requests lack required rates. Records name no price version.
    pub fn none() -> Self {
        Self::default()
    }

    /// The price list named by the settings, read and checked, or none.
    pub fn load(settings: Option<&PriceSettings>) -> Result<Self, Error> {
        let Some(settings) = settings else {
            return Ok(Self::none());
        };
        Ok(Self::new(PriceList::load(&settings.file)?))
    }

    pub fn new(list: PriceList) -> Self {
        Self {
            list: Some(list),
            unpriced: RwLock::default(),
        }
    }

    pub(crate) fn realtime_rates(&self, model: &str, provider: &str) -> Option<(u64, u64)> {
        let rates = self.list.as_ref()?.tokens().get(&price_list::ModelKey {
            model: model.into(),
            provider: provider.into(),
        })?;
        use price_list::RateKind::*;
        let input = rates.get(&Input)?;
        let output = rates.get(&Output)?;
        for (kind, rate) in rates {
            match kind {
                CacheRead | CacheWrite if rate != input => return None,
                Reasoning if rate != output => return None,
                _ => {}
            }
        }
        Some((input.micros(), output.micros()))
    }

    /// The price list's version, if there is one.
    pub fn version(&self) -> Option<&str> {
        self.list.as_ref().map(PriceList::version)
    }

    /// The price per request of `model` in nano-dollars, if the list prices it per request.
    pub fn per_request_nanos(&self, model: &str) -> Option<i64> {
        let price = self.list.as_ref()?.per_request(model)?;
        // The price list allows at most $10,000, far below the largest count.
        i64::try_from(price.nanos()).ok()
    }

    /// An explicit image table takes precedence for this model on image paths.
    pub fn check_image(
        &self,
        model: &str,
        options: Option<&crate::check::input::ImageOptions>,
    ) -> Result<(), Box<Refusal>> {
        let missing = || {
            Box::new(Refusal::new(
                403,
                "model_not_priced",
                "No applicable image rate is configured.",
                "missing image rate",
            ))
        };
        let list = self.list.as_ref().ok_or_else(missing)?;
        if list.prices_images(model) {
            if let Some(options) = options {
                list.per_image(model, &options.size, &options.quality)
                    .ok_or_else(missing)?;
            }
            return Ok(());
        }
        if self.is_unpriced(model, PriceKind::Images) {
            return Err(missing());
        }
        if let Some(refusal) = self.refusal(model, PriceKind::Tokens) {
            return Err(Box::new(refusal));
        }
        Ok(())
    }

    pub(crate) fn image_nanos(&self, model: &str, size: &str, quality: &str) -> Option<i64> {
        let price = self.list.as_ref()?.per_image(model, size, quality)?;
        i64::try_from(price.nanos()).ok()
    }

    pub(crate) fn image_provider_unpriced(&self, model: &str, provider: &str) -> bool {
        self.list.as_ref().is_some_and(|list| {
            !list.prices_images(model)
                && !list.tokens().contains_key(&price_list::ModelKey {
                    provider: provider.to_owned(),
                    model: model.to_owned(),
                })
        })
    }

    /// Without a provider match, use a rate only when every entry agrees.
    pub(crate) fn minute_nanos(&self, model: &str, provider: Option<&str>) -> Option<i64> {
        let entries = self.list.as_ref()?.tokens();
        let mut rates = entries
            .iter()
            .filter(|(key, _)| key.model == model)
            .map(|(key, rates)| {
                (
                    key.provider.as_str(),
                    rates.get(&price_list::RateKind::AudioMinute),
                )
            });
        let rate = if let Some((_, rate)) = rates.clone().find(|(name, _)| Some(*name) == provider)
        {
            rate?
        } else {
            let (_, first) = rates.next()?;
            if !rates.all(|(_, rate)| rate == first) {
                return None;
            }
            first?
        };
        i64::try_from(rate.micros()).ok()?.checked_mul(1000)
    }

    pub(crate) fn character_nanos(&self, model: &str) -> Option<i64> {
        let price = self.list.as_ref()?.per_character(model)?;
        i64::try_from(price.nanos()).ok()
    }

    /// The refusal of `model` for a request that needs a price of `kind`, if it may not be used:
    /// a report showed it has no such price, or the configured price list does not
    /// price it that way.
    pub fn refusal(&self, model: &str, kind: PriceKind) -> Option<Refusal> {
        if self.is_unpriced(model, kind) {
            return Some(Refusal::new(
                403,
                "model_not_priced",
                "This model has no price, so its use cannot be charged to a budget. It is \
                 refused until an administrator adds its price.",
                match kind {
                    PriceKind::Images
                    | PriceKind::Tokens
                    | PriceKind::Characters
                    | PriceKind::AudioMinutes => "a cost report showed the model has no price",
                    PriceKind::PerRequest => {
                        "a successful inference call showed the model has no price per request"
                    }
                },
            ));
        }
        let listed = match kind {
            PriceKind::Characters => self
                .list
                .as_ref()
                .is_some_and(|list| list.per_character(model).is_some()),
            PriceKind::Images => {
                self.list.as_ref()?.prices_images(model) || self.list.as_ref()?.prices_tokens(model)
            }
            PriceKind::Tokens => self.list.as_ref()?.prices_tokens(model),
            PriceKind::PerRequest => self.list.as_ref()?.per_request(model).is_some(),
            PriceKind::AudioMinutes => self
                .list
                .as_ref()
                .is_some_and(|list| list.prices_audio_minutes(model)),
        };
        if !listed {
            let message = match kind {
                PriceKind::Characters => "Speech requires a character rate.",
                PriceKind::Images => "No applicable image rate is configured.",
                PriceKind::Tokens => "The configured price list has no token rate for this model.",
                PriceKind::PerRequest => {
                    "The configured price list has no price per request for this model."
                }
                PriceKind::AudioMinutes => {
                    "Transcription requires a per-audio-minute rate under every provider for this model."
                }
            };
            return Some(Refusal::new(403, "model_not_priced", message, message));
        }
        None
    }

    fn is_unpriced(&self, model: &str, kind: PriceKind) -> bool {
        // A poisoned lock means a panic while adding names; the set is still a valid set.
        self.unpriced
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&(model.to_owned(), kind))
    }

    fn add_unpriced(
        &self,
        models: impl IntoIterator<Item = (String, PriceKind)>,
        metrics: &Metrics,
    ) {
        let mut unpriced = self
            .unpriced
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        unpriced.extend(models);
        metrics
            .unpriced_models
            .set(i64::try_from(unpriced.len()).unwrap_or(i64::MAX));
    }

    /// At startup: lifts the refusal of every model the price list now prices in the kind its
    /// refusal was for, if the refusal was recorded under another version of the list, and
    /// returns them. A refusal recorded
    /// under this very version stays: agentgateway had no price for the model even with this
    /// list (for example, the list names it under another provider than agentgateway uses).
    pub async fn lift_priced(&self, pool: &Pool) -> Result<Vec<String>, Error> {
        let Some(list) = &self.list else {
            return Ok(Vec::new());
        };
        let token_models: Vec<&str> = list.tokens().keys().map(|key| key.model.as_str()).collect();
        let image_models: Vec<&str> = list
            .models()
            .filter(|model| list.prices_images(model) || list.prices_tokens(model))
            .collect();
        let request_models: Vec<&str> = list.inference().keys().map(String::as_str).collect();
        let client = pool.get().await?;
        let rows = client
            .query(
                "DELETE FROM unpriced_models
                 WHERE ((price_kind = 'tokens' AND model = ANY($1::text[]))
                        OR (price_kind = 'images' AND model = ANY($4::text[]))
 OR (price_kind = 'per_request' AND model = ANY($3::text[])))
                   AND price_version IS DISTINCT FROM $2
                 RETURNING model",
                &[
                    &token_models,
                    &list.version(),
                    &request_models,
                    &image_models,
                ],
            )
            .await?;
        let mut lifted = rows
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<Vec<String>, _>>()?;
        lifted.sort();
        Ok(lifted)
    }

    /// Reads the models refused for having no price, which any instance may have added.
    pub async fn refresh(&self, pool: &Pool, metrics: &Metrics) -> Result<(), Error> {
        let client = pool.get().await?;
        let rows = client
            .query("SELECT model, price_kind FROM unpriced_models", &[])
            .await?;
        let mut models = Vec::with_capacity(rows.len());
        for row in &rows {
            let kind: &str = row.try_get(1)?;
            let kind = PriceKind::from_stored(kind)
                .ok_or("an unpriced model has an unknown price kind")?;
            models.push((row.try_get::<_, String>(0)?, kind));
        }
        self.add_unpriced(models, metrics);
        Ok(())
    }

    /// Reads the refused models every [`REFRESH_EVERY`] until `stop` resolves. A failed read
    /// keeps the models already known and is logged once until a read succeeds again.
    pub async fn keep_refreshed(
        self: std::sync::Arc<Self>,
        pool: Pool,
        metrics: std::sync::Arc<Metrics>,
        stop: impl std::future::Future<Output = ()>,
    ) {
        let mut ticks = tokio::time::interval(REFRESH_EVERY);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut failing = false;
        tokio::pin!(stop);
        loop {
            tokio::select! {
                biased;
                () = &mut stop => return,
                _ = ticks.tick() => {}
            }
            match self.refresh(&pool, &metrics).await {
                Ok(()) if failing => {
                    failing = false;
                    tracing::info!("reading the models without a price works again");
                }
                Ok(()) => {}
                Err(error) if !failing => {
                    failing = true;
                    tracing::warn!(
                        error = %crate::db::describe_any(&error),
                        "could not read the models without a price; keeping those already known"
                    );
                }
                Err(_) => {}
            }
        }
    }

    /// Records the models that cost reports showed have no price, so that every instance
    /// refuses them. Returns once the records are durable; an error means they may not be, and
    /// the reports should be sent again.
    ///
    /// Only a request checked under the price list now in force (its last allowed server check
    /// recorded this version) shows the model has no price under this list. A report of a
    /// request checked under another version, such as one queued in the collector before the
    /// model was priced and delivered after the refusal was lifted, is logged and counted but
    /// refuses nothing.
    pub async fn record_unpriced(
        &self,
        pool: &Pool,
        reports: &[UnpricedReport],
        metrics: &Metrics,
    ) -> Result<(), Error> {
        let current = self.version();
        // The first request of each model and kind checked under the current list, in a fixed
        // order.
        let mut first: BTreeMap<(&str, PriceKind), &str> = BTreeMap::new();
        for report in reports {
            metrics
                .unpriced_reports
                .get_or_create(&ModelLabels {
                    model: report.model.clone(),
                })
                .inc();
            if report.price_version.as_deref() == current {
                first
                    .entry((&report.model, report.kind))
                    .or_insert(&report.request_id);
            } else {
                tracing::warn!(
                    model = report.model,
                    request_id = report.request_id,
                    request_price_version = report.price_version.as_deref().unwrap_or("none"),
                    price_version = current.unwrap_or("none"),
                    "a report without a cost for a request checked under another price list; \
                     the model is not refused for it"
                );
            }
        }
        if first.is_empty() {
            return Ok(());
        }
        let models: Vec<&str> = first.keys().map(|(model, _)| *model).collect();
        let kinds: Vec<&str> = first.keys().map(|(_, kind)| kind.stored()).collect();
        let request_ids: Vec<&str> = first.values().copied().collect();
        let client = pool.get().await?;
        let rows = client
            .query(
                "INSERT INTO unpriced_models (model, price_kind, request_id, price_version)
                 SELECT model, price_kind, request_id, $4
                 FROM unnest($1::text[], $2::text[], $3::text[]) AS t(model, price_kind, request_id)
                 ON CONFLICT (model, price_kind) DO NOTHING
                 RETURNING model, price_kind",
                &[&models, &kinds, &request_ids, &current],
            )
            .await?;
        let added: BTreeSet<(String, String)> = rows
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect::<Result<_, tokio_postgres::Error>>()?;
        for ((model, kind), request_id) in &first {
            let kind = kind.stored();
            if added.contains(&((*model).to_owned(), kind.to_owned())) {
                tracing::error!(
                    model,
                    price_kind = kind,
                    request_id,
                    price_version = current.unwrap_or("none"),
                    "agentgateway has no price for this model, so it charged nothing for the \
                     request; the model is refused from now on. Stop agentgateway and the \
                     companion and add the missing price (a token price to both the price list \
                     and agentgateway's catalog; a per-request or image price to the list only). \
                     If the price list already had it, also delete the model's rows from \
                     unpriced_models while Postgres is running, since a restart keeps a refusal \
                     recorded under the same list version. Then start them again"
                );
            } else {
                tracing::warn!(
                    model,
                    request_id,
                    "another request of a model without a price was answered before its refusal"
                );
            }
        }
        self.add_unpriced(
            first
                .keys()
                .map(|(model, kind)| ((*model).to_owned(), *kind)),
            metrics,
        );
        Ok(())
    }
}

/// A report showing a model has no price of a kind: one with token counts but no cost, or a
/// successful KServe inference call of a model without a price per request. It names the model
/// its gateway check recorded, the kind of price missing, the request, and the price list version
/// its last allowed server check recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnpricedReport {
    pub model: String,
    pub kind: PriceKind,
    pub request_id: String,
    pub price_version: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prices() -> Prices {
        Prices::new(
            PriceList::parse(b"[tokens.custom.priced]\ninput = \"1\"\noutput = \"2\"\n")
                .expect("valid"),
        )
    }

    use PriceKind::{AudioMinutes, PerRequest, Tokens};

    #[test]
    fn without_a_list_only_models_found_without_a_price_are_refused() {
        let prices = Prices::none();
        assert_eq!(prices.refusal("priced", Tokens), None);
        assert_eq!(prices.refusal("other", Tokens), None);
        prices.add_unpriced([("other".to_owned(), Tokens)], &Metrics::default());
        let refusal = prices.refusal("other", Tokens).expect("refused");
        assert_eq!(refusal.status, 403);
        assert_eq!(refusal.body["error"]["type"], "model_not_priced");
        assert_eq!(
            refusal.reason,
            "a cost report showed the model has no price"
        );
        assert_eq!(prices.refusal("priced", Tokens), None);
        // Found without a token price, it is not refused for a request priced per request.
        assert_eq!(prices.refusal("other", PerRequest), None);
        prices.add_unpriced([("other".to_owned(), PerRequest)], &Metrics::default());
        let refusal = prices.refusal("other", PerRequest).expect("refused");
        assert!(
            refusal.reason.contains("no price per request"),
            "{refusal:?}"
        );
    }

    #[test]
    fn a_configured_list_refuses_every_model_the_list_does_not_name() {
        let prices = prices();
        assert_eq!(prices.refusal("priced", Tokens), None);
        let refusal = prices.refusal("other", Tokens).expect("refused");
        assert_eq!(refusal.body["error"]["type"], "model_not_priced");
        assert!(refusal.reason.contains("no token rate"));
    }

    #[test]
    fn a_configured_list_needs_the_kind_of_price_the_request_needs() {
        let prices = Prices::new(
            PriceList::parse(
                b"[tokens.custom.chat]\ninput = \"1\"\noutput = \"2\"\n\
                  [inference.model-k]\nper_request = \"0.0001\"\n",
            )
            .expect("valid"),
        );
        assert_eq!(prices.per_request_nanos("model-k"), Some(100_000));
        assert_eq!(prices.per_request_nanos("chat"), None);
        assert_eq!(prices.refusal("model-k", PerRequest), None);
        assert_eq!(prices.refusal("chat", Tokens), None);
        // A model priced per request only is refused for token APIs, and one priced by tokens
        // only for KServe calls, whose inference would otherwise never be charged.
        let refusal = prices.refusal("model-k", Tokens).expect("refused");
        assert!(refusal.reason.contains("no token rate"), "{refusal:?}");
        let refusal = prices.refusal("chat", PerRequest).expect("refused");
        assert!(
            refusal.reason.contains("no price per request"),
            "{refusal:?}"
        );
        assert_eq!(Prices::none().per_request_nanos("model-k"), None);
    }

    #[test]
    fn a_transcription_needs_a_minute_rate() {
        let list = PriceList::parse(
            b"[tokens.custom.chat]\ninput = \"1\"\noutput = \"2\"\n\
              [tokens.openai.whisper-1]\ninput = \"0\"\noutput = \"0\"\n\
              per_audio_minute = \"0.006\"\n",
        )
        .expect("valid");
        let prices = Prices::new(list);
        assert_eq!(prices.refusal("whisper-1", AudioMinutes), None);
        assert_eq!(prices.minute_nanos("whisper-1", None), Some(6_000_000));
        assert_eq!(
            prices.minute_nanos("whisper-1", Some("other")),
            Some(6_000_000)
        );
        // Token prices, but no minute rate: refused, since no report would show it.
        let refusal = prices.refusal("chat", AudioMinutes).expect("refused");
        assert_eq!(refusal.status, 403);
        assert_eq!(refusal.body["error"]["type"], "model_not_priced");
        assert!(
            refusal.reason.contains("per-audio-minute"),
            "{}",
            refusal.reason
        );
        assert!(prices.refusal("unknown", AudioMinutes).is_some());
        assert!(Prices::none().refusal("whisper-1", AudioMinutes).is_some());
    }

    #[test]
    fn an_unpriced_image_provider_stops_only_image_calls() {
        let prices = prices();
        assert!(prices.check_image("priced", None).is_ok());
        prices.add_unpriced(
            [("priced".to_owned(), PriceKind::Images)],
            &Metrics::default(),
        );
        assert!(prices.check_image("priced", None).is_err());
        assert!(
            prices
                .check_image(
                    "priced",
                    Some(&crate::check::input::ImageOptions {
                        size: "auto".into(),
                        quality: "auto".into(),
                        count: 1
                    })
                )
                .is_err()
        );
        assert!(prices.refusal("priced", Tokens).is_none());
    }

    #[test]
    fn realtime_rejects_different_cached_prices() {
        let list = PriceList::parse(
            b"[tokens.custom.art]\ninput = \"1\"\noutput = \"2\"\ncache_read = \"0.1\"\n",
        )
        .expect("list");
        assert!(Prices::new(list).realtime_rates("art", "custom").is_none());
    }

    #[test]
    fn the_price_kind_follows_the_path() {
        assert_eq!(PriceKind::for_path("/v2/models/m/infer"), PerRequest);
        assert_eq!(PriceKind::for_path("/v2/models/m/ready"), PerRequest);
        assert_eq!(PriceKind::for_path("/v1/chat/completions"), Tokens);
        assert_eq!(PriceKind::for_path("/v1/embeddings"), Tokens);
        assert_eq!(
            PriceKind::for_path("/v1/audio/transcriptions"),
            AudioMinutes
        );
        assert_eq!(
            PriceKind::for_path("/v1/audio/speech"),
            PriceKind::Characters
        );
        assert_eq!(PriceKind::from_stored(Tokens.stored()), Some(Tokens));
        assert_eq!(
            PriceKind::from_stored(PerRequest.stored()),
            Some(PerRequest)
        );
    }

    #[test]
    fn the_version_is_the_lists() {
        assert!(
            prices()
                .version()
                .expect("a version")
                .starts_with("sha256:")
        );
        assert_eq!(Prices::none().version(), None);
    }

    #[test]
    fn settings_require_a_file_and_reject_the_removed_strict_option() {
        let settings: PriceSettings = toml::from_str("file = \"/etc/prices.toml\"").expect("valid");
        assert_eq!(settings.file, std::path::Path::new("/etc/prices.toml"));
        assert!(toml::from_str::<PriceSettings>("file = \"x\"\nstrict = true").is_err());
    }
}
