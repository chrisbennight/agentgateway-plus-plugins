//! The cost report receiver: an OpenTelemetry (OTLP) log receiver over gRPC for agentgateway's
//! access log records, delivered through an OpenTelemetry Collector with a disk-backed queue.
//!
//! Each record of a finished request carries its cost (`agw.ai.usage.cost.total`, as text) and
//! the request id the gateway check handed out (`agw_plus.request_id`). The receiver charges a
//! whole export in one transaction and answers only after it commits. If charging fails it
//! answers `UNAVAILABLE`, which the collector retries, and never a code the collector treats as
//! permanent, which would drop the export. Duplicates are harmless, because each request is
//! charged once. Exports compressed with gzip, the collector's default, are accepted.
//!
//! A record with token counts but no cost is for a model agentgateway has no price for. Its model
//! is recorded as unpriced, and refused from then on (see [`crate::prices`]); if that record
//! cannot be written, the export is answered `UNAVAILABLE` too, so it is sent again.

use std::sync::Arc;

use deadpool_postgres::Pool;
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_server::{
    LogsService, LogsServiceServer,
};
use opentelemetry_proto::tonic::collector::logs::v1::{
    ExportLogsServiceRequest, ExportLogsServiceResponse,
};
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
use opentelemetry_proto::tonic::logs::v1::LogRecord;
use tonic::codec::CompressionEncoding;
use tonic::{Request, Response, Status};

use crate::is_request_id;
use crate::ledger::{self, Report};
use crate::metrics::{Metrics, ReportOutcome};
use crate::money::parse_dollars;
use crate::period::Zone;
use crate::prices::{Prices, UnpricedReport};

/// The attribute holding a request's cost in dollars, as text.
pub const COST_ATTRIBUTE: &str = "agw.ai.usage.cost.total";

/// The attribute the access log copies the request id into.
pub const REQUEST_ID_ATTRIBUTE: &str = "agw_plus.request_id";

/// The attributes holding a request's input and output token counts, as numbers.
pub const INPUT_TOKENS_ATTRIBUTE: &str = "gen_ai.usage.input_tokens";
pub const OUTPUT_TOKENS_ATTRIBUTE: &str = "gen_ai.usage.output_tokens";

/// Charges slower than this are logged, to explain delays in charging.
const SLOW_CHARGE: std::time::Duration = std::time::Duration::from_millis(500);

/// The receiver. Its pool is its own, separate from the checks' pool, so neither can take all
/// the connections the other needs.
#[derive(Clone)]
pub struct Receiver {
    pub pool: Pool,
    pub metrics: Arc<Metrics>,
    /// The time zone budget periods follow.
    pub zone: Zone,
    /// Where models found without a price are recorded.
    pub prices: Arc<Prices>,
}

impl Receiver {
    /// The service, ready to add to a tonic server, accepting gzip.
    pub fn into_server(self) -> LogsServiceServer<Self> {
        LogsServiceServer::new(self).accept_compressed(CompressionEncoding::Gzip)
    }
}

#[tonic::async_trait]
impl LogsService for Receiver {
    async fn export(
        &self,
        request: Request<ExportLogsServiceRequest>,
    ) -> Result<Response<ExportLogsServiceResponse>, Status> {
        let records = request
            .into_inner()
            .resource_logs
            .into_iter()
            .flat_map(|resource| resource.scope_logs)
            .flat_map(|scope| scope.log_records);
        let parsed = parse_records(records);
        self.metrics
            .count_reports(ReportOutcome::WithoutId, parsed.without_id);
        self.metrics
            .count_reports(ReportOutcome::WithoutCost, parsed.without_cost);
        self.metrics
            .count_reports(ReportOutcome::Rejected, parsed.rejected);
        if parsed.rejected > 0 {
            tracing::warn!(
                records = parsed.rejected,
                "refused cost report records whose request id or cost cannot be read; they are \
                 not charged and mark no model as unpriced"
            );
        }
        if parsed.reports.is_empty() {
            self.uncharged(&parsed.tokens_only).await?;
            return Ok(Response::new(ExportLogsServiceResponse::default()));
        }
        let started = std::time::Instant::now();
        match ledger::charge(&self.pool, &parsed.reports, &self.zone).await {
            Ok(outcome) => {
                if started.elapsed() > SLOW_CHARGE {
                    tracing::warn!(
                        reports = parsed.reports.len(),
                        took = ?started.elapsed(),
                        "slow charge"
                    );
                }
                self.metrics
                    .count_reports(ReportOutcome::Charged, outcome.charged);
                self.metrics
                    .count_reports(ReportOutcome::Duplicate, outcome.duplicates);
                self.metrics
                    .count_reports(ReportOutcome::Unmatched, outcome.unmatched);
                for request in &outcome.requests {
                    self.metrics.count_spending(request);
                }
                self.uncharged(&parsed.tokens_only).await?;
                Ok(Response::new(ExportLogsServiceResponse::default()))
            }
            Err(error) => {
                self.metrics.cost_exports_failed.inc();
                tracing::warn!(
                    reports = parsed.reports.len(),
                    error = %crate::db::describe_any(&error),
                    "could not charge; asking the sender to retry"
                );
                Err(Status::unavailable(
                    "charging failed; send the export again",
                ))
            }
        }
    }
}

