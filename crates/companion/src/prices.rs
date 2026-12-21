//! The price catalog as each instance holds it: every provider route's price versions, history
//! and scheduled versions included.
//!
//! The catalog is data in the database (`rate_kinds`, `price_versions`, `price_rates`), changed
//! through the admin API (see [`crate::admin::prices`]). Each instance holds all of it in memory
//! and reads it again whenever the [`Area::Prices`] data revision moves (see
//! [`crate::revisions`]), so a version saved at any instance is held by every instance within
//! about a second, with no restart.
//!
//! A version is a complete price: a set of rates, each for one kind of usage and optionally
//! narrowed by a condition. A route's price at a moment is its version with the latest effective
//! time at or before that moment; of versions with the same effective time, the one saved last.
//! A version takes effect at least two seconds after it is saved, so every instance holds it
//! before it applies. Versions are never changed or removed: a scheduled version is replaced by
//! saving another one, at the same effective time or earlier.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use deadpool_postgres::Pool;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::Error;
use crate::revisions::{Area, Reload};

/// Time as the API writes it, in a `to_char` format.
pub const TIME: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'";

/// The columns of a version as [`Version::from_row`] reads them, from `price_versions v` joined
/// with `provider_routes r`. The rates are read in the same statement, so a version is never
/// seen without them.
pub fn version_columns() -> String {
    format!(
        "v.id, v.route_id, r.model, r.server_label, r.upstream_provider,
         (extract(epoch FROM v.effective_at) * 1000000)::bigint,
         to_char(v.effective_at AT TIME ZONE 'UTC', {TIME}),
         to_char(v.saved_at AT TIME ZONE 'UTC', {TIME}),
         v.set_by, v.set_by_kind, v.source_kind, v.source_url,
         to_char(v.source_read_at AT TIME ZONE 'UTC', {TIME}), v.evidence_sha256,
         COALESCE((SELECT json_agg(json_build_object(
                       'kind', p.rate_kind, 'unit', k.unit, 'condition', p.condition,
                       'rate', p.rate::text) ORDER BY p.rate_kind, p.condition::text)
                   FROM price_rates p JOIN rate_kinds k ON k.name = p.rate_kind
                   WHERE p.version_id = v.id), '[]')::text,
         v.approved_by, v.proposal_id"
    )
}

/// One rate of a version.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Rate {
    /// The rate kind, such as `input_text`.
    pub kind: String,
    /// What the rate is per, such as `per_million_tokens`.
    pub unit: String,
    /// `{}` for every request, or the condition a request must match.
    pub condition: Value,
    /// US dollars per unit, as an exact decimal such as `3.00`.
    pub rate: String,
}

/// One price version of a provider route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub id: i64,
    pub route_id: i64,
    pub model: String,
    pub server_label: String,
    pub upstream_provider: String,
    /// The effective time, in microseconds since 1970.
    pub effective: i64,
    pub effective_at: String,
    pub saved_at: String,
    /// Who or what set it: `issuer#subject`, or a source's name.
    pub set_by: String,
    /// `person`, `agent`, `source` or `settings`.
    pub set_by_kind: String,
    /// Where the price came from: kind, address, when read, evidence digest.
    pub source: Value,
    pub rates: Vec<Rate>,
    /// Who approved it (`issuer#subject`), when it was saved by approving a proposal.
    pub approved_by: Option<String>,
    /// The proposal it was saved from, if any.
    pub proposal_id: Option<i64>,
}

/// Where a version stands at a moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    /// Its effective time has not come yet.
    Scheduled,
    /// It is the route's price.
    InEffect,
    /// A later version applies instead.
    Superseded,
}

impl Standing {
    pub fn name(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::InEffect => "in_effect",
            Self::Superseded => "superseded",
        }
    }
}

