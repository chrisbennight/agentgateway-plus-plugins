//! Models refused because agentgateway has no price for them.
//!
//! agentgateway's model catalog is the only source of prices: the service charges exactly the
//! cost agentgateway reports (see [`crate::charging`]). A model missing from the catalog is
//! answered and reported with its usage but no cost; a model whose catalog rate is missing in
//! another way (for example audio without a per-minute rate) is reported with a cost of zero. A
//! zero cost is not a price: every price in the catalog must be above zero, and a deliberately
//! free model is not supported. Either report means nothing could be charged, so:
//!
//! - the model is recorded in the `unpriced_models` table, an error is logged and counted
//!   (`companion_unpriced_model_reports_total`), and every check refuses the model from then on,
//!   for every API. Each instance reads the whole table every [`REFRESH_EVERY`] and replaces what
//!   it knew, so a refusal added or lifted at any instance applies at all of them within about a
//!   second.
//! - An administrator lifts the refusal through the admin interface once agentgateway's
//!   configuration gives the model a price (agentgateway reloads it while running). No restart is
//!   needed anywhere.
//! - A report still queued from before the lift must not refuse the model again. While a model is
//!   refused, its requests are refused at the gateway check, so any report of it still on its way
//!   belongs to a request whose gateway check was recorded before the refusal, and so before the
//!   lift. A lift records the newest audit log record at that moment (`unpriced_model_lifts`), and
//!   a report refuses the model again only if its request's gateway check was recorded after it.
//!   Lifting and recording take the same per-model lock, so neither can miss the other.
//!
//! Calls agentgateway reports without any usage (a KServe inference call, a failed call) are not
//! charged and refuse nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use crate::Error;
use crate::check::pipeline::Refusal;
use crate::metrics::{Metrics, ModelLabels};
use deadpool_postgres::Pool;

/// How often each instance reads the models refused for having no price.
pub const REFRESH_EVERY: Duration = Duration::from_secs(1);

/// The first key of the advisory lock taken per model while recording or lifting its refusal:
/// any fixed number, unique to this purpose. The second key is the model name's hash.
pub const MODEL_LOCK: i32 = 0x6167_7570; // "agup"

/// Takes the per-model lock for each of `models`, in a fixed order so that two transactions
/// cannot wait on each other. Held until the transaction ends.
pub async fn lock_models(
    client: &tokio_postgres::Transaction<'_>,
    models: &BTreeSet<&str>,
) -> Result<(), Error> {
    for model in models {
        client
            .execute(
                "SELECT pg_advisory_xact_lock($1, hashtext($2))",
                &[&MODEL_LOCK, model],
            )
            .await?;
    }
    Ok(())
}

/// The models refused for having no price, as last read.
#[derive(Debug, Default)]
pub struct Unpriced {
    held: std::sync::Mutex<Held>,
}

/// What an instance holds: the refused models, and the ones it is recording itself. Each of
/// those is kept, and added to every read of the table, until a read that began after its
/// transaction ended, which is sure to show whether it was recorded. Events are numbered in
/// order by `next`.
#[derive(Debug, Default)]
struct Held {
    models: Arc<BTreeSet<String>>,
    recording: Vec<Recording>,
    next: u64,
}

/// A refusal this instance is recording: its model, its number, and the number of the moment its
/// transaction ended, once it has.
#[derive(Debug)]
struct Recording {
    number: u64,
    model: String,
    settled: Option<u64>,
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

    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        // A poisoned lock means a panic while changing what is held; it is still a valid state.
        self.held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn current(&self) -> Arc<BTreeSet<String>> {
        self.held().models.clone()
    }

    #[cfg(test)]
    fn replace(&self, models: BTreeSet<String>, metrics: &Metrics) {
        metrics
            .unpriced_models
            .set(i64::try_from(models.len()).unwrap_or(i64::MAX));
        self.held().models = Arc::new(models);
    }

    /// Adds the models this instance is recording, so it refuses them at once, and returns
    /// their numbers.
    fn add(&self, added: &[&str], metrics: &Metrics) -> Vec<u64> {
        let mut numbers = Vec::with_capacity(added.len());
        if added.is_empty() {
            return numbers;
        }
        let mut held = self.held();
        let mut models = (*held.models).clone();
        for model in added {
            models.insert((*model).to_owned());
            let number = held.next;
            held.next += 1;
            held.recording.push(Recording {
                number,
                model: (*model).to_owned(),
                settled: None,
            });
            numbers.push(number);
        }
        metrics
            .unpriced_models
            .set(i64::try_from(models.len()).unwrap_or(i64::MAX));
        held.models = Arc::new(models);
        numbers
    }

