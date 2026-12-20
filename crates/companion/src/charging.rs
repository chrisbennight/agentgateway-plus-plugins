//! The cost report receiver: an OpenTelemetry (OTLP) log receiver over gRPC for agentgateway's
//! access log records, delivered through an OpenTelemetry Collector with a disk-backed queue.
//!
//! agentgateway's model catalog is the only source of prices, and the service charges exactly the
//! cost agentgateway reports. Each record of a finished request carries its cost
//! (`agw.ai.usage.cost.total`, as text) and the request id the gateway check handed out
//! (`agw_plus.request_id`). The receiver charges a whole export in one transaction and answers
//! only after it commits. If charging fails it answers `UNAVAILABLE`, which the collector retries,
//! and never a code the collector treats as permanent, which would drop the export. Duplicates are
//! harmless, because each request is charged once. Exports compressed with gzip, the collector's
//! default, are accepted.
//!
//! A record is handled by what it reports:
//!
//! - **A cost above zero** is charged.
//! - **Usage but no cost, or a cost of zero:** input or output tokens, or seconds of audio, above
//!   zero. agentgateway had no price for the model (a zero cost is not a price), so nothing can
//!   be charged; the model is refused from then on (see [`crate::unpriced`]), and the tokens are
//!   still counted in the metrics. If the refusal cannot be saved, the export is answered
//!   `UNAVAILABLE` so the collector retries.
//! - **No usage and no cost, or a cost of zero:** a call agentgateway reports no usage for, such
//!   as a failed call, a model list, or a KServe call (which agentgateway passes through without
//!   reading). It is not charged and refuses nothing. Pricing calls agentgateway cannot price is
//!   left to later work.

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
use crate::unpriced::{Unpriced, UnpricedReport};

/// The attribute holding a request's cost in dollars, as text.
pub const COST_ATTRIBUTE: &str = "agw.ai.usage.cost.total";

/// The attribute the access log copies the request id into.
pub const REQUEST_ID_ATTRIBUTE: &str = "agw_plus.request_id";

/// The attributes holding a request's input and output token counts, as numbers.
pub const INPUT_TOKENS_ATTRIBUTE: &str = "gen_ai.usage.input_tokens";
pub const OUTPUT_TOKENS_ATTRIBUTE: &str = "gen_ai.usage.output_tokens";

/// The attribute holding the seconds of audio a transcription used, as a number or text.
pub const AUDIO_SECONDS_ATTRIBUTE: &str = "gen_ai.usage.audio_seconds";

