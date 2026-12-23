//! A fake Envoy external authorization (ext_authz) service, spoken over gRPC.
//!
//! agentgateway calls it before a request (gateway- or route-level policy) or before each server
//! attempt (backend-level policy). Each test chooses the answer (allow, possibly adding headers to
//! the request, or deny with a chosen HTTP status, body, and headers), either fixed or computed
//! from each check request, and an optional delay before answering, and can read every check
//! request received and every id the service handed out.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use envoy_types::ext_authz::v3::pb::{
    Authorization, AuthorizationServer, CheckRequest, CheckResponse, DeniedHttpResponse,
    HttpResponse, HttpStatus, OkHttpResponse,
};
use envoy_types::pb::envoy::config::core::v3::header_value_option::HeaderAppendAction;
use envoy_types::pb::envoy::config::core::v3::{HeaderValue, HeaderValueOption};
use envoy_types::pb::google::protobuf::value::Kind;
use envoy_types::pb::google::protobuf::{ListValue, Struct, Value as ProtoValue};
use envoy_types::pb::google::rpc;
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;
use tonic::{Request, Response, Status};

use crate::recording::Recorder;
use crate::{AbortOnDrop, Result, address_from_gateway, bind_any_port};

/// The answer the fake gives to each check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Allow the request.
    Allow,
    /// Deny the request; the gateway answers the caller with this HTTP status and body.
    Deny { status: u16, body: String },
    /// Deny the request; the gateway answers the caller with this HTTP status, body, and these
    /// response headers.
    DenyWithHeaders {
        status: u16,
        body: String,
        headers: Vec<(String, String)>,
    },
    /// Allow the request and set these headers on it, replacing any the caller sent.
    AllowWithHeaders(Vec<(String, String)>),
    /// Allow the request and remove these headers from it, whatever the caller sent.
    AllowRemovingHeaders(Vec<String>),
    /// Allow the request, remove these headers from it, and answer with `metadata`, a JSON
    /// object, which the gateway keeps on the request as `extauthz`.
    AllowWithMetadata {
        metadata: serde_json::Value,
        remove_headers: Vec<String>,
    },
    /// Allow the request and set the header named here to a new random id for each check,
    /// replacing any value the caller sent. [`ExtAuthzServer::issued_ids`] lists the ids.
    AllowWithNewId { header: String },
    /// Like [`Decision::AllowWithNewId`], and also set these headers, replacing any the caller
    /// sent.
    AllowWithHeadersAndNewId {
        headers: Vec<(String, String)>,
        id_header: String,
    },
}

/// Computes the answer to one check from its request.
type Answer = Arc<dyn Fn(&CheckRequest) -> Decision + Send + Sync>;

#[derive(Clone)]
struct Behaviour {
    decision: Decision,
    /// Computes the answer from each check request instead of `decision`, when set.
    computed: Option<Answer>,
    delay: Duration,
    /// Answers for the next checks, one each, used before `decision` or `computed`.
    upcoming: VecDeque<Decision>,
}

#[derive(Clone)]
struct Service {
    behaviour: Arc<Mutex<Behaviour>>,
    checks: Recorder<CheckRequest>,
    issued_ids: Recorder<String>,
}

impl Service {
    /// Returns the answer for one check and the delay before giving it, taking the next queued
    /// answer if there is one. Taking it under the lock gives each queued answer to exactly one
    /// check, even when checks arrive at once.
    fn next_answer(&self, check: &CheckRequest) -> (Decision, Duration) {
        // Every update is a single assignment, push, or pop, so a panic while holding the lock
        // cannot leave the value half changed.
        let mut behaviour = self
            .behaviour
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let decision = match (behaviour.upcoming.pop_front(), &behaviour.computed) {
            (Some(queued), _) => queued,
            (None, Some(computed)) => computed(check),
            (None, None) => behaviour.decision.clone(),
        };
        (decision, behaviour.delay)
    }
}

impl Service {
    /// Generates a new id, records it, and returns it as a value for `header`.
    fn issue_id(&self, header: &str) -> std::result::Result<(String, String), Status> {
        let id = new_id().map_err(|error| Status::internal(error.to_string()))?;
        self.issued_ids.push(id.clone());
        Ok((header.to_owned(), id))
    }
}

