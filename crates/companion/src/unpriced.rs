//! Models refused because agentgateway has no price for them.
//!
//! agentgateway's model catalog is the only source of prices: the service charges exactly the
//! cost agentgateway reports (see [`crate::charging`]), and a cost of zero is a valid price for a
//! free model. A model missing from the catalog is answered and reported with its token counts
//! but no cost at all, so nothing can be charged:
//!
//! - the model is recorded in the `unpriced_models` table, an error is logged and counted
//!   (`companion_unpriced_model_reports_total`), and every check refuses the model from then on.
//!   Every change to the table raises its data revision (see [`crate::revisions`]), and each
//!   instance then reads the whole table again and replaces what it held, so a refusal added or
//!   lifted at any instance applies at all of them within about a second.
//! - An administrator lifts the refusal through the admin interface once agentgateway's
//!   configuration gives the model a price (agentgateway reloads it while running). No restart is
//!   needed anywhere. A report of a request answered before the price was added can still arrive
//!   after the lift and refuse the model again; the administrator then lifts it again.

use std::collections::BTreeSet;
use std::sync::{Arc, RwLock};

use deadpool_postgres::Pool;

use crate::Error;
use crate::check::pipeline::Refusal;
use crate::metrics::{Metrics, ModelLabels};
use crate::revisions::{Area, Reload};

/// The models refused for having no price, as last read, with the data revision they were read
/// at.
#[derive(Debug, Default)]
pub struct Unpriced {
    models: RwLock<(i64, Arc<BTreeSet<String>>)>,
}

impl Unpriced {
    pub fn new() -> Self {
        Self::default()
    }

    /// The refusal of `model`, if a report showed agentgateway has no price for it.
    pub fn refusal(&self, model: &str) -> Option<Refusal> {
        self.current().contains(model).then(|| {
            Refusal::new(
                403,
                "model_not_priced",
                "This model has no price, so its use cannot be charged to a budget. It is \
                 refused until an administrator adds its price.",
                "a cost report showed the model has no price",
            )
        })
    }

    fn current(&self) -> Arc<BTreeSet<String>> {
        // A poisoned lock means a panic while swapping in a new set; the old one is still valid.
        self.models
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .1
            .clone()
    }

    /// Holds `models`, read at data revision `revision`, unless what is held was read at a
    /// later revision: two reads finishing out of order never put back an older state.
    fn install(&self, metrics: &Metrics, revision: i64, models: BTreeSet<String>) {
        let mut held = self
            .models
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if revision < held.0 {
            return;
        }
        metrics
            .unpriced_models
            .set(i64::try_from(models.len()).unwrap_or(i64::MAX));
        *held = (revision, Arc::new(models));
    }

    /// Reads the models refused for having no price, which any instance may have added or an
    /// admin lifted, together with their data revision, and replaces those held.
    pub async fn refresh(&self, pool: &Pool, metrics: &Metrics) -> Result<(), Error> {
        let mut client = pool.get().await?;
        // One snapshot, so the models read are exactly those of the revision read.
        let transaction = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await?;
        let revision: i64 = transaction
            .query_one(
                "SELECT COALESCE((SELECT revision FROM data_revisions WHERE area = $1), 0)",
                &[&Area::UnpricedModels.name()],
            )
            .await?
            .try_get(0)?;
        let rows = transaction
            .query(
                "SELECT DISTINCT model FROM unpriced_models WHERE price_kind = 'tokens'",
                &[],
            )
            .await?;
        transaction.commit().await?;
        let read = rows
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<BTreeSet<String>, _>>()?;
        self.install(metrics, revision, read);
        Ok(())
    }

    /// How a [`crate::revisions::Watcher`] reads the refused models again when their revision
    /// moves.
    pub fn reload(self: &Arc<Self>, pool: &Pool, metrics: &Arc<Metrics>) -> (Area, Reload) {
        let (unpriced, pool, metrics) = (self.clone(), pool.clone(), metrics.clone());
        (
            Area::UnpricedModels,
            Box::new(move || {
                let (unpriced, pool, metrics) = (unpriced.clone(), pool.clone(), metrics.clone());
                Box::pin(async move { unpriced.refresh(&pool, &metrics).await })
            }),
        )
    }

    /// Records the models that reports showed have no price, so that every instance refuses
    /// them. Returns once the records are durable; an error means they may not be, and the
    /// reports should be sent again.
    pub async fn record(
        &self,
        pool: &Pool,
        reports: &[UnpricedReport],
        metrics: &Metrics,
    ) -> Result<(), Error> {
        if reports.is_empty() {
            return Ok(());
        }
        for report in reports {
            metrics
                .unpriced_reports
                .get_or_create(&ModelLabels {
                    model: report.model.clone(),
                })
                .inc();
        }
        let models: Vec<&str> = reports.iter().map(|r| r.model.as_str()).collect();
        let request_ids: Vec<&str> = reports.iter().map(|r| r.request_id.as_str()).collect();
        let mut client = pool.get().await?;
        let transaction = client.transaction().await?;
        let added: BTreeSet<String> = transaction
            .query(
                "INSERT INTO unpriced_models (model, price_kind, request_id)
                 SELECT DISTINCT ON (model) model, 'tokens', request_id
                 FROM unnest($1::text[], $2::text[]) AS t(model, request_id)
                 ORDER BY model
                 ON CONFLICT (model, price_kind) DO NOTHING
                 RETURNING model",
                &[&models, &request_ids],
            )
            .await?
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<_, _>>()?;
        if !added.is_empty() {
            crate::revisions::bump(&transaction, Area::UnpricedModels).await?;
        }
        transaction.commit().await?;
        // The connection goes back to the pool before the read below takes one, so a pool of
        // one connection is enough.
        drop(client);
        for model in &added {
            tracing::error!(
                model,
                "agentgateway has no price for this model, so it charged nothing for the \
                 request; the model is refused from now on. Give it a price in agentgateway's \
                 modelCatalog, then lift the refusal in the admin interface (see \"Models \
                 without a price\" in the companion README)"
            );
        }
        // This instance refuses the reported models at once, including those another instance
        // recorded first and this one has not read yet; reading the table again, rather than
        // adding them, never puts back a refusal an admin lifted meanwhile.
        // If that read fails, the records are still durable and their revision has moved, so the
        // next poll of the revisions reads them.
        let held = self.current();
        if models.iter().any(|model| !held.contains(*model))
            && let Err(error) = self.refresh(pool, metrics).await
        {
            tracing::warn!(
                error = %crate::db::describe_any(&error),
                "could not read the models without a price again; the next poll will"
            );
        }
        Ok(())
    }
}

/// A report showing a model has no price: token counts but no cost. It names the model its
/// gateway check recorded, and the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnpricedReport {
    pub model: String,
    pub request_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_models_found_without_a_price_are_refused_and_a_refresh_replaces_them() {
        let unpriced = Unpriced::new();
        let metrics = Metrics::default();
        assert_eq!(unpriced.refusal("model-a"), None);
        unpriced.install(&metrics, 1, BTreeSet::from(["model-a".to_owned()]));
        let refusal = unpriced.refusal("model-a").expect("refused");
        assert_eq!(refusal.status, 403);
        assert_eq!(refusal.body["error"]["type"], "model_not_priced");
        assert_eq!(unpriced.refusal("model-b"), None);
        // An older read finishing late is ignored.
        unpriced.install(&metrics, 0, BTreeSet::new());
        assert!(unpriced.refusal("model-a").is_some());
        unpriced.install(&metrics, 2, BTreeSet::new());
        assert_eq!(unpriced.refusal("model-a"), None);
    }
}