    /// Marks the refusals numbered `numbers` as settled: their transaction has committed, failed,
    /// or been abandoned. Any read of the table that begins after this shows whether they were
    /// recorded, so they are kept only until such a read.
    fn settle(&self, numbers: &[u64]) {
        if numbers.is_empty() {
            return;
        }
        let mut held = self.held();
        let at = held.next;
        held.next += 1;
        for recording in &mut held.recording {
            if numbers.contains(&recording.number) {
                recording.settled = Some(at);
            }
        }
    }

    /// Reads the models refused for having no price, which any instance may have added or an
    /// admin lifted, and replaces those held. A refusal this instance is recording, or settled
    /// after the read began, may be missing from it, so those are kept too.
    pub async fn refresh(&self, pool: &Pool, metrics: &Metrics) -> Result<(), Error> {
        let started = self.held().next;
        let client = pool.get().await?;
        let rows = client
            .query("SELECT DISTINCT model FROM unpriced_models", &[])
            .await?;
        let models = rows
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<BTreeSet<String>, _>>()?;
        self.apply_read(models, started, metrics);
        Ok(())
    }

    /// Replaces the held models with `models`, read by a read that began at `started`, plus the
    /// refusals still being recorded or settled since then.
    fn apply_read(&self, mut models: BTreeSet<String>, started: u64, metrics: &Metrics) {
        let mut held = self.held();
        held.recording
            .retain(|recording| recording.settled.is_none_or(|at| at >= started));
        models.extend(
            held.recording
                .iter()
                .map(|recording| recording.model.clone()),
        );
        metrics
            .unpriced_models
            .set(i64::try_from(models.len()).unwrap_or(i64::MAX));
        held.models = Arc::new(models);
    }

    /// Reads the refused models every [`REFRESH_EVERY`] until `stop` resolves. A failed read
    /// keeps the models already known and is logged once until a read succeeds again.
    pub async fn keep_refreshed(
        self: Arc<Self>,
        pool: Pool,
        metrics: Arc<Metrics>,
        stop: impl std::future::Future<Output = ()>,
    ) {
        crate::db::keep_reading("the models without a price", REFRESH_EVERY, stop, || {
            self.refresh(&pool, &metrics)
        })
        .await;
    }

