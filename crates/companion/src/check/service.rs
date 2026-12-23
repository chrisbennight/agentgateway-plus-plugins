//! The Envoy external authorization (`ext_authz`) gRPC service agentgateway calls for both
//! checks.

use std::sync::Arc;
use std::time::{Instant, SystemTime};

use envoy_types::ext_authz::v3::pb::{
    Authorization, AuthorizationServer, CheckRequest, CheckResponse, DeniedHttpResponse,
    HttpResponse, HttpStatus, OkHttpResponse,
};
use envoy_types::pb::envoy::config::core::v3::header_value_option::HeaderAppendAction;
use envoy_types::pb::envoy::config::core::v3::{HeaderValue, HeaderValueOption};
use envoy_types::pb::google::protobuf::Struct;
use envoy_types::pb::google::rpc;
use serde_json::{Map, json};
use tonic::{Request, Response, Status};

use crate::check::identity::Caller;
use crate::check::input::{CHECK_CONTEXT, CheckInput, MCP_CHECK, json_to_struct};
use crate::check::pipeline::{
    Answer, AuditStage, BudgetStage, IdentityStage, Outcome, Pipeline, PolicyStage, Refusal,
};
use crate::mcp::IDENTITY_ENTRY;
use crate::mcp::route_check::RouteCheck;
use crate::metrics::{Metrics, Stage};

/// Allow a 16 MiB upload plus space for headers and the authorization message.
pub const MAX_CHECK_BYTES: usize = 17 * 1024 * 1024;

/// Checks slower than this are logged, to explain slow answers.
const SLOW_CHECK: std::time::Duration = std::time::Duration::from_millis(100);

/// The gRPC service around a [`Pipeline`].
pub struct CheckService<I, P, B, A> {
    pipeline: Arc<Pipeline<I, P, B, A>>,
    metrics: Arc<Metrics>,
    mcp: Option<RouteCheck<A>>,
    upload_bytes: tokio::sync::Semaphore,
}

impl<I, P, B, A> CheckService<I, P, B, A> {
    pub fn new(pipeline: Arc<Pipeline<I, P, B, A>>, metrics: Arc<Metrics>) -> Self {
        Self {
            pipeline,
            metrics,
            mcp: None,
            upload_bytes: tokio::sync::Semaphore::new(64 * 1024 * 1024),
        }
    }

    /// Answers the checks of MCP routes too. Without this they are refused.
    pub fn with_mcp(mut self, check: RouteCheck<A>) -> Self {
        self.mcp = Some(check);
        self
    }

    fn record_check(&self, input: &CheckInput, outcome: &Outcome, started: Instant) {
        let elapsed = started.elapsed();
        if let Some(stage) = outcome.failed_stage {
            self.metrics.count_stage_error(stage);
        }
        let point = input.point.metric();
        self.metrics
            .count_check(point, outcome.outcome, elapsed.as_secs_f64());
        if elapsed > SLOW_CHECK {
            tracing::warn!(point = point.name(), took = ?elapsed, "slow check");
        }
    }

    /// The service, ready to add to a tonic server.
    pub fn into_server(self) -> AuthorizationServer<Self>
    where
        Self: Authorization,
    {
        AuthorizationServer::new(self).max_decoding_message_size(MAX_CHECK_BYTES)
    }
}

