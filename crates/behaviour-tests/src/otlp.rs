//! A fake OpenTelemetry (OTLP) log receiver, spoken over gRPC.
//!
//! agentgateway can export a log record for each request, including token counts and cost. The
//! receiver stores every record so tests can check what the gateway reported.

use opentelemetry_proto::tonic::collector::logs::v1::logs_service_server::{
    LogsService, LogsServiceServer,
};
use opentelemetry_proto::tonic::collector::logs::v1::{
    ExportLogsServiceRequest, ExportLogsServiceResponse,
};
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
use opentelemetry_proto::tonic::logs::v1::LogRecord;
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;
use tonic::{Request, Response, Status};

use crate::recording::Recorder;
use crate::{AbortOnDrop, Result, address_from_gateway, bind_any_port};

#[derive(Clone)]
struct Service {
    records: Recorder<LogRecord>,
}

#[tonic::async_trait]
impl LogsService for Service {
    async fn export(
        &self,
        request: Request<ExportLogsServiceRequest>,
    ) -> std::result::Result<Response<ExportLogsServiceResponse>, Status> {
        for resource_logs in request.into_inner().resource_logs {
            for scope_logs in resource_logs.scope_logs {
                for record in scope_logs.log_records {
                    self.records.push(record);
                }
            }
        }
        Ok(Response::new(ExportLogsServiceResponse::default()))
    }
}

/// A running fake log receiver. It stops when dropped.
pub struct OtlpLogsReceiver {
    port: u16,
    service: Service,
    _task: AbortOnDrop,
}

impl OtlpLogsReceiver {
    /// Starts the receiver on a port chosen by the operating system.
    pub async fn start() -> Result<Self> {
        let (listener, port) = bind_any_port().await?;
        let service = Service {
            records: Recorder::default(),
        };
        let server = Server::builder().add_service(LogsServiceServer::new(service.clone()));
        let task = tokio::spawn(async move {
            // The server only stops when the test drops it, so a serve error means no records
            // arrive and the test reports that.
            let _ = server
                .serve_with_incoming(TcpIncoming::from(listener))
                .await;
        });
        Ok(Self {
            port,
            service,
            _task: AbortOnDrop(task),
        })
    }

    /// The local port the receiver listens on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The URL at which the gateway container reaches this receiver.
    pub fn url_from_gateway(&self) -> String {
        format!("http://{}", address_from_gateway(self.port))
    }

    /// Every log record received so far, oldest first.
    pub fn records(&self) -> Vec<LogRecord> {
        self.service.records.all()
    }
}

/// Returns the value of the attribute named `key` on a log record, if present.
pub fn attribute<'a>(record: &'a LogRecord, key: &str) -> Option<&'a AnyValue> {
    find(&record.attributes, key)
}

/// Returns the value of an attribute as text, if it is a string attribute.
pub fn string_attribute<'a>(record: &'a LogRecord, key: &str) -> Option<&'a str> {
    match attribute(record, key)?.value.as_ref()? {
        any_value::Value::StringValue(value) => Some(value),
        _ => None,
    }
}

/// Returns the value of an attribute as a whole number, if it is an integer attribute.
pub fn int_attribute(record: &LogRecord, key: &str) -> Option<i64> {
    match attribute(record, key)?.value.as_ref()? {
        any_value::Value::IntValue(value) => Some(*value),
        _ => None,
    }
}

fn find<'a>(attributes: &'a [KeyValue], key: &str) -> Option<&'a AnyValue> {
    attributes
        .iter()
        .find(|attribute| attribute.key == key)
        .and_then(|attribute| attribute.value.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_proto::tonic::collector::logs::v1::logs_service_client::LogsServiceClient;
    use opentelemetry_proto::tonic::logs::v1::{ResourceLogs, ScopeLogs};

    #[tokio::test]
    async fn stores_every_exported_record() {
        let receiver = OtlpLogsReceiver::start().await.expect("start");
        let mut client =
            LogsServiceClient::connect(format!("http://127.0.0.1:{}", receiver.port()))
                .await
                .expect("connect");

        let model = KeyValue {
            key: "gen_ai.request.model".to_owned(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue("fake-model".to_owned())),
            }),
            ..Default::default()
        };
        let record = LogRecord {
            attributes: vec![model],
            ..Default::default()
        };
        let request = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![record.clone(), record],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        client.export(request).await.expect("export");

        let records = receiver.records();
        assert_eq!(records.len(), 2);
        assert_eq!(
            string_attribute(&records[0], "gen_ai.request.model"),
            Some("fake-model")
        );
    }
}
