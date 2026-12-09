//! Whether a caller may use a model: the policy stage.
//!
//! The settings choose one of two policies, and there is no default:
//!
//! - [`CedarAuthzen`] asks the Cedar policy service (`crates/cedar-pdp`) over the AuthZEN
//!   Authorization API on every gateway check and every server attempt. Anything other than a
//!   clear answer within the time limit refuses the request (see [`CedarAuthzen`]).
//! - [`AllowSignedIn`] lets every signed-in caller use every model that has a server group. It
//!   allows far more than a real policy would, so it must be chosen by name.
//!
//! # What is sent
//!
//! Each question is one AuthZEN evaluation request, built from the caller and the target:
//!
//! - **Subject**: type `user`. A caller with an access token is `issuer#subject`, the same user
//!   the audit log and the budgets name. agentgateway passes on an API key's metadata but nothing
//!   that identifies the key itself, and every key names its team, so a caller with an API key is
//!   `apikey:<team>`: all keys of one team are one subject, and policies should allow keys by
//!   team (`principal in Team::"..."`). Token users never have that form, because an issuer is a
//!   URL. The properties are `team` and `organization` when the caller has them, and `roles`
//!   (possibly empty).
//! - **Action**, from the request path (see [`action_for_path`]): `/v1/chat/completions` is
//!   `chat`, `/v1/embeddings` is `embeddings`, `/v1/messages` is `messages`, a KServe inference
//!   call (`/v2/models/{name}/infer`, optionally with `/versions/{version}` before `infer`) is
//!   `infer`, and KServe's model metadata and readiness paths (`/v2/models/{name}` and
//!   `/v2/models/{name}/ready`, with the same optional version) are `list`, because they only
//!   show that the model exists, as the model list does. Any other path that names a model is
//!   refused with 403 without asking, so a new kind of call cannot slip past the policies under
//!   another action's name.
//! - **Resource**: type `model`, the model's name as its id, and the properties `group` (its
//!   server group) and, at a server check only, `server` (the label of the server about to be
//!   tried).
//!
//! Requests that name no model (the model lists and KServe's server-level paths) reach no model
//! server, so they are allowed without asking; the model list will ask about each model itself.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::Error;
use crate::check::identity::{Caller, CallerKind};
use crate::check::input::Point;
use crate::check::pipeline::{PolicyDecision, PolicyStage, Refusal, Target, Verdict};
use crate::config::{CedarSettings, Policy};

/// The AuthZEN endpoint for one access question, under the policy service's URL.
pub const EVALUATION_PATH: &str = "/access/v1/evaluation";

/// The prefix of the subject id of a caller with an API key; the team follows.
pub const API_KEY_SUBJECT_PREFIX: &str = "apikey:";

/// The largest answer read from the policy service. Its answers are a few hundred bytes.
const MAX_ANSWER_BYTES: usize = 64 * 1024;

/// The longest policy version or reason accepted from the policy service, in bytes. Both are
/// short fixed texts; the limit keeps audit records small.
const MAX_POLICY_TEXT_BYTES: usize = 256;

/// Every signed-in caller may use every model that has a server group.
#[derive(Clone, Copy, Debug, Default)]
pub struct AllowSignedIn;

impl PolicyStage for AllowSignedIn {
    async fn authorize(
        &self,
        _caller: &Caller,
        _target: &Target<'_>,
    ) -> Result<PolicyDecision, Error> {
        Ok(Verdict::Allow.into())
    }
}

/// The policy the settings chose.
#[derive(Clone, Debug)]
pub enum ConfiguredPolicy {
    AllowSignedIn(AllowSignedIn),
    Cedar(CedarAuthzen),
}

impl ConfiguredPolicy {
    pub fn new(settings: &Policy) -> Result<Self, Error> {
        Ok(match settings {
            Policy::AllowSignedIn {} => Self::AllowSignedIn(AllowSignedIn),
            Policy::Cedar(settings) => Self::Cedar(CedarAuthzen::new(settings)?),
        })
    }
}