    /// Records the models that reports showed have no price, so that every instance refuses
    /// them. Returns once the records are durable; an error means they may not be, and the
    /// reports should be sent again.
    ///
    /// A report refuses its model only if its request's gateway check was recorded after the
    /// model's last lift (see the module documentation); an earlier one is logged and counted.
    pub async fn record(
        &self,
        pool: &Pool,
        reports: &[UnpricedReport],
        metrics: &Metrics,
    ) -> Result<(), Error> {
        if reports.is_empty() {
            return Ok(());
        }
        // The newest request of each model, in a fixed order.
        let mut newest: BTreeMap<&str, &UnpricedReport> = BTreeMap::new();
        for report in reports {
            metrics
                .unpriced_reports
                .get_or_create(&ModelLabels {
                    model: report.model.clone(),
                })
                .inc();
            let entry = newest.entry(&report.model).or_insert(report);
            if report.audit_id > entry.audit_id {
                *entry = report;
            }
        }
        let names: BTreeSet<&str> = newest.keys().copied().collect();
        let models: Vec<&str> = newest.keys().copied().collect();
        let audit_ids: Vec<i64> = newest.values().map(|r| r.audit_id).collect();
        let mut client = pool.get().await?;
        let transaction = client.transaction().await?;
        lock_models(&transaction, &names).await?;
        // Read after the locks are held, so a lift that committed first is seen.
        let lifted: BTreeSet<String> = transaction
            .query(
                "SELECT t.model
                 FROM unnest($1::text[], $2::bigint[]) AS t(model, audit_id)
                 JOIN unpriced_model_lifts l
                   ON l.model = t.model AND t.audit_id <= l.last_audit_id",
                &[&models, &audit_ids],
            )
            .await?
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<_, _>>()?;
        let mut refuse = (Vec::new(), Vec::new());
        for (model, report) in &newest {
            if lifted.contains(*model) {
                tracing::warn!(
                    model,
                    request_id = report.request_id,
                    "a report without a price for a request checked before the model's refusal \
                     was lifted; the model is not refused for it"
                );
            } else {
                refuse.0.push(*model);
                refuse.1.push(report.request_id.as_str());
            }
        }
        let added: BTreeSet<String> = transaction
            .query(
                "INSERT INTO unpriced_models (model, price_kind, request_id)
                 SELECT model, 'tokens', request_id
                 FROM unnest($1::text[], $2::text[]) AS t(model, request_id)
                 ON CONFLICT (model, price_kind) DO NOTHING
                 RETURNING model",
                &[&refuse.0, &refuse.1],
            )
            .await?
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<_, _>>()?;
        // Held in memory before the commit releases the per-model locks, so a lift that follows
        // and the read after it always come later and clear it. Should the commit fail, the
        // export is sent again, and the next read of the table drops the refusal meanwhile.
        // Settled however the commit ends, even if this export is abandoned while it waits.
        let held = Settling {
            unpriced: self,
            numbers: self.add(&refuse.0, metrics),
        };
        transaction.commit().await?;
        drop(held);
        for (model, request_id) in refuse.0.iter().zip(&refuse.1) {
            if added.contains(*model) {
                tracing::error!(
                    model,
                    request_id,
                    "agentgateway has no price for this model, so it charged nothing for the \
                     request; the model is refused from now on. Give it a price above zero in \
                     agentgateway's modelCatalog, then lift the refusal in the admin interface \
                     (see \"Models without a price\" in the companion README)"
                );
            } else {
                tracing::warn!(
                    model,
                    request_id,
                    "another request of a model without a price was answered before its refusal"
                );
            }
        }
        Ok(())
    }
}

/// Settles the refusals it holds when dropped (see [`Unpriced::settle`]).
struct Settling<'a> {
    unpriced: &'a Unpriced,
    numbers: Vec<u64>,
}

impl Drop for Settling<'_> {
    fn drop(&mut self) {
        self.unpriced.settle(&self.numbers);
    }
}

/// A report showing a model has no price: usage but no cost, or a cost of zero. It names the
/// model and the audit log id of its request's gateway check, and the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnpricedReport {
    pub model: String,
    pub request_id: String,
    pub audit_id: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A refusal being recorded survives a read that may predate it, until a read that began
    /// after its transaction ended, however it ended: even an abandoned export settles it.
    #[test]
    fn a_refusal_being_recorded_is_kept_until_a_later_read() {
        let unpriced = Unpriced::new();
        let metrics = Metrics::default();
        let started = unpriced.held().next;
        let settling = Settling {
            unpriced: &unpriced,
            numbers: unpriced.add(&["model-a"], &metrics),
        };
        unpriced.apply_read(BTreeSet::new(), started, &metrics);
        assert!(
            unpriced.refusal("model-a").is_some(),
            "kept while recording"
        );
        drop(settling);
        unpriced.apply_read(BTreeSet::new(), started, &metrics);
        assert!(
            unpriced.refusal("model-a").is_some(),
            "kept by a read that began before it settled"
        );
        let later = unpriced.held().next;
        unpriced.apply_read(BTreeSet::new(), later, &metrics);
        assert!(
            unpriced.refusal("model-a").is_none(),
            "a later read decides, here showing it was never recorded"
        );
    }

    #[test]
    fn only_models_found_without_a_price_are_refused_and_a_refresh_replaces_them() {
        let unpriced = Unpriced::new();
        let metrics = Metrics::default();
        assert_eq!(unpriced.refusal("model-a"), None);
        let numbers = unpriced.add(&["model-a"], &metrics);
        unpriced.settle(&numbers);
        let refusal = unpriced.refusal("model-a").expect("refused");
        assert_eq!(refusal.status, 403);
        assert_eq!(refusal.body["error"]["type"], "model_not_priced");
        assert_eq!(
            refusal.reason,
            "a cost report showed the model has no price"
        );
        assert_eq!(unpriced.refusal("model-b"), None);
        // A lifted refusal is gone once the table is read again.
        unpriced.replace(BTreeSet::new(), &metrics);
        assert_eq!(unpriced.refusal("model-a"), None);
    }
}