#[tonic::async_trait]
impl Authorization for Service {
    async fn check(
        &self,
        request: Request<CheckRequest>,
    ) -> std::result::Result<Response<CheckResponse>, Status> {
        // Record before waiting, so a test can see the call arrived even when the gateway gives
        // up before the answer.
        let check = request.into_inner();
        let (decision, delay) = self.next_answer(&check);
        self.checks.push(check);
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let response = match &decision {
            Decision::AllowWithNewId { header } => allowed(&[self.issue_id(header)?]),
            Decision::AllowWithHeadersAndNewId { headers, id_header } => {
                let mut headers = headers.clone();
                headers.push(self.issue_id(id_header)?);
                allowed(&headers)
            }
            decision => check_response(decision),
        };
        Ok(Response::new(response))
    }
}

fn check_response(decision: &Decision) -> CheckResponse {
    match decision {
        Decision::Allow => allowed(&[]),
        Decision::AllowWithHeaders(headers) => allowed(headers),
        Decision::AllowRemovingHeaders(names) => removing(names),
        Decision::AllowWithMetadata {
            metadata,
            remove_headers,
        } => {
            let mut response = removing(remove_headers);
            response.dynamic_metadata = metadata.as_object().map(json_to_struct);
            response
        }
        // Answered in `check`, which generates the id; an empty value never matches one.
        Decision::AllowWithNewId { header } => allowed(&[(header.clone(), String::new())]),
        Decision::AllowWithHeadersAndNewId { headers, id_header } => {
            let mut headers = headers.clone();
            headers.push((id_header.clone(), String::new()));
            allowed(&headers)
        }
        Decision::Deny { status, body } => denied(*status, body, &[]),
        Decision::DenyWithHeaders {
            status,
            body,
            headers,
        } => denied(*status, body, headers),
    }
}

fn allowed(headers: &[(String, String)]) -> CheckResponse {
    let mut ok = OkHttpResponse::default();
    ok.headers = header_options(headers);
    let mut response = CheckResponse::default();
    let mut status = rpc::Status::default();
    status.code = tonic::Code::Ok.into();
    response.status = Some(status);
    response.http_response = Some(HttpResponse::OkResponse(ok));
    response
}

/// An answer that allows the request and removes these headers from it.
fn removing(names: &[String]) -> CheckResponse {
    let mut response = allowed(&[]);
    if let Some(HttpResponse::OkResponse(ok)) = response.http_response.as_mut() {
        ok.headers_to_remove = names.to_vec();
    }
    response
}

fn denied(http_status: u16, body: &str, headers: &[(String, String)]) -> CheckResponse {
    let mut code = HttpStatus::default();
    code.code = i32::from(http_status);
    let mut denied = DeniedHttpResponse::default();
    denied.status = Some(code);
    denied.body = body.to_owned();
    denied.headers = header_options(headers);
    let mut response = CheckResponse::default();
    let mut status = rpc::Status::default();
    status.code = tonic::Code::PermissionDenied.into();
    response.status = Some(status);
    response.http_response = Some(HttpResponse::DeniedResponse(denied));
    response
}

/// Headers that replace any existing header of the same name, so a caller cannot slip in its own
/// value next to the service's.
fn header_options(headers: &[(String, String)]) -> Vec<HeaderValueOption> {
    headers
        .iter()
        .map(|(key, value)| {
            let mut header = HeaderValue::default();
            header.key = key.clone();
            header.value = value.clone();
            let mut option = HeaderValueOption::default();
            option.header = Some(header);
            option.append_action = HeaderAppendAction::OverwriteIfExistsOrAdd.into();
            option
        })
        .collect()
}

/// A random 128-bit id written as 32 lowercase hexadecimal digits.
pub(crate) fn new_id() -> std::result::Result<String, getrandom::Error> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// A running fake authorization service. It stops when dropped, or gracefully with
/// [`ExtAuthzServer::stop`].
pub struct ExtAuthzServer {
    port: u16,
    service: Service,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    stopped: Option<tokio::sync::oneshot::Receiver<()>>,
    _task: AbortOnDrop,
}

impl ExtAuthzServer {
    /// Starts a service that allows every request without delay.
    pub async fn start() -> Result<Self> {
        Self::start_with(Decision::Allow, Duration::ZERO).await
    }

    /// Starts a service that answers each check, without delay, with what `answer` returns for
    /// that check request.
    pub async fn start_answering(
        answer: impl Fn(&CheckRequest) -> Decision + Send + Sync + 'static,
    ) -> Result<Self> {
        let server = Self::start().await?;
        server.answer_with(answer);
        Ok(server)
    }

    /// Starts a service that gives `decision` after waiting `delay`.
    pub async fn start_with(decision: Decision, delay: Duration) -> Result<Self> {
        let (listener, port) = bind_any_port().await?;
        Ok(Self::serve(listener, port, decision, delay))
    }