impl PolicyStage for ConfiguredPolicy {
    async fn authorize(
        &self,
        caller: &Caller,
        target: &Target<'_>,
    ) -> Result<PolicyDecision, Error> {
        match self {
            Self::AllowSignedIn(policy) => policy.authorize(caller, target).await,
            Self::Cedar(policy) => policy.authorize(caller, target).await,
        }
    }
}

/// Asks the Cedar policy service over AuthZEN (see the module documentation for what is sent).
///
/// Only an answer with status 200 whose body is a JSON object with a `decision` of `true` or
/// `false` and a `context.policy_version` text counts. `true` allows; `false` refuses with 403.
/// No answer within the time limit, a refused connection, any other status, a body that is not
/// such an object, or a body larger than 64 KiB is an error, which the pipeline turns into a 503
/// refusal: a request is never allowed because the policy service could not be asked.
///
/// The service is reached over plain HTTP, with no proxy and without following redirects, so it
/// must be on a private network, as the policy service itself requires.
#[derive(Clone, Debug)]
pub struct CedarAuthzen {
    client: reqwest::Client,
    endpoint: reqwest::Url,
    timeout: Duration,
}

impl CedarAuthzen {
    pub fn new(settings: &CedarSettings) -> Result<Self, Error> {
        let endpoint = settings.url()?.join(EVALUATION_PATH)?;
        let timeout = Duration::from_millis(settings.timeout_ms);
        let client = reqwest::Client::builder()
            // The policy service is on the private network; a proxy named in the environment
            // must not see or answer access questions.
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(timeout)
            .build()?;
        Ok(Self {
            client,
            endpoint,
            timeout,
        })
    }

    /// Sends one evaluation request and reads the decision.
    async fn ask(&self, request: &Value) -> Result<PolicyDecision, Error> {
        let mut response = self
            .client
            .post(self.endpoint.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(request)?)
            .send()
            .await?;
        let status = response.status();
        if status != reqwest::StatusCode::OK {
            return Err(format!(
                "the policy service answered with status {}",
                status.as_u16()
            )
            .into());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > MAX_ANSWER_BYTES {
                return Err("the policy service's answer is too large".into());
            }
            body.extend_from_slice(&chunk);
        }
        read_decision(&body)
    }
}

impl PolicyStage for CedarAuthzen {
    async fn authorize(
        &self,
        caller: &Caller,
        target: &Target<'_>,
    ) -> Result<PolicyDecision, Error> {
        let (Some(model), Some(group)) = (target.model, target.group) else {
            // Only the paths that need no model get here without one; they reach no model.
            return Ok(Verdict::Allow.into());
        };
        let Some(action) = action_for_path(target.path) else {
            return Ok(Verdict::Refuse(Refusal::new(
                403,
                "forbidden",
                "This kind of request is not allowed.",
                "the path is no action the policies decide",
            ))
            .into());
        };
        let request = evaluation_request(caller, action, model, group, target.point)?;
        match tokio::time::timeout(self.timeout, self.ask(&request)).await {
            Ok(decision) => decision,
            Err(_) => Err(format!(
                "the policy service did not answer within {} ms",
                self.timeout.as_millis()
            )
            .into()),
        }
    }
}

/// The policy action for a request path, or `None` for a path no action covers (see the module
/// documentation).
pub fn action_for_path(path: &str) -> Option<&'static str> {
    match path {
        "/v1/chat/completions" => Some("chat"),
        "/v1/embeddings" => Some("embeddings"),
        "/v1/messages" => Some("messages"),
        _ => kserve_action(path),
    }
}

/// The action for a KServe path naming a model.
fn kserve_action(path: &str) -> Option<&'static str> {
    let rest = path.strip_prefix("/v2/models/")?;
    let parts: Vec<&str> = rest.split('/').collect();
    let after_model = match parts.as_slice() {
        [model, rest @ ..] if !model.is_empty() => rest,
        _ => return None,
    };
    let after_version = match after_model {
        ["versions", version, rest @ ..] if !version.is_empty() => rest,
        other => other,
    };
    match after_version {
        [] | ["ready"] => Some("list"),
        ["infer"] => Some("infer"),
        _ => None,
    }
}

