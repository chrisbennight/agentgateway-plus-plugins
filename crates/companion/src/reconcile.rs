//! Comparing the spend ledger with agentgateway's own cost metric, to find cost reports that were
//! lost or charged more than once.
//!
//! agentgateway adds every request's cost to the Prometheus counter
//! `agentgateway_gen_ai_client_cost_usd_total` when the request finishes, and sends a cost report
//! that reaches the ledger a moment later. The service reads that counter from every gateway
//! instance listed in the settings (`[reconciliation]`), adds them up, and compares how much it
//! has grown with how much the ledger has charged since the comparison began:
//!
//! - **Shortfall**: what the counter had counted `settle_seconds` ago, minus what the ledger has
//!   charged since. Every report for a request finished by then should have arrived, so a
//!   shortfall above the tolerance means reports were lost (or are badly delayed).
//! - **Excess**: what the ledger has charged since `settle_seconds` after the start, minus what
//!   the counter counted since the start. Reports charged in that window are for requests the
//!   counter had already counted, so an excess above the tolerance means the ledger charged more
//!   than agentgateway reported, such as a report charged twice.
//!
//! Both are zero or below when every report arrives once within `settle_seconds`, however busy
//! the gateway is. While either is above the tolerance, `companion_reconciliation_alert` is 1, and
//! an error is logged when it begins. The comparison starts again from the current values every
//! hour while no alert is raised, so a small loss stays visible for at least an hour.
//!
//! Every instance of the companion service makes the same comparison: the ledger is shared, and
//! the counters are read from the gateways. A gateway instance that is not listed adds charges
//! without adding to the counters, which shows as an excess. A gateway that restarts starts its
//! counter from zero; the drop is noticed and the counter's earlier value kept, but costs counted
//! between the last read and the restart are not seen.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use deadpool_postgres::Pool;
use serde::Deserialize;

use crate::Error;
use crate::metrics::Metrics;
use crate::money::{NANOS_PER_DOLLAR, format_dollars, parse_limit};

/// agentgateway's counter of the cost of finished requests, in US dollars.
pub const COST_METRIC: &str = "agentgateway_gen_ai_client_cost_usd_total";

/// How long a comparison runs before it starts again from the current values, while no alert is
/// raised.
pub const RESTART_AFTER: Duration = Duration::from_secs(3_600);

/// The longest an answer from a gateway's metrics may take.
const SCRAPE_TIMEOUT: Duration = Duration::from_secs(5);

/// The `[reconciliation]` settings.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReconciliationSettings {
    /// The Prometheus metrics address of every agentgateway instance, such as
    /// `http://agentgateway:15020/metrics`.
    pub gateways: Vec<String>,
    /// How often to compare, in seconds.
    #[serde(default = "default_interval")]
    pub interval_seconds: u64,
    /// How long a cost report may take from agentgateway to the ledger, in seconds.
    #[serde(default = "default_settle")]
    pub settle_seconds: u64,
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

fn default_tolerance() -> String {
    "0.01".to_owned()
}

/// The settings, checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checked {
    pub gateways: Vec<reqwest::Url>,
    pub interval: Duration,
    pub settle: Duration,
    pub tolerance_nanos: i64,
}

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
        let tolerance_nanos = parse_limit(&self.tolerance).map_err(|_| {
            "reconciliation.tolerance must be a non-negative amount of dollars, such as \"0.01\""
        })?;
        Ok(Checked {
            gateways,
            interval: Duration::from_secs(self.interval_seconds),
            settle: Duration::from_secs(self.settle_seconds),
            tolerance_nanos,
        })
    }
}