    /// Starts a service that allows every request, on `port`, as a restarted instance of a
    /// service would.
    pub async fn start_on_port(port: u16) -> Result<Self> {
        let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
        Ok(Self::serve(listener, port, Decision::Allow, Duration::ZERO))
    }

    fn serve(
        listener: tokio::net::TcpListener,
        port: u16,
        decision: Decision,
        delay: Duration,
    ) -> Self {
        let service = Service {
            behaviour: Arc::new(Mutex::new(Behaviour {
                decision,
                computed: None,
                delay,
                upcoming: VecDeque::new(),
            })),
            checks: Recorder::default(),
            issued_ids: Recorder::default(),
        };
        let server = Server::builder().add_service(
            AuthorizationServer::new(service.clone())
                .max_decoding_message_size(companion::check::service::MAX_CHECK_BYTES),
        );
        let (stop, stop_requested) = tokio::sync::oneshot::channel::<()>();
        let (finished, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            // The server only stops when the test stops or drops it, so a serve error means
            // checks fail and the test reports that.
            let _ = server
                .serve_with_incoming_shutdown(TcpIncoming::from(listener), async {
                    let _ = stop_requested.await;
                })
                .await;
            let _ = finished.send(());
        });
        Self {
            port,
            service,
            stop: Some(stop),
            stopped: Some(stopped),
            _task: AbortOnDrop(task),
        }
    }

    /// Stops the service as a server process stops on a stop signal: it stops accepting
    /// connections at once, finishes the checks in progress, closes its connections, and
    /// releases its port. Returns, once it has, how many checks it answered.
    pub async fn stop(mut self) -> usize {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(stopped) = self.stopped.take() {
            let _ = stopped.await;
        }
        self.check_count()
    }

    /// The local port the service listens on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The `host:port` address at which the gateway container reaches this service.
    pub fn address_from_gateway(&self) -> String {
        address_from_gateway(self.port)
    }

    /// Changes the answer to later checks, replacing an answer computed per check.
    pub fn set_decision(&self, decision: Decision) {
        self.update(|behaviour| {
            behaviour.decision = decision;
            behaviour.computed = None;
        });
    }

    /// Answers each later check with what `answer` returns for that check request, replacing the
    /// decision set with [`Self::set_decision`]. Queued answers still come first.
    pub fn answer_with(&self, answer: impl Fn(&CheckRequest) -> Decision + Send + Sync + 'static) {
        self.update(|behaviour| behaviour.computed = Some(Arc::new(answer)));
    }

    /// Answers the next checks with `decisions`, one each in order, then goes back to the
    /// decision set with [`Self::set_decision`].
    pub fn queue_decisions(&self, decisions: impl IntoIterator<Item = Decision>) {
        self.update(|behaviour| behaviour.upcoming.extend(decisions));
    }

    /// Changes how long the service waits before answering later checks.
    pub fn set_delay(&self, delay: Duration) {
        self.update(|behaviour| behaviour.delay = delay);
    }

    /// Every check request received so far, oldest first.
    pub fn checks(&self) -> Vec<CheckRequest> {
        self.service.checks.all()
    }

    /// Every id handed out by [`Decision::AllowWithNewId`] so far, oldest first.
    pub fn issued_ids(&self) -> Vec<String> {
        self.service.issued_ids.all()
    }

    /// The number of check requests received so far.
    pub fn check_count(&self) -> usize {
        self.service.checks.len()
    }

    fn update(&self, change: impl FnOnce(&mut Behaviour)) {
        let mut behaviour = self
            .service
            .behaviour
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        change(&mut behaviour);
    }
}

/// Returns the value of a request header as the check saw it, if present. agentgateway sends
/// header names in lowercase.
pub fn checked_header<'a>(check: &'a CheckRequest, name: &str) -> Option<&'a str> {
    let http = check.attributes.as_ref()?.request.as_ref()?.http.as_ref()?;
    http.headers.get(name).map(String::as_str)
}

/// Returns the metadata the gateway sent under `namespace` in `metadata_context.filter_metadata`,
/// as JSON. The gateway fills it from the `protocol.grpc.metadata` CEL expressions of the policy.
pub fn checked_metadata(check: &CheckRequest, namespace: &str) -> Option<serde_json::Value> {
    let metadata = check.attributes.as_ref()?.metadata_context.as_ref()?;
    metadata.filter_metadata.get(namespace).map(struct_to_json)
}

pub(crate) fn struct_to_json(fields: &Struct) -> serde_json::Value {
    serde_json::Value::Object(
        fields
            .fields
            .iter()
            .map(|(key, value)| (key.clone(), value_to_json(value)))
            .collect(),
    )
}

