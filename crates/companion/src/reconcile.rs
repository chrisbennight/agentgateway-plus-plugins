//! Comparing the spend ledger with agentgateway's own cost metric, to find cost reports that were
//! lost or charged more than once.
//!
//! agentgateway adds every request's cost to the Prometheus counter
//! `agentgateway_gen_ai_client_cost_usd_total` when the request finishes, and sends a cost report
//! that reaches the ledger a moment later. Every `interval_seconds` the service reads that counter
//! from every gateway listed in `[reconciliation]`, and records how much it grew since the last
//! reading: one interval of time, and the cost agentgateway counted in it.
//!
//! Once an interval is older than `settle_seconds`, every report for a request that started in it
//! should have been charged. The comparison then covers every such settled interval of the last
//! `horizon_seconds`: the cost the counters grew by in them, against the charges for requests
//! whose gateway check happened within them (`charges.started_at`, the time of the request's
//! gateway allow). The difference is the cost not accounted for:
//!
//! - positive, a **shortfall**: agentgateway counted cost the ledger never charged, so reports were
//!   lost (or are later than `settle_seconds`);
//! - negative, an **excess**: the ledger charged more than agentgateway counted, such as one report
//!   charged twice.
//!
//! Losses add up over the whole horizon, so many small losses raise the alert once together they
//! pass the tolerance, and newer traffic that is charged correctly does not hide them. Nothing is
//! forgotten until it is older than the horizon.
//!
//! The counter counts a request when it finishes and the ledger by when it started, so a request
//! running across either end of the compared time shows on one side only until the intervals
//! around it settle. The alert is therefore raised only once the difference has stayed beyond the
//! tolerance for `settle_seconds`: a real loss stays for the whole horizon, while a request in
//! flight at an edge is accounted for once it ends (requests longer than `settle_seconds` can
//! still raise it).
//!
//! **Restarts.** agentgateway 1.8.1 exposes no process start time, so a restart is recognised by
//! its counter series: a series that went down or disappeared means the process started again
//! from zero, and the interval then counts everything the new process has counted. The remaining
//! blind spot is a restart after which every series the old process had has already grown past
//! its old value by the next reading; the interval then misses what the old process counted
//! since the reading before, which shows as an excess. Reading every few seconds makes this
//! unlikely.
//!
//! Times are taken from the companion service's clock, the same clock that stamps the gateway
//! checks the charges are dated by. Every instance makes the same comparison, from when it
//! started; list every gateway instance, because one left out shows as an excess.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use deadpool_postgres::Pool;
use serde::Deserialize;

use crate::Error;
use crate::metrics::Metrics;
use crate::money::{NANOS_PER_DOLLAR, format_dollars, parse_limit};

/// agentgateway's counter of the cost of finished requests, in US dollars.
pub const COST_METRIC: &str = "agentgateway_gen_ai_client_cost_usd_total";

/// The longest an answer from a gateway's metrics may take.
const SCRAPE_TIMEOUT: Duration = Duration::from_secs(5);

/// The `[reconciliation]` settings.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReconciliationSettings {
    /// The Prometheus metrics address of every agentgateway instance, such as
    /// `http://agentgateway:15020/metrics`.
    pub gateways: Vec<String>,
    /// How often to read the counters and compare, in seconds.
    #[serde(default = "default_interval")]
    pub interval_seconds: u64,
    /// How long after a request starts its cost report is surely charged, in seconds: longer
    /// than the longest request plus the time a report takes to arrive.
    #[serde(default = "default_settle")]
    pub settle_seconds: u64,
    /// How far back the comparison adds up, in seconds; longer than `settle_seconds`.
    #[serde(default = "default_horizon")]
    pub horizon_seconds: u64,
    /// The largest disagreement that raises no alert, in dollars, as text such as `"0.01"`.
    #[serde(default = "default_tolerance")]
    pub tolerance: String,
}

fn default_interval() -> u64 {
    15
}

fn default_settle() -> u64 {
    60
}

fn default_horizon() -> u64 {
    86_400
}

fn default_tolerance() -> String {
    "0.01".to_owned()
}