impl Receiver {
    /// Handles the reports that carry token counts but no cost, for requests a server check
    /// allowed: agentgateway had no price for their models, which are recorded as unpriced and
    /// refused from then on if the request was checked under the price list now in force (see
    /// [`Prices::record_unpriced`]); and their tokens are counted under the caller and model their
    /// gateway allow recorded.
    ///
    /// This runs only once the export's charges are committed. If the callers cannot be found or
    /// the models cannot be recorded, the export is answered `UNAVAILABLE` and sent again; its
    /// charges are then duplicates, and its tokens are counted only once the recording succeeds.
    /// Nothing marks a report without a cost as seen, so a report delivered twice counts its
    /// tokens twice.
    async fn uncharged(&self, reports: &[Report]) -> Result<(), Status> {
        if reports.is_empty() {
            return Ok(());
        }
        let ids: Vec<&str> = reports
            .iter()
            .map(|report| report.request_id.as_str())
            .collect();
        let callers = ledger::callers_of(&self.pool, &ids)
            .await
            .map_err(|error| self.retry(reports.len(), "find the callers of", &error))?;
        let unpriced: Vec<UnpricedReport> = reports
            .iter()
            .filter_map(|report| {
                let caller = callers.get(report.request_id.as_str())?;
                Some(UnpricedReport {
                    model: caller.model.clone()?,
                    request_id: report.request_id.clone(),
                    price_version: caller.price_version.clone(),
                })
            })
            .collect();
        self.prices
            .record_unpriced(&self.pool, &unpriced, &self.metrics)
            .await
            .map_err(|error| self.retry(reports.len(), "record the models of", &error))?;
        for report in reports {
            if let Some(caller) = callers.get(report.request_id.as_str()) {
                self.metrics.count_tokens(
                    &caller.owners,
                    &caller.model,
                    report.input_tokens,
                    report.output_tokens,
                );
            }
        }
        Ok(())
    }

    /// Logs a failure to handle reports without a cost, and asks the sender to retry.
    fn retry(&self, reports: usize, what: &str, error: &crate::Error) -> Status {
        self.metrics.cost_exports_failed.inc();
        tracing::warn!(
            reports,
            error = %crate::db::describe_any(error),
            "could not {what} reports without a cost; asking the sender to retry"
        );
        Status::unavailable("recording reports without a cost failed; send the export again")
    }
}

/// The reports of one export, and counts of the records that cannot be charged.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    pub reports: Vec<Report>,
    pub received: u64,
    /// Records without a request id, for example requests refused at the gateway check.
    pub without_id: u64,
    /// Records with a request id but no cost: a model without a price, a KServe call (priced
    /// from our own price list instead), a model list or KServe server-level request (which
    /// reaches no model), or a request that failed before the model answered.
    pub without_cost: u64,
    /// The records without a cost that carry token counts, for the token metrics only.
    pub tokens_only: Vec<Report>,
    /// Records refused: the request id is not one the gateway check could have handed out, or
    /// the cost is present but not a non-negative decimal (as text or a number) or is above the
    /// per-request ceiling. The rest of the export is still charged.
    pub rejected: u64,
}

