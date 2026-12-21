//! The model registry as each instance holds it: every model, its group and its approval status.
//!
//! The registry is data in the database (`model_groups`, `models`, `provider_routes`), changed
//! through the admin API (see [`crate::admin::registry`]). Each instance holds the models in
//! memory for its checks and its model list, and reads them again whenever the
//! [`Area::Registry`] data revision moves (see [`crate::revisions`]), so a change made at any
//! instance applies at every instance within about a second, with no restart. Only approved
//! models are served and listed.
//!
//! A new deployment imports the settings file's `model_groups` once, at its first start, as
//! groups and as models pending an admin's approval ([`seed`]). Later starts leave the registry
//! as the admin API made it.
//!
//! A group's name is the value of the group header each agentgateway route matches, so a new group
//! also needs its route in agentgateway's configuration, which agentgateway reloads while running.
//! A new model in an existing group needs no change there.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};

use deadpool_postgres::Pool;

use crate::Error;
use crate::revisions::{Area, Reload};

/// Whether a model may be served.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Proposed, waiting for an admin's approval.
    Pending,
    Approved,
    /// Withdrawn by an admin.
    Disabled,
}

impl Status {
    /// The status as the database and the API write it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Disabled => "disabled",
        }
    }

    /// The status written as [`Status::name`] gives it.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "pending" => Some(Self::Pending),
            "approved" => Some(Self::Approved),
            "disabled" => Some(Self::Disabled),
            _ => None,
        }
    }
}

/// The registry at one moment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Groups {
    by_model: HashMap<String, (String, Status)>,
    /// Every approved model and its group, sorted by model name.
    approved: Vec<(String, String)>,
}

impl Groups {
    /// A registry where every model of `routes`, which maps each model to its group, is approved.
    pub fn new(routes: HashMap<String, String>) -> Self {
        Self::with_status(
            routes
                .into_iter()
                .map(|(model, group)| (model, group, Status::Approved)),
        )
    }

    /// A registry of `(model, group, status)` entries.
    pub fn with_status(entries: impl IntoIterator<Item = (String, String, Status)>) -> Self {
        let by_model: HashMap<String, (String, Status)> = entries
            .into_iter()
            .map(|(model, group, status)| (model, (group, status)))
            .collect();
        let mut approved: Vec<(String, String)> = by_model
            .iter()
            .filter(|(_, (_, status))| *status == Status::Approved)
            .map(|(model, (group, _))| (model.clone(), group.clone()))
            .collect();
        approved.sort();
        Self { by_model, approved }
    }

    /// The group and status of `model`, if it is registered.
    pub fn lookup(&self, model: &str) -> Option<(&str, Status)> {
        self.by_model
            .get(model)
            .map(|(group, status)| (group.as_str(), *status))
    }

    /// The group serving `model`, if it is approved.
    pub fn group_of(&self, model: &str) -> Option<&str> {
        match self.lookup(model) {
            Some((group, Status::Approved)) => Some(group),
            _ => None,
        }
    }

    /// Every approved model and its group, sorted by model name.
    pub fn models(&self) -> &[(String, String)] {
        &self.approved
    }
}

/// The registry as last read, shared by the checks and the model list.
#[derive(Debug, Default)]
pub struct ModelGroups {
    current: RwLock<Arc<Groups>>,
}

impl ModelGroups {
    /// A registry where every model of `routes`, which maps each model to its group, is
    /// approved.
    pub fn new(routes: HashMap<String, String>) -> Self {
        Self {
            current: RwLock::new(Arc::new(Groups::new(routes))),
        }
    }

    /// Holds `groups` until the next [`ModelGroups::refresh`].
    pub fn holding(groups: Groups) -> Self {
        Self {
            current: RwLock::new(Arc::new(groups)),
        }
    }

    /// The registry now.
    pub fn current(&self) -> Arc<Groups> {
        // A poisoned lock means a panic while swapping in a new registry; the old one is valid.
        self.current
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn replace(&self, groups: Groups) {
        *self
            .current
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(groups);
    }

    /// Reads every model from the database and holds them from now on.
    pub async fn refresh(&self, pool: &Pool) -> Result<(), Error> {
        let client = pool.get().await?;
        let rows = client
            .query("SELECT name, group_name, status FROM models", &[])
            .await?;
        let mut entries = Vec::with_capacity(rows.len());
        for row in &rows {
            let status: &str = row.try_get(2)?;
            let status = Status::parse(status).ok_or("a model has an unknown status")?;
            entries.push((row.try_get(0)?, row.try_get(1)?, status));
        }
        let groups = Groups::with_status(entries);
        if *self.current() != groups {
            tracing::info!(
                models = groups.by_model.len(),
                approved = groups.approved.len(),
                "model registry read"
            );
        }
        self.replace(groups);
        Ok(())
    }

    /// How a [`crate::revisions::Watcher`] reads the registry again when its revision moves.
    pub fn reload(self: &Arc<Self>, pool: &Pool) -> (Area, Reload) {
        let (groups, pool) = (self.clone(), pool.clone());
        (
            Area::Registry,
            Box::new(move || {
                let (groups, pool) = (groups.clone(), pool.clone());
                Box::pin(async move { groups.refresh(&pool).await })
            }),
        )
    }
}

/// Imports the settings file's `model_groups` (each group and the models it serves) into the
/// registry, unless they were imported before: each group is added, and each model is added to
/// its group pending approval, with a change record by the settings. Of instances starting
/// together, exactly one imports; the others wait for it and find the import done. A group or
/// model already in the registry is left as it is. Returns whether this call imported.
pub async fn seed(
    client: &mut tokio_postgres::Client,
    model_groups: &BTreeMap<String, Vec<String>>,
) -> Result<bool, Error> {
    let transaction = client.transaction().await?;
    let first = transaction
        .query_opt(
            "INSERT INTO registry_seeded (item) VALUES ('settings')
             ON CONFLICT (item) DO NOTHING RETURNING item",
            &[],
        )
        .await?
        .is_some();
    if !first {
        return Ok(false);
    }
    let actor = crate::admin::store::Actor::settings();
    for (group, models) in model_groups {
        crate::admin::registry::seed_group(&transaction, &actor, group, models).await?;
    }
    crate::revisions::bump(&transaction, Area::Registry).await?;
    transaction.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_approved_models_are_served_and_listed() {
        let groups = Groups::with_status([
            ("b".to_owned(), "g".to_owned(), Status::Approved),
            ("a".to_owned(), "g".to_owned(), Status::Approved),
            ("p".to_owned(), "g".to_owned(), Status::Pending),
            ("d".to_owned(), "h".to_owned(), Status::Disabled),
        ]);
        assert_eq!(groups.group_of("a"), Some("g"));
        assert_eq!(groups.group_of("p"), None);
        assert_eq!(groups.group_of("d"), None);
        assert_eq!(groups.group_of("x"), None);
        assert_eq!(groups.lookup("p"), Some(("g", Status::Pending)));
        assert_eq!(groups.lookup("d"), Some(("h", Status::Disabled)));
        assert_eq!(groups.lookup("x"), None);
        assert_eq!(
            groups.models(),
            [
                ("a".to_owned(), "g".to_owned()),
                ("b".to_owned(), "g".to_owned())
            ]
        );
    }

    #[test]
    fn statuses_are_written_and_read_back() {
        for status in [Status::Pending, Status::Approved, Status::Disabled] {
            assert_eq!(Status::parse(status.name()), Some(status));
        }
        assert_eq!(Status::parse("other"), None);
    }
}