/// The settings, checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checked {
    pub gateways: Vec<reqwest::Url>,
    pub interval: Duration,
    pub settle: Duration,
    pub horizon: Duration,
    pub tolerance_nanos: i64,
}

/// The longest horizon: 30 days.
const MAX_HORIZON_SECONDS: u64 = 30 * 86_400;

impl ReconciliationSettings {
    pub fn checked(&self) -> Result<Checked, Error> {
        if self.gateways.is_empty() {
            return Err("reconciliation.gateways must list every agentgateway instance".into());
        }
        let mut gateways = Vec::with_capacity(self.gateways.len());
        for (index, text) in self.gateways.iter().enumerate() {
            // The parser's message can quote the URL, so it is not passed on.
            let url = reqwest::Url::parse(text)
                .ok()
                .filter(|url| {
                    url.scheme() == "http"
                        && url.host_str().is_some_and(|host| !host.is_empty())
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.query().is_none()
                        && url.fragment().is_none()
                })
                .ok_or_else(|| {
                    format!(
                        "reconciliation.gateways[{index}] must be an http:// URL of agentgateway's \
                         metrics, such as http://agentgateway:15020/metrics, without a user name, \
                         password, query, or fragment"
                    )
                })?;
            gateways.push(url);
        }
        if !(1..=3_600).contains(&self.interval_seconds) {
            return Err("reconciliation.interval_seconds must be from 1 to 3600".into());
        }
        if !(1..=86_400).contains(&self.settle_seconds) {
            return Err("reconciliation.settle_seconds must be from 1 to 86400".into());
        }
        if self.horizon_seconds <= self.settle_seconds || self.horizon_seconds > MAX_HORIZON_SECONDS
        {
            return Err(format!(
                "reconciliation.horizon_seconds must be longer than settle_seconds and at most \
                 {MAX_HORIZON_SECONDS}"
            )
            .into());
        }
        let tolerance_nanos = parse_limit(&self.tolerance).map_err(|_| {
            "reconciliation.tolerance must be a non-negative amount of dollars, such as \"0.01\""
        })?;
        Ok(Checked {
            gateways,
            interval: Duration::from_secs(self.interval_seconds),
            settle: Duration::from_secs(self.settle_seconds),
            horizon: Duration::from_secs(self.horizon_seconds),
            tolerance_nanos,
        })
    }
}

/// Each series of [`COST_METRIC`] in a Prometheus text page, by its label set as written, in
/// nano-dollars. No series (no priced request yet) is an empty map.
pub fn cost_series(page: &str) -> Result<BTreeMap<String, i64>, Error> {
    let mut series = BTreeMap::new();
    for line in page.lines() {
        let Some(rest) = line.strip_prefix(COST_METRIC) else {
            continue;
        };
        let (labels, rest) = if let Some(inside) = rest.strip_prefix('{') {
            match after_labels(inside) {
                Some(rest) => (&inside[..inside.len() - rest.len() - 1], rest),
                None => return Err("a cost series has unreadable labels".into()),
            }
        } else if rest.starts_with([' ', '\t']) {
            ("", rest)
        } else {
            // Another metric whose name starts the same way.
            continue;
        };
        let value: f64 = rest
            .split_whitespace()
            .next()
            .and_then(|value| value.parse().ok())
            .ok_or("a cost series has no number")?;
        if !value.is_finite() || value < 0.0 {
            return Err("a cost series is negative or not a finite number".into());
        }
        let nanos = (value * NANOS_PER_DOLLAR as f64).round();
        if nanos >= i64::MAX as f64 {
            return Err("a cost series is too large".into());
        }
        series.insert(labels.to_owned(), nanos as i64);
    }
    Ok(series)
}

/// The text after the closing brace of a label set that `text` starts inside of.
fn after_labels(text: &str) -> Option<&str> {
    let mut quoted = false;
    let mut escaped = false;
    for (index, character) in text.char_indices() {
        match character {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '}' if !quoted => return Some(&text[index + 1..]),
            _ => {}
        }
    }
    None
}

