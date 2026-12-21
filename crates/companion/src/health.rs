//! What each instance knows about its own health, and how it tells the others.
//!
//! Every instance keeps, in memory, how late the usage reports it charged arrived, the state of
//! its reconciliation (see [`crate::reconcile`]), and how its background jobs last went. Every
//! [`BEAT_EVERY`] it writes that, with when it was last seen, to its own row of
//! `companion_instances`, so the system health operation of the admin API, answered by any
//! instance, shows every instance (see [`crate::admin::health`]). An instance not seen for
//! [`UP_WITHIN_SECONDS`] seconds is shown as down; one that stops removes its row, and a row not
//! seen for a day is removed by any instance.
//!
//! **Usage report delay** is the time from the moment agentgateway wrote a report (the access log
//! record's time) to the moment the companion charged it, taken for the oldest record of each
//! export. It includes the collector's queue, so it grows when reports wait there. It depends on
//! the gateway's clock and the companion's clock agreeing.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use deadpool_postgres::Pool;
use serde_json::{Value, json};

use crate::Error;

/// How often each instance writes its row.
pub const BEAT_EVERY: Duration = Duration::from_secs(5);

/// An instance last seen longer ago than this is shown as down: three missed beats.
pub const UP_WITHIN_SECONDS: i64 = 15;

/// How far back the largest usage report delay is taken from.
const DELAY_WINDOW: Duration = Duration::from_secs(300);

/// The longest host name kept.
const MAX_HOST_BYTES: usize = 255;

/// The name of the job that reads changed data into memory (see [`crate::revisions`]).
pub const RELOAD_JOB: &str = "reload_data";

/// The name of the reconciliation's job (see [`crate::reconcile`]).
pub const RECONCILIATION_JOB: &str = "reconciliation";

/// How one background job last went.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Job {
    last_started: Option<SystemTime>,
    last_success: Option<SystemTime>,
    last_failure: Option<SystemTime>,
    last_error: Option<String>,
}

#[derive(Debug, Default)]
struct State {
    /// When each export with timed records was charged, and its oldest record's delay, within
    /// [`DELAY_WINDOW`], oldest first.
    delays: VecDeque<(SystemTime, Duration)>,
    /// When an export was last charged.
    last_charged: Option<SystemTime>,
    /// The reconciliation's latest state, if it runs here.
    reconciliation: Option<Value>,
    jobs: BTreeMap<&'static str, Job>,
}

/// One instance's health.
#[derive(Debug)]
pub struct Health {
    /// The instance's id, new at every start.
    pub id: String,
    host: String,
    started_at: SystemTime,
    state: Mutex<State>,
}

/// `time` as the admin API writes times: RFC 3339 in UTC with microseconds.
pub fn time_text(time: SystemTime) -> String {
    jiff::Timestamp::try_from(time)
        .map(|time| time.strftime("%Y-%m-%dT%H:%M:%S%.6fZ").to_string())
        .unwrap_or_default()
}