#[tonic::async_trait]
impl<I, P, B, A> Authorization for CheckService<I, P, B, A>
where
    I: IdentityStage,
    P: PolicyStage,
    B: BudgetStage,
    A: AuditStage,
{
    async fn check(
        &self,
        request: Request<CheckRequest>,
    ) -> Result<Response<CheckResponse>, Status> {
        let started = Instant::now();
        if let Some(mcp) = &self.mcp
            && let Some(attributes) = &request.get_ref().attributes
            && attributes
                .context_extensions
                .get(CHECK_CONTEXT)
                .is_some_and(|check| check == MCP_CHECK)
        {
            return Ok(Response::new(mcp.check(attributes).await));
        }
        let input = match CheckInput::read(request.get_ref()) {
            Ok(input) => input,
            Err(error) => {
                // A fault in the gateway's configuration: nothing identifies the check, so there
                // is nothing to file an audit record under.
                self.metrics.count_stage_error(Stage::Request);
                tracing::warn!(%error, "cannot read the check request; refusing");
                return Ok(Response::new(denied(&Refusal::failed(
                    "the check request cannot be read",
                ))));
            }
        };
        let mut upload = input
            .needs_upload()
            .then_some(request.into_inner())
            .and_then(Upload::read);
        // Never wait for capacity with an upload in memory. Drop excess bytes before
        // identity lookup and pass the refusal through the usual audit path.
        let permit = upload
            .as_ref()
            .map(|body| {
                self.upload_bytes
                    .try_acquire_many(u32::try_from(body.bytes.len()).unwrap_or(u32::MAX))
            })
            .transpose();
        let upload = if permit.is_err() {
            drop(upload.take());
            Err(())
        } else {
            Ok(upload)
        };
        let mut outcome = self
            .pipeline
            .check_request(&input, SystemTime::now(), upload)
            .await;
        self.record_check(&input, &outcome, started);
        // Realtime has one fixed upstream. Run its server check here, before the
        // exact route hands the socket to the companion. Never select an AI route.
        if input.path == "/v1/realtime"
            && input.point == crate::check::input::Point::Gateway
            && let Answer::Allow {
                set,
                remove,
                identity,
            } = &mut outcome.answer
        {
            set.retain(|(key, _)| key != crate::MODEL_GROUP_HEADER);
            remove.push(crate::MODEL_GROUP_HEADER.to_owned());
            let mut server = input.clone();
            server.point = crate::check::input::Point::Server {
                label: "realtime".into(),
            };
            server.upgrade = false;
            // As on every server check, the caller is the one the gateway check named.
            server.identity = identity.clone();
            server.token = None;
            server.credentials = Default::default();
            server.routed_model = server.model.clone();
            // The client may have supplied a group header. Resolve the group from the registry.
            server.routed_group = None;
            server.request_id = set
                .iter()
                .find(|(key, _)| key == crate::REQUEST_ID_HEADER)
                .map(|(_, value)| value.clone());
            let server_started = Instant::now();
            let checked = self.pipeline.check(&server, SystemTime::now()).await;
            self.record_check(&server, &checked, server_started);
            if matches!(checked.answer, Answer::Refuse(_)) {
                outcome = checked;
            }
        }
        Ok(Response::new(match &outcome.answer {
            Answer::Allow {
                set,
                remove,
                identity,
            } => {
                let mut response = allowed(set, remove);
                response.dynamic_metadata = identity.as_ref().map(identity_metadata);
                response
            }
            Answer::Refuse(refusal) => denied(refusal),
        }))
    }
}

pub(super) struct Upload {
    pub content_type: String,
    pub bytes: Vec<u8>,
}

impl Upload {
    fn read(request: CheckRequest) -> Option<Self> {
        let mut http = request.attributes?.request?.http?;
        if http.raw_body.is_empty() {
            return None;
        }
        Some(Self {
            content_type: http.headers.remove("content-type")?,
            bytes: http.raw_body,
        })
    }
}

/// Read routing and billing fields from the entire upload, including fields after the file.
/// Invalid or ambiguous forms leave the request without a routable model.
pub(super) async fn upload_fields(
    request: Upload,
    image: bool,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    parse_fields(&request.content_type, request.bytes, image).await
}

async fn parse_fields(
    content_type: &str,
    body: Vec<u8>,
    image: bool,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let boundary = multer::parse_boundary(content_type).ok()?;
    let stream = axum::body::Body::from(body).into_data_stream();
    let limits = multer::SizeLimit::new().for_field("model", crate::config::MAX_NAME_BYTES as u64);
    let limits = if image {
        limits
            .for_field("size", 128)
            .for_field("quality", 128)
            .for_field("n", 16)
    } else {
        limits
    };
    let mut form = multer::Multipart::with_constraints(
        stream,
        boundary,
        multer::Constraints::new().size_limit(limits),
    );
    let mut fields = serde_json::Map::new();
    while let Some(field) = form.next_field().await.ok()? {
        if let Some(name @ ("model" | "size" | "quality" | "n")) = field.name() {
            if !image && name != "model" {
                continue;
            }
            if fields.contains_key(name) || field.file_name().is_some() {
                return None;
            }
            let name = name.to_owned();
            let value = field.bytes().await.ok()?;
            if value.len() > crate::config::MAX_NAME_BYTES {
                return None;
            }
            let text = std::str::from_utf8(&value).ok()?;
            let parsed = if name == "n" {
                // Retain invalid text for option validation without losing the model.
                match text.parse::<i32>() {
                    Ok(n) => serde_json::Value::from(n),
                    Err(_) => serde_json::Value::from(text),
                }
            } else {
                serde_json::Value::from(text)
            };
            fields.insert(name, parsed);
        }
    }
    (image || fields.contains_key("model")).then_some(fields)
}