/// How much one gateway's counters grew from `before` to `after`, and whether the gateway
/// restarted in between: a series that went down or disappeared means a new process, whose
/// series all started from zero.
pub fn growth(before: &BTreeMap<String, i64>, after: &BTreeMap<String, i64>) -> (i64, bool) {
    let restarted = before
        .iter()
        .any(|(labels, old)| after.get(labels).is_none_or(|new| new < old));
    let total = |series: &BTreeMap<String, i64>| {
        series
            .values()
            .fold(0_i64, |sum, value| sum.saturating_add(*value))
    };
    if restarted {
        (total(after), true)
    } else {
        (total(after).saturating_sub(total(before)), false)
    }
}

/// One interval between two readings, and how much the counters of every gateway grew in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Interval {
    start: SystemTime,
    end: SystemTime,
    growth: i64,
}

/// The settled part of the horizon: from `start` to `end`, the counters grew by `counted`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub start: SystemTime,
    pub end: SystemTime,
    pub counted: i64,
}

/// The comparison's state between rounds.
#[derive(Debug, Default)]
pub struct Tracker {
    /// The last reading: when, and each gateway's series.
    last: Option<(SystemTime, Vec<BTreeMap<String, i64>>)>,
    /// Intervals within the horizon, oldest first, each starting where the one before ended.
    intervals: VecDeque<Interval>,
    /// Since when the difference has been beyond the tolerance, if it is.
    beyond_since: Option<SystemTime>,
    /// Whether an alert is raised.
    alert: bool,
}

impl Tracker {
    /// Records a reading of every gateway taken at `at`, and returns how many gateways restarted
    /// since the last one. The first reading only marks the start.
    pub fn observe(&mut self, at: SystemTime, readings: Vec<BTreeMap<String, i64>>) -> usize {
        let mut restarts = 0;
        if let Some((since, before)) = &self.last {
            let mut grown: i64 = 0;
            for (index, after) in readings.iter().enumerate() {
                let (growth, restarted) = match before.get(index) {
                    Some(before) => growth(before, after),
                    None => growth(&BTreeMap::new(), after),
                };
                restarts += usize::from(restarted);
                grown = grown.saturating_add(growth);
            }
            self.intervals.push_back(Interval {
                start: *since,
                end: at,
                growth: grown,
            });
        }
        self.last = Some((at, readings));
        restarts
    }

    /// The settled intervals within the horizon at `now`, after dropping those older than it;
    /// `None` while no interval has settled.
    pub fn window(
        &mut self,
        now: SystemTime,
        settle: Duration,
        horizon: Duration,
    ) -> Option<Window> {
        if let Some(oldest) = now.checked_sub(horizon) {
            while self
                .intervals
                .front()
                .is_some_and(|interval| interval.start < oldest)
            {
                self.intervals.pop_front();
            }
        }
        let settled_by = now.checked_sub(settle)?;
        let mut window: Option<Window> = None;
        for interval in self
            .intervals
            .iter()
            .take_while(|interval| interval.end <= settled_by)
        {
            let current = window.get_or_insert(Window {
                start: interval.start,
                end: interval.end,
                counted: 0,
            });
            current.end = interval.end;
            current.counted = current.counted.saturating_add(interval.growth);
        }
        window
    }

    /// Whether the alert is raised at `now`, given the difference found then: once it has been
    /// beyond `tolerance` for `settle`, until it is within it again.
    pub fn judge(
        &mut self,
        now: SystemTime,
        difference: i64,
        tolerance: i64,
        settle: Duration,
    ) -> bool {
        if difference.saturating_abs() > tolerance {
            let since = *self.beyond_since.get_or_insert(now);
            if now.duration_since(since).is_ok_and(|held| held >= settle) {
                self.alert = true;
            }
        } else {
            self.beyond_since = None;
            self.alert = false;
        }
        self.alert
    }
}

/// Reads the counters and the ledger, and raises or clears the alert.
pub struct Reconciler {
    pool: Pool,
    client: reqwest::Client,
    settings: Checked,
    metrics: Arc<Metrics>,
    tracker: Tracker,
}