/// The attributes holding the request's path, without its query, as text, and the HTTP status
/// answered to the caller, as a number. agentgateway's exported access log uses OpenTelemetry's
/// names for them.
pub const PATH_ATTRIBUTE: &str = "url.path";
pub const STATUS_ATTRIBUTE: &str = "http.response.status_code";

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
    pub unpriced: Arc<Unpriced>,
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
            self.uncharged(&parsed.unpriced, &parsed.too_small).await?;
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
                self.uncharged(&parsed.unpriced, &parsed.too_small).await?;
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
    /// Handles the reports that show usage but no cost (or a cost of zero), for requests a server
    /// check allowed: agentgateway had no price for their models, which are recorded as unpriced
    /// and refused from then on (see [`Unpriced::record`]); and their tokens are counted under the
    /// caller and model their gateway allow recorded.
    ///
    /// This runs only once the export's charges are committed. If the callers cannot be found or
    /// the models cannot be recorded, the export is answered `UNAVAILABLE` and sent again; its
    /// charges are then duplicates, and its tokens are counted only once the recording succeeds.
    /// Nothing marks such a report as seen, so a report delivered twice counts its tokens twice.
    ///
    /// `too_small` are reports at a cost too small to charge: their tokens are counted, and they
    /// refuse nothing.
    async fn uncharged(&self, unpriced: &[Report], too_small: &[Report]) -> Result<(), Status> {
        if unpriced.is_empty() && too_small.is_empty() {
            return Ok(());
        }
        // Each report, and whether it shows its model has no price.
        let reports: Vec<(&Report, bool)> = unpriced
            .iter()
            .map(|report| (report, true))
            .chain(too_small.iter().map(|report| (report, false)))
            .collect();
        let ids: Vec<&str> = reports
            .iter()
            .map(|(report, _)| report.request_id.as_str())
            .collect();
        let mut callers = ledger::callers_of(&self.pool, &ids)
            .await
            .map_err(|error| self.retry(reports.len(), "find the callers of", &error))?;
        // A committed charge supersedes a report without a cost, including on export retries.
        callers.retain(|_, caller| !caller.charged);
        let matched: Vec<_> = reports
            .iter()
            .filter_map(|(report, refuses)| {
                Some((*report, *refuses, callers.get(report.request_id.as_str())?))
            })
            .collect();
        let refusing: Vec<UnpricedReport> = matched
            .iter()
            .filter(|(_, refuses, _)| *refuses)
            .filter_map(|(report, _, caller)| {
                Some(UnpricedReport {
                    model: caller.model.clone()?,
                    request_id: report.request_id.clone(),
                    audit_id: caller.audit_id,
                })
            })
            .collect();
        self.unpriced
            .record(&self.pool, &refusing, &self.metrics)
            .await
            .map_err(|error| self.retry(reports.len(), "record the models of", &error))?;
        for (report, _, caller) in matched {
            self.metrics.count_tokens(
                &caller.owners,
                &caller.model,
                report.input_tokens,
                report.output_tokens,
            );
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
    /// The records with a cost above zero, to charge.
    pub reports: Vec<Report>,
    pub received: u64,
    /// Records without a request id, for example requests refused at the gateway check.
    pub without_id: u64,
    /// Records with a request id but no cost to charge: those with usage but no cost (also in
    /// `unpriced`), and those with neither usage nor a cost above zero.
    pub without_cost: u64,
    /// The records with usage but no cost, or a cost of zero: their models have no price.
    pub unpriced: Vec<Report>,
    /// The records with usage at a cost above zero too small to charge (below a nano-dollar):
    /// priced, so they refuse nothing, but their tokens still count in the metrics.
    pub too_small: Vec<Report>,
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
        // Whether the reported cost is above zero before rounding: a cost below a nano-dollar
        // rounds to nothing in the ledger, yet shows the model has a price.
        let mut priced = false;
        let cost = match cost_attribute(&record.attributes) {
            Cost::Text(text) => {
                priced = text.trim().parse::<f64>().is_ok_and(|cost| cost > 0.0);
                parse_dollars(text).map(Some)
            }
            Cost::Number(text) => {
                priced = text.parse::<f64>().is_ok_and(|cost| cost > 0.0);
                parse_dollars(&text).map(Some)
            }
            // A cost that is there but cannot be read is a malformed report, not a model
            // without a price: it is refused and counted, and marks no model as unpriced.
            Cost::Unreadable => {
                parsed.rejected += 1;
                continue;
            }
            Cost::Missing => Ok(None),
        };
        let report = Report {
            request_id: request_id.to_owned(),
            cost_nanos: 0,
            input_tokens,
            output_tokens,
        };
        match cost {
            Ok(Some(cost_nanos)) if cost_nanos > 0 => parsed.reports.push(Report {
                cost_nanos,
                ..report
            }),
            // No cost, or a cost of zero: a zero cost is not a price. A cost too small to charge
            // is a price, so it refuses nothing.
            Ok(_) => {
                parsed.without_cost += 1;
                let used = input_tokens.is_some_and(|count| count > 0)
                    || output_tokens.is_some_and(|count| count > 0)
                    || audio_used(&record.attributes);
                if used && priced {
                    parsed.too_small.push(report);
                } else if used {
                    parsed.unpriced.push(report);
                }
            }
            Err(_) => parsed.rejected += 1,
        }
    }
    parsed
}

/// True if the record reports more than zero seconds of audio.
fn audio_used(attributes: &[KeyValue]) -> bool {
    let seconds = match numeric_attribute(attributes, AUDIO_SECONDS_ATTRIBUTE) {
        Cost::Text(text) => text.parse::<f64>().ok(),
        Cost::Number(text) => text.parse::<f64>().ok(),
        Cost::Missing | Cost::Unreadable => None,
    };
    seconds.is_some_and(|seconds| seconds > 0.0)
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
    numeric_attribute(attributes, COST_ATTRIBUTE)
}

