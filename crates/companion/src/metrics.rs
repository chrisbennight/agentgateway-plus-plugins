//! Prometheus metrics, served at `GET /metrics`.
//!
//! Labels carry only fixed words (the check point, the outcome, the stage), never a value taken
//! from a request, so the number of series stays fixed. The one exception is spending: the
//! spending and token counters are labelled with the user, team, organization, and model each
//! charge was recorded under, as the audit log names them (a verified identity and a configured
//! model), so they have one series for each combination that has spent money. The MCP server
//! metrics and the count of tool definitions to review are labelled with the server names in
//! agentgateway's configuration. The count of unpriced usage is labelled with the usage kind and
//! the reason, both fixed words.

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use prometheus_client::encoding::{EncodeLabelSet, EncodeLabelValue, LabelValueEncoder};
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::Histogram;
use prometheus_client::registry::Registry;

use crate::ledger::{ChargedRequest, Owners};
use crate::money::NANOS_PER_DOLLAR;

/// Which check: before a route is chosen, before a server attempt, or the MCP hook.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum Point {
    Gateway,
    Server,
    /// A decision of the MCP hook: a request, or a tool list.
    Mcp,
}

/// How a check ended.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum CheckOutcome {
    /// Allowed.
    Allowed,
    /// Refused by a decision: no sign-in, an unknown model, a policy, or a used-up budget.
    Refused,
    /// Refused because something failed: a stage returned an error, or the audit record could not
    /// be written.
    Failed,
}

/// The pipeline stages, for counting their failures.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum Stage {
    /// Reading the check request itself, before any stage.
    Request,
    Identity,
    Policy,
    Budget,
    Audit,
}

/// How a tool definition recorded for review differs from the one recorded before it.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum Change {
    /// The tool was not recorded before.
    New,
    Wording,
    Behaviour,
}

/// What happened to a cost report record.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum ReportOutcome {
    Charged,
    /// Already charged, by an earlier export or earlier in the same one.
    Duplicate,
    /// Its request id matches no gateway allow, so it cannot be charged to anyone.
    Unmatched,
    /// No request id: a request refused before the gateway check handed one out.
    WithoutId,
    /// Nothing to charge: no usage, as for a failed call or a KServe model's metadata.
    WithoutUsage,
    /// A request id that the gateway check could not have handed out, or a usage count that is
    /// present but not a non-negative number.
    Rejected,
}

/// Writes label values in lowercase snake case, as Prometheus labels usually are.
macro_rules! label_values {
    ($($kind:ty { $($variant:ident => $text:literal),+ $(,)? })+) => {$(
        impl $kind {
            pub fn name(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
        }
        impl EncodeLabelValue for $kind {
            fn encode(&self, encoder: &mut LabelValueEncoder) -> Result<(), std::fmt::Error> {
                EncodeLabelValue::encode(&self.name(), encoder)
            }
        }
    )+};
}

label_values! {
    Point { Gateway => "gateway", Server => "server", Mcp => "mcp" }
    CheckOutcome { Allowed => "allowed", Refused => "refused", Failed => "failed" }
    Stage {
        Request => "request",
        Identity => "identity",
        Policy => "policy",
        Budget => "budget",
        Audit => "audit",
    }
    Change { New => "new", Wording => "wording", Behaviour => "behaviour" }
    ReportOutcome {
        Charged => "charged",
        Duplicate => "duplicate",
        Unmatched => "unmatched",
        WithoutId => "without_id",
        WithoutUsage => "without_usage",
        Rejected => "rejected",
    }
    AuditOutcome { Written => "written", Failed => "failed" }
    TokenKind { Input => "input", Output => "output" }
    McpListOutcome { Listed => "listed", Missing => "missing" }
}

/// Whose spending, on which model. A value that is not known (an API key has no user) is empty.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct SpendLabels {
    pub user: String,
    pub team: String,
    pub organization: String,
    pub model: String,
}

/// Input or output tokens.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum TokenKind {
    Input,
    Output,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct TokenLabels {
    pub user: String,
    pub team: String,
    pub organization: String,
    pub model: String,
    pub kind: TokenKind,
}

/// A count the reconciliation compares: `reports`, `input_tokens`, `output_tokens`,
/// `cache_read_tokens` or `cache_write_tokens`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct CounterLabels {
    pub counter: &'static str,
}

/// A trusted price source, by the name the settings give it.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct SourceLabels {
    pub source: String,
}

