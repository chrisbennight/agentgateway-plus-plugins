//! Our price list in the companion service, and the models refused for having no price.
//!
//! The price list (`crates/price-list`) is the file agentgateway's prices are checked against.
//! The service reads it at startup and uses it four ways:
//!
//! - **Its version** is recorded with every decision in the audit log and, through the request's
//!   last allowed server check, with every charge.
//! - **Prices per request.** KServe inference calls carry no token counts, so agentgateway
//!   reports them without a cost. The service charges the model's price per request from the
//!   list for every inference call a model server answered successfully (see
//!   [`crate::charging`]).
//! - **Models without a price.** agentgateway charges nothing for a model it has no price for: it
//!   reports the request's token counts but no cost. A successful KServe inference call of a model
//!   the list has no price per request for cannot be charged either. When a cost report shows
//!   either, the model is
//!   recorded in the `unpriced_models` table, an error is logged and counted
//!   (`companion_unpriced_model_reports_total`), and every check refuses the model from then on.
//!   Only a request checked under the price list now in force can do this: a report of a request
//!   checked under an earlier list (delivered late, after the model was priced) is only logged
//!   and counted.
//!   Each instance reads the table every second, so all of them refuse it. The refusal is lifted
//!   by adding the model's price to the price list (and to agentgateway's configuration, which
//!   the configuration check enforces) and restarting the service: at startup, every model the
//!   price list prices is removed from the table, unless its refusal was recorded under this same
//!   version of the list, which already named it and still left agentgateway without a price. An administrator can also delete a model's row;
//!   each instance stops refusing it once restarted.
//! - **Strict mode** (`strict = true`) refuses every model the price list does not name, by tokens
//!   or per request, from its first request.
//!
//! A model is matched by name alone, whatever its provider: the companion service sees the model
//! a request names, not the provider agentgateway prices it under.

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
    /// Our price list, the same file agentgateway's `modelCatalog` is checked against.
    pub file: PathBuf,
    /// Refuse every model the price list does not name, from its first request.
    #[serde(default)]
    pub strict: bool,
}

/// How often each instance reads the models refused for having no price.
pub const REFRESH_EVERY: Duration = Duration::from_secs(1);

/// The price list and the models refused for having no price.
#[derive(Debug, Default)]
pub struct Prices {
    list: Option<PriceList>,
    strict: bool,
    /// Models a cost report showed have no price. Only ever grows while the service runs: a
    /// refusal is lifted at startup.
    unpriced: RwLock<BTreeSet<String>>,
}

impl Prices {
    /// No price list: nothing is refused for its price, and records name no price version.
    pub fn none() -> Self {
        Self::default()
    }

    /// The price list named by the settings, read and checked, or none.
    pub fn load(settings: Option<&PriceSettings>) -> Result<Self, Error> {
        let Some(settings) = settings else {
            return Ok(Self::none());
        };
        Ok(Self::new(PriceList::load(&settings.file)?, settings.strict))
    }

    pub fn new(list: PriceList, strict: bool) -> Self {
        Self {
            list: Some(list),
            strict,
            unpriced: RwLock::default(),
        }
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

    /// The refusal of `model`, if it may not be used: it is known to have no price, or strict
    /// mode is on and the price list does not name it.
    pub fn refusal(&self, model: &str) -> Option<Refusal> {
        if self.is_unpriced(model) {
            return Some(Refusal::new(
                403,
                "model_not_priced",
                "This model has no price, so its use cannot be charged to a budget. It is \
                 refused until an administrator adds its price.",
                "a cost report showed the model has no price",
            ));
        }
        let listed = self
            .list
            .as_ref()
            .is_some_and(|list| list.prices_model(model));
        if self.strict && !listed {
            return Some(Refusal::new(
                403,
                "model_not_priced",
                "This model is not in the price list, so its use cannot be charged to a budget. \
                 It is refused until an administrator adds its price.",
                "the model is not in the price list, and the settings refuse such models",
            ));
        }
        None
    }

    fn is_unpriced(&self, model: &str) -> bool {
        // A poisoned lock means a panic while adding names; the set is still a valid set.
        self.unpriced
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(model)
    }

    fn add_unpriced<'a>(&self, models: impl IntoIterator<Item = &'a str>, metrics: &Metrics) {
        let mut unpriced = self
            .unpriced
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        unpriced.extend(models.into_iter().map(str::to_owned));
        metrics
            .unpriced_models
            .set(i64::try_from(unpriced.len()).unwrap_or(i64::MAX));
    }

