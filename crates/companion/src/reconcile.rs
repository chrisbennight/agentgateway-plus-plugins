//! Comparing the usage counts the companion recorded with agentgateway's own request and token
//! counters, to find usage reports that were lost or counted twice.
//!
//! agentgateway observes every finished request's token counts in the Prometheus histogram
//! `agentgateway_gen_ai_client_token_usage`, one series per token type (`input`, `output`,
//! `input_cache_read`, `input_cache_write`) and label set, when it writes the request's usage
//! report. Each charge records the token counts its report gave (`charges.reported_*`). So for
//! the same requests the histogram's sums equal the recorded sums per token type, and successful
//! POST requests on model group routes correspond to charges with a request count. Dollars are
//! not compared: the companion prices usage itself, and agentgateway's cost figure is neither
//! read nor compared.
//!
//! The histogram grows when a request finishes, and its report is charged a moment later, so
//! both sides are dated by completion: the counters by when they grew, the ledger by when each
//! charge was recorded (`charges.charged_at`).
//!
//! Every `interval_seconds` the service reads those series from every gateway listed in
//! `[reconciliation]` and records the interval since the last reading with how much each counter
//! grew in it. Each round compares the intervals that ended at least `settle_seconds` ago and
//! within the last `horizon_seconds`: what the counters grew by in them, against what the ledger
//! recorded in them, counter by counter (reports, input, output, cache read and cache write
//! tokens). The difference is what is not accounted for:
//!
//! - positive, a **shortfall**: agentgateway counted usage the companion never recorded, so
//!   reports were lost (or are late);
//! - negative, an **excess**: the companion recorded more than agentgateway counted, such as one
//!   report's usage recorded twice.
//!
//! A report delivered twice is charged once (charges are keyed by request id), so it raises
//! nothing.
//!
//! Differences add up over the whole horizon: many small losses raise the alert once together they
//! pass the tolerance, newer traffic that is recorded correctly does not hide older losses, and
//! nothing is forgotten until it is older than the horizon. The alert is raised once a difference
//! has stayed beyond its tolerance (`tolerance_reports` for the report count, `tolerance_tokens`
//! for each token count) for `settle_seconds`, and cleared when every difference is back within it.
//!
//! **The remaining limit.** A report is charged a moment after its request is counted, so at
//! each end of the compared time (and around an interval left out, below) up to one report
//! delay's worth of traffic is on one side only. With steady traffic the two ends cancel; when
//! traffic changes, the difference can move by that much, so on a busy deployment set the
//! tolerances above one report delay's worth of traffic.
//!
//! **Restarts.** agentgateway 1.8.1 exposes no process start time, so a restart is recognised by
//! its series: a series that went down or disappeared means a new process, counting from zero,
//! which has lost what the old one counted since the last reading. An interval in which any
//! gateway restarted is left out of the comparison on both sides (its counter growth and the
//! charges recorded in it), and logged and counted as not compared. A restart after which every
//! series of the old process has already grown past its old value by the next reading is not
//! recognised; reading every few seconds makes that unlikely.
//!
//! Every instance makes the same comparison, from when it started; list every gateway instance,
//! because one left out shows as an excess. Interval times come from Postgres's clock, the clock
//! that stamps the charges. Each instance's latest result is shown by the system health
//! operation (see [`crate::health`]).

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use deadpool_postgres::Pool;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::Error;
use crate::groups::{Groups, ModelGroups};
use crate::health::{Health, RECONCILIATION_JOB, time_text};
use crate::metrics::{CounterLabels, Metrics};

/// agentgateway's histogram of the tokens of finished requests, by token type.
pub const TOKEN_USAGE_METRIC: &str = "agentgateway_gen_ai_client_token_usage";

/// The longest an answer from a gateway's metrics may take.
const SCRAPE_TIMEOUT: Duration = Duration::from_secs(5);

/// What is compared.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Counter {
    /// Successful model calls, including those without token usage.
    Reports,
    InputTokens,
    OutputTokens,
    CacheReadTokens,
    CacheWriteTokens,
}

/// A number for each [`Counter`], in the order of [`Counter::ALL`].
pub type Counts = [i64; 5];

impl Counter {
    pub const ALL: [Self; 5] = [
        Self::Reports,
        Self::InputTokens,
        Self::OutputTokens,
        Self::CacheReadTokens,
        Self::CacheWriteTokens,
    ];

    /// The name used in metrics and the health view.
    pub fn name(self) -> &'static str {
        match self {
            Self::Reports => "reports",
            Self::InputTokens => "input_tokens",
            Self::OutputTokens => "output_tokens",
            Self::CacheReadTokens => "cache_read_tokens",
            Self::CacheWriteTokens => "cache_write_tokens",
        }
    }

    fn index(self) -> usize {
        self as usize
    }

    /// Token sums by type.
    fn of(token_type: &str) -> Option<Self> {
        match token_type {
            "input" => Some(Self::InputTokens),
            "output" => Some(Self::OutputTokens),
            "input_cache_read" => Some(Self::CacheReadTokens),
            "input_cache_write" => Some(Self::CacheWriteTokens),
            _ => None,
        }
    }
}

