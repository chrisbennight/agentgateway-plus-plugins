//! Model groups: which server group serves each model.
//!
//! The groups are data in Postgres (`model_groups` and `model_group_models`), changed through the
//! admin interface while the service runs. Each instance holds them in memory for its checks and
//! its model list, and reads them again every [`REFRESH_EVERY`], so a change made at any instance
//! applies at every instance within about a second, with no restart. A failed read keeps the
//! groups already held.
//!
//! The settings file's `model_groups` give the groups of the first start only, as for budgets:
//! the first start writes them, with a marker in `model_group_settings_written`, and every later
//! start ignores them and logs when they differ from what is stored. Instances starting together
//! and admin changes take turns through a Postgres advisory lock ([`GROUPS_LOCK`]).
//!
//! A group's name is the value of the group header each agentgateway route matches, so a new group
//! needs its route in agentgateway's configuration, which agentgateway reloads while running.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use deadpool_postgres::Pool;

use crate::Error;
use crate::config::{MAX_MODELS, MAX_NAME_BYTES, is_model_name, is_plain_name};

/// How often each instance reads the model groups.
pub const REFRESH_EVERY: Duration = Duration::from_secs(1);

/// The key of the advisory lock held while the settings' groups are written and while the admin
/// interface changes groups: any fixed number, unique to this purpose within the database. It
/// spells "agwgrps1" in ASCII.
pub const GROUPS_LOCK: i64 = 0x6167_7767_7270_7331;

/// The groups at one moment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Groups {
    by_model: HashMap<String, String>,
    /// Every model and its group, sorted by model name.
    sorted: Vec<(String, String)>,
}

impl Groups {
    /// `routes` maps each model to its group.
    pub fn new(routes: HashMap<String, String>) -> Self {
        let mut sorted: Vec<(String, String)> = routes
            .iter()
            .map(|(model, group)| (model.clone(), group.clone()))
            .collect();
        sorted.sort();
        Self {
            by_model: routes,
            sorted,
        }
    }

    /// The group serving `model`, if any.
    pub fn group_of(&self, model: &str) -> Option<&str> {
        self.by_model.get(model).map(String::as_str)
    }

    /// Every model and its group, sorted by model name.
    pub fn models(&self) -> &[(String, String)] {
        &self.sorted
    }
}

/// The groups as last read, shared by the checks and the model list.
#[derive(Debug, Default)]
pub struct ModelGroups {
    current: RwLock<Arc<Groups>>,
}

impl ModelGroups {
    /// Groups that stay as given unless read from the database.
    pub fn new(routes: HashMap<String, String>) -> Self {
        Self {
            current: RwLock::new(Arc::new(Groups::new(routes))),
        }
    }

    /// The groups now.
    pub fn current(&self) -> Arc<Groups> {
        // A poisoned lock means a panic while swapping in new groups; the old ones are valid.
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

    /// Reads the groups from the database and replaces those held.
    pub async fn refresh(&self, pool: &Pool) -> Result<(), Error> {
        let client = pool.get().await?;
        let rows = client
            .query("SELECT model, group_name FROM model_group_models", &[])
            .await?;
        let routes = rows
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect::<Result<HashMap<String, String>, tokio_postgres::Error>>()?;
        self.replace(Groups::new(routes));
        Ok(())
    }

    /// Reads the groups every [`REFRESH_EVERY`] until `stop` resolves.
    pub async fn keep_refreshed(
        self: Arc<Self>,
        pool: Pool,
        stop: impl std::future::Future<Output = ()>,
    ) {
        crate::db::keep_reading("the model groups", REFRESH_EVERY, stop, || {
            self.refresh(&pool)
        })
        .await;
    }
}

/// Each model's group, checked: names are non-empty and at most [`MAX_NAME_BYTES`] long, without
/// control characters, quotes, or backslashes; group names are also printable ASCII without
/// spaces (a group name becomes a header value that routes match exactly); no model is in two
/// groups, and at most [`MAX_MODELS`] models are listed. `what` names where the groups come from,
/// for the error.
pub fn routes_of(
    groups: &BTreeMap<String, Vec<String>>,
    what: &str,
) -> Result<HashMap<String, String>, Error> {
    let mut routes = HashMap::new();
    for (group, models) in groups {
        check_group_name(group, what)?;
        for model in models {
            check_model_name(model, what)?;
            if routes.insert(model.clone(), group.clone()).is_some() {
                return Err(format!("{what}: a model is listed in two groups, or twice").into());
            }
        }
    }
    if routes.len() > MAX_MODELS {
        return Err(format!("{what}: at most {MAX_MODELS} models may be listed").into());
    }
    Ok(routes)
}

/// Checks a group name (see [`routes_of`]).
pub fn check_group_name(group: &str, what: &str) -> Result<(), Error> {
    if is_plain_name(group) {
        Ok(())
    } else {
        Err(format!(
            "{what}: a group name must be 1 to {MAX_NAME_BYTES} printable ASCII characters \
             without spaces, quotes, or backslashes"
        )
        .into())
    }
}

/// Checks a model name (see [`routes_of`]).
pub fn check_model_name(model: &str, what: &str) -> Result<(), Error> {
    if is_model_name(model) {
        Ok(())
    } else {
        Err(format!(
            "{what}: model names must be 1 to {MAX_NAME_BYTES} bytes without control \
             characters, quotes, or backslashes"
        )
        .into())
    }
}

/// What [`seed`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Seeded {
    /// Whether this start wrote the settings' groups: it is the first start.
    pub written: bool,
    /// For a later start: whether the settings' groups differ from what is stored, and are
    /// ignored.
    pub ignored_differences: bool,
}