pub fn parse_records(records: impl IntoIterator<Item = LogRecord>) -> Parsed {
    let mut parsed = Parsed::default();
    for record in records {
        parsed.received += 1;
        let Some(request_id) =
            string_attribute(&record.attributes, REQUEST_ID_ATTRIBUTE).filter(|id| !id.is_empty())
        else {
            parsed.without_id += 1;
            continue;
        };
        if !is_request_id(request_id) {
            parsed.rejected += 1;
            continue;
        }
        let input_tokens = count_attribute(&record.attributes, INPUT_TOKENS_ATTRIBUTE);
        let output_tokens = count_attribute(&record.attributes, OUTPUT_TOKENS_ATTRIBUTE);
        let cost = match cost_attribute(&record.attributes) {
            Cost::Text(text) => parse_dollars(text),
            Cost::Number(text) => parse_dollars(&text),
            // A cost that is there but cannot be read is a malformed report, not a model
            // without a price: it is refused and counted, and marks no model as unpriced.
            Cost::Unreadable => {
                parsed.rejected += 1;
                continue;
            }
            Cost::Missing => {
                parsed.without_cost += 1;
                // Not charged, but its tokens still count in the metrics: a model without a
                // price is reported with its token counts and no cost.
                if input_tokens.is_some() || output_tokens.is_some() {
                    parsed.tokens_only.push(Report {
                        request_id: request_id.to_owned(),
                        cost_nanos: 0,
                        input_tokens,
                        output_tokens,
                    });
                }
                continue;
            }
        };
        match cost {
            Ok(cost_nanos) => parsed.reports.push(Report {
                request_id: request_id.to_owned(),
                cost_nanos,
                input_tokens,
                output_tokens,
            }),
            Err(_) => parsed.rejected += 1,
        }
    }
    parsed
}

/// A record's cost attribute, as agentgateway may write it.
enum Cost<'a> {
    Missing,
    /// Text, such as `"0.025"`, as agentgateway 1.8.1 writes it.
    Text(&'a str),
    /// A number, written out as plain decimal text.
    Number(String),
    /// Present, but not text or a number.
    Unreadable,
}

fn cost_attribute(attributes: &[KeyValue]) -> Cost<'_> {
    let Some(attribute) = attributes
        .iter()
        .find(|attribute| attribute.key == COST_ATTRIBUTE)
    else {
        return Cost::Missing;
    };
    match attribute
        .value
        .as_ref()
        .and_then(|value| value.value.as_ref())
    {
        Some(any_value::Value::StringValue(text)) => Cost::Text(text),
        Some(any_value::Value::IntValue(whole)) => Cost::Number(whole.to_string()),
        // Rust writes a finite f64 in plain decimal without an exponent; a negative, infinite,
        // or not-a-number value is then refused as not a non-negative decimal.
        Some(any_value::Value::DoubleValue(value)) => Cost::Number(value.to_string()),
        _ => Cost::Unreadable,
    }
}

fn string_attribute<'a>(attributes: &'a [KeyValue], key: &str) -> Option<&'a str> {
    let value = attributes
        .iter()
        .find(|attribute| attribute.key == key)?
        .value
        .as_ref()?
        .value
        .as_ref()?;
    match value {
        any_value::Value::StringValue(text) => Some(text),
        _ => None,
    }
}

/// A token count: a non-negative whole number. Anything else is left out of the metrics rather
/// than guessed at; it does not affect the charge.
fn count_attribute(attributes: &[KeyValue], key: &str) -> Option<i64> {
    let value = attributes
        .iter()
        .find(|attribute| attribute.key == key)?
        .value
        .as_ref()?
        .value
        .as_ref()?;
    match value {
        any_value::Value::IntValue(count) if *count >= 0 => Some(*count),
        _ => None,
    }
}