impl Health {
    /// A new instance's health, with a new id, and the host name from `HOSTNAME`, as containers
    /// set it.
    pub fn new() -> Result<Self, Error> {
        let host = std::env::var("HOSTNAME")
            .ok()
            .filter(|host| {
                !host.is_empty() && host.len() <= MAX_HOST_BYTES && !host.contains(char::is_control)
            })
            .unwrap_or_else(|| "unknown".to_owned());
        Ok(Self {
            id: crate::check::pipeline::new_request_id()?,
            host,
            started_at: SystemTime::now(),
            state: Mutex::new(State::default()),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        // A panic while updating leaves values that are each still valid.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Records that an export was charged at `now`, whose oldest record agentgateway wrote at
    /// `oldest`, if its records have a time.
    pub fn export_charged(&self, now: SystemTime, oldest: Option<SystemTime>) {
        let mut state = self.state();
        state.last_charged = Some(now);
        if let Some(oldest) = oldest {
            // A record dated after now (clocks that disagree) counts as no delay.
            let delay = now.duration_since(oldest).unwrap_or_default();
            state.delays.push_back((now, delay));
        }
        prune(&mut state.delays, now);
    }

    /// Replaces the reconciliation's state.
    pub fn set_reconciliation(&self, reconciliation: Value) {
        self.state().reconciliation = Some(reconciliation);
    }

    /// Show the current attempt even while it is waiting for a result.
    pub fn job_started(&self, name: &'static str) {
        self.state().jobs.entry(name).or_default().last_started = Some(SystemTime::now());
    }

    /// Records that the job `name` ran successfully at `at`.
    pub fn job_succeeded(&self, name: &'static str, at: SystemTime) {
        self.state().jobs.entry(name).or_default().last_success = Some(at);
    }

    /// Records that the job `name` failed at `at` with `error`, a message that names no secret.
    pub fn job_failed(&self, name: &'static str, at: SystemTime, error: &str) {
        let mut state = self.state();
        let job = state.jobs.entry(name).or_default();
        job.last_failure = Some(at);
        job.last_error = Some(error.chars().take(500).collect());
    }

    /// What this instance knows about its health at `now`, as stored in its row.
    pub fn snapshot(&self, now: SystemTime) -> Value {
        let mut state = self.state();
        prune(&mut state.delays, now);
        let seconds = |delay: Duration| (delay.as_secs_f64() * 1_000.0).round() / 1_000.0;
        let latest = state
            .delays
            .back()
            .filter(|(at, _)| Some(*at) == state.last_charged)
            .map(|(_, delay)| seconds(*delay));
        let largest = state
            .delays
            .iter()
            .map(|(_, delay)| *delay)
            .max()
            .map(seconds);
        let jobs: Vec<Value> = state
            .jobs
            .iter()
            .map(|(name, job)| {
                json!({
                    "name": name,
                    "last_started_at": job.last_started.map(time_text),
                    "last_success_at": job.last_success.map(time_text),
                    "last_failure_at": job.last_failure.map(time_text),
                    "last_error": job.last_error,
                })
            })
            .collect();
        json!({
            "usage_reports": {
                "last_charged_at": state.last_charged.map(time_text),
                "latest_delay_seconds": latest,
                "max_delay_seconds": largest,
            },
            "reconciliation": state.reconciliation,
            "jobs": jobs,
        })
    }

    /// Writes this instance's row, and removes rows not seen for a day.
    pub async fn beat(&self, pool: &Pool) -> Result<(), Error> {
        let state = self.snapshot(SystemTime::now()).to_string();
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO companion_instances (id, host, version, started_at, seen_at, state)
                 VALUES ($1, $2, $3, $4, now(), $5::text::jsonb)
                 ON CONFLICT (id) DO UPDATE SET seen_at = now(), state = EXCLUDED.state",
                &[
                    &self.id,
                    &self.host,
                    &env!("CARGO_PKG_VERSION"),
                    &self.started_at,
                    &state,
                ],
            )
            .await?;
        client
            .execute(
                "DELETE FROM companion_instances WHERE seen_at < now() - interval '1 day'",
                &[],
            )
            .await?;
        Ok(())
    }

    /// Writes this instance's row every [`BEAT_EVERY`] until `stop` resolves, then removes it.
    /// A failed write is logged once until one succeeds again.
    pub async fn keep_beating(self: Arc<Self>, pool: Pool, stop: impl Future<Output = ()>) {
        let mut ticks = tokio::time::interval(BEAT_EVERY);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut failing = false;
        tokio::pin!(stop);
        loop {
            tokio::select! {
                biased;
                () = &mut stop => break,
                _ = ticks.tick() => {}
            }
            match self.beat(&pool).await {
                Ok(()) if failing => {
                    failing = false;
                    tracing::info!("writing this instance's health works again");
                }
                Ok(()) => {}
                Err(error) if !failing => {
                    failing = true;
                    tracing::warn!(
                        error = %crate::db::describe_any(&error),
                        "could not write this instance's health; the system health view shows \
                         it as down until a write succeeds"
                    );
                }
                Err(_) => {}
            }
        }
        // A stopped instance leaves the view at once; if this fails, its row is shown as down
        // and removed a day later.
        let removed = async {
            pool.get()
                .await?
                .execute("DELETE FROM companion_instances WHERE id = $1", &[&self.id])
                .await?;
            Ok::<_, Error>(())
        };
        match tokio::time::timeout(Duration::from_secs(2), removed).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::info!(
                error = %crate::db::describe_any(&error),
                "could not remove this instance from the system health view; it is shown as down"
            ),
            Err(_) => tracing::info!(
                "removing this instance from the system health view took too long; it is shown \
                 as down"
            ),
        }
    }
}

/// Drops delays older than [`DELAY_WINDOW`] at `now`.
fn prune(delays: &mut VecDeque<(SystemTime, Duration)>, now: SystemTime) {
    let Some(oldest) = now.checked_sub(DELAY_WINDOW) else {
        return;
    };
    while delays.front().is_some_and(|(at, _)| *at < oldest) {
        delays.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + seconds)
    }

    #[test]
    fn delays_are_kept_for_five_minutes_and_jobs_by_name() {
        let health = Health::new().expect("health");
        assert_eq!(health.id.len(), 32);
        let empty = health.snapshot(at(0));
        assert_eq!(empty["usage_reports"]["latest_delay_seconds"], Value::Null);
        assert_eq!(empty["reconciliation"], Value::Null);
        assert_eq!(empty["jobs"], json!([]));

        health.export_charged(at(10), Some(at(7)));
        health.export_charged(at(20), Some(at(19) + Duration::from_millis(500)));
        // Records without a time have no known delay; a record from the future is no delay.
        health.export_charged(at(30), None);
        assert_eq!(
            health.snapshot(at(30))["usage_reports"]["latest_delay_seconds"],
            Value::Null
        );
        health.export_charged(at(40), Some(at(41)));
        let snapshot = health.snapshot(at(40));
        assert_eq!(snapshot["usage_reports"]["latest_delay_seconds"], 0.0);
        assert_eq!(snapshot["usage_reports"]["max_delay_seconds"], 3.0);
        assert_eq!(
            snapshot["usage_reports"]["last_charged_at"],
            time_text(at(40))
        );
        // Five minutes later only the last two are within the window.
        let later = health.snapshot(at(315));
        assert_eq!(later["usage_reports"]["max_delay_seconds"], 0.5);

        health.job_failed(RELOAD_JOB, at(50), "down");
        health.job_succeeded(RELOAD_JOB, at(60));
        health.set_reconciliation(json!({"alert": false}));
        let snapshot = health.snapshot(at(60));
        assert_eq!(
            snapshot["jobs"],
            json!([{
                "name": RELOAD_JOB,
                "last_started_at": null,
                "last_success_at": time_text(at(60)),
                "last_failure_at": time_text(at(50)),
                "last_error": "down",
            }])
        );
        assert_eq!(snapshot["reconciliation"], json!({"alert": false}));
    }

    #[test]
    fn times_are_written_in_utc_with_microseconds() {
        assert_eq!(
            time_text(SystemTime::UNIX_EPOCH + Duration::from_micros(1_500_000)),
            "1970-01-01T00:00:01.500000Z"
        );
    }
}