/// The sum of every series of [`COST_METRIC`] in a Prometheus text page, in nano-dollars. No
/// series (no priced request yet) is zero.
pub fn cost_in(page: &str) -> Result<i64, Error> {
    let mut nanos: i64 = 0;
    for line in page.lines() {
        let Some(rest) = line.strip_prefix(COST_METRIC) else {
            continue;
        };
        let rest = if let Some(labels) = rest.strip_prefix('{') {
            match after_labels(labels) {
                Some(rest) => rest,
                None => return Err("a cost series has unreadable labels".into()),
            }
        } else if rest.starts_with([' ', '\t']) {
            rest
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
        let series = (value * NANOS_PER_DOLLAR as f64).round();
        if series >= i64::MAX as f64 {
            return Err("a cost series is too large".into());
        }
        nanos = nanos
            .checked_add(series as i64)
            .ok_or("the cost series add up to too much")?;
    }
    Ok(nanos)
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

/// What one comparison found, in nano-dollars; `None` where too little time has passed since the
/// comparison began.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Findings {
    pub shortfall: Option<i64>,
    pub excess: Option<i64>,
}

impl Findings {
    /// The larger disagreement, zero when there is none.
    pub fn disagreement(self) -> i64 {
        self.shortfall
            .unwrap_or(0)
            .max(self.excess.unwrap_or(0))
            .max(0)
    }
}

/// The comparison's state, kept between rounds. Times come from Postgres's clock, which also
/// stamps every charge.
#[derive(Debug, Default)]
pub struct Tracker {
    /// When the comparison began, and the counters' total then.
    start: Option<(SystemTime, i64)>,
    /// Totals read since then, oldest first.
    samples: VecDeque<(SystemTime, i64)>,
    /// Each gateway's last reading, and what earlier restarts of it had counted.
    last: Vec<Option<i64>>,
    carried: Vec<i64>,
    /// Whether an alert is raised.
    alert: bool,
}

impl Tracker {
    /// The counters' total from one reading of each gateway, in nano-dollars. A gateway whose
    /// counter went down has restarted; what it had counted before is kept.
    pub fn total(&mut self, readings: &[i64]) -> i64 {
        self.last.resize(readings.len(), None);
        self.carried.resize(readings.len(), 0);
        let mut total: i64 = 0;
        for (index, &reading) in readings.iter().enumerate() {
            if let Some(last) = self.last[index]
                && reading < last
            {
                self.carried[index] = self.carried[index].saturating_add(last);
            }
            self.last[index] = Some(reading);
            total = total.saturating_add(self.carried[index].saturating_add(reading));
        }
        total
    }

    /// When the comparison began, if it has.
    pub fn started(&self) -> Option<SystemTime> {
        self.start.map(|(at, _)| at)
    }

    /// Begins the comparison again at `at`, when the counters' total was `total`. `at` must be
    /// read before the counters, so no charge for a request they counted can be stamped earlier.
    pub fn restart(&mut self, at: SystemTime, total: i64) {
        self.start = Some((at, total));
        self.samples.clear();
        self.samples.push_back((at, total));
    }

    /// One round: at `now`, the ledger had charged `charged` since the start and
    /// `charged_settled` since `settle` after it (both read at `now`, before the counters), and
    /// the counters' total was then `total`.
    pub fn compare(
        &mut self,
        now: SystemTime,
        charged: i64,
        charged_settled: i64,
        total: i64,
        settle: Duration,
    ) -> Findings {
        let Some((start, start_total)) = self.start else {
            return Findings::default();
        };
        self.samples.push_back((now, total));
        let settled_at = now.checked_sub(settle);
        // Keep the newest total at least `settle` old, and every newer one.
        while self.samples.len() > 1
            && settled_at.is_some_and(|settled_at| self.samples[1].0 <= settled_at)
        {
            self.samples.pop_front();
        }
        let shortfall = settled_at
            .and_then(|settled_at| {
                self.samples
                    .front()
                    .filter(|(at, _)| *at <= settled_at && *at >= start)
            })
            .map(|&(_, settled_total)| (settled_total - start_total) - charged);
        let excess = (now >= start + settle).then(|| charged_settled - (total - start_total));
        Findings { shortfall, excess }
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

    /// One round: the ledger first, then the counters, so the counters include at least every
    /// request whose charge the ledger read could see.
    async fn round(&mut self) -> Result<(), Error> {
        let Some(start) = self.tracker.started() else {
            let now = self.database_now().await?;
            let total = self.read_counters().await?;
            self.tracker.restart(now, total);
            tracing::info!(
                gateways = self.settings.gateways.len(),
                "comparing the ledger with agentgateway's cost metric"
            );
            return Ok(());
        };
        let (now, charged, charged_settled) = self.charged_since(start).await?;
        let total = self.read_counters().await?;
        let findings =
            self.tracker
                .compare(now, charged, charged_settled, total, self.settings.settle);
        self.report(findings);
        if !self.tracker.alert
            && now
                .duration_since(start)
                .is_ok_and(|elapsed| elapsed >= RESTART_AFTER)
        {
            self.tracker.restart(now, total);
        }
        Ok(())
    }

    async fn database_now(&self) -> Result<SystemTime, Error> {
        let client = self.pool.get().await?;
        Ok(client.query_one("SELECT now()", &[]).await?.try_get(0)?)
    }

    /// Postgres's time now, what the ledger has charged since `start`, and what it has charged
    /// since `settle` after it, in nano-dollars.
    async fn charged_since(&self, start: SystemTime) -> Result<(SystemTime, i64, i64), Error> {
        let settled = start + self.settings.settle;
        let client = self.pool.get().await?;
        let row = client
            .query_one(
                "SELECT now(),
                        coalesce(sum(cost_nanos), 0)::bigint,
                        coalesce(sum(cost_nanos) FILTER (WHERE charged_at >= $2), 0)::bigint
                 FROM charges WHERE charged_at >= $1",
                &[&start, &settled],
            )
            .await?;
        Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?))
    }

    /// The counters' total across every gateway, in nano-dollars.
    async fn read_counters(&mut self) -> Result<i64, Error> {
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
            readings.push(cost_in(&page)?);
        }
        Ok(self.tracker.total(&readings))
    }

    fn report(&mut self, findings: Findings) {
        let dollars = |nanos: Option<i64>| nanos.unwrap_or(0) as f64 / NANOS_PER_DOLLAR as f64;
        self.metrics
            .reconciliation_shortfall
            .set(dollars(findings.shortfall));
        self.metrics
            .reconciliation_excess
            .set(dollars(findings.excess));
        let alert = findings.disagreement() > self.settings.tolerance_nanos;
        self.metrics.reconciliation_alert.set(i64::from(alert));
        let shown = |nanos: Option<i64>| match nanos {
            Some(nanos) if nanos < 0 => format!("-{}", format_dollars(nanos.saturating_neg())),
            Some(nanos) => format_dollars(nanos),
            None => "not yet known".to_owned(),
        };
        match (self.tracker.alert, alert) {
            (false, true) => {
                self.metrics.reconciliation_alerts.inc();
                tracing::error!(
                    shortfall = shown(findings.shortfall),
                    excess = shown(findings.excess),
                    tolerance = format_dollars(self.settings.tolerance_nanos),
                    "the ledger and agentgateway's cost metric disagree: a shortfall means cost \
                     reports were lost or are late, an excess that the ledger charged more than \
                     agentgateway reported"
                );
            }
            (true, false) => tracing::info!(
                shortfall = shown(findings.shortfall),
                excess = shown(findings.excess),
                "the ledger and agentgateway's cost metric agree again"
            ),
            _ => {}
        }
        self.tracker.alert = alert;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + seconds)
    }

    #[test]
    fn the_cost_is_the_sum_of_every_series_in_nano_dollars() {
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
        assert_eq!(cost_in(page).expect("readable"), 1_025_005_850);
        assert_eq!(cost_in("").expect("readable"), 0);
        assert_eq!(
            cost_in("agentgateway_gen_ai_client_cost_usd_total 2.5 1700000000\n").expect("ok"),
            2_500_000_000
        );
        for bad in [
            "agentgateway_gen_ai_client_cost_usd_total{a=\"b\" 1\n",
            "agentgateway_gen_ai_client_cost_usd_total{} NaN\n",
            "agentgateway_gen_ai_client_cost_usd_total{} -1\n",
            "agentgateway_gen_ai_client_cost_usd_total{}\n",
        ] {
            assert!(cost_in(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_restarted_gateway_keeps_what_it_had_counted() {
        let mut tracker = Tracker::default();
        assert_eq!(tracker.total(&[100, 50]), 150);
        assert_eq!(tracker.total(&[120, 50]), 170);
        // The second gateway restarted and has counted 10 since.
        assert_eq!(tracker.total(&[120, 10]), 180);
        assert_eq!(tracker.total(&[130, 15]), 195);
    }

    /// Reports arrive within the settling time, under steady traffic: no disagreement.
    #[test]
    fn late_but_complete_reports_raise_nothing() {
        let settle = 10 * SECOND;
        let mut tracker = Tracker::default();
        // Before the start, 5 had been counted, and a request costing 3 was in flight.
        tracker.restart(at(0), 5);
        let mut findings = Vec::new();
        // Each second a request costing 2 finishes and is counted; its report is charged 2
        // seconds later. The report of the request in flight at the start (3) is charged at
        // second 1.
        for second in 1..=30_i64 {
            let total = 5 + 2 * second;
            let charged = 3 + 2 * (second - 2).max(0);
            // Charged at second 10 or later: the requests that finished at second 8 or later.
            let charged_settled = 2 * (second - 9).max(0);
            findings.push(tracker.compare(
                at(u64::try_from(second).expect("positive")),
                charged,
                charged_settled,
                total,
                settle,
            ));
        }
        for found in &findings {
            assert!(found.disagreement() <= 0, "{found:?}");
        }
        assert_eq!(findings[5].shortfall, None, "too early to know");
        assert!(findings[20].shortfall.is_some() && findings[20].excess.is_some());
    }

    #[test]
    fn a_lost_report_shows_as_a_shortfall_once_settled() {
        let settle = 5 * SECOND;
        let mut tracker = Tracker::default();
        tracker.restart(at(0), 0);
        // At second 1 the gateway counts a request costing 7 whose report is lost.
        let mut last = Findings::default();
        for second in 1..=10 {
            last = tracker.compare(at(second), 0, 0, 7, settle);
            if second < 6 {
                assert_eq!(last.disagreement(), 0, "second {second}: {last:?}");
            }
        }
        assert_eq!(last.shortfall, Some(7));
        assert_eq!(last.excess, Some(-7));
    }

    #[test]
    fn a_report_charged_twice_shows_as_an_excess() {
        let settle = 5 * SECOND;
        let mut tracker = Tracker::default();
        tracker.restart(at(0), 0);
        let mut last = Findings::default();
        for second in 1..=10 {
            // A request costing 4 at second 6, charged twice by second 7.
            let (total, charged) = match second {
                0..=5 => (0, 0),
                6 => (4, 0),
                _ => (4, 8),
            };
            last = tracker.compare(at(second), charged, charged, total, settle);
        }
        assert_eq!(last.excess, Some(4));
        assert_eq!(last.disagreement(), 4);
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