/// An MCP server, by its name in agentgateway's configuration.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct McpServerLabels {
    pub server: String,
}

/// Whether a tool list had tools of the server.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum McpListOutcome {
    Listed,
    Missing,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct McpListLabels {
    pub server: String,
    pub outcome: McpListOutcome,
}

/// A usage kind that could not be priced, and why.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct UnpricedLabels {
    pub usage_kind: &'static str,
    pub reason: &'static str,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct CheckLabels {
    pub point: Point,
    pub outcome: CheckOutcome,
}

/// An MCP server, by the name agentgateway's configuration gives it, and what changed.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct ToolChangeLabels {
    pub server: String,
    pub change: Change,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct PointLabels {
    pub point: Point,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct StageLabels {
    pub stage: Stage,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct ReportLabels {
    pub outcome: ReportOutcome,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct AuditLabels {
    pub outcome: AuditOutcome,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum AuditOutcome {
    Written,
    Failed,
}

/// Every metric the service exports.
pub struct Metrics {
    registry: Registry,
    pub checks: Family<CheckLabels, Counter>,
    pub check_seconds: Family<PointLabels, Histogram>,
    pub stage_errors: Family<StageLabels, Counter>,
    pub tool_changes: Family<ToolChangeLabels, Counter>,
    pub audit_records: Family<AuditLabels, Counter>,
    pub audit_statements: Counter,
    pub audit_batch_seconds: Histogram,
    pub cost_records: Family<ReportLabels, Counter>,
    pub cost_exports_failed: Counter,
    pub spend_dollars: Family<SpendLabels, Counter<f64, AtomicU64>>,
    pub charged_requests: Family<SpendLabels, Counter>,
    pub tokens: Family<TokenLabels, Counter>,
    pub ready: Gauge,
    pub unpriced_usage: Family<UnpricedLabels, Counter>,
    pub reconciliation_shortfall: Family<CounterLabels, Gauge>,
    pub reconciliation_excess: Family<CounterLabels, Gauge>,
    pub reconciliation_alert: Gauge,
    pub reconciliation_alerts: Counter,
    pub reconciliation_failures: Counter,
    pub reconciliation_skipped: Counter,
    pub price_source_last_success: Family<SourceLabels, Gauge>,
    pub mcp_server_lists: Family<McpListLabels, Counter>,
    pub mcp_server_last_listed: Family<McpServerLabels, Gauge>,
    pub mcp_server_last_missing: Family<McpServerLabels, Gauge>,
    /// How the last tool list went for each server, to notice changes.
    mcp_server_state: Mutex<HashMap<String, McpListOutcome>>,
}

/// Bucket bounds for check and batch durations, in seconds: from half a millisecond up to the
/// gateway's 2 second check timeout.
const DURATION_BUCKETS: [f64; 15] = [
    0.000_5, 0.001, 0.002, 0.003, 0.005, 0.007_5, 0.01, 0.015, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0,
    2.0,
];

fn duration_histogram() -> Histogram {
    Histogram::new(DURATION_BUCKETS)
}

impl Default for Metrics {
    fn default() -> Self {
        let mut registry = Registry::with_prefix("companion");
        let checks = Family::<CheckLabels, Counter>::default();
        // From 0, so that an alert on its increase sees the first failure.
        let _ = checks.get_or_create(&CheckLabels {
            point: Point::Mcp,
            outcome: CheckOutcome::Failed,
        });
        registry.register(
            "checks",
            "Checks answered, by check point and outcome",
            checks.clone(),
        );
        let check_seconds =
            Family::<PointLabels, Histogram>::new_with_constructor(duration_histogram as fn() -> _);
        registry.register(
            "check_duration_seconds",
            "Time from receiving a check to answering it",
            check_seconds.clone(),
        );
        let stage_errors = Family::<StageLabels, Counter>::default();
        registry.register(
            "stage_errors",
            "Checks refused because a pipeline stage failed, by stage",
            stage_errors.clone(),
        );
        let tool_changes = Family::<ToolChangeLabels, Counter>::default();
        registry.register(
            "mcp_tool_changes",
            "New and changed MCP tool definitions recorded for review, by server and what changed",
            tool_changes.clone(),
        );
        let audit_records = Family::<AuditLabels, Counter>::default();
        registry.register(
            "audit_records",
            "Audit records written or refused by Postgres",
            audit_records.clone(),
        );
        let audit_statements = Counter::default();
        registry.register(
            "audit_insert_statements",
            "Insert statements sent for audit batches, including those that split a refused batch",
            audit_statements.clone(),
        );
        let audit_batch_seconds = duration_histogram();
        registry.register(
            "audit_batch_duration_seconds",
            "Time to write one audit batch, including any splitting",
            audit_batch_seconds.clone(),
        );
        let cost_records = Family::<ReportLabels, Counter>::default();
        registry.register(
            "cost_report_records",
            "Cost report records received, by what happened to them",
            cost_records.clone(),
        );
        let cost_exports_failed = Counter::default();
        registry.register(
            "cost_report_exports_failed",
            "Cost report exports answered with UNAVAILABLE so the sender retries them",
            cost_exports_failed.clone(),
        );
        let spend_dollars = Family::<SpendLabels, Counter<f64, AtomicU64>>::default();
        registry.register(
            "spend_dollars",
            "Dollars charged to budgets, by user, team, organization, and model",
            spend_dollars.clone(),
        );
        let charged_requests = Family::<SpendLabels, Counter>::default();
        registry.register(
            "charged_requests",
            "Requests charged, by user, team, organization, and model",
            charged_requests.clone(),
        );
        let tokens = Family::<TokenLabels, Counter>::default();
        registry.register(
            "tokens",
            "Input and output tokens of charged requests, by user, team, organization, and model",
            tokens.clone(),
        );
        let ready = Gauge::default();
        registry.register(
            "ready",
            "1 once migrations are applied and the service takes checks",
            ready.clone(),
        );
        let unpriced_usage = Family::<UnpricedLabels, Counter>::default();
        registry.register(
            "unpriced_usage",
            "Usage of charged requests that could not be priced and is never charged, by usage \
             kind and reason (no_route, no_price, no_rate, inconsistent_counts)",
            unpriced_usage.clone(),
        );
        let reconciliation_shortfall = Family::<CounterLabels, Gauge>::default();
        registry.register(
            "reconciliation_shortfall",
            "How much agentgateway's request and token counters counted that the companion has \
             not recorded, over the compared part of the horizon, by counter: reports lost or late",
            reconciliation_shortfall.clone(),
        );
        let reconciliation_excess = Family::<CounterLabels, Gauge>::default();
        registry.register(
            "reconciliation_excess",
            "How much the companion recorded beyond what agentgateway's request and token \
             counters counted, over the compared part of the horizon, by counter: reports counted \
             twice",
            reconciliation_excess.clone(),
        );
        let reconciliation_alert = Gauge::default();
        registry.register(
            "reconciliation_alert",
            "1 once the recorded counts and agentgateway's counters have disagreed by more than \
             the tolerance for the settling time, until they agree again",
            reconciliation_alert.clone(),
        );
        let reconciliation_alerts = Counter::default();
        registry.register(
            "reconciliation_alerts",
            "Times the recorded counts and agentgateway's counters began to disagree by more than \
             the tolerance",
            reconciliation_alerts.clone(),
        );
        let reconciliation_failures = Counter::default();
        registry.register(
            "reconciliation_failures",
            "Comparisons skipped because agentgateway's metrics or the ledger could not be read",
            reconciliation_failures.clone(),
        );
        let reconciliation_skipped = Counter::default();
        registry.register(
            "reconciliation_intervals_not_compared",
            "Intervals left out of the comparison because an agentgateway instance restarted in \
             them",
            reconciliation_skipped.clone(),
        );
        let price_source_last_success = Family::<SourceLabels, Gauge>::default();
        registry.register(
            "price_source_last_success_timestamp",
            "When each trusted price source last read its list and applied it, in seconds since \
             1970, as the database records it for every instance",
            price_source_last_success.clone(),
        );
        let mcp_server_lists = Family::<McpListLabels, Counter>::default();
        registry.register(
            "mcp_server_lists",
            "Tool lists from agentgateway, by MCP server and whether the server's tools were in \
             the list or missing",
            mcp_server_lists.clone(),
        );
        let mcp_server_last_listed = Family::<McpServerLabels, Gauge>::default();
        registry.register(
            "mcp_server_last_listed_timestamp",
            "When a tool list last had tools of each MCP server, in seconds since 1970, or 0 if \
             none has since this instance started",
            mcp_server_last_listed.clone(),
        );
        let mcp_server_last_missing = Family::<McpServerLabels, Gauge>::default();
        registry.register(
            "mcp_server_last_missing_timestamp",
            "When a tool list last lacked the tools of each MCP server, in seconds since 1970, or \
             0 if none has since this instance started",
            mcp_server_last_missing.clone(),
        );
        Self {
            registry,
            checks,
            check_seconds,
            stage_errors,
            tool_changes,
            audit_records,
            audit_statements,
            audit_batch_seconds,
            cost_records,
            cost_exports_failed,
            spend_dollars,
            charged_requests,
            tokens,
            ready,
            unpriced_usage,
            reconciliation_shortfall,
            reconciliation_excess,
            reconciliation_alert,
            reconciliation_alerts,
            reconciliation_failures,
            reconciliation_skipped,
            price_source_last_success,
            mcp_server_lists,
            mcp_server_last_listed,
            mcp_server_last_missing,
            mcp_server_state: Mutex::default(),
        }
    }
}

impl Metrics {
    /// The metrics in the Prometheus text format.
    pub fn encode(&self) -> Result<String, std::fmt::Error> {
        let mut text = String::new();
        prometheus_client::encoding::text::encode(&mut text, &self.registry)?;
        Ok(text)
    }

    pub fn count_check(&self, point: Point, outcome: CheckOutcome, seconds: f64) {
        self.checks
            .get_or_create(&CheckLabels { point, outcome })
            .inc();
        self.check_seconds
            .get_or_create(&PointLabels { point })
            .observe(seconds);
    }

    /// Records whether a tool list had tools of `server`. Returns whether this differs from the
    /// list before. A server is taken to be there until a list lacks it.
    pub fn count_mcp_list(&self, server: &str, outcome: McpListOutcome, now: SystemTime) -> bool {
        // Both counts exist from the first list on, so that a server's first miss after that
        // shows as an increase.
        for counted in [McpListOutcome::Listed, McpListOutcome::Missing] {
            self.mcp_server_lists
                .get_or_create(&McpListLabels {
                    server: server.to_owned(),
                    outcome: counted,
                })
                .inc_by(u64::from(counted == outcome));
        }
        let labels = McpServerLabels {
            server: server.to_owned(),
        };
        let seconds = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let seconds = i64::try_from(seconds).unwrap_or(i64::MAX);
        for (last, about) in [
            (&self.mcp_server_last_listed, McpListOutcome::Listed),
            (&self.mcp_server_last_missing, McpListOutcome::Missing),
        ] {
            // Creating the series on its own shows 0 for what has not happened yet.
            let last = last.get_or_create(&labels);
            if about == outcome {
                last.set(seconds);
            }
        }
        self.mcp_server_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(server.to_owned(), outcome)
            .unwrap_or(McpListOutcome::Listed)
            != outcome
    }

    pub fn count_stage_error(&self, stage: Stage) {
        self.stage_errors
            .get_or_create(&StageLabels { stage })
            .inc();
    }

    pub fn count_tool_change(&self, server: &str, change: Change) {
        self.tool_changes
            .get_or_create(&ToolChangeLabels {
                server: server.to_owned(),
                change,
            })
            .inc();
    }

    pub fn count_reports(&self, outcome: ReportOutcome, count: u64) {
        if count > 0 {
            self.cost_records
                .get_or_create(&ReportLabels { outcome })
                .inc_by(count);
        }
    }

    /// Counts one request charged now: its cost, and its tokens when the report gave them.
    pub fn count_spending(&self, request: &ChargedRequest) {
        let text = |value: &Option<String>| value.clone().unwrap_or_default();
        let labels = SpendLabels {
            user: text(&request.owners.user),
            team: text(&request.owners.team),
            organization: text(&request.owners.org),
            model: text(&request.model),
        };
        self.spend_dollars
            .get_or_create(&labels)
            .inc_by(request.cost_nanos as f64 / NANOS_PER_DOLLAR as f64);
        self.charged_requests.get_or_create(&labels).inc();
        self.count_tokens(
            &request.owners,
            &request.model,
            request.input_tokens,
            request.output_tokens,
        );
    }

    /// Counts one part of a charged request that could not be priced.
    pub fn count_unpriced(&self, usage_kind: &'static str, reason: crate::pricing::Reason) {
        self.unpriced_usage
            .get_or_create(&UnpricedLabels {
                usage_kind,
                reason: reason.name(),
            })
            .inc();
    }

    /// Counts a charged request's tokens, those the report gives.
    fn count_tokens(
        &self,
        owners: &Owners,
        model: &Option<String>,
        input: Option<i64>,
        output: Option<i64>,
    ) {
        let text = |value: &Option<String>| value.clone().unwrap_or_default();
        for (kind, count) in [(TokenKind::Input, input), (TokenKind::Output, output)] {
            if let Some(count) = count.and_then(|count| u64::try_from(count).ok()) {
                self.tokens
                    .get_or_create(&TokenLabels {
                        user: text(&owners.user),
                        team: text(&owners.team),
                        organization: text(&owners.org),
                        model: text(model),
                        kind,
                    })
                    .inc_by(count);
            }
        }
    }

    pub fn count_audit(&self, outcome: AuditOutcome, count: u64) {
        if count > 0 {
            self.audit_records
                .get_or_create(&AuditLabels { outcome })
                .inc_by(count);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_are_written_in_the_text_format_with_fixed_labels() {
        let metrics = Metrics::default();
        metrics.count_check(Point::Server, CheckOutcome::Refused, 0.002);
        metrics.count_stage_error(Stage::Budget);
        metrics.count_reports(ReportOutcome::Charged, 3);
        metrics.count_unpriced("images", crate::pricing::Reason::NoRate);
        let text = metrics.encode().expect("encodes");
        assert!(
            text.contains("companion_checks_total{point=\"server\",outcome=\"refused\"} 1"),
            "{text}"
        );
        assert!(
            text.contains("companion_stage_errors_total{stage=\"budget\"} 1"),
            "{text}"
        );
        assert!(
            text.contains("companion_cost_report_records_total{outcome=\"charged\"} 3"),
            "{text}"
        );
        assert!(
            text.contains("companion_check_duration_seconds_bucket"),
            "{text}"
        );
        assert!(text.contains("companion_ready 0"), "{text}");
        assert!(
            text.contains(
                "companion_unpriced_usage_total{usage_kind=\"images\",reason=\"no_rate\"} 1"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_server_missing_from_tool_lists_keeps_the_time_it_was_last_listed() {
        let metrics = Metrics::default();
        let at = |seconds| UNIX_EPOCH + std::time::Duration::from_secs(seconds);
        assert!(!metrics.count_mcp_list("docs", McpListOutcome::Listed, at(100)));
        assert!(
            metrics
                .encode()
                .expect("encodes")
                .contains("{server=\"docs\",outcome=\"missing\"} 0")
        );
        assert!(metrics.count_mcp_list("docs", McpListOutcome::Missing, at(200)));
        assert!(!metrics.count_mcp_list("docs", McpListOutcome::Missing, at(300)));
        assert!(metrics.count_mcp_list("never", McpListOutcome::Missing, at(300)));
        let text = metrics.encode().expect("encodes");
        for line in [
            "companion_mcp_server_lists_total{server=\"docs\",outcome=\"listed\"} 1",
            "companion_mcp_server_lists_total{server=\"docs\",outcome=\"missing\"} 2",
            "companion_mcp_server_last_listed_timestamp{server=\"docs\"} 100",
            "companion_mcp_server_last_listed_timestamp{server=\"never\"} 0",
            "companion_mcp_server_last_missing_timestamp{server=\"docs\"} 300",
            "companion_mcp_server_last_missing_timestamp{server=\"never\"} 300",
        ] {
            assert!(text.contains(line), "{line} is not in {text}");
        }
        assert!(metrics.count_mcp_list("docs", McpListOutcome::Listed, at(400)));
    }

    #[test]
    fn spending_is_counted_by_owner_and_model() {
        let metrics = Metrics::default();
        let request = ChargedRequest {
            request_id: "a".repeat(32),
            server_label: "a-primary".to_owned(),
            unpriced: Vec::new(),
            owners: Owners {
                user: None,
                team: Some("blue".to_owned()),
                org: Some("acme".to_owned()),
            },
            model: Some("general-chat".to_owned()),
            cost_nanos: 1_500_000_000,
            input_tokens: Some(11),
            output_tokens: None,
        };
        metrics.count_spending(&request);
        metrics.count_spending(&request);
        let text = metrics.encode().expect("encodes");
        let labels = "user=\"\",team=\"blue\",organization=\"acme\",model=\"general-chat\"";
        for line in [
            format!("companion_spend_dollars_total{{{labels}}} 3.0"),
            format!("companion_charged_requests_total{{{labels}}} 2"),
            format!("companion_tokens_total{{{labels},kind=\"input\"}} 22"),
        ] {
            assert!(text.contains(&line), "{line} missing from\n{text}");
        }
        assert!(!text.contains("kind=\"output\""), "{text}");
    }
}