impl Version {
    /// A version read with [`version_columns`].
    pub fn from_row(row: &tokio_postgres::Row) -> Result<Self, Error> {
        let rates: Option<String> = row.try_get(14)?;
        let rates = match rates {
            Some(text) => serde_json::from_str(&text)
                .map_err(|_| "a price version's stored rates are unreadable")?,
            None => Vec::new(),
        };
        Ok(Self {
            id: row.try_get(0)?,
            route_id: row.try_get(1)?,
            model: row.try_get(2)?,
            server_label: row.try_get(3)?,
            upstream_provider: row.try_get(4)?,
            effective: row.try_get(5)?,
            effective_at: row.try_get(6)?,
            saved_at: row.try_get(7)?,
            set_by: row.try_get(8)?,
            set_by_kind: row.try_get(9)?,
            source: json!({
                "kind": row.try_get::<_, String>(10)?,
                "url": row.try_get::<_, Option<String>>(11)?,
                "read_at": row.try_get::<_, Option<String>>(12)?,
                "evidence_sha256": row.try_get::<_, Option<String>>(13)?,
            }),
            rates,
            approved_by: row.try_get(15)?,
            proposal_id: row.try_get(16)?,
        })
    }

    /// The version as the admin API writes it.
    pub fn json(&self, standing: Standing) -> Value {
        json!({
            "id": self.id,
            "route_id": self.route_id,
            "model": self.model,
            "server_label": self.server_label,
            "upstream_provider": self.upstream_provider,
            "effective_at": self.effective_at,
            "saved_at": self.saved_at,
            "set_by": self.set_by,
            "set_by_kind": self.set_by_kind,
            "source": self.source,
            "rates": self.rates_json(),
            "approved_by": self.approved_by,
            "proposal_id": self.proposal_id,
            "standing": standing.name(),
        })
    }

    /// The rates as the APIs write them.
    pub fn rates_json(&self) -> Value {
        self.rates
            .iter()
            .map(|rate| {
                json!({
                    "kind": rate.kind,
                    "unit": rate.unit,
                    "condition": rate.condition,
                    "rate": rate.rate,
                })
            })
            .collect()
    }

    /// Whether the version has a rate for `kind` that applies to every request.
    pub fn has_base_rate(&self, kind: &str) -> bool {
        self.rates
            .iter()
            .any(|rate| rate.kind == kind && rate.condition.as_object().is_some_and(Map::is_empty))
    }
}

/// The catalog at one moment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Catalog {
    /// Each route's versions, by effective time and then by when saved.
    by_route: HashMap<i64, Vec<Version>>,
    /// Each model's routes that have versions, by server label.
    routes_of_model: HashMap<String, Vec<i64>>,
}

impl Catalog {
    pub fn new(versions: impl IntoIterator<Item = Version>) -> Self {
        let mut by_route: HashMap<i64, Vec<Version>> = HashMap::new();
        for version in versions {
            by_route.entry(version.route_id).or_default().push(version);
        }
        let mut routes_of_model: HashMap<String, Vec<(String, i64)>> = HashMap::new();
        for (route, versions) in &mut by_route {
            versions.sort_by_key(|version| (version.effective, version.id));
            if let Some(first) = versions.first() {
                routes_of_model
                    .entry(first.model.clone())
                    .or_default()
                    .push((first.server_label.clone(), *route));
            }
        }
        let routes_of_model = routes_of_model
            .into_iter()
            .map(|(model, mut routes)| {
                routes.sort();
                (model, routes.into_iter().map(|(_, route)| route).collect())
            })
            .collect();
        Self {
            by_route,
            routes_of_model,
        }
    }

    /// The route's version in effect at `at` (microseconds since 1970), if any.
    pub fn in_effect(&self, route: i64, at: i64) -> Option<&Version> {
        self.history(route)
            .iter()
            .rev()
            .find(|version| version.effective <= at)
    }

    /// Every version of the route, by effective time and then by when saved.
    pub fn history(&self, route: i64) -> &[Version] {
        self.by_route.get(&route).map_or(&[], Vec::as_slice)
    }

    /// Where `version` stands at `at`.
    pub fn standing(&self, version: &Version, at: i64) -> Standing {
        if version.effective > at {
            Standing::Scheduled
        } else if self
            .in_effect(version.route_id, at)
            .is_some_and(|current| current.id == version.id)
        {
            Standing::InEffect
        } else {
            Standing::Superseded
        }
    }

