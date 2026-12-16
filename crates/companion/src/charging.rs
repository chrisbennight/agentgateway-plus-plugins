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
//! A token report without a cost can identify an unpriced model. Images require evidence
//! of a provider mismatch before the service refuses later image calls (see [`crate::prices`]).
//! If the service cannot save the refusal, it returns `UNAVAILABLE` so the collector retries.
//!
//! **KServe inference calls** pass through agentgateway unchanged, so it reads no token counts
//! and reports no cost for them. Their access log record is still exported when the request
//! finishes, with the request id, the path (`url.path`), and the status answered to the caller
//! (`http.response.status_code`); this record is the sign that the call finished. A record for an
//! inference path (`/v2/models/{name}[/versions/{version}]/infer`) answered with a 2xx status is
//! charged the model's price per request from our price list, in the same transaction as the
//! export's reported costs, and the charge is marked as priced from the list. The model is the
//! one the request's gateway check recorded, and the call is charged only if that check recorded
//! the action `infer` and a server check allowed an attempt, so the model metadata, readiness,
//! and health paths are never charged. A call that failed (any other status, for example a 5xx
//! after every server group failed) is not charged. A successful call of a model the list has no
//! price per request for is handled like a model without a price: the model is refused from then
//! on. The price is the one in the list the service runs with when the record arrives.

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

use crate::check::policy::action_for_path;
use crate::is_request_id;
use crate::ledger::{self, PriceSource, Report, RequestCaller};
use crate::metrics::{Metrics, ReportOutcome};
use crate::money::parse_dollars;
use crate::period::Zone;
use crate::prices::{PriceKind, Prices, UnpricedReport};

/// The attribute holding a request's cost in dollars, as text.
pub const COST_ATTRIBUTE: &str = "agw.ai.usage.cost.total";

/// The attribute the access log copies the request id into.
pub const REQUEST_ID_ATTRIBUTE: &str = "agw_plus.request_id";

/// The attributes holding a request's input and output token counts, as numbers.
pub const INPUT_TOKENS_ATTRIBUTE: &str = "gen_ai.usage.input_tokens";
pub const OUTPUT_TOKENS_ATTRIBUTE: &str = "gen_ai.usage.output_tokens";

/// The attributes holding the request's path, without its query, as text, and the HTTP status
/// answered to the caller, as a number. agentgateway's exported access log uses OpenTelemetry's
/// names for them.
pub const PATH_ATTRIBUTE: &str = "url.path";
pub const STATUS_ATTRIBUTE: &str = "http.response.status_code";

