//! The usage report receiver: an OpenTelemetry (OTLP) log receiver over gRPC for agentgateway's
//! access log records, delivered through an OpenTelemetry Collector with a disk-backed queue.
//!
//! Each record of a finished request carries the request id the gateway check handed out
//! (`agw_plus.request_id`) and the usage counts agentgateway read from the answer: input, cache
//! read, cache write, audio and output tokens, reasoning tokens, seconds of audio, and, as fields
//! the access log adds, image input tokens and the service tier. The companion service prices
//! these counts itself (see [`crate::pricing`] and [`crate::ledger::charge`]); agentgateway's own
//! cost figure is not read.
//!
//! The receiver charges a whole export in one transaction and answers only after it commits. If
//! charging fails it answers `UNAVAILABLE`, which the collector retries, and never a code the
//! collector treats as permanent, which would drop the export. Duplicates are harmless, because
//! each request is charged once. Exports compressed with gzip, the collector's default, are
//! accepted.
//!
//! Usage that cannot be priced (no provider route, no price, no rate, or counts that contradict
//! each other) is recorded as unpriced usage with the charge, logged as a warning and counted in
//! `companion_unpriced_usage_total`. It never refuses a request and is never charged later.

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
use crate::ledger::{self, Report, Usage};
use crate::metrics::{Metrics, ReportOutcome};
use crate::period::Zone;
use crate::prices::PriceCatalog;
use crate::pricing::quantity_text;

/// The attribute the access log copies the request id into.
pub const REQUEST_ID_ATTRIBUTE: &str = "agw_plus.request_id";

/// The token counts agentgateway reports, as whole numbers. Input tokens include cache reads and
/// writes, audio and images; output tokens include reasoning and audio.
pub const INPUT_TOKENS_ATTRIBUTE: &str = "gen_ai.usage.input_tokens";
pub const CACHE_READ_ATTRIBUTE: &str = "gen_ai.usage.cache_read.input_tokens";
pub const CACHE_WRITE_ATTRIBUTE: &str = "gen_ai.usage.cache_creation.input_tokens";
pub const INPUT_AUDIO_ATTRIBUTE: &str = "gen_ai.usage.input_audio_tokens";
pub const OUTPUT_TOKENS_ATTRIBUTE: &str = "gen_ai.usage.output_tokens";
pub const REASONING_ATTRIBUTE: &str = "gen_ai.usage.reasoning_tokens";
pub const OUTPUT_AUDIO_ATTRIBUTE: &str = "gen_ai.usage.output_audio_tokens";

/// The image input tokens, a field the access log adds (`llm.inputImageTokens`).
pub const INPUT_IMAGE_ATTRIBUTE: &str = "agw_plus.llm.input_image_tokens";

/// The service tier the provider served the request at, a field the access log adds
/// (`llm.serviceTier`); agentgateway fills it for its `openAI` and `anthropic` provider types.
pub const SERVICE_TIER_ATTRIBUTE: &str = "agw_plus.llm.service_tier";

/// The seconds of audio a transcription used, as a number.
pub const AUDIO_SECONDS_ATTRIBUTE: &str = "gen_ai.usage.audio_seconds";

/// The model that actually answered, such as a dated name, recorded with the charge.
pub const RESPONSE_MODEL_ATTRIBUTE: &str = "gen_ai.response.model";

/// The request's path, without its query, as text, and the HTTP status answered to the caller,
/// as a number. agentgateway's exported access log uses OpenTelemetry's names for them.
pub const PATH_ATTRIBUTE: &str = "url.path";
pub const STATUS_ATTRIBUTE: &str = "http.response.status_code";

/// The longest service tier or served model name kept; a longer one is left out.
const MAX_TEXT_BYTES: usize = 256;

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
    /// The prices charges are computed at.
    pub prices: Arc<PriceCatalog>,
    /// Where how late reports arrive is recorded for the system health view, if anywhere.
    pub health: Option<Arc<crate::health::Health>>,
}