/// The AuthZEN evaluation request for `caller` doing `action` on `model` in `group`, at `point`.
pub fn evaluation_request(
    caller: &Caller,
    action: &str,
    model: &str,
    group: &str,
    point: &Point,
) -> Result<Value, Error> {
    let id = match (caller.kind, &caller.user, &caller.team) {
        (CallerKind::Token, Some(user), _) => user.clone(),
        (CallerKind::ApiKey, _, Some(team)) => format!("{API_KEY_SUBJECT_PREFIX}{team}"),
        // The identity stage never lets such a caller through; refuse rather than guess.
        _ => return Err("the caller has no user or team to ask the policy service about".into()),
    };
    let mut subject = Map::new();
    if let Some(team) = &caller.team {
        subject.insert("team".to_owned(), json!(team));
    }
    if let Some(org) = &caller.org {
        subject.insert("organization".to_owned(), json!(org));
    }
    subject.insert("roles".to_owned(), json!(caller.roles));
    let mut resource = Map::new();
    resource.insert("group".to_owned(), json!(group));
    if let Point::Server { label } = point {
        resource.insert("server".to_owned(), json!(label));
    }
    Ok(json!({
        "subject": {"type": "user", "id": id, "properties": subject},
        "action": {"name": action},
        "resource": {"type": "model", "id": model, "properties": resource},
    }))
}

/// Reads an evaluation answer's body (see [`CedarAuthzen`] for what counts).
pub fn read_decision(body: &[u8]) -> Result<PolicyDecision, Error> {
    // Read into typed fields rather than a JSON value: a value keeps only the last of two
    // members with the same name, so `{"decision": false, "decision": true}` could read as an
    // allow. Derived fields refuse a repeated name as an error, which refuses the request.
    // Derived fields would also read a JSON array by position, so first require the answer and
    // its context to be JSON objects.
    let shape: Value = serde_json::from_slice(body)
        .map_err(|_| "the policy service's answer is not a clear decision")?;
    if !matches!(&shape, Value::Object(top) if matches!(top.get("context"), Some(Value::Object(_))))
    {
        return Err("the policy service's answer is not a clear decision".into());
    }
    let answer: EvaluationAnswer = serde_json::from_slice(body)
        .map_err(|_| "the policy service's answer is not a clear decision")?;
    if !storable(&answer.context.policy_version) {
        return Err("the policy service's answer has no usable policy version".into());
    }
    if answer
        .context
        .reason
        .as_deref()
        .is_some_and(|reason| !storable(reason))
    {
        return Err("the policy service's reason is not usable text".into());
    }
    let verdict = if answer.decision {
        Verdict::Allow
    } else {
        Verdict::Refuse(Refusal::new(
            403,
            "forbidden",
            "You may not use this model.",
            "the policy does not allow the request",
        ))
    };
    Ok(PolicyDecision {
        verdict,
        policy_version: Some(answer.context.policy_version),
        policy_reason: answer.context.reason,
    })
}

/// The parts of an AuthZEN evaluation answer this service reads. Other members are ignored.
#[derive(Deserialize)]
struct EvaluationAnswer {
    decision: bool,
    context: AnswerContext,
}

#[derive(Deserialize)]
struct AnswerContext {
    policy_version: String,
    reason: Option<String>,
}