fn numeric_attribute<'a>(attributes: &'a [KeyValue], key: &str) -> Cost<'a> {
    let Some(attribute) = attributes.iter().find(|attribute| attribute.key == key) else {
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

/// Builds the access log record agentgateway exports for a request passed through to a KServe
/// server: no cost or token counts, with the request's path and the status answered.
pub fn passthrough_record(request_id: &str, path: &str, status: i64) -> LogRecord {
    let mut record = record(Some(request_id), None);
    record.attributes.push(KeyValue {
        key: PATH_ATTRIBUTE.to_owned(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(path.to_owned())),
        }),
        ..Default::default()
    });
    record.attributes.push(KeyValue {
        key: STATUS_ATTRIBUTE.to_owned(),
        value: Some(AnyValue {
            value: Some(any_value::Value::IntValue(status)),
        }),
        ..Default::default()
    });
    record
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

    fn attribute(key: &str, value: any_value::Value) -> KeyValue {
        KeyValue {
            key: key.to_owned(),
            value: Some(AnyValue { value: Some(value) }),
            ..Default::default()
        }
    }

    /// A record with `cost` and the given usage attributes.
    fn used(id: &str, cost: Option<&str>, usage: &[(&str, any_value::Value)]) -> LogRecord {
        let mut record = record(Some(id), cost);
        for (key, value) in usage {
            record.attributes.push(attribute(key, value.clone()));
        }
        record
    }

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
                unpriced: Vec::new(),
                too_small: Vec::new(),
            }
        );
    }

    /// Every API is charged the cost agentgateway reports, whatever its path or status: the
    /// service has no prices of its own.
    #[test]
    fn a_reported_cost_is_charged_whatever_the_api() {
        let mut records = Vec::new();
        for (id, path) in [
            (A, "/v1/audio/transcriptions"),
            (B, "/v1/images/generations"),
            (C, "/v1/audio/speech"),
        ] {
            let mut record = passthrough_record(id, path, 200);
            record
                .attributes
                .extend(super::record(None, Some("0.25")).attributes);
            records.push(record);
        }
        let parsed = parse_records(records);
        assert_eq!(
            parsed
                .reports
                .iter()
                .map(|report| (report.request_id.as_str(), report.cost_nanos))
                .collect::<Vec<_>>(),
            [(A, 250_000_000), (B, 250_000_000), (C, 250_000_000)]
        );
        assert!(parsed.unpriced.is_empty());
    }

    /// A cost of zero is not a price. With usage above zero it means agentgateway's catalog has
    /// no rate for what was used, exactly like a missing cost; without usage nothing was used, so
    /// nothing is charged and no model is refused.
    #[test]
    fn a_zero_cost_with_usage_is_no_price_and_without_usage_is_nothing() {
        let transcription = |id: &str, cost: Option<&str>, seconds: any_value::Value| {
            let mut record = passthrough_record(id, "/v1/audio/transcriptions", 200);
            record
                .attributes
                .extend(super::record(None, cost).attributes);
            record
                .attributes
                .push(attribute(AUDIO_SECONDS_ATTRIBUTE, seconds));
            record
        };
        let tokens = |count: i64| {
            [
                (INPUT_TOKENS_ATTRIBUTE, any_value::Value::IntValue(count)),
                (OUTPUT_TOKENS_ATTRIBUTE, any_value::Value::IntValue(count)),
            ]
        };
        let parsed = parse_records([
            used(A, Some("0"), &tokens(5)),
            used(B, None, &tokens(5)),
            transcription(C, Some("0.000"), any_value::Value::DoubleValue(12.5)),
        ]);
        assert!(parsed.reports.is_empty(), "{parsed:?}");
        assert_eq!(
            parsed
                .unpriced
                .iter()
                .map(|report| report.request_id.as_str())
                .collect::<Vec<_>>(),
            [A, B, C]
        );
        assert_eq!(parsed.unpriced[0].input_tokens, Some(5));
        assert_eq!(parsed.without_cost, 3);

        // No usage: a failed or empty call, or one agentgateway passes through without reading.
        let parsed = parse_records([
            used(A, Some("0"), &tokens(0)),
            record(Some(B), Some("0")),
            transcription(C, Some("0"), any_value::Value::StringValue("0".to_owned())),
            passthrough_record(C, "/v2/models/model-k/infer", 200),
            transcription(C, None, any_value::Value::IntValue(0)),
        ]);
        assert!(
            parsed.reports.is_empty() && parsed.unpriced.is_empty(),
            "{parsed:?}"
        );
        assert_eq!(parsed.without_cost, 5);
    }

    /// A cost above zero but below a nano-dollar rounds to nothing in the ledger, yet it is a
    /// price: it is not charged and refuses nothing.
    #[test]
    fn a_cost_too_small_to_charge_is_still_a_price() {
        let tokens = [(INPUT_TOKENS_ATTRIBUTE, any_value::Value::IntValue(4))];
        let mut as_number = used(B, None, &tokens);
        as_number.attributes.push(attribute(
            COST_ATTRIBUTE,
            any_value::Value::DoubleValue(0.000_000_000_4),
        ));
        let parsed = parse_records([used(A, Some("0.0000000004"), &tokens), as_number]);
        assert!(parsed.reports.is_empty(), "{parsed:?}");
        assert!(parsed.unpriced.is_empty(), "{parsed:?}");
        assert_eq!(parsed.without_cost, 2);
        // Their tokens still count in the metrics.
        assert_eq!(parsed.too_small.len(), 2);
        assert_eq!(parsed.too_small[0].input_tokens, Some(4));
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
        let counted = used(
            A,
            Some("0.001"),
            &[
                (INPUT_TOKENS_ATTRIBUTE, any_value::Value::IntValue(11)),
                (OUTPUT_TOKENS_ATTRIBUTE, any_value::Value::IntValue(7)),
            ],
        );
        let odd = used(
            B,
            Some("0.001"),
            &[
                (INPUT_TOKENS_ATTRIBUTE, any_value::Value::IntValue(-1)),
                (
                    OUTPUT_TOKENS_ATTRIBUTE,
                    any_value::Value::StringValue("7".to_owned()),
                ),
            ],
        );
        // No cost: not charged, but its tokens are kept for the metrics.
        let unpriced = used(
            C,
            None,
            &[(INPUT_TOKENS_ATTRIBUTE, any_value::Value::IntValue(5))],
        );
        let parsed = parse_records([counted, odd, unpriced, record(Some(C), None)]);
        assert_eq!(parsed.without_cost, 2);
        assert_eq!(
            parsed.unpriced,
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
            let mut record = used(
                id,
                None,
                &[(INPUT_TOKENS_ATTRIBUTE, any_value::Value::IntValue(11))],
            );
            record.attributes.push(attribute(COST_ATTRIBUTE, value));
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
            parsed.unpriced.is_empty(),
            "a malformed cost does not make the model look unpriced"
        );
    }
}
