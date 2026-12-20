//! Model groups: which server group serves each model.
//!
//! The groups come from the settings file's `model_groups`. Each instance holds them in memory
//! for its checks and its model list, and reads the settings file again every [`REFRESH_EVERY`]:
//! when the file has changed, its new groups replace those held, so a group added or changed in
//! the file routes requests within about a second, with no restart. A file that cannot be read or
//! is not valid is logged as an error, and the groups already held stay in use.
//!
//! A group's name is the value of the group header each agentgateway route matches, so a new group
//! also needs its route in agentgateway's configuration, which agentgateway reloads while running.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// How often each instance reads the settings file again.
pub const REFRESH_EVERY: Duration = Duration::from_secs(1);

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
    /// `routes` maps each model to its group.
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

    fn replace(&self, routes: HashMap<String, String>) {
        *self
            .current
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(Groups::new(routes));
    }

    /// Reads the settings file at `path` every [`REFRESH_EVERY`] until `stop` resolves, and
    /// replaces the groups held whenever its text has changed and is valid.
    pub async fn keep_reloaded(
        self: Arc<Self>,
        path: PathBuf,
        stop: impl std::future::Future<Output = ()>,
    ) {
        let mut ticks = tokio::time::interval(REFRESH_EVERY);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Nothing read yet, so the first read applies the file as it is now, even if it changed
        // while the service was starting.
        let mut last: Option<String> = None;
        let mut failing = false;
        tokio::pin!(stop);
        loop {
            tokio::select! {
                biased;
                () = &mut stop => return,
                _ = ticks.tick() => {}
            }
            let text = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) => {
                    // Logged once until the file can be read again.
                    if !failing {
                        failing = true;
                        tracing::error!(
                            %error,
                            "cannot read the settings file; keeping the model groups held"
                        );
                    }
                    continue;
                }
            };
            failing = false;
            if last.as_deref() == Some(text.as_str()) {
                continue;
            }
            last = Some(text.clone());
            match crate::config::Config::parse(&text).and_then(|config| config.model_routes()) {
                Ok(routes) => {
                    if *self.current() != Groups::new(routes.clone()) {
                        tracing::info!(
                            models = routes.len(),
                            "model groups read again from the settings file"
                        );
                    }
                    self.replace(routes);
                }
                Err(error) => tracing::error!(
                    %error,
                    "the changed settings file is not valid; keeping the model groups held"
                ),
            }
        }
    }
}