/// The `[reconciliation]` settings.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReconciliationSettings {
    /// The Prometheus metrics address of every agentgateway instance, such as
    /// `http://agentgateway:15020/metrics`.
    #[serde(default)]
    pub gateways: Vec<String>,
    /// How often to read the counters and compare, in seconds.
    #[serde(default = "default_interval")]
    pub interval_seconds: u64,
    /// How long a usage report may take to be charged, in seconds; also how long a difference
    /// must last before it raises the alert.
    #[serde(default = "default_settle")]
    pub settle_seconds: u64,
    /// How far back the comparison adds up, in seconds: at least twice `settle_seconds` plus two
    /// intervals, so a loss can raise the alert before it leaves the horizon.
    #[serde(default = "default_horizon")]
    pub horizon_seconds: u64,
    /// The largest disagreement in the number of reports that raises no alert.
    #[serde(default)]
    pub tolerance_reports: u64,
    /// The largest disagreement in each token count that raises no alert.
    #[serde(default)]
    pub tolerance_tokens: u64,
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

/// The settings, checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checked {
    pub gateways: Vec<reqwest::Url>,
    pub interval: Duration,
    pub settle: Duration,
    pub horizon: Duration,
    /// The tolerance of each counter.
    pub tolerances: Counts,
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
                "reconciliation.horizon_seconds must be at least twice \
                 reconciliation.settle_seconds plus twice reconciliation.interval_seconds, so a \
                 loss can raise the alert before it leaves the horizon, and at most \
                 {MAX_HORIZON_SECONDS}"
            )
            .into());
        }
        let limit = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
        let tokens = limit(self.tolerance_tokens);
        Ok(Checked {
            gateways,
            interval: Duration::from_secs(self.interval_seconds),
            settle: Duration::from_secs(self.settle_seconds),
            horizon: Duration::from_secs(self.horizon_seconds),
            tolerances: [
                limit(self.tolerance_reports),
                tokens,
                tokens,
                tokens,
                tokens,
            ],
        })
    }
}

/// Request and token counters by label set.
pub type Reading = BTreeMap<(Counter, String), i64>;

/// Count successful model calls independently of whether the gateway observed any tokens.
fn usage_series(page: &str, groups: &Groups) -> Result<Reading, Error> {
    let mut series = BTreeMap::new();
    for line in page.lines() {
        let (request, rest) = if let Some(rest) = line.strip_prefix("agentgateway_requests_total") {
            (true, rest)
        } else if let Some(rest) = line
            .strip_prefix(TOKEN_USAGE_METRIC)
            .and_then(|s| s.strip_prefix("_sum"))
        {
            (false, rest)
        } else {
            continue;
        };
        let (labels, rest) = if let Some(inside) = rest.strip_prefix('{') {
            match after_labels(inside) {
                Some(rest) => (&inside[..inside.len() - rest.len() - 1], rest),
                None => return Err("a usage series has unreadable labels".into()),
            }
        } else if rest.starts_with([' ', '\t']) {
            ("", rest)
        } else {
            continue;
        };
        let counter = if request {
            // The route label includes the namespace. Model metadata uses GET, while
            // inference, speech, transcription and image generation all use POST.
            if label_value(labels, "method").as_deref() != Some("POST")
                || !label_value(labels, "status").is_some_and(|s| s.starts_with('2'))
                || !label_value(labels, "route").is_some_and(|s| {
                    s.rsplit('/').next().is_some_and(|name| {
                        name.starts_with("group-")
                            || groups.models().iter().any(|(_, group)| group == name)
                    })
                })
            {
                continue;
            }
            Counter::Reports
        } else if let Some(counter) =
            label_value(labels, "gen_ai_token_type").and_then(|kind| Counter::of(&kind))
        {
            counter
        } else {
            continue;
        };
        let value: f64 = rest
            .split_whitespace()
            .next()
            .and_then(|value| value.parse().ok())
            .ok_or("a usage series has no number")?;
        if !value.is_finite() || value < 0.0 || value >= i64::MAX as f64 {
            return Err("a usage series is negative, too large, or not a number".into());
        }
        series.insert((counter, labels.to_owned()), value.round() as i64);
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

/// The value of the label `name` in a label set as written (`a="1",b="2"`), unescaped.
fn label_value(labels: &str, name: &str) -> Option<String> {
    let mut rest = labels;
    loop {
        rest = rest.trim_start_matches([',', ' ']);
        if rest.is_empty() {
            return None;
        }
        let (key, after) = rest.split_once("=\"")?;
        let mut value = String::new();
        let mut end = None;
        let mut characters = after.char_indices();
        while let Some((index, character)) = characters.next() {
            match character {
                '\\' => match characters.next()?.1 {
                    'n' => value.push('\n'),
                    other => value.push(other),
                },
                '"' => {
                    end = Some(index);
                    break;
                }
                other => value.push(other),
            }
        }
        let end = end?;
        if key.trim() == name {
            return Some(value);
        }
        rest = &after[end + 1..];
    }
}

/// How much one gateway's counters grew from `before` to `after`, and whether the gateway
/// restarted in between: a series that went down or disappeared means a new process, whose
/// series all started from zero.
pub fn growth(before: &Reading, after: &Reading) -> (Counts, bool) {
    let restarted = before
        .iter()
        .any(|(key, old)| after.get(key).is_none_or(|new| new < old));
    let totals = |reading: &Reading| {
        let mut totals = [0_i64; 5];
        for ((counter, _), value) in reading {
            let total = &mut totals[counter.index()];
            *total = total.saturating_add(*value);
        }
        totals
    };
    let after_totals = totals(after);
    if restarted {
        return (after_totals, true);
    }
    let before_totals = totals(before);
    let mut grown = [0_i64; 5];
    for counter in Counter::ALL {
        let index = counter.index();
        grown[index] = after_totals[index].saturating_sub(before_totals[index]);
    }
    (grown, false)
}

fn add(sum: &mut Counts, more: &Counts) {
    for (total, value) in sum.iter_mut().zip(more) {
        *total = total.saturating_add(*value);
    }
}

/// One interval between two readings: how much the counters of every gateway grew in it, and
/// whether a gateway restarted in it, which leaves it out of the comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Interval {
    start: SystemTime,
    end: SystemTime,
    growth: Counts,
    restarted: bool,
}

/// What a round compares: the times whose counter growth and charges are compared (each from its
/// start, inclusive, to its end), and how much the counters grew in them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Compared {
    pub ranges: Vec<(SystemTime, SystemTime)>,
    pub counted: Counts,
}