impl Reconciler {
    pub fn new(pool: Pool, settings: Checked, metrics: Arc<Metrics>) -> Result<Self, Error> {
        Ok(Self {
            pool,
            client: reqwest::Client::builder().timeout(SCRAPE_TIMEOUT).build()?,
            settings,
            metrics,
            tracker: Tracker::default(),
        })
    }

    /// Compares every `interval_seconds` until `stop` resolves.
    pub async fn run(mut self, stop: impl std::future::Future<Output = ()>) {
        let mut ticks = tokio::time::interval(self.settings.interval);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tokio::pin!(stop);
        tracing::info!(
            gateways = self.settings.gateways.len(),
            "comparing the ledger with agentgateway's cost metric"
        );
        loop {
            tokio::select! {
                biased;
                () = &mut stop => return,
                _ = ticks.tick() => {}
            }
            if let Err(error) = self.round().await {
                self.metrics.reconciliation_failures.inc();
                tracing::warn!(
                    error = %crate::db::describe_any(&error),
                    "could not compare the ledger with agentgateway's cost metric this time"
                );
            }
        }
    }

    /// One round: read every gateway (a failure leaves the last reading in place, so the next
    /// interval covers the gap), then compare the settled part of the horizon with the ledger.
    async fn round(&mut self) -> Result<(), Error> {
        let at = SystemTime::now();
        let readings = self.read_counters().await?;
        let restarts = self.tracker.observe(at, readings);
        if restarts > 0 {
            tracing::info!(
                restarts,
                "an agentgateway instance restarted; its counter is counted again from zero"
            );
        }
        let now = SystemTime::now();
        let Some(window) = self
            .tracker
            .window(now, self.settings.settle, self.settings.horizon)
        else {
            return Ok(());
        };
        let charged = self.charged_between(window.start, window.end).await?;
        self.report(now, window.counted.saturating_sub(charged));
        Ok(())
    }

    /// What the ledger charged for requests whose gateway check was at or after `start` and
    /// before `end`, in nano-dollars.
    async fn charged_between(&self, start: SystemTime, end: SystemTime) -> Result<i64, Error> {
        let client = self.pool.get().await?;
        let row = client
            .query_one(
                "SELECT coalesce(sum(cost_nanos), 0)::bigint FROM charges
                 WHERE started_at >= $1 AND started_at < $2",
                &[&start, &end],
            )
            .await?;
        Ok(row.try_get(0)?)
    }

    /// Every gateway's cost series.
    async fn read_counters(&self) -> Result<Vec<BTreeMap<String, i64>>, Error> {
        let mut readings = Vec::with_capacity(self.settings.gateways.len());
        for url in &self.settings.gateways {
            let page = self
                .client
                .get(url.clone())
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                // The error can quote the URL; the host is enough to find the gateway.
                .map_err(|_| {
                    format!(
                        "could not read the metrics of the gateway at {}",
                        url.host_str().unwrap_or("?")
                    )
                })?
                .text()
                .await?;
            readings.push(cost_series(&page)?);
        }
        Ok(readings)
    }

    /// Publishes the difference and raises or clears the alert.
    fn report(&mut self, now: SystemTime, difference: i64) {
        let dollars = |nanos: i64| nanos as f64 / NANOS_PER_DOLLAR as f64;
        self.metrics
            .reconciliation_shortfall
            .set(dollars(difference.max(0)));
        self.metrics
            .reconciliation_excess
            .set(dollars(difference.saturating_neg().max(0)));
        let was = self.tracker.alert;
        let alert = self.tracker.judge(
            now,
            difference,
            self.settings.tolerance_nanos,
            self.settings.settle,
        );
        self.metrics.reconciliation_alert.set(i64::from(alert));
        let shortfall = format_dollars(difference.max(0));
        let excess = format_dollars(difference.saturating_neg().max(0));
        match (was, alert) {
            (false, true) => {
                self.metrics.reconciliation_alerts.inc();
                tracing::error!(
                    shortfall,
                    excess,
                    tolerance = format_dollars(self.settings.tolerance_nanos),
                    "the ledger and agentgateway's cost metric disagree: a shortfall means cost \
                     reports were lost or are late, an excess that the ledger charged more than \
                     agentgateway reported"
                );
            }
            (true, false) => tracing::info!(
                shortfall,
                excess,
                "the ledger and agentgateway's cost metric agree again"
            ),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + seconds)
    }