/// The policy action of a KServe inference call, the only call charged a price per request.
pub const INFER_ACTION: &str = "infer";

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
        let mut parsed = parse_records(records);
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
        if !parsed.images.is_empty() {
            let ids: Vec<_> = parsed
                .images
                .iter()
                .map(|(report, _, _)| report.request_id.as_str())
                .collect();
            let callers = ledger::callers_of(&self.pool, &ids)
                .await
                .map_err(|error| self.retry(ids.len(), "find image callers for", &error))?;
            for (report, action, reported) in parsed.images {
                let id = report.request_id.as_str();
                let Some(caller) = callers
                    .get(id)
                    .filter(|c| c.action.as_deref() == Some(action))
                else {
                    self.metrics.count_reports(ReportOutcome::Unmatched, 1);
                    continue;
                };
                let rate = caller.legacy_image_rate.or_else(|| {
                    self.prices.image_nanos(
                        caller.model.as_deref()?,
                        caller.image_size.as_deref()?,
                        caller.image_quality.as_deref()?,
                    )
                });
                let token_usage =
                    report.input_tokens.unwrap_or(0) > 0 || report.output_tokens.unwrap_or(0) > 0;
                if let Ok(Some(cost_nanos)) = reported
                    && (token_usage || rate.is_none() && cost_nanos > 0)
                {
                    parsed.reports.push(Report {
                        cost_nanos,
                        ..report
                    });
                } else if let Some(rate) = rate {
                    let cost = caller.image_count.and_then(|count| rate.checked_mul(count));
                    if let Some(cost_nanos) = cost {
                        parsed.reports.push(Report {
                            cost_nanos,
                            source: PriceSource::PriceList,
                            ..report
                        });
                    } else {
                        self.metrics.count_reports(ReportOutcome::Rejected, 1);
                        tracing::error!(
                            request_id = id,
                            "missing image count or charge exceeds the accounting limit"
                        );
                    }
                } else if reported.is_err() {
                    self.metrics.count_reports(ReportOutcome::Rejected, 1);
                    tracing::warn!(request_id = id, "invalid image cost");
                } else {
                    self.metrics.count_reports(ReportOutcome::WithoutCost, 1);
                    parsed.tokens_only.push(report);
                }
            }
        }
        if !parsed.audio.is_empty() {
            let ids: Vec<_> = parsed
                .audio
                .iter()
                .map(|(report, _)| report.request_id.as_str())
                .collect();
            let callers = ledger::callers_of(&self.pool, &ids)
                .await
                .map_err(|error| self.retry(ids.len(), "find audio callers for", &error))?;
            for (report, duration) in parsed.audio {
                let id = report.request_id.as_str();
                let action = if duration.is_some() || report.source == PriceSource::Transcription {
                    "transcribe"
                } else {
                    "speech"
                };
                let Some(caller) = callers
                    .get(id)
                    .filter(|c| c.action.as_deref() == Some(action))
                else {
                    self.metrics.count_reports(ReportOutcome::Unmatched, 1);
                    continue;
                };
                if report.source == PriceSource::Transcription {
                    parsed.reports.push(report);
                    continue;
                }
                let cost = caller.model.as_deref().and_then(|model| match duration {
                    Some(nanos) => {
                        let rate = self
                            .prices
                            .minute_nanos(model, report.provider.as_deref())?;
                        i64::try_from(
                            (i128::from(nanos) * i128::from(rate) + 30_000_000_000)
                                / 60_000_000_000,
                        )
                        .ok()
                    }
                    None => self
                        .prices
                        .character_nanos(model)?
                        .checked_mul(caller.input_characters?),
                });
                if let Some(cost_nanos) = cost {
                    parsed.reports.push(Report {
                        cost_nanos,
                        ..report
                    });
                } else {
                    tracing::error!(
                        request_id = id,
                        "audio charge lacks an unambiguous rate or usage count, or exceeds ledger capacity"
                    );
                    self.metrics.count_reports(ReportOutcome::Rejected, 1);
                    if report.input_tokens.is_some() || report.output_tokens.is_some() {
                        parsed.tokens_only.push(report);
                    }
                }
            }
        }
        // Within an export, prefer a reported media cost to a local calculation for the same request.
        parsed.reports.sort_by_key(|report| match report.source {
            PriceSource::Image | PriceSource::Transcription => 0,
            PriceSource::PriceList => 1,
            PriceSource::CostReport => 2,
        });
        let inference = self.price_inference(&parsed.inference).await?;
        parsed.reports.extend(inference.reports);
        if parsed.reports.is_empty() {
            self.uncharged(&parsed.tokens_only).await?;
            self.unpriced_inference(&inference.unpriced).await?;
            return Ok(Response::new(ExportLogsServiceResponse::default()));
        }
        let started = std::time::Instant::now();
        match ledger::charge_with_version(
            &self.pool,
            &parsed.reports,
            &self.zone,
            self.prices.version(),
        )
        .await
        {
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
                self.unpriced_inference(&inference.unpriced).await?;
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
        let mut callers = ledger::callers_of(&self.pool, &ids)
            .await
            .map_err(|error| self.retry(reports.len(), "find the callers of", &error))?;
        // A committed charge supersedes incomplete records, including on export retries.
        callers.retain(|_, caller| !caller.charged && caller.action.as_deref() != Some("realtime"));
        let matched = reports.iter().filter_map(|report| {
            let caller = callers.get(report.request_id.as_str())?;
            if report.source == PriceSource::Transcription
                && caller.action.as_deref() != Some("transcribe")
            {
                return None;
            }
            Some((report, caller))
        });
        let unpriced: Vec<UnpricedReport> = matched
            .clone()
            .filter_map(|(report, caller)| {
                // Preserve token metrics for actions billed in other units.
                if caller.legacy_image_rate.is_some()
                    || matches!(
                        caller.action.as_deref(),
                        Some("speech" | "transcribe" | "infer")
                    )
                {
                    return None;
                }
                Some(UnpricedReport {
                    model: caller.model.clone()?,
                    kind: if matches!(
                        caller.action.as_deref(),
                        Some("edit_image" | "generate_image")
                    ) {
                        // A missing cost alone cannot establish a configuration error.
                        if report.source != PriceSource::Image
                            || !self.prices.image_provider_unpriced(
                                caller.model.as_deref()?,
                                report.provider.as_deref()?,
                            )
                        {
                            return None;
                        }
                        PriceKind::Images
                    } else {
                        PriceKind::Tokens
                    },
                    request_id: report.request_id.clone(),
                    price_version: caller.price_version.clone(),
                })
            })
            .collect();
        self.prices
            .record_unpriced(&self.pool, &unpriced, &self.metrics)
            .await
            .map_err(|error| self.retry(reports.len(), "record the models of", &error))?;
        for (report, caller) in matched {
            self.metrics.count_tokens(
                &caller.owners,
                &caller.model,
                report.input_tokens,
                report.output_tokens,
            );
        }
        Ok(())
    }

    /// Prices the successful KServe inference calls of an export from the price list: a report
    /// at the model's price per request for each call whose gateway check recorded the action
    /// `infer` and whose attempt a server check allowed, and the calls of models the list has no
    /// price per request for. A call with no such checks is counted as unmatched and not charged,
    /// as a cost report would be.
    async fn price_inference(&self, calls: &[String]) -> Result<PricedInference, Status> {
        let mut priced = PricedInference::default();
        if calls.is_empty() {
            return Ok(priced);
        }
        let ids: Vec<&str> = calls.iter().map(String::as_str).collect();
        let callers = ledger::callers_of(&self.pool, &ids)
            .await
            .map_err(|error| self.retry(calls.len(), "find the callers of", &error))?;
        let mut unmatched = 0;
        for request_id in calls {
            match price_call(callers.get(request_id.as_str()), &self.prices) {
                CallPrice::Charge(cost_nanos) => priced.reports.push(Report {
                    request_id: request_id.clone(),
                    cost_nanos,
                    source: PriceSource::PriceList,
                    ..Report::default()
                }),
                CallPrice::Unpriced {
                    model,
                    price_version,
                } => {
                    priced.unpriced.push(UnpricedReport {
                        model,
                        kind: PriceKind::PerRequest,
                        request_id: request_id.clone(),
                        price_version,
                    });
                }
                CallPrice::NotInference => {}
                CallPrice::Unmatched => unmatched += 1,
            }
        }
        self.metrics
            .count_reports(ReportOutcome::Unmatched, unmatched);
        let not_charged = (calls.len() - priced.reports.len()) as u64 - unmatched;
        self.metrics
            .count_reports(ReportOutcome::WithoutCost, not_charged);
        Ok(priced)
    }

    /// Records the models of successful inference calls that the price list has no price per
    /// request for, so they are refused from then on, as for a model without a token price. Runs
    /// only once the export's charges are committed.
    async fn unpriced_inference(&self, reports: &[UnpricedReport]) -> Result<(), Status> {
        if reports.is_empty() {
            return Ok(());
        }
        self.prices
            .record_unpriced(&self.pool, reports, &self.metrics)
            .await
            .map_err(|error| self.retry(reports.len(), "record the models of", &error))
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

/// The successful inference calls of an export, priced from the price list.
#[derive(Debug, Default)]
struct PricedInference {
    /// The calls to charge, at their models' prices per request.
    reports: Vec<Report>,
    /// The calls of models the price list has no price per request for.
    unpriced: Vec<UnpricedReport>,
}

/// What to do with a successful inference call.
#[derive(Debug, PartialEq, Eq)]
enum CallPrice {
    /// Charge this many nano-dollars.
    Charge(i64),
    /// The model has no price per request.
    Unpriced {
        model: String,
        price_version: Option<String>,
    },
    /// The gateway check recorded another action, so this is no inference call.
    NotInference,
    /// No gateway allow and server allow, or no model, recorded for the request.
    Unmatched,
}

/// How to charge a successful inference call whose checks recorded `caller`.
fn price_call(caller: Option<&RequestCaller>, prices: &Prices) -> CallPrice {
    let Some(caller) = caller else {
        return CallPrice::Unmatched;
    };
    if caller.action.as_deref() != Some(INFER_ACTION) {
        return CallPrice::NotInference;
    }
    let Some(model) = caller.model.clone() else {
        return CallPrice::Unmatched;
    };
    match prices.per_request_nanos(&model) {
        Some(nanos) => CallPrice::Charge(nanos),
        None => CallPrice::Unpriced {
            model,
            price_version: caller.price_version.clone(),
        },
    }
}

pub type ImageReport = (Report, &'static str, Result<Option<i64>, ()>);

/// The reports of one export, and counts of the records that cannot be charged.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    pub reports: Vec<Report>,
    pub received: u64,
    /// Records without a request id, for example requests refused at the gateway check.
    pub without_id: u64,
    /// Records with a request id but no cost, other than successful KServe inference calls: a
    /// model without a price, a model list, KServe metadata, or server-level request (which runs
    /// no model), or a request that failed before the model answered.
    pub without_cost: u64,
    /// The records without a cost that carry token counts, for the token metrics only.
    pub tokens_only: Vec<Report>,
    /// The request ids of successful KServe inference calls: records without a cost or token
    /// counts for an inference path, answered with a 2xx status. They are charged a price per
    /// request from the price list.
    pub inference: Vec<String>,
    /// Only transcription priced from duration carries nanoseconds of audio.
    pub audio: Vec<(Report, Option<i64>)>,
    /// Successful images and the reported token cost, when available.
    pub images: Vec<ImageReport>,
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
        let provider = || {
            string_attribute(&record.attributes, "gen_ai.provider.name")
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
        };
        let audio = || Report {
            provider: provider(),
            request_id: request_id.to_owned(),
            input_tokens: count_attribute(&record.attributes, INPUT_TOKENS_ATTRIBUTE),
            output_tokens: count_attribute(&record.attributes, OUTPUT_TOKENS_ATTRIBUTE),
            source: PriceSource::PriceList,
            ..Report::default()
        };
        if string_attribute(&record.attributes, PATH_ATTRIBUTE) == Some("/v1/audio/speech") {
            if successful_status(&record.attributes) {
                parsed.audio.push((audio(), None));
            } else {
                parsed.without_cost += 1;
            }
            continue;
        }
        let input_tokens = count_attribute(&record.attributes, INPUT_TOKENS_ATTRIBUTE);
        let output_tokens = count_attribute(&record.attributes, OUTPUT_TOKENS_ATTRIBUTE);
        if string_attribute(&record.attributes, PATH_ATTRIBUTE)
            == Some(crate::prices::TRANSCRIPTION_PATH)
            && !successful_status(&record.attributes)
        {
            parsed.without_cost += 1;
            continue;
        }
        let reported = cost_attribute(&record.attributes);
        if let Some(path @ ("/v1/images/generations" | "/v1/images/edits")) =
            string_attribute(&record.attributes, PATH_ATTRIBUTE)
        {
            if successful_status(&record.attributes) {
                let report = match reported {
                    Cost::Text(s) => parse_dollars(s).map(Some).map_err(|_| ()),
                    Cost::Number(s) => parse_dollars(&s).map(Some).map_err(|_| ()),
                    Cost::Missing => Ok(None),
                    Cost::Unreadable => Err(()),
                };
                parsed.images.push((
                    Report {
                        request_id: request_id.to_owned(),
                        input_tokens,
                        output_tokens,
                        source: PriceSource::Image,
                        provider: provider(),
                        ..Report::default()
                    },
                    if path == "/v1/images/edits" {
                        "edit_image"
                    } else {
                        "generate_image"
                    },
                    report,
                ));
            } else {
                parsed.without_cost += 1;
            }
            continue;
        }
        // A provider outside the model's catalog entries may report duration with zero cost.
        if string_attribute(&record.attributes, PATH_ATTRIBUTE)
            == Some(crate::prices::TRANSCRIPTION_PATH)
            && successful_status(&record.attributes)
            && match &reported {
                Cost::Missing => true,
                Cost::Text(s) => parse_dollars(s) == Ok(0),
                Cost::Number(s) => parse_dollars(s) == Ok(0),
                Cost::Unreadable => false,
            }
        {
            let duration = match numeric_attribute(&record.attributes, "gen_ai.usage.audio_seconds")
            {
                Cost::Text(s) => crate::money::parse_limit(s).ok(),
                Cost::Number(s) => crate::money::parse_limit(&s).ok(),
                _ => None,
            };
            if let Some(duration) = duration {
                parsed.audio.push((audio(), Some(duration)));
            } else {
                if input_tokens.is_some() || output_tokens.is_some() {
                    parsed.tokens_only.push(Report {
                        source: PriceSource::Transcription,
                        ..audio()
                    });
                }
                tracing::error!(
                    request_id,
                    "transcription report has neither a cost nor a usable duration"
                );
                parsed.rejected += 1;
            }
            continue;
        }
        let cost = match reported {
            Cost::Text(text) => parse_dollars(text),
            Cost::Number(text) => parse_dollars(&text),
            // A cost that is there but cannot be read is a malformed report, not a model
            // without a price: it is refused and counted, and marks no model as unpriced.
            Cost::Unreadable => {
                parsed.rejected += 1;
                continue;
            }
            Cost::Missing => {
                // Not charged, but its tokens still count in the metrics: a model without a
                // price is reported with its token counts and no cost.
                if input_tokens.is_some() || output_tokens.is_some() {
                    parsed.without_cost += 1;
                    parsed.tokens_only.push(Report {
                        request_id: request_id.to_owned(),
                        cost_nanos: 0,
                        input_tokens,
                        output_tokens,
                        source: PriceSource::CostReport,
                        provider: None,
                    });
                } else if is_successful_inference(&record.attributes) {
                    parsed.inference.push(request_id.to_owned());
                } else {
                    parsed.without_cost += 1;
                }
                continue;
            }
        };
        match cost {
            Ok(cost_nanos) => {
                let report = Report {
                    request_id: request_id.to_owned(),
                    cost_nanos,
                    input_tokens,
                    output_tokens,
                    provider: None,
                    source: if string_attribute(&record.attributes, PATH_ATTRIBUTE)
                        == Some(crate::prices::TRANSCRIPTION_PATH)
                    {
                        PriceSource::Transcription
                    } else {
                        PriceSource::CostReport
                    },
                };
                if report.source == PriceSource::Transcription {
                    parsed.audio.push((report, None));
                } else {
                    parsed.reports.push(report);
                }
            }
            Err(_) => parsed.rejected += 1,
        }
    }
    parsed
}

