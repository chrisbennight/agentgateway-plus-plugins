//! Comparing the spend ledger with agentgateway's own cost metric, to find cost reports that were
//! lost or charged more than once.
//!
//! **No longer matches the ledger.** The companion service now charges every request from its
//! usage counts at its own prices (`charges.price_source = 'price_list'`), which agentgateway's
//! cost metric does not count, and this comparison adds up only charges made from agentgateway's
//! reported cost (`'cost_report'`), which no release makes any more. With charges from counts it
//! therefore shows every report as lost: leave `[reconciliation]` unset until the comparison is
//! made by token counts instead of dollars.
//!
//! agentgateway adds every request's cost to the Prometheus counter
//! `agentgateway_gen_ai_client_cost_usd_total` when the request finishes, and sends a cost report
//! that is charged a moment later. Both sides are therefore dated by completion: the counter by
//! when it grew, the ledger by when each charge was recorded (`charges.charged_at`). Every charge
//! is a cost agentgateway reported, so with one source of prices the two disagree only when
//! reports are lost or charged twice. Charges an earlier release made from its own price list
//! (`charges.price_source = 'price_list'`) were never in agentgateway's metric and are left out.
//!
//! Every `interval_seconds` the service reads that counter from every gateway listed in
//! `[reconciliation]` and records the interval since the last reading with how much the counters
//! grew in it. Each round compares the intervals that ended at least `settle_seconds` ago and
//! within the last `horizon_seconds`: what the counters grew by in them, against what the ledger
//! charged in them. The difference is the cost not accounted for:
//!
//! - positive, a **shortfall**: agentgateway counted cost the ledger never charged, so reports were
//!   lost (or are late);
//! - negative, an **excess**: the ledger charged more than agentgateway counted, such as one report
//!   charged twice.
//!
//! Differences add up over the whole horizon: many small losses raise the alert once together they
//! pass the tolerance, newer traffic that is charged correctly does not hide older losses, and
//! nothing is forgotten until it is older than the horizon. The alert is raised once the difference
//! has stayed beyond the tolerance for `settle_seconds`, and cleared when it is back within it.
//!
//! **The remaining limit.** A report is charged a moment after its request is counted, so at
//! each end of the compared time (and around an interval left out, below) up to one report
//! delay's worth of traffic is on one side only. With steady traffic the two ends cancel; when
//! traffic changes, the difference can move by that much, so set the tolerance above the cost of
//! one report delay's worth of traffic.
//!
//! **Restarts.** agentgateway 1.8.1 exposes no process start time, so a restart is recognised by
//! its counter series: a series that went down or disappeared means a new process, counting from
//! zero, which has lost what the old one counted since the last reading. An interval in which any
//! gateway restarted is left out of the comparison on both sides (its counter growth and the
//! charges recorded in it), and logged and counted as not compared. A restart after which every
//! series of the old process has already grown past its old value by the next reading is not
//! recognised; reading every few seconds makes that unlikely.
//!
//! Every instance makes the same comparison, from when it started; list every gateway instance,
//! because one left out shows as an excess. Interval times come from Postgres's clock, the clock
//! that stamps the charges.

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
    /// How long a cost report may take to be charged, in seconds; also how long a difference
    /// must last before it raises the alert.
    #[serde(default = "default_settle")]
    pub settle_seconds: u64,
    /// How far back the comparison adds up, in seconds: at least twice `settle_seconds` plus two
    /// intervals, so a loss can raise the alert before it leaves the horizon.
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
        // A loss is compared once its interval is settle_seconds old, and must then stay
        // beyond the tolerance for settle_seconds more before it raises the alert, so it must
        // stay within the horizon for twice the settling time, plus up to two intervals of
        // reading delay.
        if self.horizon_seconds < 2 * self.settle_seconds + 2 * self.interval_seconds
            || self.horizon_seconds > MAX_HORIZON_SECONDS
        {
            return Err(format!(
                "reconciliation.horizon_seconds must be at least twice settle_seconds plus two \
                 intervals, so a loss can raise the alert before it leaves the horizon, and at \
                 most {MAX_HORIZON_SECONDS}"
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

/// One interval between two readings: how much the counters of every gateway grew in it, and
/// whether a gateway restarted in it, which leaves it out of the comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Interval {
    start: SystemTime,
    end: SystemTime,
    growth: i64,
    restarted: bool,
}

/// What a round compares: the times whose counter growth and charges are compared (each from its
/// start, inclusive, to its end), and how much the counters grew in them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Compared {
    pub ranges: Vec<(SystemTime, SystemTime)>,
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
    /// Records a reading of every gateway taken at `at`, and returns whether a gateway restarted
    /// since the last one (the interval is then left out). The first reading only marks the
    /// start.
    pub fn observe(&mut self, at: SystemTime, readings: Vec<BTreeMap<String, i64>>) -> bool {
        let mut restarted = false;
        if let Some((since, before)) = &self.last {
            let mut grown: i64 = 0;
            for (index, after) in readings.iter().enumerate() {
                let (growth, again) = match before.get(index) {
                    Some(before) => growth(before, after),
                    None => growth(&BTreeMap::new(), after),
                };
                restarted |= again;
                grown = grown.saturating_add(growth);
            }
            self.intervals.push_back(Interval {
                start: *since,
                end: at,
                growth: grown,
                restarted,
            });
        }
        self.last = Some((at, readings));
        restarted
    }

    /// What to compare at `now`: the intervals that ended at least `settle` ago and no more than
    /// `horizon` ago, without those a restart left out, joined into ranges. Intervals that ended
    /// before the horizon are dropped. `None` while there is nothing to compare.
    pub fn compared(
        &mut self,
        now: SystemTime,
        settle: Duration,
        horizon: Duration,
    ) -> Option<Compared> {
        if let Some(oldest) = now.checked_sub(horizon) {
            while self
                .intervals
                .front()
                .is_some_and(|interval| interval.end < oldest)
            {
                self.intervals.pop_front();
            }
        }
        let settled_by = now.checked_sub(settle)?;
        let mut compared = Compared::default();
        let mut any = false;
        for interval in self
            .intervals
            .iter()
            .take_while(|interval| interval.end <= settled_by)
        {
            any = true;
            if interval.restarted {
                continue;
            }
            compared.counted = compared.counted.saturating_add(interval.growth);
            match compared.ranges.last_mut() {
                Some((_, end)) if *end == interval.start => *end = interval.end,
                _ => compared.ranges.push((interval.start, interval.end)),
            }
        }
        any.then_some(compared)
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

/// Reads the counters with `read`, and only once they are read takes the time with `time`, the
/// boundary of the ledger's interval. A request counted in the snapshot finished before the
/// boundary, so its charge can never fall before the interval its count is in; a request that
/// finishes after the snapshot is counted in the next interval, as its charge is.
pub async fn snapshot_then_time<R, T>(
    read: impl std::future::Future<Output = Result<R, Error>>,
    time: impl std::future::Future<Output = Result<T, Error>>,
) -> Result<(R, T), Error> {
    let readings = read.await?;
    let at = time.await?;
    Ok((readings, at))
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
    /// interval covers the gap), then compare what has settled.
    async fn round(&mut self) -> Result<(), Error> {
        let (readings, at) = snapshot_then_time(self.read_counters(), self.database_now()).await?;
        if self.tracker.observe(at, readings) {
            self.metrics.reconciliation_skipped.inc();
            tracing::info!(
                "an agentgateway instance restarted, so what it counted since the last reading is \
                 unknown; this interval is not compared"
            );
        }
        let Some(compared) = self
            .tracker
            .compared(at, self.settings.settle, self.settings.horizon)
        else {
            return Ok(());
        };
        let charged = self.charged_in(&compared.ranges).await?;
        self.report(at, compared.counted.saturating_sub(charged));
        Ok(())
    }

    async fn database_now(&self) -> Result<SystemTime, Error> {
        let client = self.pool.get().await?;
        Ok(client.query_one("SELECT now()", &[]).await?.try_get(0)?)
    }

    /// What the ledger charged within `ranges` (each from its start, inclusive, to its end), by
    /// when each charge was recorded, in nano-dollars.
    async fn charged_in(&self, ranges: &[(SystemTime, SystemTime)]) -> Result<i64, Error> {
        let starts: Vec<SystemTime> = ranges.iter().map(|(start, _)| *start).collect();
        let ends: Vec<SystemTime> = ranges.iter().map(|(_, end)| *end).collect();
        let client = self.pool.get().await?;
        let row = client
            .query_one(
                "SELECT coalesce(sum(c.cost_nanos), 0)::bigint
                 FROM unnest($1::timestamptz[], $2::timestamptz[]) AS r(range_start, range_end)
                 JOIN charges c
                   ON c.charged_at >= r.range_start AND c.charged_at < r.range_end
                 -- Charges an earlier release priced itself are not in agentgateway's metric.
                 WHERE c.price_source = 'cost_report'",
                &[&starts, &ends],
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

    /// A simulated deployment: requests are counted by the gateway when they finish and charged
    /// some seconds later, unless their report is lost.
    struct Simulation {
        settle: Duration,
        horizon: Duration,
        tolerance: i64,
        /// Each request: when it finishes, its cost, and when it is charged, if ever.
        requests: Vec<(u64, i64, Option<u64>)>,
        /// Ledger rows no request explains, such as a report charged twice: (cost, charged at).
        extra_charges: Vec<(i64, u64)>,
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

        /// A request of `cost` finishing each second before `until`, charged `delay` seconds
        /// later. Request `n` finishes at second `n`.
        fn steady(&mut self, until: u64, cost: i64, delay: u64) {
            for finish in 0..until {
                self.requests.push((finish, cost, Some(finish + delay)));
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
            for (finish, cost, _) in &self.requests {
                if *finish <= now && *finish >= from {
                    *series.entry(format!("cost=\"{cost}\"")).or_insert(0) += cost;
                }
            }
            series
        }

        /// One round at second `now`: the difference, if anything was compared, and the alert.
        fn round(&mut self, now: u64) -> (Option<i64>, bool) {
            let reading = self.reading(now);
            self.tracker.observe(at(now), vec![reading]);
            let Some(compared) = self.tracker.compared(at(now), self.settle, self.horizon) else {
                return (None, self.tracker.alert);
            };
            let within = |charged: u64| {
                charged <= now
                    && compared
                        .ranges
                        .iter()
                        .any(|(start, end)| at(charged) >= *start && at(charged) < *end)
            };
            let charged: i64 = self
                .requests
                .iter()
                .filter(|(_, _, charged)| charged.is_some_and(within))
                .map(|(_, cost, _)| cost)
                .chain(
                    self.extra_charges
                        .iter()
                        .filter(|(_, charged)| within(*charged))
                        .map(|(cost, _)| cost),
                )
                .sum();
            let difference = compared.counted - charged;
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
    fn steady_traffic_straddling_readings_raises_nothing() {
        let mut simulation = Simulation::new(20, 300);
        // A request of 3 finishes every second and is charged 2 seconds later, so at every
        // reading (every 5 seconds) two reports are on their way.
        simulation.steady(800, 3, 2);
        for (now, difference, alert) in simulation.run(10, 700, 5) {
            assert!(!alert, "second {now}: {difference:?}");
            assert!(
                difference.is_none_or(|difference| difference.abs() <= 6),
                "second {now}: {difference:?}"
            );
        }
    }

    #[test]
    fn lost_reports_amid_steady_traffic_add_up_and_alert() {
        let mut simulation = Simulation::new(20, 600);
        simulation.steady(500, 3, 2);
        // Four reports of 3 lost, far apart: each alone is within the tolerance of 10, and
        // correctly charged traffic keeps arriving after each.
        for lost in [50, 120, 190, 260] {
            simulation.requests[lost].2 = None;
        }
        let rounds = simulation.run(10, 400, 5);
        let first_alert = rounds
            .iter()
            .find(|(_, _, alert)| *alert)
            .expect("an alert");
        // The fourth loss is in the interval ending at 265, compared from 285, and must hold for
        // 20 seconds more.
        assert!((285..=310).contains(&first_alert.0), "{first_alert:?}");
        let (_, difference, alert) = rounds.last().expect("rounds");
        assert_eq!(*difference, Some(12), "the losses stay counted");
        assert!(alert);
    }

    #[test]
    fn losses_are_forgotten_only_beyond_the_horizon() {
        let mut simulation = Simulation::new(10, 120);
        simulation.steady(500, 3, 1);
        for lost in [20, 21, 22, 23] {
            simulation.requests[lost].2 = None;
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
        simulation.steady(300, 3, 1);
        for (now, difference, alert) in simulation.run(10, 250, 5) {
            assert!(!alert, "second {now}: {difference:?}");
        }
        // A request charged twice: a second ledger row of 30 the gateway never counted.
        let mut simulation = Simulation::new(10, 600);
        simulation.steady(300, 30, 1);
        simulation.extra_charges.push((30, 102));
        let rounds = simulation.run(10, 250, 5);
        let (_, difference, alert) = rounds.last().expect("rounds");
        assert_eq!(*difference, Some(-30));
        assert!(alert);
    }

    #[test]
    fn an_interval_with_a_restart_is_left_out_on_both_sides() {
        let mut simulation = Simulation::new(20, 600);
        simulation.steady(300, 3, 2);
        // The gateway restarts at 148, after the reading at 145: what it counted from 146 to
        // 147, and a burst of 200 requests just before the restart, are lost from its counter
        // but charged. Compared, that would be an excess of over 600.
        for _ in 0..200 {
            simulation.requests.push((147, 3, Some(149)));
        }
        simulation.restart_at = Some(148);
        let rounds = simulation.run(10, 300, 5);
        for (now, difference, alert) in &rounds {
            assert!(!alert, "second {now}: {difference:?}");
            assert!(
                difference.is_none_or(|difference| difference.abs() <= 6),
                "second {now}: {difference:?}"
            );
        }
        let skipped = simulation
            .tracker
            .intervals
            .iter()
            .filter(|interval| interval.restarted)
            .count();
        assert_eq!(skipped, 1, "only the interval with the restart is left out");
    }

    #[test]
    fn long_settling_times_still_produce_results() {
        let hour = 3_600;
        let mut simulation = Simulation::new(2 * hour, 24 * hour);
        simulation.steady(5 * hour, 3, 1);
        simulation.requests[100].2 = None;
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

    /// At the shortest horizon the settings accept, a single loss still raises the alert before
    /// it leaves the horizon.
    #[test]
    fn at_the_shortest_horizon_a_loss_still_alerts() {
        let (interval, settle) = (15, 60);
        let horizon = 2 * settle + 2 * interval;
        let mut simulation = Simulation::new(settle, horizon);
        simulation.steady(600, 30, 1);
        simulation.requests[200].2 = None;
        let rounds = simulation.run(10, 600, interval);
        assert!(
            rounds.iter().any(|(_, _, alert)| *alert),
            "the loss raised the alert"
        );
        // With the horizon the settings used to allow (one settling time plus two intervals),
        // the same loss leaves the horizon before it has lasted the settling time.
        let mut short = Simulation::new(settle, settle + 2 * interval);
        short.steady(600, 30, 1);
        short.requests[200].2 = None;
        assert!(
            short
                .run(10, 600, interval)
                .iter()
                .all(|(_, _, alert)| !*alert),
            "a shorter horizon forgets the loss first"
        );
    }

    /// The counters are read before the time that bounds the ledger's interval is taken.
    #[tokio::test]
    async fn the_counters_are_read_before_the_boundary_time_is_taken() {
        let order = std::sync::Mutex::new(Vec::new());
        let read = async {
            order.lock().expect("lock").push("read");
            Ok::<_, Error>(1)
        };
        let time = async {
            order.lock().expect("lock").push("time");
            Ok::<_, Error>(2)
        };
        let (readings, at) = snapshot_then_time(read, time).await.expect("both");
        assert_eq!((readings, at), (1, 2));
        assert_eq!(*order.lock().expect("lock"), ["read", "time"]);
        // A failed read takes no time and ends the round.
        let timed = std::sync::atomic::AtomicBool::new(false);
        let failed = snapshot_then_time(async { Err::<i32, Error>("down".into()) }, async {
            timed.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok::<i32, Error>(0)
        })
        .await;
        assert!(failed.is_err());
        assert!(!timed.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// A request that finishes between a reading and the boundary time: with the boundary taken
    /// after the snapshot, its count and its charge land in the same interval, so nothing shows
    /// as an excess.
    #[test]
    fn a_request_finishing_around_a_reading_is_compared_on_one_side_only_briefly() {
        let mut tracker = Tracker::default();
        let settle = Duration::from_secs(10);
        let horizon = Duration::from_secs(1_000);
        tracker.observe(at(0), vec![series(&[])]);
        // A request finishes at 99.5 (before the snapshot at 100, so it is counted) and is
        // charged at 100.2, after the snapshot but before the boundary time at 100.5.
        tracker.observe(
            at(100) + Duration::from_millis(500),
            vec![series(&[("", 7)])],
        );
        tracker.observe(at(200), vec![series(&[("", 7)])]);
        let compared = tracker
            .compared(at(300), settle, horizon)
            .expect("compared");
        let charged_at = at(100) + Duration::from_millis(200);
        let charged: i64 = compared
            .ranges
            .iter()
            .filter(|(start, end)| charged_at >= *start && charged_at < *end)
            .map(|_| 7)
            .sum();
        // The first interval holds both the count and the charge.
        assert_eq!(compared.counted - charged, 0);
        let first = (at(0), at(100) + Duration::from_millis(500));
        assert!(charged_at >= first.0 && charged_at < first.1);
    }

    #[test]
    fn intervals_are_dropped_by_their_end() {
        let mut tracker = Tracker::default();
        tracker.observe(at(0), vec![BTreeMap::new()]);
        // One long interval, from 0 to 100, then short ones.
        tracker.observe(at(100), vec![series(&[("", 5)])]);
        tracker.observe(at(105), vec![series(&[("", 6)])]);
        // At 160 with a horizon of 70 the long interval started before the horizon but ended
        // within it, so it is still compared.
        let compared = tracker
            .compared(at(160), Duration::from_secs(10), Duration::from_secs(70))
            .expect("compared");
        assert_eq!(compared.counted, 6);
        assert_eq!(compared.ranges, vec![(at(0), at(105))]);
        // Later it has ended before the horizon and is dropped.
        let compared = tracker
            .compared(at(171), Duration::from_secs(10), Duration::from_secs(70))
            .expect("compared");
        assert_eq!(compared.counted, 1);
        assert_eq!(compared.ranges, vec![(at(100), at(105))]);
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
        // The shortest horizon: twice the settling time plus two intervals.
        settings(
            "gateways = [\"http://a:1/\"]\ninterval_seconds = 10\nsettle_seconds = 60\n\
             horizon_seconds = 140",
        )
        .expect("valid");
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
                "gateways = [\"http://a:1/\"]\ninterval_seconds = 10\nsettle_seconds = 60\n\
                 horizon_seconds = 139",
                "horizon_seconds",
            ),
            (
                "gateways = [\"http://a:1/\"]\nhorizon_seconds = 2600000",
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