fn json_to_struct(fields: &serde_json::Map<String, serde_json::Value>) -> Struct {
    let mut result = Struct::default();
    result.fields = fields
        .iter()
        .map(|(key, value)| (key.clone(), json_to_value(value)))
        .collect();
    result
}

fn json_to_value(value: &serde_json::Value) -> ProtoValue {
    let kind = match value {
        serde_json::Value::Null => Kind::NullValue(0),
        serde_json::Value::Bool(flag) => Kind::BoolValue(*flag),
        // Every protobuf number is a double, which holds any number a test writes.
        serde_json::Value::Number(number) => Kind::NumberValue(number.as_f64().unwrap_or_default()),
        serde_json::Value::String(text) => Kind::StringValue(text.clone()),
        serde_json::Value::Array(items) => {
            let mut list = ListValue::default();
            list.values = items.iter().map(json_to_value).collect();
            Kind::ListValue(list)
        }
        serde_json::Value::Object(fields) => Kind::StructValue(json_to_struct(fields)),
    };
    let mut result = ProtoValue::default();
    result.kind = Some(kind);
    result
}

fn value_to_json(value: &ProtoValue) -> serde_json::Value {
    match &value.kind {
        None | Some(Kind::NullValue(_)) => serde_json::Value::Null,
        Some(Kind::NumberValue(number)) => serde_json::json!(number),
        Some(Kind::StringValue(text)) => serde_json::Value::String(text.clone()),
        Some(Kind::BoolValue(flag)) => serde_json::Value::Bool(*flag),
        Some(Kind::StructValue(fields)) => struct_to_json(fields),
        Some(Kind::ListValue(list)) => list.values.iter().map(value_to_json).collect(),
        // The protobuf type may gain kinds later; make any such value visible in a failed
        // assertion rather than silently null.
        Some(other) => serde_json::Value::String(format!("unsupported protobuf value: {other:?}")),
    }
}

/// Returns a static context value the gateway configuration attached to the check
/// (`protocol.grpc.context`), if present.
pub fn context_value<'a>(check: &'a CheckRequest, key: &str) -> Option<&'a str> {
    let attributes = check.attributes.as_ref()?;
    attributes.context_extensions.get(key).map(String::as_str)
}

/// Returns the path of the request a check was made for, if present.
pub fn checked_path(check: &CheckRequest) -> Option<&str> {
    let http = check.attributes.as_ref()?.request.as_ref()?.http.as_ref()?;
    Some(http.path.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use envoy_types::pb::envoy::service::auth::v3::authorization_client::AuthorizationClient;

    #[tokio::test]
    async fn answers_with_the_chosen_decision_and_records_each_check() {
        let server = ExtAuthzServer::start().await.expect("start");
        let mut client =
            AuthorizationClient::connect(format!("http://127.0.0.1:{}", server.port()))
                .await
                .expect("connect");

        let allowed = client
            .check(CheckRequest::default())
            .await
            .expect("check")
            .into_inner();
        assert_eq!(allowed.status.expect("status").code, 0);

        server.set_decision(Decision::Deny {
            status: 429,
            body: "budget used up".to_owned(),
        });
        let denied = client
            .check(CheckRequest::default())
            .await
            .expect("check")
            .into_inner();
        assert_eq!(
            denied.status.expect("status").code,
            i32::from(tonic::Code::PermissionDenied)
        );
        match denied.http_response {
            Some(HttpResponse::DeniedResponse(response)) => {
                assert_eq!(response.status.expect("http status").code, 429);
                assert_eq!(response.body, "budget used up");
            }
            other => panic!("expected a denied response, got {other:?}"),
        }
        assert_eq!(server.check_count(), 2);
    }

    #[tokio::test]
    async fn queued_decisions_answer_one_check_each_before_the_set_decision() {
        let server = ExtAuthzServer::start().await.expect("start");
        server.queue_decisions([
            Decision::Allow,
            Decision::Deny {
                status: 403,
                body: "denied".to_owned(),
            },
        ]);
        let mut client =
            AuthorizationClient::connect(format!("http://127.0.0.1:{}", server.port()))
                .await
                .expect("connect");
        let mut codes = Vec::new();
        for _ in 0..3 {
            let answer = client
                .check(CheckRequest::default())
                .await
                .expect("check")
                .into_inner();
            codes.push(answer.status.expect("status").code);
        }
        let ok = i32::from(tonic::Code::Ok);
        assert_eq!(
            codes,
            vec![ok, i32::from(tonic::Code::PermissionDenied), ok]
        );
    }
}