    /// Every version whose effective time is after `at`, soonest first.
    pub fn scheduled(&self, at: i64) -> Vec<&Version> {
        let mut scheduled: Vec<&Version> = self
            .by_route
            .values()
            .flatten()
            .filter(|version| version.effective > at)
            .collect();
        scheduled.sort_by_key(|version| (version.effective, version.id));
        scheduled
    }

    /// The prices of `model`'s routes in effect at `at`, by server label, as the model list
    /// shows them.
    pub fn model_prices(&self, model: &str, at: i64) -> Value {
        self.routes_of_model
            .get(model)
            .into_iter()
            .flatten()
            .filter_map(|route| self.in_effect(*route, at))
            .map(|version| {
                json!({
                    "server_label": version.server_label,
                    "upstream_provider": version.upstream_provider,
                    "effective_at": version.effective_at,
                    "rates": version.rates_json(),
                })
            })
            .collect()
    }
}

/// The `prices` data revision: 0 before any price was saved.
pub async fn prices_revision(client: &impl tokio_postgres::GenericClient) -> Result<i64, Error> {
    Ok(client
        .query_opt(
            "SELECT revision FROM data_revisions WHERE area = $1",
            &[&Area::Prices.name()],
        )
        .await?
        .map(|row| row.try_get(0))
        .transpose()?
        .unwrap_or(0))
}

/// `time` in microseconds since 1970.
pub fn micros(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |elapsed| {
        i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX)
    })
}

/// The catalog as last read, shared by the admin interface, the model list and charging, with
/// the `prices` data revision it was read at.
#[derive(Debug, Default)]
pub struct PriceCatalog {
    current: RwLock<(i64, Arc<Catalog>)>,
}

/// Reads the `prices` data revision, then every version, through `client`.
async fn load(client: &impl tokio_postgres::GenericClient) -> Result<(i64, Catalog), Error> {
    let revision = prices_revision(client).await?;
    let rows = client
        .query(
            &format!(
                "SELECT {} FROM price_versions v JOIN provider_routes r ON r.id = v.route_id",
                version_columns()
            ),
            &[],
        )
        .await?;
    let versions = rows
        .iter()
        .map(Version::from_row)
        .collect::<Result<Vec<_>, _>>()?;
    Ok((revision, Catalog::new(versions)))
}

impl PriceCatalog {
    /// The catalog now.
    pub fn current(&self) -> Arc<Catalog> {
        self.held().1
    }