/// Short non-empty text Postgres can store.
fn storable(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_POLICY_TEXT_BYTES && !text.contains('\0')
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::post;

    use super::*;

    fn alice() -> Caller {
        Caller {
            kind: CallerKind::Token,
            user: Some("https://issuer#alice".to_owned()),
            team: Some("ml-platform".to_owned()),
            org: Some("acme".to_owned()),
            roles: vec!["researcher".to_owned()],
        }
    }

    fn api_key() -> Caller {
        Caller {
            kind: CallerKind::ApiKey,
            user: None,
            team: Some("batch".to_owned()),
            org: None,
            roles: Vec::new(),
        }
    }

    fn server() -> Point {
        Point::Server {
            label: "kserve-fraud-primary".to_owned(),
        }
    }

    #[test]
    fn paths_map_to_the_policy_services_actions() {
        for (path, action) in [
            ("/v1/chat/completions", Some("chat")),
            ("/v1/embeddings", Some("embeddings")),
            ("/v1/messages", Some("messages")),
            ("/v2/models/fraud-detector/infer", Some("infer")),
            ("/v2/models/fraud-detector/versions/2/infer", Some("infer")),
            ("/v2/models/fraud-detector", Some("list")),
            ("/v2/models/fraud-detector/ready", Some("list")),
            ("/v2/models/fraud-detector/versions/2", Some("list")),
            ("/v2/models/fraud-detector/versions/2/ready", Some("list")),
            ("/v1/completions", None),
            ("/v1/responses", None),
            ("/v1/chat/completions/extra", None),
            ("/v2/models/fraud-detector/generate", None),
            ("/v2/models/fraud-detector/", None),
            ("/v2/models/fraud-detector/versions//infer", None),
            ("/v2/models//infer", None),
            ("/v2/repository/index", None),
        ] {
            assert_eq!(action_for_path(path), action, "{path}");
        }
    }

    #[test]
    fn a_token_caller_is_their_user_and_the_server_is_sent_only_at_the_server_check() {
        let request = evaluation_request(
            &alice(),
            "infer",
            "fraud-detector",
            "kserve-fraud",
            &server(),
        )
        .expect("request");
        assert_eq!(
            request,
            json!({
                "subject": {"type": "user", "id": "https://issuer#alice", "properties": {
                    "team": "ml-platform", "organization": "acme", "roles": ["researcher"],
                }},
                "action": {"name": "infer"},
                "resource": {"type": "model", "id": "fraud-detector", "properties": {
                    "group": "kserve-fraud", "server": "kserve-fraud-primary",
                }},
            })
        );
        let request =
            evaluation_request(&alice(), "chat", "general-chat", "general", &Point::Gateway)
                .expect("request");
        assert_eq!(
            request["resource"]["properties"],
            json!({"group": "general"})
        );
    }

    #[test]
    fn an_api_key_caller_is_its_team() {
        let request = evaluation_request(
            &api_key(),
            "chat",
            "general-chat",
            "general",
            &Point::Gateway,
        )
        .expect("request");
        assert_eq!(
            request["subject"],
            json!({"type": "user", "id": "apikey:batch", "properties": {
                "team": "batch", "roles": [],
            }})
        );
        let nobody = Caller {
            team: None,
            ..api_key()
        };
        assert!(
            evaluation_request(&nobody, "chat", "m", "g", &Point::Gateway).is_err(),
            "a caller with nothing to name is an error, never a guess"
        );
    }

    #[test]
    fn answers_are_read_strictly() {
        let allowed = read_decision(
            br#"{"decision": true, "context": {"policy_version": "sha256:ab", "reason": "permitted"}}"#,
        )
        .expect("clear");
        assert_eq!(allowed.verdict, Verdict::Allow);
        assert_eq!(allowed.policy_version.as_deref(), Some("sha256:ab"));
        assert_eq!(allowed.policy_reason.as_deref(), Some("permitted"));
        let denied = read_decision(
            br#"{"decision": false, "context": {"policy_version": "sha256:ab", "reason": "no_permitting_policy"}}"#,
        )
        .expect("clear");
        match denied.verdict {
            Verdict::Refuse(refusal) => assert_eq!(refusal.status, 403),
            Verdict::Allow => panic!("a false decision allowed"),
        }
        let long = format!(
            r#"{{"decision": true, "context": {{"policy_version": "{}"}}}}"#,
            "x".repeat(300)
        );
        for unclear in [
            "not json",
            "[]",
            // Positional arrays in place of the answer or its context.
            r#"[true, {"policy_version": "v"}]"#,
            r#"{"decision": true, "context": ["v", "r"]}"#,
            r#"{"context": {"policy_version": "v"}}"#,
            r#"{"decision": "true", "context": {"policy_version": "v"}}"#,
            r#"{"decision": 1, "context": {"policy_version": "v"}}"#,
            r#"{"decision": true}"#,
            r#"{"decision": true, "context": {}}"#,
            r#"{"decision": true, "context": {"policy_version": ""}}"#,
            r#"{"decision": true, "context": {"policy_version": 7}}"#,
            r#"{"decision": true, "context": {"policy_version": "v", "reason": 7}}"#,
            long.as_str(),
            // A repeated member is never resolved by taking one of them.
            r#"{"decision": false, "decision": true, "context": {"policy_version": "v"}}"#,
            r#"{"decision": true, "context": {"policy_version": "v", "policy_version": "w"}}"#,
            r#"{"decision": true, "context": {"policy_version": "v"}, "context": {"policy_version": "v"}}"#,
            r#"{"decision": true, "context": {"policy_version": "v", "reason": "a", "reason": "b"}}"#,
        ] {
            assert!(read_decision(unclear.as_bytes()).is_err(), "{unclear}");
        }
    }

    #[test]
    fn a_large_but_valid_answer_from_many_matching_policies_is_read() {
        // What the policy service sends when many policies permit: 32 listed ids (its limit),
        // each as long as it allows (256 bytes), and a note that the list was cut.
        let ids: Vec<String> = (0..32)
            .map(|index| format!("permit-{index:03}-{}", "x".repeat(245)))
            .collect();
        let body = serde_json::to_vec(&json!({
            "decision": true,
            "context": {
                "policy_version": "sha256:ab",
                "reason": "permitted",
                "policies": ids,
                "policies_truncated": true,
            },
        }))
        .expect("serializes");
        assert!(body.len() < MAX_ANSWER_BYTES, "{}", body.len());
        let decision = read_decision(&body).expect("clear");
        assert_eq!(decision.verdict, Verdict::Allow);
    }

    /// How the fake policy service answers.
    #[derive(Clone)]
    enum Answer {
        Status(StatusCode, &'static str),
        /// A redirect to a path on the same service that answers with an allow.
        Redirect(StatusCode),
        Slow(Duration),
    }

    /// A fake policy service that answers every evaluation as told and records the bodies.
    struct FakeService {
        address: std::net::SocketAddr,
        bodies: Arc<Mutex<Vec<Value>>>,
        _task: tokio::task::JoinHandle<()>,
    }

    async fn fake_service(answer: Answer) -> FakeService {
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route(
                EVALUATION_PATH,
                post(
                    |State((answer, bodies)): State<(Answer, Arc<Mutex<Vec<Value>>>)>,
                     body: Bytes| async move {
                        bodies
                            .lock()
                            .unwrap()
                            .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                        match answer {
                            Answer::Status(status, body) => (status, body).into_response(),
                            Answer::Redirect(status) => {
                                (status, [("location", "/allow")], "").into_response()
                            }
                            Answer::Slow(delay) => {
                                tokio::time::sleep(delay).await;
                                (StatusCode::OK, ALLOW).into_response()
                            }
                        }
                    },
                ),
            )
            .route(
                "/allow",
                axum::routing::any(|| async { (StatusCode::OK, ALLOW) }),
            )
            .with_state((answer, bodies.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        FakeService {
            address,
            bodies,
            _task: task,
        }
    }

    const ALLOW: &str =
        r#"{"decision": true, "context": {"policy_version": "sha256:v1", "reason": "permitted"}}"#;

    fn stage(address: std::net::SocketAddr) -> CedarAuthzen {
        CedarAuthzen::new(&CedarSettings {
            url: format!("http://{address}"),
            timeout_ms: 150,
        })
        .expect("stage")
    }

    async fn ask(stage: &CedarAuthzen, path: &str) -> Result<PolicyDecision, Error> {
        stage
            .authorize(
                &alice(),
                &Target {
                    point: &server(),
                    path,
                    model: Some("fraud-detector"),
                    group: Some("kserve-fraud"),
                },
            )
            .await
    }

    #[tokio::test]
    async fn an_allow_from_the_service_allows_and_names_the_policy_version() {
        let service = fake_service(Answer::Status(StatusCode::OK, ALLOW)).await;
        let decision = ask(&stage(service.address), "/v2/models/fraud-detector/infer")
            .await
            .expect("answered");
        assert_eq!(decision.verdict, Verdict::Allow);
        assert_eq!(decision.policy_version.as_deref(), Some("sha256:v1"));
        let bodies = service.bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["action"]["name"], "infer");
        assert_eq!(
            bodies[0]["resource"]["properties"]["server"],
            "kserve-fraud-primary"
        );
    }

    #[tokio::test]
    async fn a_deny_from_the_service_refuses_with_403() {
        let service = fake_service(Answer::Status(
            StatusCode::OK,
            r#"{"decision": false, "context": {"policy_version": "sha256:v1", "reason": "no_permitting_policy"}}"#,
        ))
        .await;
        let decision = ask(&stage(service.address), "/v2/models/fraud-detector/infer")
            .await
            .expect("answered");
        match decision.verdict {
            Verdict::Refuse(refusal) => assert_eq!(refusal.status, 403),
            Verdict::Allow => panic!("allowed"),
        }
        assert_eq!(
            decision.policy_reason.as_deref(),
            Some("no_permitting_policy")
        );
    }

    #[tokio::test]
    async fn every_unclear_answer_or_failure_is_an_error() {
        for answer in [
            Answer::Status(StatusCode::INTERNAL_SERVER_ERROR, ALLOW),
            Answer::Status(StatusCode::BAD_REQUEST, ALLOW),
            // Redirects are not followed, even to an allow.
            Answer::Redirect(StatusCode::FOUND),
            Answer::Redirect(StatusCode::TEMPORARY_REDIRECT),
            Answer::Status(StatusCode::OK, "{not json"),
            Answer::Status(StatusCode::OK, r#"{"context": {"policy_version": "v"}}"#),
            Answer::Status(StatusCode::OK, r#"{"decision": true}"#),
            Answer::Slow(Duration::from_millis(400)),
        ] {
            let service = fake_service(answer).await;
            let started = std::time::Instant::now();
            let result = ask(&stage(service.address), "/v1/chat/completions").await;
            assert!(result.is_err(), "{result:?}");
            assert!(
                started.elapsed() < Duration::from_millis(350),
                "an answer is waited for at most the time limit"
            );
        }
    }

    #[tokio::test]
    async fn a_service_that_is_down_is_an_error() {
        // A port that was just in use and is now closed refuses connections.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        drop(listener);
        let result = ask(&stage(address), "/v1/chat/completions").await;
        assert!(result.is_err(), "{result:?}");
    }

    #[tokio::test]
    async fn requests_without_a_model_or_without_an_action_do_not_ask() {
        let service = fake_service(Answer::Status(StatusCode::OK, ALLOW)).await;
        let stage = stage(service.address);
        let decision = stage
            .authorize(
                &alice(),
                &Target {
                    point: &Point::Gateway,
                    path: "/v1/models",
                    model: None,
                    group: None,
                },
            )
            .await
            .expect("decided");
        assert_eq!(decision.verdict, Verdict::Allow);
        let decision = ask(&stage, "/v1/completions").await.expect("decided");
        match decision.verdict {
            Verdict::Refuse(refusal) => assert_eq!(refusal.status, 403),
            Verdict::Allow => panic!("a path no action covers was allowed"),
        }
        assert!(service.bodies.lock().unwrap().is_empty());
    }
}
