//! Data revisions: how a change made at one instance reaches what every instance holds in memory.
//!
//! The `data_revisions` table has one row per [`Area`] of data instances hold in memory, with a
//! number that every transaction changing the area raises ([`bump`]). Each instance reads the
//! table every [`POLL_EVERY`] (one small query) and reads an area again when its number has
//! moved since it last read it, so a committed change applies at every instance within about a
//! second, with no restart. The checks read only memory.
//!
//! The number is read before the area, so a change committed while the area is being read is
//! seen at the next poll at the latest. An area whose reading fails keeps what was read before
//! and is read again at the next poll.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use crate::Error;
use deadpool_postgres::Pool;

/// How often each instance reads the revision numbers.
pub const POLL_EVERY: Duration = Duration::from_millis(500);

/// An area of data that instances hold in memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Area {
    /// The model registry: every model, its group and its approval status (see
    /// [`crate::groups`]).
    Registry,
    /// Which claims grant which admin interface role (see [`crate::admin::roles`]).
    RoleMappings,
    /// The price catalog: every provider route's price versions (see [`crate::prices`]).
    Prices,
    /// API keys (see [`crate::keys`]). Every change to one raises the number; no instance holds
    /// keys in memory, since each lookup reads the database.
    Keys,
}

impl Area {
    /// The area's row in `data_revisions`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Registry => "registry",
            Self::RoleMappings => "role_mappings",
            Self::Prices => "prices",
            Self::Keys => "keys",
        }
    }
}

/// Raises `area`'s revision number. Call it in the transaction that changes the area, so the
/// number moves exactly when the change commits.
pub async fn bump(client: &tokio_postgres::Transaction<'_>, area: Area) -> Result<(), Error> {
    client
        .execute(
            "INSERT INTO data_revisions (area, revision) VALUES ($1, 1)
             ON CONFLICT (area) DO UPDATE SET revision = data_revisions.revision + 1",
            &[&area.name()],
        )
        .await?;
    Ok(())
}

/// Reads one area into memory.
pub type Reload =
    Box<dyn Fn() -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send>> + Send + Sync>;

/// The areas an instance holds, each with how to read it, and the revision each was last read
/// at.
pub struct Watcher {
    pool: Pool,
    areas: Vec<(Area, Reload)>,
    /// The revision each area was last read at; an area not here has not been read yet.
    read_at: HashMap<Area, Option<i64>>,
    /// Where each poll's outcome is recorded for the system health view.
    health: Option<std::sync::Arc<crate::health::Health>>,
}

impl Watcher {
    pub fn new(pool: Pool) -> Self {
        Self {
            pool,
            areas: Vec::new(),
            read_at: HashMap::new(),
            health: None,
        }
    }

    /// Records each poll's outcome in `health`.
    #[must_use]
    pub fn with_health(mut self, health: std::sync::Arc<crate::health::Health>) -> Self {
        self.health = Some(health);
        self
    }

    /// Adds an area and how to read it.
    #[must_use]
    pub fn with(mut self, area: Area, reload: Reload) -> Self {
        self.areas.push((area, reload));
        self
    }

    /// Reads the revision numbers, then every area not read yet or whose number has moved.
    /// Returns an error if the numbers or any area could not be read; the areas that were read
    /// are kept as read.
    pub async fn poll(&mut self) -> Result<(), Error> {
        let revisions: HashMap<String, i64> = {
            let client = self.pool.get().await?;
            client
                .query("SELECT area, revision FROM data_revisions", &[])
                .await?
                .iter()
                .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
                .collect::<Result<_, tokio_postgres::Error>>()?
        };
        let mut failed = None;
        for (area, reload) in &self.areas {
            // An area that has never changed has no row; it is read once, at the first poll.
            let current = revisions.get(area.name()).copied();
            if self.read_at.get(area) == Some(&current) {
                continue;
            }
            match reload().await {
                Ok(()) => {
                    self.read_at.insert(*area, current);
                }
                Err(error) => failed = Some(error),
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// Polls every [`POLL_EVERY`] until `stop` resolves. A failed poll is logged once until one
    /// succeeds again.
    pub async fn keep_polling(mut self, stop: impl Future<Output = ()>) {
        let mut ticks = tokio::time::interval(POLL_EVERY);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut failing = false;
        tokio::pin!(stop);
        loop {
            tokio::select! {
                biased;
                () = &mut stop => return,
                _ = ticks.tick() => {}
            }
            if let Some(health) = &self.health {
                health.job_started(crate::health::RELOAD_JOB);
            }
            let polled = self.poll().await;
            if let Some(health) = &self.health {
                let now = std::time::SystemTime::now();
                match &polled {
                    Ok(()) => health.job_succeeded(crate::health::RELOAD_JOB, now),
                    Err(error) => health.job_failed(
                        crate::health::RELOAD_JOB,
                        now,
                        &crate::db::describe_any(error),
                    ),
                }
            }
            match polled {
                Ok(()) if failing => {
                    failing = false;
                    tracing::info!("reading the data revisions works again");
                }
                Ok(()) => {}
                Err(error) if !failing => {
                    failing = true;
                    tracing::warn!(
                        error = %crate::db::describe_any(&error),
                        "could not read the data revisions or an area they name; keeping what \
                         was read before"
                    );
                }
                Err(_) => {}
            }
        }
    }
}