impl Receiver {
    /// The service, ready to add to a tonic server, accepting gzip.
    pub fn into_server(self) -> LogsServiceServer<Self> {
        LogsServiceServer::new(self).accept_compressed(CompressionEncoding::Gzip)
    }
}

/// Record spending and every unpriced part once the ledger commits, for either report path.
pub(crate) fn observe_charges(metrics: &Metrics, requests: &[ledger::ChargedRequest]) {
    for request in requests {
        metrics.count_spending(request);
        for part in &request.unpriced {
            metrics.count_unpriced(part.kind, part.reason);
            tracing::warn!(
                request_id = %request.request_id,
                model = request.model.as_deref().unwrap_or_default(),
                server_label = %request.server_label,
                usage_kind = part.kind,
                quantity = %quantity_text(part.quantity),
                reason = part.reason.name(),
                "usage could not be priced; it is recorded as unpriced and not charged"
            );
        }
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
            .count_reports(ReportOutcome::Rejected, parsed.rejected);
        if parsed.rejected > 0 {
            tracing::warn!(
                records = parsed.rejected,
                "refused usage report records whose request id or usage counts cannot be read; \
                 they are not charged"
            );
        }
        if parsed.reports.is_empty() {
            return Ok(Response::new(ExportLogsServiceResponse::default()));
        }
        let started = std::time::Instant::now();
        match ledger::charge(&self.pool, &self.prices, &parsed.reports, &self.zone).await {
            Ok(outcome) => {
                if let Some(health) = &self.health
                    && !outcome.requests.is_empty()
                {
                    let oldest = outcome
                        .requests
                        .iter()
                        .filter_map(|request| {
                            parsed.written.get(&request.request_id).copied().flatten()
                        })
                        .min();
                    health.export_charged(std::time::SystemTime::now(), oldest);
                }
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
                self.metrics
                    .count_reports(ReportOutcome::WithoutUsage, outcome.without_usage);
                observe_charges(&self.metrics, &outcome.requests);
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

/// The reports of one export, and counts of the records that cannot be charged.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    /// The records with a request id, to charge.
    pub reports: Vec<Report>,
    pub received: u64,
    /// Records without a request id, for example requests refused at the gateway check.
    pub without_id: u64,
    /// Records refused: the request id is not one the gateway check could have handed out, or a
    /// usage count is present but not a non-negative number. The rest of the export is still
    /// charged.
    pub rejected: u64,
    /// When the gateway wrote the first report for each request.
    written: std::collections::HashMap<String, Option<std::time::SystemTime>>,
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
        match usage(&record.attributes) {
            Some(usage) => {
                // The time the record was written, else when the exporter saw it; zero when
                // neither is given.
                let nanos = match record.time_unix_nano {
                    0 => record.observed_time_unix_nano,
                    nanos => nanos,
                };
                let written = (nanos > 0)
                    .then(|| std::time::UNIX_EPOCH + std::time::Duration::from_nanos(nanos));
                parsed
                    .written
                    .entry(request_id.to_owned())
                    .or_insert(written);
                parsed.reports.push(Report {
                    request_id: request_id.to_owned(),
                    usage,
                });
            }
            // A count that is there but cannot be read is a malformed report: guessing at it
            // could charge the wrong amount, so the record is refused and counted.
            None => parsed.rejected += 1,
        }
    }
    parsed
}

/// The usage a record reports; `None` when a count is present but cannot be read.
fn usage(attributes: &[KeyValue]) -> Option<Usage> {
    let count = |key| count_attribute(attributes, key);
    let text = |key| {
        string_attribute(attributes, key)
            .filter(|text| {
                !text.is_empty() && text.len() <= MAX_TEXT_BYTES && !text.contains(char::is_control)
            })
            .map(str::to_owned)
    };
    Some(Usage {
        input_tokens: count(INPUT_TOKENS_ATTRIBUTE)?,
        unsplit_input: 0,
        cache_read: count(CACHE_READ_ATTRIBUTE)?,
        cache_write: count(CACHE_WRITE_ATTRIBUTE)?,
        input_audio: count(INPUT_AUDIO_ATTRIBUTE)?,
        input_image: count(INPUT_IMAGE_ATTRIBUTE)?,
        output_tokens: count(OUTPUT_TOKENS_ATTRIBUTE)?,
        reasoning: count(REASONING_ATTRIBUTE)?,
        output_audio: count(OUTPUT_AUDIO_ATTRIBUTE)?,
        audio_millis: seconds_attribute(attributes, AUDIO_SECONDS_ATTRIBUTE)?,
        service_tier: text(SERVICE_TIER_ATTRIBUTE),
        served_model: text(RESPONSE_MODEL_ATTRIBUTE),
        status: match value(attributes, STATUS_ATTRIBUTE) {
            Some(any_value::Value::IntValue(status)) => Some(*status),
            _ => None,
        },
    })
}

fn value<'a>(attributes: &'a [KeyValue], key: &str) -> Option<&'a any_value::Value> {
    attributes
        .iter()
        .find(|attribute| attribute.key == key)?
        .value
        .as_ref()?
        .value
        .as_ref()
}