/// An allowing answer that sets `set` (replacing any value the caller sent) and removes `remove`.
pub fn allowed(set: &[(String, String)], remove: &[String]) -> CheckResponse {
    let mut ok = OkHttpResponse::default();
    ok.headers = header_options(set);
    ok.headers_to_remove = remove.to_vec();
    let mut status = rpc::Status::default();
    status.code = tonic::Code::Ok.into();
    let mut response = CheckResponse::default();
    response.status = Some(status);
    response.http_response = Some(HttpResponse::OkResponse(ok));
    response
}

/// The metadata of an allowing answer that names `caller`: agentgateway keeps it on the request
/// as `extauthz`, where every later check and processor reads it.
pub(crate) fn identity_metadata(caller: &Caller) -> Struct {
    let entries = Map::from_iter([(IDENTITY_ENTRY.to_owned(), json!(caller))]);
    json_to_struct(&entries)
}

/// A refusing answer: the gateway answers the caller with the refusal's status, body, and
/// headers.
pub fn denied(refusal: &Refusal) -> CheckResponse {
    let mut code = HttpStatus::default();
    code.code = i32::from(refusal.status);
    let mut denied = DeniedHttpResponse::default();
    denied.status = Some(code);
    denied.body = refusal.body.to_string();
    let mut headers = vec![("content-type".to_owned(), "application/json".to_owned())];
    headers.extend(refusal.headers.iter().cloned());
    denied.headers = header_options(&headers);
    let mut status = rpc::Status::default();
    status.code = tonic::Code::PermissionDenied.into();
    let mut response = CheckResponse::default();
    response.status = Some(status);
    response.http_response = Some(HttpResponse::DeniedResponse(denied));
    response
}

/// Headers that replace any header of the same name, so a caller cannot slip in its own value
/// next to the service's.
fn header_options(headers: &[(String, String)]) -> Vec<HeaderValueOption> {
    headers
        .iter()
        .map(|(key, value)| {
            let mut header = HeaderValue::default();
            header.key.clone_from(key);
            header.value.clone_from(value);
            let mut option = HeaderValueOption::default();
            option.header = Some(header);
            option.append_action = HeaderAppendAction::OverwriteIfExistsOrAdd.into();
            option
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::parse_fields;

    #[tokio::test]
    async fn image_options_after_the_file_are_checked() {
        let ty = "multipart/form-data; boundary=part";
        for (extra, valid) in [
            ("", true),
            (
                "--part\r\nContent-Disposition: form-data; name=\"n\"\r\n\r\n3\r\n",
                false,
            ),
        ] {
            let form = format!(
                "--part\r\nContent-Disposition: form-data; name=\"image\"; filename=\"x\"\r\n\r\nxyz\r\n--part\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nart\r\n--part\r\nContent-Disposition: form-data; name=\"n\"\r\n\r\n2\r\n{extra}--part--\r\n"
            );
            assert_eq!(
                parse_fields(ty, form.as_bytes().to_vec(), false)
                    .await
                    .expect("audio ignores image fields")
                    .len(),
                1
            );
            if valid {
                let invalid = parse_fields(
                    ty,
                    form.replace("\r\n2\r\n", "\r\ntwo\r\n").into_bytes(),
                    true,
                )
                .await
                .expect("model retained");
                assert_eq!(invalid["model"], "art");
                assert!(crate::check::input::ImageOptions::read(&invalid).is_none());
            }
            let fields = parse_fields(ty, form.into_bytes(), true).await;
            assert_eq!(fields.is_some(), valid);
            if let Some(fields) = fields {
                let options =
                    crate::check::input::ImageOptions::read(&fields).expect("valid options");
                assert_eq!(options.count, 2);
                assert_eq!(options.size, "auto");
                assert_eq!(options.quality, "auto");
            }
        }
    }

    #[tokio::test]
    async fn multipart_needs_one_unambiguous_model() {
        let content = "multipart/form-data; boundary=example";
        let field = "--example\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nvoice\r\n";
        let end = "--example--\r\n";
        let body = format!("{field}{end}").into_bytes();
        assert_eq!(
            parse_fields(content, body.clone(), false)
                .await
                .expect("fields")["model"]
                .as_str(),
            Some("voice")
        );
        assert!(
            parse_fields("application/json", body, false)
                .await
                .is_none()
        );
        assert!(
            parse_fields(content, format!("{field}{field}{end}").into_bytes(), false)
                .await
                .is_none()
        );
        assert!(
            parse_fields(content, field.as_bytes().to_vec(), false)
                .await
                .is_none()
        );
    }
}