/// The comparison's state between rounds.
#[derive(Debug, Default)]
pub struct Tracker {
    /// The last reading: when, and each gateway's series.
    last: Option<(SystemTime, Vec<Reading>)>,
    /// Intervals within the horizon, oldest first, each starting where the one before ended.
    intervals: VecDeque<Interval>,
    /// Since when a difference has been beyond its tolerance, if one is.
    beyond_since: [Option<SystemTime>; 5],
    /// Whether an alert is raised.
    alert: bool,
}

impl Tracker {
    /// Records a reading of every gateway taken at `at`, and returns whether a gateway restarted
    /// since the last one (the interval is then left out). The first reading only marks the
    /// start.
    pub fn observe(&mut self, at: SystemTime, readings: Vec<Reading>) -> bool {
        let mut restarted = false;
        if let Some((since, before)) = &self.last {
            let mut grown = [0_i64; 5];
            for (index, after) in readings.iter().enumerate() {
                let (growth, again) = match before.get(index) {
                    Some(before) => growth(before, after),
                    None => growth(&BTreeMap::new(), after),
                };
                restarted |= again;
                add(&mut grown, &growth);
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
            add(&mut compared.counted, &interval.growth);
            match compared.ranges.last_mut() {
                Some((_, end)) if *end == interval.start => *end = interval.end,
                _ => compared.ranges.push((interval.start, interval.end)),
            }
        }
        any.then_some(compared)
    }

    /// Whether the alert is raised at `now`, given the differences found then: once one has been
    /// beyond its tolerance for `settle`, until every one is within it again.
    pub fn judge(
        &mut self,
        now: SystemTime,
        differences: &Counts,
        tolerances: &Counts,
        settle: Duration,
    ) -> bool {
        for ((difference, tolerance), since) in differences
            .iter()
            .zip(tolerances)
            .zip(&mut self.beyond_since)
        {
            if difference.saturating_abs() > *tolerance {
                let start = *since.get_or_insert(now);
                if now.duration_since(start).is_ok_and(|held| held >= settle) {
                    self.alert = true;
                }
            } else {
                *since = None;
            }
        }
        if self.beyond_since.iter().all(Option::is_none) {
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

/// The latest comparison, as the health view shows it.
fn state_json(
    settings: &Checked,
    at: SystemTime,
    compared: Option<(&Compared, &Counts)>,
    alert: bool,
    not_compared: u64,
) -> Value {
    let (from, until, counters) = match compared {
        Some((compared, recorded)) => {
            let mut counters = Map::new();
            for counter in Counter::ALL {
                let index = counter.index();
                let difference = compared.counted[index].saturating_sub(recorded[index]);
                counters.insert(
                    counter.name().to_owned(),
                    json!({
                        "counted": compared.counted[index],
                        "recorded": recorded[index],
                        "shortfall": difference.max(0),
                        "excess": difference.saturating_neg().max(0),
                    }),
                );
            }
            (
                compared.ranges.first().map(|(start, _)| time_text(*start)),
                compared.ranges.last().map(|(_, end)| time_text(*end)),
                Value::Object(counters),
            )
        }
        None => (None, None, Value::Null),
    };
    json!({
        "gateways": settings.gateways.len(),
        "last_round_at": time_text(at),
        "compared_from": from,
        "compared_until": until,
        "counters": counters,
        "alert": alert,
        "intervals_not_compared": not_compared,
        "tolerance_reports": settings.tolerances[Counter::Reports.index()],
        "tolerance_tokens": settings.tolerances[Counter::InputTokens.index()],
    })
}

/// Reads the counters and the ledger, and raises or clears the alert.
pub struct Reconciler {
    pool: Pool,
    client: reqwest::Client,
    settings: Checked,
    metrics: Arc<Metrics>,
    health: Arc<Health>,
    tracker: Tracker,
    groups: Arc<ModelGroups>,
    /// Intervals left out since this instance started.
    not_compared: u64,
}

impl Reconciler {
    pub fn new(
        pool: Pool,
        settings: Checked,
        metrics: Arc<Metrics>,
        health: Arc<Health>,
        groups: Arc<ModelGroups>,
    ) -> Result<Self, Error> {
        Ok(Self {
            pool,
            client: reqwest::Client::builder().timeout(SCRAPE_TIMEOUT).build()?,
            settings,
            metrics,
            health,
            tracker: Tracker::default(),
            groups,
            not_compared: 0,
        })
    }

    /// Compares every `interval_seconds` until `stop` resolves.
    pub async fn run(mut self, stop: impl std::future::Future<Output = ()>) {
        let mut ticks = tokio::time::interval(self.settings.interval);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tokio::pin!(stop);
        tracing::info!(
            gateways = self.settings.gateways.len(),
            "comparing the recorded usage counts with agentgateway's request and token counters"
        );
        loop {
            tokio::select! {
                biased;
                () = &mut stop => return,
                _ = ticks.tick() => {}
            }
            self.health.job_started(RECONCILIATION_JOB);
            match self.round().await {
                Ok(()) => self
                    .health
                    .job_succeeded(RECONCILIATION_JOB, SystemTime::now()),
                Err(error) => {
                    self.metrics.reconciliation_failures.inc();
                    let error = crate::db::describe_any(&error);
                    self.health
                        .job_failed(RECONCILIATION_JOB, SystemTime::now(), &error);
                    tracing::warn!(
                        error,
                        "could not compare the recorded usage counts with agentgateway's \
                         counters this time"
                    );
                }
            }
        }
    }

    /// One round: read every gateway (a failure leaves the last reading in place, so the next
    /// interval covers the gap), then compare what has settled.
    async fn round(&mut self) -> Result<(), Error> {
        let (readings, at) = snapshot_then_time(self.read_counters(), self.database_now()).await?;
        if self.tracker.observe(at, readings) {
            self.not_compared += 1;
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
            self.health.set_reconciliation(state_json(
                &self.settings,
                at,
                None,
                self.tracker.alert,
                self.not_compared,
            ));
            return Ok(());
        };
        let recorded = self.recorded_in(&compared.ranges).await?;
        self.report(at, &compared, &recorded);
        Ok(())
    }

    async fn database_now(&self) -> Result<SystemTime, Error> {
        let client = self.pool.get().await?;
        Ok(client.query_one("SELECT now()", &[]).await?.try_get(0)?)
    }

    /// What the ledger recorded within `ranges` (each from its start, inclusive, to its end), by
    /// when each charge was recorded: the charges for successful model calls, and the sum of each
    /// reported token count.
    async fn recorded_in(&self, ranges: &[(SystemTime, SystemTime)]) -> Result<Counts, Error> {
        let starts: Vec<SystemTime> = ranges.iter().map(|(start, _)| *start).collect();
        let ends: Vec<SystemTime> = ranges.iter().map(|(_, end)| *end).collect();
        let client = self.pool.get().await?;
        let row = client
            .query_one(
                "SELECT count(*) FILTER (WHERE c.counts->'parts' ? 'requests'),
                        coalesce(sum(c.reported_input_tokens), 0)::bigint,
                        coalesce(sum(c.reported_output_tokens), 0)::bigint,
                        coalesce(sum(c.reported_cache_read_tokens), 0)::bigint,
                        coalesce(sum(c.reported_cache_write_tokens), 0)::bigint
                 FROM unnest($1::timestamptz[], $2::timestamptz[]) AS r(range_start, range_end)
                 JOIN charges c
                   ON c.charged_at >= r.range_start AND c.charged_at < r.range_end
                 -- The voice relay charges responses directly, outside gateway usage reporting.
                 WHERE strpos(c.request_id, ':') = 0",
                &[&starts, &ends],
            )
            .await?;
        Ok([
            row.try_get(0)?,
            row.try_get(1)?,
            row.try_get(2)?,
            row.try_get(3)?,
            row.try_get(4)?,
        ])
    }

    /// Every gateway's token usage series.
    async fn read_counters(&self) -> Result<Vec<Reading>, Error> {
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
            readings.push(usage_series(&page, &self.groups.current())?);
        }
        Ok(readings)
    }

    /// Publishes the differences and raises or clears the alert.
    fn report(&mut self, now: SystemTime, compared: &Compared, recorded: &Counts) {
        let mut differences = [0_i64; 5];
        for counter in Counter::ALL {
            let index = counter.index();
            let difference = compared.counted[index].saturating_sub(recorded[index]);
            differences[index] = difference;
            let labels = CounterLabels {
                counter: counter.name(),
            };
            self.metrics
                .reconciliation_shortfall
                .get_or_create(&labels)
                .set(difference.max(0));
            self.metrics
                .reconciliation_excess
                .get_or_create(&labels)
                .set(difference.saturating_neg().max(0));
        }
        let was = self.tracker.alert;
        let alert = self.tracker.judge(
            now,
            &differences,
            &self.settings.tolerances,
            self.settings.settle,
        );
        self.metrics.reconciliation_alert.set(i64::from(alert));
        self.health.set_reconciliation(state_json(
            &self.settings,
            now,
            Some((compared, recorded)),
            alert,
            self.not_compared,
        ));
        let named = |sign: i64| -> String {
            Counter::ALL
                .iter()
                .filter(|counter| differences[counter.index()].signum() == sign)
                .map(|counter| {
                    format!(
                        "{} {}",
                        counter.name(),
                        differences[counter.index()].saturating_abs()
                    )
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        match (was, alert) {
            (false, true) => {
                self.metrics.reconciliation_alerts.inc();
                tracing::error!(
                    shortfall = named(1),
                    excess = named(-1),
                    "the recorded usage counts and agentgateway's counters disagree: a shortfall \
                     means usage reports were lost or are late, an excess that usage was recorded \
                     twice"
                );
            }
            (true, false) => {
                tracing::info!("the recorded usage counts and agentgateway's counters agree again")
            }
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

    /// A reading of `reports` requests with `tokens` input tokens in one label set.
    fn reading(labels: &str, reports: i64, tokens: i64) -> Reading {
        BTreeMap::from([
            ((Counter::Reports, labels.to_owned()), reports),
            ((Counter::InputTokens, labels.to_owned()), tokens),
        ])
    }

    #[test]
    fn each_token_series_is_read_by_counter() {
        let page = "\
# HELP agentgateway_gen_ai_client_token_usage Number of tokens used per request.
# TYPE agentgateway_gen_ai_client_token_usage histogram
agentgateway_gen_ai_client_token_usage_sum{gen_ai_token_type=\"input\",gen_ai_request_model=\"a\",route=\"x}\\\"y\"} 1043
agentgateway_gen_ai_client_token_usage_count{gen_ai_token_type=\"input\",gen_ai_request_model=\"a\",route=\"x}\\\"y\"} 3
agentgateway_gen_ai_client_token_usage_bucket{gen_ai_token_type=\"input\",gen_ai_request_model=\"a\",le=\"1\"} 0
agentgateway_gen_ai_client_token_usage_sum{gen_ai_token_type=\"output\",gen_ai_request_model=\"a\"} 2.5e2
agentgateway_gen_ai_client_token_usage_count{gen_ai_token_type=\"output\",gen_ai_request_model=\"a\"} 3
agentgateway_gen_ai_client_token_usage_sum{gen_ai_token_type=\"input_cache_read\"} 300
agentgateway_gen_ai_client_token_usage_sum{gen_ai_token_type=\"input_cache_write\"} 40
agentgateway_gen_ai_client_token_usage_sum{gen_ai_token_type=\"reasoning\"} 9
agentgateway_gen_ai_client_token_usage_sum 5
agentgateway_gen_ai_client_token_usage_other 7
agentgateway_gen_ai_client_cost_usd_total{gen_ai_request_model=\"a\"} 1.5
agentgateway_requests_total{method=\"POST\",status=\"200\",route=\"default/kserve-fraud\"} 4
agentgateway_requests_total{method=\"GET\",status=\"200\",route=\"default/group-a\"} 2
agentgateway_requests_total{method=\"POST\",status=\"403\",route=\"default/group-a\"} 1
agentgateway_requests_total{method=\"POST\",status=\"200\",route=\"default/check-relay\"} 9
# EOF
";
        let route = "gen_ai_token_type=\"input\",gen_ai_request_model=\"a\",route=\"x}\\\"y\"";
        assert_eq!(
            usage_series(
                page,
                &Groups::new([("fraud".into(), "kserve-fraud".into())].into())
            )
            .expect("readable"),
            BTreeMap::from([
                (
                    (
                        Counter::Reports,
                        "method=\"POST\",status=\"200\",route=\"default/kserve-fraud\"".to_owned()
                    ),
                    4
                ),
                ((Counter::InputTokens, route.to_owned()), 1_043),
                (
                    (
                        Counter::OutputTokens,
                        "gen_ai_token_type=\"output\",gen_ai_request_model=\"a\"".to_owned()
                    ),
                    250
                ),
                (
                    (
                        Counter::CacheReadTokens,
                        "gen_ai_token_type=\"input_cache_read\"".to_owned()
                    ),
                    300
                ),
                (
                    (
                        Counter::CacheWriteTokens,
                        "gen_ai_token_type=\"input_cache_write\"".to_owned()
                    ),
                    40
                ),
            ])
        );
        assert!(
            usage_series("", &Groups::default())
                .expect("readable")
                .is_empty()
        );
        for bad in [
            "agentgateway_gen_ai_client_token_usage_sum{gen_ai_token_type=\"input\" 1\n",
            "agentgateway_gen_ai_client_token_usage_sum{gen_ai_token_type=\"input\"} NaN\n",
            "agentgateway_gen_ai_client_token_usage_sum{gen_ai_token_type=\"input\"} -1\n",
            "agentgateway_requests_total{method=\"POST\",status=\"200\",route=\"group-a\"}\n",
        ] {
            assert!(usage_series(bad, &Groups::default()).is_err(), "{bad}");
        }
    }

    #[test]
    fn label_values_are_found_and_unescaped() {
        let labels = "a=\"x,y\",gen_ai_token_type=\"in\\\"put\", b=\"z\"";
        assert_eq!(
            label_value(labels, "gen_ai_token_type").as_deref(),
            Some("in\"put")
        );
        assert_eq!(label_value(labels, "b").as_deref(), Some("z"));
        assert_eq!(label_value(labels, "c"), None);
        assert_eq!(label_value("a=\"unterminated", "a"), None);
    }

    #[test]
    fn growth_counts_a_restarted_process_from_zero() {
        let before = {
            let mut before = reading("a", 10, 100);
            before.extend(reading("b", 5, 50));
            before
        };
        let grown = |after: &Reading| growth(&before, after);
        let mut after = reading("a", 12, 120);
        after.extend(reading("b", 5, 50));
        assert_eq!(grown(&after), ([2, 20, 0, 0, 0], false));
        after.extend(reading("c", 1, 5));
        assert_eq!(grown(&after), ([3, 25, 0, 0, 0], false));
        // A series went down: a new process, counted whole.
        let mut after = reading("a", 1, 10);
        after.extend(reading("b", 6, 60));
        assert_eq!(grown(&after), ([7, 70, 0, 0, 0], true));
        // A new process that has already counted past the old total, but has not yet seen
        // model b again: its series is missing, so the restart is still recognised.
        assert_eq!(grown(&reading("a", 40, 400)), ([40, 400, 0, 0, 0], true));
    }

    /// A simulated deployment: requests are counted by the gateway when they finish and charged
    /// some seconds later, unless their report is lost.
    struct Simulation {
        settle: Duration,
        horizon: Duration,
        tolerances: Counts,
        /// Each request: when it finishes, its input tokens, and when it is charged, if ever.
        requests: Vec<(u64, i64, Option<u64>)>,
        /// Charges no counted request explains, such as one report's usage recorded twice:
        /// (input tokens, charged at).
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
                tolerances: [0, 10, 10, 10, 10],
                requests: Vec::new(),
                extra_charges: Vec::new(),
                restart_at: None,
                tracker: Tracker::default(),
            }
        }

        /// A request of `tokens` finishing each second before `until`, charged `delay` seconds
        /// later. Request `n` finishes at second `n`.
        fn steady(&mut self, until: u64, tokens: i64, delay: u64) {
            for finish in 0..until {
                self.requests.push((finish, tokens, Some(finish + delay)));
            }
        }

        /// The gateway's series at `now`: one label set per token count, of the requests
        /// finished by then (since the restart, if there was one).
        fn reading(&self, now: u64) -> Reading {
            let from = self
                .restart_at
                .filter(|restart| now >= *restart)
                .unwrap_or(0);
            let mut series = Reading::new();
            for (finish, tokens, _) in &self.requests {
                if *finish <= now && *finish >= from {
                    let labels = format!("tokens=\"{tokens}\"");
                    *series
                        .entry((Counter::Reports, labels.clone()))
                        .or_insert(0) += 1;
                    *series.entry((Counter::InputTokens, labels)).or_insert(0) += tokens;
                }
            }
            series
        }

        /// One round at second `now`: the differences, if anything was compared, and the alert.
        fn round(&mut self, now: u64) -> (Option<Counts>, bool) {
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
            let mut recorded = [0_i64; 5];
            for tokens in self
                .requests
                .iter()
                .filter(|(_, _, charged)| charged.is_some_and(within))
                .map(|(_, tokens, _)| *tokens)
                .chain(
                    self.extra_charges
                        .iter()
                        .filter(|(_, charged)| within(*charged))
                        .map(|(tokens, _)| *tokens),
                )
            {
                recorded[0] += 1;
                recorded[1] += tokens;
            }
            let mut differences = [0_i64; 5];
            for index in 0..5 {
                differences[index] = compared.counted[index] - recorded[index];
            }
            let alert = self
                .tracker
                .judge(at(now), &differences, &self.tolerances, self.settle);
            (Some(differences), alert)
        }

        /// Rounds every `step` seconds from `from` to `until`.
        fn run(&mut self, from: u64, until: u64, step: u64) -> Vec<(u64, Option<Counts>, bool)> {
            (from..=until)
                .step_by(usize::try_from(step).expect("small"))
                .map(|now| {
                    let (differences, alert) = self.round(now);
                    (now, differences, alert)
                })
                .collect()
        }
    }

    #[test]
    fn steady_traffic_straddling_readings_raises_nothing_with_a_tolerance() {
        let mut simulation = Simulation::new(20, 300);
        simulation.tolerances = [2, 6, 6, 6, 6];
        // A request of 3 tokens finishes every second and is charged 2 seconds later, so at
        // every reading (every 5 seconds) two reports are on their way.
        simulation.steady(800, 3, 2);
        for (now, differences, alert) in simulation.run(10, 700, 5) {
            assert!(!alert, "second {now}: {differences:?}");
            assert!(
                differences.is_none_or(
                    |differences| differences[0].abs() <= 2 && differences[1].abs() <= 6
                ),
                "second {now}: {differences:?}"
            );
        }
    }

    #[test]
    fn lost_reports_amid_steady_traffic_add_up_and_alert() {
        let mut simulation = Simulation::new(20, 600);
        // Tolerances above the reports on their way at any moment.
        simulation.tolerances = [3, 10, 10, 10, 10];
        simulation.steady(500, 3, 2);
        // Four reports of 3 tokens lost, far apart: each alone is within the tolerances, and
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
        let (_, differences, alert) = rounds.last().expect("rounds");
        assert_eq!(
            *differences,
            Some([4, 12, 0, 0, 0]),
            "the losses stay counted"
        );
        assert!(alert);
    }

    #[test]
    fn a_single_lost_report_raises_a_shortfall_at_no_tolerance() {
        let mut simulation = Simulation::new(10, 600);
        simulation.tolerances = [0; 5];
        // Requests finish and are charged within the same interval, so nothing straddles.
        for finish in (2..300).step_by(10) {
            simulation.requests.push((finish, 7, Some(finish + 1)));
        }
        simulation.requests[5].2 = None;
        let rounds = simulation.run(0, 250, 10);
        let (_, differences, alert) = rounds.last().expect("rounds");
        assert_eq!(*differences, Some([1, 7, 0, 0, 0]));
        assert!(alert);
        assert!(
            rounds
                .iter()
                .take_while(|(now, _, _)| *now < 50)
                .all(|(_, _, alert)| !alert),
            "nothing before the loss"
        );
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
        let (_, differences, alert) = rounds.last().expect("rounds");
        assert_eq!(*differences, Some([0; 5]));
        assert!(!alert, "older than the horizon");
    }

    #[test]
    fn duplicates_charged_once_raise_nothing_and_usage_recorded_twice_is_an_excess() {
        // A report delivered twice is charged once, so the ledger is just as without it.
        let mut simulation = Simulation::new(10, 600);
        simulation.tolerances = [1, 10, 10, 10, 10];
        simulation.steady(300, 3, 1);
        for (now, differences, alert) in simulation.run(10, 250, 5) {
            assert!(!alert, "second {now}: {differences:?}");
        }
        // One report's usage recorded a second time: a charge of 30 tokens the gateway never
        // counted.
        let mut simulation = Simulation::new(10, 600);
        simulation.tolerances = [1, 10, 10, 10, 10];
        simulation.steady(300, 30, 1);
        simulation.extra_charges.push((30, 102));
        let rounds = simulation.run(10, 250, 5);
        let (_, differences, alert) = rounds.last().expect("rounds");
        assert_eq!(*differences, Some([-1, -30, 0, 0, 0]));
        assert!(alert);
    }

    #[test]
    fn an_interval_with_a_restart_is_left_out_on_both_sides() {
        let mut simulation = Simulation::new(20, 600);
        simulation.tolerances = [2, 6, 6, 6, 6];
        simulation.steady(300, 3, 2);
        // The gateway restarts at 148, after the reading at 145: what it counted from 146 to
        // 147, and a burst of 200 requests just before the restart, are lost from its counter
        // but charged. Compared, that would be an excess of over 200 reports.
        for _ in 0..200 {
            simulation.requests.push((147, 3, Some(149)));
        }
        simulation.restart_at = Some(148);
        let rounds = simulation.run(10, 300, 5);
        for (now, differences, alert) in &rounds {
            assert!(!alert, "second {now}: {differences:?}");
            assert!(
                differences.is_none_or(|differences| differences[0].abs() <= 2),
                "second {now}: {differences:?}"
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
        simulation.tolerances = [0, 2, 2, 2, 2];
        let rounds = simulation.run(10, 5 * hour, 60);
        assert!(
            rounds
                .iter()
                .any(|(now, differences, _)| *now < 3 * hour && differences.is_some()),
            "a result within three hours"
        );
        let (_, differences, alert) = rounds.last().expect("rounds");
        assert_eq!(*differences, Some([1, 3, 0, 0, 0]));
        assert!(alert);
    }

    /// At the shortest horizon the settings accept, a single loss still raises the alert before
    /// it leaves the horizon.
    #[test]
    fn at_the_shortest_horizon_a_loss_still_alerts() {
        let (interval, settle) = (15, 60);
        let horizon = 2 * settle + 2 * interval;
        let mut simulation = Simulation::new(settle, horizon);
        simulation.tolerances = [0, 10, 10, 10, 10];
        simulation.steady(600, 30, 1);
        simulation.requests[200].2 = None;
        let rounds = simulation.run(10, 600, interval);
        assert!(
            rounds.iter().any(|(_, _, alert)| *alert),
            "the loss raised the alert"
        );
        // With a horizon of one settling time plus two intervals, the same loss leaves the
        // horizon before it has lasted the settling time.
        let mut short = Simulation::new(settle, settle + 2 * interval);
        short.tolerances = [0, 10, 10, 10, 10];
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
        tracker.observe(at(0), vec![Reading::new()]);
        // A request finishes at 99.5 (before the snapshot at 100, so it is counted) and is
        // charged at 100.2, after the snapshot but before the boundary time at 100.5.
        tracker.observe(
            at(100) + Duration::from_millis(500),
            vec![reading("", 1, 7)],
        );
        tracker.observe(at(200), vec![reading("", 1, 7)]);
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
        assert_eq!(compared.counted[1] - charged, 0);
        let first = (at(0), at(100) + Duration::from_millis(500));
        assert!(charged_at >= first.0 && charged_at < first.1);
    }

    #[test]
    fn intervals_are_dropped_by_their_end() {
        let mut tracker = Tracker::default();
        tracker.observe(at(0), vec![Reading::new()]);
        // One long interval, from 0 to 100, then short ones.
        tracker.observe(at(100), vec![reading("", 1, 5)]);
        tracker.observe(at(105), vec![reading("", 2, 6)]);
        // At 160 with a horizon of 70 the long interval started before the horizon but ended
        // within it, so it is still compared.
        let compared = tracker
            .compared(at(160), Duration::from_secs(10), Duration::from_secs(70))
            .expect("compared");
        assert_eq!(compared.counted, [2, 6, 0, 0, 0]);
        assert_eq!(compared.ranges, vec![(at(0), at(105))]);
        // Later it has ended before the horizon and is dropped.
        let compared = tracker
            .compared(at(171), Duration::from_secs(10), Duration::from_secs(70))
            .expect("compared");
        assert_eq!(compared.counted, [1, 1, 0, 0, 0]);
        assert_eq!(compared.ranges, vec![(at(100), at(105))]);
    }

    #[test]
    fn the_state_shown_names_each_counter_and_the_compared_time() {
        let settings = ReconciliationSettings {
            gateways: vec!["http://a:1/".to_owned()],
            interval_seconds: 1,
            settle_seconds: 1,
            horizon_seconds: 60,
            tolerance_reports: 0,
            tolerance_tokens: 5,
        }
        .checked()
        .expect("valid");
        let compared = Compared {
            ranges: vec![(at(0), at(10)), (at(20), at(30))],
            counted: [3, 30, 9, 0, 1],
        };
        let state = state_json(
            &settings,
            at(40),
            Some((&compared, &[4, 25, 9, 0, 0])),
            true,
            2,
        );
        assert_eq!(state["compared_from"], time_text(at(0)));
        assert_eq!(state["compared_until"], time_text(at(30)));
        assert_eq!(
            state["counters"]["reports"],
            json!({"counted": 3, "recorded": 4, "shortfall": 0, "excess": 1})
        );
        assert_eq!(
            state["counters"]["input_tokens"],
            json!({"counted": 30, "recorded": 25, "shortfall": 5, "excess": 0})
        );
        assert_eq!(state["alert"], true);
        assert_eq!(state["intervals_not_compared"], 2);
        assert_eq!(state["tolerance_tokens"], 5);
        let empty = state_json(&settings, at(40), None, false, 0);
        assert_eq!(empty["counters"], Value::Null);
        assert_eq!(empty["compared_from"], Value::Null);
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
        assert_eq!(checked.tolerances, [0; 5]);
        let tolerant =
            settings("gateways = [\"http://a:1/\"]\ntolerance_reports = 2\ntolerance_tokens = 500")
                .expect("valid");
        assert_eq!(tolerant.tolerances, [2, 500, 500, 500, 500]);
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
                "gateways = [\"http://a:1/\"]\ntolerance_reports = -1",
                "tolerance_reports",
            ),
            // The dollar tolerance is gone with the dollar comparison.
            (
                "gateways = [\"http://a:1/\"]\ntolerance = \"0.01\"",
                "tolerance",
            ),
        ] {
            let error = settings(text).expect_err(text);
            assert!(error.contains(expected), "{text}: {error}");
            assert!(!error.contains("secret"), "{error}");
        }
    }
}