fn string_attribute<'a>(attributes: &'a [KeyValue], key: &str) -> Option<&'a str> {
    match value(attributes, key)? {
        any_value::Value::StringValue(text) => Some(text),
        _ => None,
    }
}

/// A count: `Some(None)` when absent, `Some(Some(n))` for a non-negative whole number, and
/// `None` for anything else.
fn count_attribute(attributes: &[KeyValue], key: &str) -> Option<Option<i64>> {
    match value(attributes, key) {
        None => Some(None),
        Some(any_value::Value::IntValue(count)) if *count >= 0 => Some(Some(*count)),
        Some(_) => None,
    }
}

/// The largest number of seconds read: about 290 million years, so the count in thousandths
/// fits.
const MAX_SECONDS: f64 = 9.0e15;

/// Seconds in thousandths, rounded to the nearest: `Some(None)` when absent, and `None` for
/// anything but a non-negative finite number.
fn seconds_attribute(attributes: &[KeyValue], key: &str) -> Option<Option<i64>> {
    let seconds = match value(attributes, key) {
        None => return Some(None),
        Some(any_value::Value::IntValue(seconds)) => *seconds as f64,
        Some(any_value::Value::DoubleValue(seconds)) => *seconds,
        Some(_) => return None,
    };
    // The comparison is false for not-a-number, so that is refused too.
    if !(0.0..=MAX_SECONDS).contains(&seconds) {
        return None;
    }
    Some(Some((seconds * 1_000.0).round() as i64))
}

/// Builds the access log record agentgateway exports for a request passed through to a KServe
/// server: no usage counts, with the request's path and the status answered.
pub fn passthrough_record(request_id: &str, path: &str, status: i64) -> LogRecord {
    let mut record = record(Some(request_id));
    record.attributes.push(text_attribute(PATH_ATTRIBUTE, path));
    record.attributes.push(KeyValue {
        key: STATUS_ATTRIBUTE.to_owned(),
        value: Some(AnyValue {
            value: Some(any_value::Value::IntValue(status)),
        }),
        ..Default::default()
    });
    record
}

/// Builds an access log record as agentgateway exports it, with only the request id, for tests
/// and measurements.
pub fn record(request_id: Option<&str>) -> LogRecord {
    LogRecord {
        attributes: request_id
            .map(|id| text_attribute(REQUEST_ID_ATTRIBUTE, id))
            .into_iter()
            .collect(),
        ..Default::default()
    }
}