/// Writes the settings' groups at the first start (see the module documentation). `settings`
/// must already be checked with [`routes_of`].
pub async fn seed(
    client: &mut tokio_postgres::Client,
    settings: &BTreeMap<String, Vec<String>>,
) -> Result<Seeded, Error> {
    let transaction = client.transaction().await?;
    // Read committed, so after waiting for the lock each statement sees what the instance that
    // held it committed.
    transaction
        .batch_execute("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .await?;
    transaction
        .execute("SELECT pg_advisory_xact_lock($1)", &[&GROUPS_LOCK])
        .await?;
    let first = transaction
        .execute(
            "INSERT INTO model_group_settings_written (item) VALUES ('settings')
             ON CONFLICT (item) DO NOTHING",
            &[],
        )
        .await?
        == 1;
    if !first {
        let rows = transaction
            .query(
                "SELECT g.name, m.model FROM model_groups g
                 LEFT JOIN model_group_models m ON m.group_name = g.name",
                &[],
            )
            .await?;
        let mut stored: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for row in &rows {
            let models = stored.entry(row.try_get(0)?).or_default();
            if let Some(model) = row.try_get::<_, Option<String>>(1)? {
                models.push(model);
            }
        }
        let sorted = |groups: &BTreeMap<String, Vec<String>>| {
            groups
                .iter()
                .map(|(name, models)| {
                    let mut models = models.clone();
                    models.sort();
                    (name.clone(), models)
                })
                .collect::<BTreeMap<_, _>>()
        };
        transaction.commit().await?;
        return Ok(Seeded {
            written: false,
            ignored_differences: !settings.is_empty() && sorted(settings) != sorted(&stored),
        });
    }
    let names: Vec<&str> = settings.keys().map(String::as_str).collect();
    transaction
        .execute(
            "INSERT INTO model_groups (name) SELECT unnest($1::text[])
             ON CONFLICT (name) DO NOTHING",
            &[&names],
        )
        .await?;
    let (models, groups): (Vec<&str>, Vec<&str>) = settings
        .iter()
        .flat_map(|(group, models)| {
            models
                .iter()
                .map(move |model| (model.as_str(), group.as_str()))
        })
        .unzip();
    transaction
        .execute(
            "INSERT INTO model_group_models (model, group_name)
             SELECT * FROM unnest($1::text[], $2::text[])
             ON CONFLICT (model) DO NOTHING",
            &[&models, &groups],
        )
        .await?;
    transaction.commit().await?;
    Ok(Seeded {
        written: true,
        ignored_differences: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups(entries: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        entries
            .iter()
            .map(|(group, models)| {
                (
                    (*group).to_owned(),
                    models.iter().map(|model| (*model).to_owned()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn routes_follow_the_groups_and_refuse_a_model_in_two() {
        let routes =
            routes_of(&groups(&[("a", &["m1", "m2"]), ("b", &["m3"])]), "test").expect("valid");
        assert_eq!(routes["m2"], "a");
        assert_eq!(routes["m3"], "b");
        assert!(routes_of(&groups(&[("a", &["m1"]), ("b", &["m1"])]), "test").is_err());
        assert!(routes_of(&groups(&[("a b", &["m1"])]), "test").is_err());
        assert!(routes_of(&groups(&[("a", &["m\"1"])]), "test").is_err());
        // No groups at all is valid: every model is then refused until an admin adds one.
        assert!(
            routes_of(&BTreeMap::new(), "test")
                .expect("valid")
                .is_empty()
        );
    }

    #[test]
    fn the_groups_held_are_replaced_whole() {
        let held = ModelGroups::new(HashMap::from([("m1".to_owned(), "a".to_owned())]));
        let before = held.current();
        assert_eq!(before.group_of("m1"), Some("a"));
        held.replace(Groups::new(HashMap::from([(
            "m2".to_owned(),
            "b".to_owned(),
        )])));
        assert_eq!(held.current().group_of("m1"), None);
        assert_eq!(held.current().models(), [("m2".to_owned(), "b".to_owned())]);
        // A reader holding the earlier groups keeps a consistent view.
        assert_eq!(before.group_of("m1"), Some("a"));
    }
}