    fn series(values: &[(&str, i64)]) -> BTreeMap<String, i64> {
        values
            .iter()
            .map(|(labels, value)| ((*labels).to_owned(), *value))
            .collect()
    }

    #[test]
    fn each_cost_series_is_read_in_nano_dollars() {
        let page = "\
# HELP agentgateway_gen_ai_client_cost_usd Cumulative USD cost of generative AI requests.
# TYPE agentgateway_gen_ai_client_cost_usd counter
agentgateway_gen_ai_client_cost_usd_total{gen_ai_request_model=\"a\",route=\"x}\\\"y\"} 0.025
agentgateway_gen_ai_client_cost_usd_total{gen_ai_request_model=\"b\"} 1.000005850
agentgateway_gen_ai_client_cost_usd_total_other 7
agentgateway_gen_ai_client_cost_usd_created{gen_ai_request_model=\"a\"} 1.8e9
agentgateway_other_total 5
# EOF
";
        assert_eq!(
            cost_series(page).expect("readable"),
            series(&[
                ("gen_ai_request_model=\"a\",route=\"x}\\\"y\"", 25_000_000),
                ("gen_ai_request_model=\"b\"", 1_000_005_850),
            ])
        );
        assert!(cost_series("").expect("readable").is_empty());
        assert_eq!(
            cost_series("agentgateway_gen_ai_client_cost_usd_total 2.5 1700000000\n").expect("ok"),
            series(&[("", 2_500_000_000)])
        );
        for bad in [
            "agentgateway_gen_ai_client_cost_usd_total{a=\"b\" 1\n",
            "agentgateway_gen_ai_client_cost_usd_total{} NaN\n",
            "agentgateway_gen_ai_client_cost_usd_total{} -1\n",
            "agentgateway_gen_ai_client_cost_usd_total{}\n",
        ] {
            assert!(cost_series(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn growth_counts_a_restarted_process_from_zero() {
        let before = series(&[("a", 100), ("b", 50)]);
        assert_eq!(
            growth(&before, &series(&[("a", 120), ("b", 50)])),
            (20, false)
        );
        assert_eq!(
            growth(&before, &series(&[("a", 120), ("b", 50), ("c", 5)])),
            (25, false)
        );
        // A series went down: a new process, counted whole.
        assert_eq!(
            growth(&before, &series(&[("a", 10), ("b", 60)])),
            (70, true)
        );
        // A new process that has already counted past the old total, but has not yet seen
        // model b again: its series is missing, so the restart is still recognised.
        assert_eq!(growth(&before, &series(&[("a", 400)])), (400, true));
    }

    /// A simulated deployment, one request starting each second: each is counted by the gateway
    /// when it finishes and charged some seconds later, unless its report is lost.
    struct Simulation {
        settle: Duration,
        horizon: Duration,
        tolerance: i64,
        /// Each request: when it starts and finishes, its cost, and when it is charged, if ever.
        requests: Vec<(u64, u64, i64, Option<u64>)>,
        /// Ledger rows no request explains, such as a report charged twice: (start, cost,
        /// charged at).
        extra_charges: Vec<(u64, i64, u64)>,
        /// When the gateway restarted, if it did: its counters count again from zero.
        restart_at: Option<u64>,
        tracker: Tracker,
    }

    impl Simulation {
        fn new(settle: u64, horizon: u64) -> Self {
            Self {
                settle: Duration::from_secs(settle),
                horizon: Duration::from_secs(horizon),
                tolerance: 10,
                requests: Vec::new(),
                extra_charges: Vec::new(),
                restart_at: None,
                tracker: Tracker::default(),
            }
        }

        /// A request of `cost` starting each second before `until`, taking `duration` seconds,
        /// charged `delay` seconds after it finishes. Request `n` starts at second `n`.
        fn steady(&mut self, until: u64, cost: i64, duration: u64, delay: u64) {
            for start in 0..until {
                self.requests.push((
                    start,
                    start + duration,
                    cost,
                    Some(start + duration + delay),
                ));
            }
        }

        /// The gateway's series at `now`: one series per cost, of the requests finished by then
        /// (since the restart, if there was one).
        fn reading(&self, now: u64) -> BTreeMap<String, i64> {
            let from = self
                .restart_at
                .filter(|restart| now >= *restart)
                .unwrap_or(0);
            let mut series = BTreeMap::new();
            for (_, finish, cost, _) in &self.requests {
                if *finish <= now && *finish >= from {
                    *series.entry(format!("cost=\"{cost}\"")).or_insert(0) += cost;
                }
            }
            series
        }

        /// One round at second `now`: the difference, if any interval has settled, and the
        /// alert.
        fn round(&mut self, now: u64) -> (Option<i64>, bool) {
            let reading = self.reading(now);
            self.tracker.observe(at(now), vec![reading]);
            let Some(window) = self.tracker.window(at(now), self.settle, self.horizon) else {
                return (None, self.tracker.alert);
            };
            let within = |start: u64| at(start) >= window.start && at(start) < window.end;
            let charged: i64 = self
                .requests
                .iter()
                .filter(|(start, _, _, charged)| {
                    within(*start) && charged.is_some_and(|charged| charged <= now)
                })
                .map(|(_, _, cost, _)| cost)
                .chain(
                    self.extra_charges
                        .iter()
                        .filter(|(start, _, charged)| within(*start) && *charged <= now)
                        .map(|(_, cost, _)| cost),
                )
                .sum();
            let difference = window.counted - charged;
            let alert = self
                .tracker
                .judge(at(now), difference, self.tolerance, self.settle);
            (Some(difference), alert)
        }

        /// Rounds every `step` seconds from `from` to `until`.
        fn run(&mut self, from: u64, until: u64, step: u64) -> Vec<(u64, Option<i64>, bool)> {
            (from..=until)
                .step_by(usize::try_from(step).expect("small"))
                .map(|now| {
                    let (difference, alert) = self.round(now);
                    (now, difference, alert)
                })
                .collect()
        }
    }

    #[test]
    fn steady_traffic_charged_correctly_raises_nothing() {
        let mut simulation = Simulation::new(20, 300);
        // Requests of 3 that take 4 seconds and are charged 2 seconds later; four are running
        // at every reading, including the first.
        simulation.steady(800, 3, 4, 2);
        for (now, difference, alert) in simulation.run(10, 700, 5) {
            assert!(!alert, "second {now}: {difference:?}");
            assert!(
                difference.is_none_or(|difference| difference.abs() <= 3),
                "second {now}: {difference:?}"
            );
        }
    }

    #[test]
    fn lost_reports_amid_steady_traffic_add_up_and_alert() {
        let mut simulation = Simulation::new(20, 600);
        simulation.steady(500, 3, 1, 2);
        // Four reports of 3 lost, far apart: each alone is within the tolerance of 10, and
        // correctly charged traffic keeps arriving after each.
        for lost in [50, 120, 190, 260] {
            simulation.requests[lost].3 = None;
        }
        let rounds = simulation.run(10, 400, 5);
        let first_alert = rounds
            .iter()
            .find(|(_, _, alert)| *alert)
            .expect("an alert");
        // The fourth loss settles at 285 and must hold for 20 seconds more.
        assert!((285..=310).contains(&first_alert.0), "{first_alert:?}");
        let (_, difference, alert) = rounds.last().expect("rounds");
        assert_eq!(*difference, Some(12), "the losses stay counted");
        assert!(alert);
    }

    #[test]
    fn losses_are_forgotten_only_beyond_the_horizon() {
        let mut simulation = Simulation::new(10, 120);
        simulation.steady(500, 3, 1, 1);
        for lost in [20, 21, 22, 23] {
            simulation.requests[lost].3 = None;
        }
        let rounds = simulation.run(10, 400, 5);
        assert!(rounds.iter().any(|(now, _, alert)| *alert && *now < 150));
        let (_, difference, alert) = rounds.last().expect("rounds");
        assert_eq!(*difference, Some(0));
        assert!(!alert, "older than the horizon");
    }

    #[test]
    fn duplicates_charged_once_raise_nothing_and_a_double_charge_is_an_excess() {
        // A report delivered twice is charged once, so the ledger is just as without it.
        let mut simulation = Simulation::new(10, 600);
        simulation.steady(300, 3, 1, 1);
        for (now, difference, alert) in simulation.run(10, 250, 5) {
            assert!(!alert, "second {now}: {difference:?}");
        }
        // A request charged twice: a second ledger row of 30 the gateway never counted.
        let mut simulation = Simulation::new(10, 600);
        simulation.steady(300, 30, 1, 1);
        simulation.extra_charges.push((100, 30, 102));
        let rounds = simulation.run(10, 250, 5);
        let (_, difference, alert) = rounds.last().expect("rounds");
        assert_eq!(*difference, Some(-30));
        assert!(alert);
    }

    #[test]
    fn a_restart_past_the_old_value_does_not_distort_the_comparison() {
        let mut simulation = Simulation::new(20, 600);
        // Two kinds of request, so the gateway has two series. Only the cheaper kind runs
        // around the restart, just after the reading at 145, so by the next reading the new
        // process has counted far past the old value of that series while the other is
        // missing.
        simulation.steady(300, 3, 1, 1);
        for start in (0..100).step_by(10) {
            simulation
                .requests
                .push((start, start + 1, 7, Some(start + 2)));
        }
        simulation.restart_at = Some(146);
        for _ in 0..200 {
            simulation.requests.push((147, 148, 3, Some(149)));
        }
        for (now, difference, alert) in simulation.run(10, 300, 5) {
            assert!(!alert, "second {now}: {difference:?}");
            assert!(
                difference.is_none_or(|difference| difference == 0),
                "second {now}: {difference:?}"
            );
        }
    }

    #[test]
    fn long_settling_times_still_produce_results() {
        let hour = 3_600;
        let mut simulation = Simulation::new(2 * hour, 24 * hour);
        simulation.steady(5 * hour, 3, 1, 1);
        simulation.requests[100].3 = None;
        simulation.tolerance = 2;
        let rounds = simulation.run(10, 5 * hour, 60);
        assert!(
            rounds
                .iter()
                .any(|(now, difference, _)| *now < 3 * hour && difference.is_some()),
            "a result within three hours"
        );
        let (_, difference, alert) = rounds.last().expect("rounds");
        assert_eq!(*difference, Some(3));
        assert!(alert);
    }

    #[test]
    fn settings_are_checked() {
        let settings = |text: &str| -> Result<Checked, String> {
            toml::from_str::<ReconciliationSettings>(text)
                .map_err(|error| error.to_string())?
                .checked()
                .map_err(|error| error.to_string())
        };
        let checked =
            settings("gateways = [\"http://agentgateway:15020/metrics\"]").expect("valid");
        assert_eq!(checked.interval, Duration::from_secs(15));
        assert_eq!(checked.settle, Duration::from_secs(60));
        assert_eq!(checked.horizon, Duration::from_secs(86_400));
        assert_eq!(checked.tolerance_nanos, 10_000_000);
        for (text, expected) in [
            ("gateways = []", "must list every"),
            ("gateways = [\"https://a:1/metrics\"]", "gateways[0]"),
            (
                "gateways = [\"http://user:secret@a:1/metrics\"]",
                "gateways[0]",
            ),
            (
                "gateways = [\"http://a:1/\"]\ninterval_seconds = 0",
                "interval_seconds",
            ),
            (
                "gateways = [\"http://a:1/\"]\nsettle_seconds = 0",
                "settle_seconds",
            ),
            (
                "gateways = [\"http://a:1/\"]\nsettle_seconds = 600\nhorizon_seconds = 600",
                "horizon_seconds",
            ),
            (
                "gateways = [\"http://a:1/\"]\ntolerance = \"-1\"",
                "tolerance",
            ),
        ] {
            let error = settings(text).expect_err(text);
            assert!(error.contains(expected), "{text}: {error}");
            assert!(!error.contains("secret"), "{error}");
        }
    }
}