    /// At startup: lifts the refusal of every model the price list now prices, if the refusal
    /// was recorded under another version of the list, and returns them. A refusal recorded
    /// under this very version stays: agentgateway had no price for the model even with this
    /// list (for example, the list names it under another provider than agentgateway uses).
    pub async fn lift_priced(&self, pool: &Pool) -> Result<Vec<String>, Error> {
        let Some(list) = &self.list else {
            return Ok(Vec::new());
        };
        let models: Vec<&str> = list.models().collect();
        let client = pool.get().await?;
        let rows = client
            .query(
                "DELETE FROM unpriced_models
                 WHERE model = ANY($1::text[]) AND price_version IS DISTINCT FROM $2
                 RETURNING model",
                &[&models, &list.version()],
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
            .query("SELECT model FROM unpriced_models", &[])
            .await?;
        let models = rows
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<Vec<String>, _>>()?;
        self.add_unpriced(models.iter().map(String::as_str), metrics);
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
        // The first request of each model checked under the current list, in a fixed order.
        let mut first: BTreeMap<&str, &str> = BTreeMap::new();
        for report in reports {
            metrics
                .unpriced_reports
                .get_or_create(&ModelLabels {
                    model: report.model.clone(),
                })
                .inc();
            if report.price_version.as_deref() == current {
                first.entry(&report.model).or_insert(&report.request_id);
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
        let models: Vec<&str> = first.keys().copied().collect();
        let request_ids: Vec<&str> = first.values().copied().collect();
        let client = pool.get().await?;
        let rows = client
            .query(
                "INSERT INTO unpriced_models (model, request_id, price_version)
                 SELECT model, request_id, $3 FROM unnest($1::text[], $2::text[])
                     AS t(model, request_id)
                 ON CONFLICT (model) DO NOTHING
                 RETURNING model",
                &[&models, &request_ids, &current],
            )
            .await?;
        let added: BTreeSet<String> = rows
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<_, _>>()?;
        for (model, request_id) in &first {
            if added.contains(*model) {
                tracing::error!(
                    model,
                    request_id,
                    price_version = current.unwrap_or("none"),
                    "agentgateway has no price for this model, so it charged nothing for the \
                     request; the model is refused from now on. Add its price to the price list \
                     and restart to lift the refusal"
                );
            } else {
                tracing::warn!(
                    model,
                    request_id,
                    "another request of a model without a price was answered before its refusal"
                );
            }
        }
        self.add_unpriced(models, metrics);
        Ok(())
    }
}

/// A report with token counts but no cost: the model its gateway check recorded, the request,
/// and the price list version its last allowed server check recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnpricedReport {
    pub model: String,
    pub request_id: String,
    pub price_version: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prices(strict: bool) -> Prices {
        Prices::new(
            PriceList::parse(b"[tokens.custom.priced]\ninput = \"1\"\noutput = \"2\"\n")
                .expect("valid"),
            strict,
        )
    }

    #[test]
    fn without_strict_mode_only_models_found_without_a_price_are_refused() {
        let prices = prices(false);
        assert_eq!(prices.refusal("priced"), None);
        assert_eq!(prices.refusal("other"), None);
        prices.add_unpriced(["other"], &Metrics::default());
        let refusal = prices.refusal("other").expect("refused");
        assert_eq!(refusal.status, 403);
        assert_eq!(refusal.body["error"]["type"], "model_not_priced");
        assert_eq!(
            refusal.reason,
            "a cost report showed the model has no price"
        );
        assert_eq!(prices.refusal("priced"), None);
    }

    #[test]
    fn strict_mode_refuses_every_model_the_list_does_not_name() {
        let prices = prices(true);
        assert_eq!(prices.refusal("priced"), None);
        let refusal = prices.refusal("other").expect("refused");
        assert_eq!(refusal.body["error"]["type"], "model_not_priced");
        assert!(refusal.reason.contains("not in the price list"));
        // Strict mode needs a price list: without one, nothing is listed.
        let none = Prices {
            strict: true,
            ..Prices::none()
        };
        assert!(none.refusal("priced").is_some());
    }

    #[test]
    fn prices_per_request_count_as_listed() {
        let prices = Prices::new(
            PriceList::parse(b"[inference.model-k]\nper_request = \"0.0001\"\n").expect("valid"),
            true,
        );
        assert_eq!(prices.per_request_nanos("model-k"), Some(100_000));
        assert_eq!(prices.per_request_nanos("other"), None);
        assert_eq!(prices.refusal("model-k"), None, "strict mode allows it");
        assert!(prices.refusal("other").is_some());
        assert_eq!(Prices::none().per_request_nanos("model-k"), None);
    }

    #[test]
    fn the_version_is_the_lists() {
        assert!(
            prices(false)
                .version()
                .expect("a version")
                .starts_with("sha256:")
        );
        assert_eq!(Prices::none().version(), None);
    }

    #[test]
    fn settings_name_the_file_and_default_to_not_strict() {
        let settings: PriceSettings = toml::from_str("file = \"/etc/prices.toml\"").expect("valid");
        assert!(!settings.strict);
        assert!(toml::from_str::<PriceSettings>("file = \"x\"\nstrcit = true").is_err());
    }
}