/// True if the record is for a KServe inference path and its answer to the caller had a 2xx
/// status.
fn is_successful_inference(attributes: &[KeyValue]) -> bool {
    successful_status(attributes)
        && string_attribute(attributes, PATH_ATTRIBUTE).and_then(action_for_path)
            == Some(INFER_ACTION)
}

fn successful_status(attributes: &[KeyValue]) -> bool {
    let status = attributes
        .iter()
        .find(|attribute| attribute.key == STATUS_ATTRIBUTE)
        .and_then(|attribute| attribute.value.as_ref()?.value.as_ref());
    matches!(status, Some(any_value::Value::IntValue(code)) if (200..300).contains(code))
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
                inference: Vec::new(),
                audio: Vec::new(),
                images: Vec::new(),
            }
        );
    }

    #[test]
    fn failed_transcriptions_never_charge_a_reported_cost() {
        for cost in ["0", "0.1"] {
            let mut failed = passthrough_record(A, crate::prices::TRANSCRIPTION_PATH, 503);
            failed
                .attributes
                .extend(record(None, Some(cost)).attributes);
            let parsed = parse_records([failed]);
            assert_eq!(parsed.without_cost, 1);
            assert!(parsed.reports.is_empty() && parsed.audio.is_empty());
        }
    }

    #[test]
    fn only_successful_speech_is_charged_by_character() {
        let parsed = parse_records([
            passthrough_record(A, "/v1/audio/speech", 200),
            passthrough_record(B, "/v1/audio/speech", 503),
        ]);
        assert_eq!(
            parsed.audio,
            [(
                Report {
                    request_id: A.to_owned(),
                    source: PriceSource::PriceList,
                    ..Report::default()
                },
                None
            )]
        );
        assert_eq!(parsed.without_cost, 1);
        assert!(parsed.reports.is_empty());
    }

    #[test]
    fn successful_inference_calls_are_set_apart_for_their_price_per_request() {
        let parsed = parse_records([
            passthrough_record(A, "/v2/models/model-k/infer", 200),
            passthrough_record(B, "/v2/models/model-k/versions/3/infer", 201),
            // Failed, metadata, readiness, server-level, and other paths are not charged.
            passthrough_record(C, "/v2/models/model-k/infer", 503),
            passthrough_record(C, "/v2/models/model-k/infer", 403),
            passthrough_record(C, "/v2/models/model-k", 200),
            passthrough_record(C, "/v2/models/model-k/ready", 200),
            passthrough_record(C, "/v2/health/ready", 200),
            passthrough_record(C, "/v1/models", 200),
            // No status: the call cannot be known to have succeeded.
            record(Some(C), None),
        ]);
        assert_eq!(parsed.inference, [A, B]);
        assert_eq!(parsed.without_cost, 7);
        assert!(parsed.reports.is_empty());
        // A record with a cost is charged that cost, whatever its path.
        let mut with_cost = passthrough_record(A, "/v2/models/model-k/infer", 200);
        with_cost.attributes.push(KeyValue {
            key: COST_ATTRIBUTE.to_owned(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue("0.5".to_owned())),
            }),
            ..Default::default()
        });
        let parsed = parse_records([with_cost]);
        assert!(parsed.inference.is_empty());
        assert_eq!(parsed.reports[0].cost_nanos, 500_000_000);
        assert_eq!(parsed.reports[0].source, PriceSource::CostReport);
    }

    #[test]
    fn an_inference_call_is_charged_its_models_price_per_request() {
        let prices = Prices::new(
            price_list::PriceList::parse(b"[inference.model-k]\nper_request = \"0.0001\"\n")
                .expect("valid"),
        );
        let caller = |model: &str, action: &str| RequestCaller {
            model: Some(model.to_owned()),
            action: Some(action.to_owned()),
            price_version: Some("v1".to_owned()),
            ..RequestCaller::default()
        };
        assert_eq!(
            price_call(Some(&caller("model-k", "infer")), &prices),
            CallPrice::Charge(100_000)
        );
        assert_eq!(
            price_call(Some(&caller("model-x", "infer")), &prices),
            CallPrice::Unpriced {
                model: "model-x".to_owned(),
                price_version: Some("v1".to_owned())
            }
        );
        assert_eq!(
            price_call(Some(&caller("model-k", "list")), &prices),
            CallPrice::NotInference
        );
        assert_eq!(price_call(None, &prices), CallPrice::Unmatched);
        let without_model = RequestCaller {
            action: Some("infer".to_owned()),
            ..RequestCaller::default()
        };
        assert_eq!(
            price_call(Some(&without_model), &prices),
            CallPrice::Unmatched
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
                source: PriceSource::CostReport,
                provider: None,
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