/// Builds an access log record as agentgateway exports it, for tests and measurements.
pub fn record(request_id: Option<&str>, cost: Option<&str>) -> LogRecord {
    let text = |key: &str, value: &str| KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(value.to_owned())),
        }),
        ..Default::default()
    };
    let mut attributes = Vec::new();
    if let Some(id) = request_id {
        attributes.push(text(REQUEST_ID_ATTRIBUTE, id));
    }
    if let Some(cost) = cost {
        attributes.push(text(COST_ATTRIBUTE, cost));
    }
    LogRecord {
        attributes,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const C: &str = "cccccccccccccccccccccccccccccccc";

    #[test]
    fn reads_the_request_id_and_cost_and_counts_what_cannot_be_charged() {
        let parsed = parse_records([
            record(Some(A), Some("0.001")),
            record(None, Some("0.001")),
            record(Some(""), Some("0.001")),
            record(Some(B), None),
            record(Some(C), Some("-1")),
            record(Some(A), Some("0.001")),
        ]);
        assert_eq!(
            parsed,
            Parsed {
                reports: vec![
                    Report {
                        request_id: A.to_owned(),
                        cost_nanos: 1_000_000,
                        ..Report::default()
                    },
                    Report {
                        request_id: A.to_owned(),
                        cost_nanos: 1_000_000,
                        ..Report::default()
                    },
                ],
                received: 6,
                without_id: 2,
                without_cost: 1,
                rejected: 1,
                tokens_only: Vec::new(),
            }
        );
    }

    #[test]
    fn bad_records_are_refused_one_by_one_and_the_rest_are_charged() {
        let parsed = parse_records([
            record(Some("aaaaaaaaaaaaaaaa\0aaaaaaaaaaaaaaa"), Some("0.001")),
            record(Some("not-an-id"), Some("0.001")),
            record(Some(B), Some("10000.01")),
            record(Some(A), Some("0.002")),
        ]);
        assert_eq!(parsed.rejected, 3);
        assert_eq!(
            parsed.reports,
            vec![Report {
                request_id: A.to_owned(),
                cost_nanos: 2_000_000,
                ..Report::default()
            }]
        );
    }

    #[test]
    fn token_counts_are_read_when_they_are_whole_numbers() {
        let count = |key: &str, value: any_value::Value| KeyValue {
            key: key.to_owned(),
            value: Some(AnyValue { value: Some(value) }),
            ..Default::default()
        };
        let mut counted = record(Some(A), Some("0.001"));
        counted.attributes.push(count(
            INPUT_TOKENS_ATTRIBUTE,
            any_value::Value::IntValue(11),
        ));
        counted.attributes.push(count(
            OUTPUT_TOKENS_ATTRIBUTE,
            any_value::Value::IntValue(7),
        ));
        let mut odd = record(Some(B), Some("0.001"));
        odd.attributes.push(count(
            INPUT_TOKENS_ATTRIBUTE,
            any_value::Value::IntValue(-1),
        ));
        odd.attributes.push(count(
            OUTPUT_TOKENS_ATTRIBUTE,
            any_value::Value::StringValue("7".to_owned()),
        ));
        // No cost: not charged, but its tokens are kept for the metrics.
        let mut unpriced = record(Some(C), None);
        unpriced
            .attributes
            .push(count(INPUT_TOKENS_ATTRIBUTE, any_value::Value::IntValue(5)));
        let parsed = parse_records([counted, odd, unpriced, record(Some(C), None)]);
        assert_eq!(parsed.without_cost, 2);
        assert_eq!(
            parsed.tokens_only,
            vec![Report {
                request_id: C.to_owned(),
                cost_nanos: 0,
                input_tokens: Some(5),
                output_tokens: None,
            }]
        );
        assert_eq!(parsed.reports[0].input_tokens, Some(11));
        assert_eq!(parsed.reports[0].output_tokens, Some(7));
        assert_eq!(parsed.reports[1].input_tokens, None);
        assert_eq!(parsed.reports[1].output_tokens, None);
        assert_eq!(parsed.reports[1].cost_nanos, 1_000_000, "still charged");
    }

    #[test]
    fn a_cost_written_as_a_number_is_charged_and_an_unreadable_one_refused() {
        let with_cost = |id: &str, value: any_value::Value| {
            let mut record = record(Some(id), None);
            record.attributes.push(KeyValue {
                key: COST_ATTRIBUTE.to_owned(),
                value: Some(AnyValue { value: Some(value) }),
                ..Default::default()
            });
            record.attributes.push(KeyValue {
                key: INPUT_TOKENS_ATTRIBUTE.to_owned(),
                value: Some(AnyValue {
                    value: Some(any_value::Value::IntValue(11)),
                }),
                ..Default::default()
            });
            record
        };
        let parsed = parse_records([
            with_cost(A, any_value::Value::DoubleValue(0.001)),
            with_cost(B, any_value::Value::IntValue(2)),
            with_cost(C, any_value::Value::BoolValue(true)),
            with_cost(C, any_value::Value::DoubleValue(-1.0)),
            with_cost(C, any_value::Value::DoubleValue(f64::NAN)),
        ]);
        assert_eq!(
            parsed
                .reports
                .iter()
                .map(|report| (report.request_id.as_str(), report.cost_nanos))
                .collect::<Vec<_>>(),
            [(A, 1_000_000), (B, 2_000_000_000)]
        );
        assert_eq!(parsed.rejected, 3);
        assert_eq!(parsed.without_cost, 0);
        assert!(
            parsed.tokens_only.is_empty(),
            "a malformed cost does not make the model look unpriced"
        );
    }
}