fn text_attribute(key: &str, value: &str) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(value.to_owned())),
        }),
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

    /// A record of request `id` with the given attributes.
    fn used(id: &str, usage: &[(&str, any_value::Value)]) -> LogRecord {
        let mut record = record(Some(id));
        for (key, value) in usage {
            record.attributes.push(attribute(key, value.clone()));
        }
        record
    }

    fn int(value: i64) -> any_value::Value {
        any_value::Value::IntValue(value)
    }

    fn text(value: &str) -> any_value::Value {
        any_value::Value::StringValue(value.to_owned())
    }

    #[test]
    fn reads_every_usage_count_the_report_gives() {
        let parsed = parse_records([used(
            A,
            &[
                (INPUT_TOKENS_ATTRIBUTE, int(1_000)),
                (CACHE_READ_ATTRIBUTE, int(300)),
                (CACHE_WRITE_ATTRIBUTE, int(40)),
                (INPUT_AUDIO_ATTRIBUTE, int(7)),
                (INPUT_IMAGE_ATTRIBUTE, int(10)),
                (OUTPUT_TOKENS_ATTRIBUTE, int(200)),
                (REASONING_ATTRIBUTE, int(50)),
                (OUTPUT_AUDIO_ATTRIBUTE, int(9)),
                (
                    AUDIO_SECONDS_ATTRIBUTE,
                    any_value::Value::DoubleValue(90.25),
                ),
                (SERVICE_TIER_ATTRIBUTE, text("priority")),
                (RESPONSE_MODEL_ATTRIBUTE, text("model-a-2026-12-01")),
                (STATUS_ATTRIBUTE, int(200)),
                // agentgateway's own cost figure is not read.
                ("agw.ai.usage.cost.total", text("not a number")),
            ],
        )]);
        assert_eq!(parsed.rejected, 0);
        assert_eq!(
            parsed.reports,
            [Report {
                request_id: A.to_owned(),
                usage: Usage {
                    input_tokens: Some(1_000),
                    unsplit_input: 0,
                    cache_read: Some(300),
                    cache_write: Some(40),
                    input_audio: Some(7),
                    input_image: Some(10),
                    output_tokens: Some(200),
                    reasoning: Some(50),
                    output_audio: Some(9),
                    audio_millis: Some(90_250),
                    service_tier: Some("priority".to_owned()),
                    served_model: Some("model-a-2026-12-01".to_owned()),
                    status: Some(200),
                },
            }]
        );
    }

    #[test]
    fn reads_the_request_id_and_counts_what_cannot_be_charged() {
        let parsed = parse_records([
            record(Some(A)),
            record(None),
            record(Some("")),
            record(Some("not-an-id")),
            record(Some("aaaaaaaaaaaaaaaa\0aaaaaaaaaaaaaaa")),
            passthrough_record(B, "/v2/models/model-k/infer", 200),
        ]);
        assert_eq!(parsed.received, 6);
        assert_eq!(parsed.without_id, 2);
        assert_eq!(parsed.rejected, 2);
        assert_eq!(
            parsed
                .reports
                .iter()
                .map(|report| (report.request_id.as_str(), report.usage.status))
                .collect::<Vec<_>>(),
            [(A, None), (B, Some(200))]
        );
    }

    #[test]
    fn a_count_that_cannot_be_read_refuses_only_its_record() {
        let parsed = parse_records([
            used(A, &[(INPUT_TOKENS_ATTRIBUTE, int(-1))]),
            used(A, &[(OUTPUT_TOKENS_ATTRIBUTE, text("7"))]),
            used(
                A,
                &[(
                    AUDIO_SECONDS_ATTRIBUTE,
                    any_value::Value::DoubleValue(f64::NAN),
                )],
            ),
            used(
                A,
                &[(AUDIO_SECONDS_ATTRIBUTE, any_value::Value::DoubleValue(-1.0))],
            ),
            used(B, &[(AUDIO_SECONDS_ATTRIBUTE, int(12))]),
            // A tier or model that is not storable text is left out, not refused.
            used(
                C,
                &[
                    (SERVICE_TIER_ATTRIBUTE, text("bad\0tier")),
                    (RESPONSE_MODEL_ATTRIBUTE, int(3)),
                ],
            ),
        ]);
        assert_eq!(parsed.rejected, 4);
        assert_eq!(parsed.reports.len(), 2);
        assert_eq!(parsed.reports[0].usage.audio_millis, Some(12_000));
        assert_eq!(parsed.reports[1].usage.service_tier, None);
        assert_eq!(parsed.reports[1].usage.served_model, None);
    }
}