    fn held(&self) -> (i64, Arc<Catalog>) {
        // A poisoned lock means a panic while swapping in a new catalog; the old one is valid.
        self.current
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The catalog as committed at `revision` or later: the one held, unless it was read at an
    /// earlier revision, in which case it is read again first through `client`, the caller's own
    /// connection or transaction, so a charge holding a connection never waits for a second one
    /// from the same pool. The revision is read before the versions, so the versions read are at
    /// least as new as the revision they are held under.
    pub async fn at_least(
        &self,
        client: &impl tokio_postgres::GenericClient,
        revision: i64,
    ) -> Result<Arc<Catalog>, Error> {
        let (held, catalog) = self.held();
        if held >= revision {
            return Ok(catalog);
        }
        let (revision, catalog) = load(client).await?;
        self.install(revision, catalog);
        Ok(self.current())
    }

    /// Reads the `prices` data revision and every version, in one snapshot, and holds them from
    /// now on, unless what is held was read at a later revision: two reads finishing out of
    /// order never put back an older catalog.
    pub async fn refresh(&self, pool: &Pool) -> Result<(), Error> {
        let mut client = pool.get().await?;
        let transaction = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await?;
        let (revision, catalog) = load(&*transaction).await?;
        transaction.commit().await?;
        self.install(revision, catalog);
        Ok(())
    }

    /// Holds `catalog`, read at `revision`, unless what is held was read at a later revision.
    fn install(&self, revision: i64, catalog: Catalog) {
        let mut held = self
            .current
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if revision < held.0 {
            return;
        }
        if *held.1 != catalog {
            tracing::info!(
                routes = catalog.by_route.len(),
                versions = catalog.by_route.values().map(Vec::len).sum::<usize>(),
                "price catalog read"
            );
        }
        *held = (revision, Arc::new(catalog));
    }

    /// How a [`crate::revisions::Watcher`] reads the catalog again when its revision moves.
    pub fn reload(self: &Arc<Self>, pool: &Pool) -> (Area, Reload) {
        let (catalog, pool) = (self.clone(), pool.clone());
        (
            Area::Prices,
            Box::new(move || {
                let (catalog, pool) = (catalog.clone(), pool.clone());
                Box::pin(async move { catalog.refresh(&pool).await })
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(id: i64, route: i64, effective: i64, kinds: &[&str]) -> Version {
        Version {
            id,
            route_id: route,
            model: "model-a".to_owned(),
            server_label: format!("label-{route}"),
            upstream_provider: "openai".to_owned(),
            effective,
            effective_at: String::new(),
            saved_at: String::new(),
            set_by: "ada".to_owned(),
            set_by_kind: "person".to_owned(),
            source: json!({"kind": "person"}),
            rates: kinds
                .iter()
                .map(|kind| Rate {
                    kind: (*kind).to_owned(),
                    unit: "per_million_tokens".to_owned(),
                    condition: json!({}),
                    rate: "1.00".to_owned(),
                })
                .collect(),
            approved_by: None,
            proposal_id: None,
        }
    }

    #[test]
    fn the_price_at_a_moment_is_the_latest_effective_version_saved_last() {
        let catalog = Catalog::new([
            version(3, 1, 300, &[]),
            version(1, 1, 100, &[]),
            // Saved after version 3 at the same effective time, so it replaces it.
            version(4, 1, 300, &[]),
            version(2, 2, 100, &[]),
        ]);
        let at = |moment| catalog.in_effect(1, moment).map(|version| version.id);
        assert_eq!(at(99), None);
        assert_eq!(at(100), Some(1));
        assert_eq!(at(299), Some(1));
        assert_eq!(at(300), Some(4));
        assert_eq!(catalog.in_effect(9, 1_000), None);
        let standing = |id: i64, moment| {
            let version = catalog
                .history(1)
                .iter()
                .find(|version| version.id == id)
                .expect("a version");
            catalog.standing(version, moment)
        };
        assert_eq!(standing(1, 200), Standing::InEffect);
        assert_eq!(standing(4, 200), Standing::Scheduled);
        assert_eq!(standing(1, 300), Standing::Superseded);
        assert_eq!(standing(3, 300), Standing::Superseded);
        assert_eq!(standing(4, 300), Standing::InEffect);
        let scheduled: Vec<i64> = catalog.scheduled(100).iter().map(|v| v.id).collect();
        assert_eq!(scheduled, [3, 4]);
    }

    #[test]
    fn model_prices_list_each_routes_price_in_effect() {
        let catalog = Catalog::new([
            version(1, 2, 100, &["input_text"]),
            version(2, 1, 100, &["output"]),
            version(3, 1, 500, &["input_text"]),
        ]);
        let prices = catalog.model_prices("model-a", 200);
        assert_eq!(prices[0]["server_label"], "label-1");
        assert_eq!(prices[0]["rates"][0]["kind"], "output");
        assert_eq!(prices[1]["server_label"], "label-2");
        assert_eq!(catalog.model_prices("model-a", 50), json!([]));
        assert_eq!(catalog.model_prices("other", 200), json!([]));
    }

    #[test]
    fn only_a_rate_without_a_condition_is_a_base_rate() {
        let mut tiered = version(1, 1, 0, &["input_text"]);
        tiered.rates.push(Rate {
            kind: "output".to_owned(),
            unit: "per_million_tokens".to_owned(),
            condition: json!({"service_tier": "priority"}),
            rate: "2".to_owned(),
        });
        assert!(tiered.has_base_rate("input_text"));
        assert!(!tiered.has_base_rate("output"));
        assert!(!tiered.has_base_rate("images"));
    }
}
