//! Sending each model to its own server group through one entry point, with a check before every
//! server attempt.
//!
//! agentgateway's `llm` section chooses a server by the model named in the request body, but its
//! models accept no backend-level `extAuthz`, so nothing could check each server attempt. The
//! general `routes` form accepts backend-level `extAuthz` on every provider of an `ai` backend,
//! but routes match only on the path, headers, query and method.
//!
//! The two are joined by a gateway-level `extAuthz` check. Gateway-level policies run before a
//! route is chosen, and headers set by an allowing answer are visible to route matching. The check
//! receives the requested model (computed from the body by a CEL expression, or read from a KServe
//! path), answers with a header naming the model's server group, and refuses models that belong to
//! no group. Each group is a route matching that header, whose `ai` backend lists the group's
//! servers with a backend-level check carrying the server's label.
//!
//! Sign-in also happens at the gateway level, before the check, so the check sees the caller's
//! verified identity. `jwtAuth` and `apiKey` both run in `optional` mode, each reading its own
//! header (`Authorization: Bearer` for tokens, `x-api-key` for keys): a credential that is sent
//! must be valid, so an invalid token or an unknown key is refused with 401 before the check.
//! Neither can be strict, because each would then refuse every request signed in the other way. A
//! request with no credential at all, or with both a token and a key, reaches the check, which
//! refuses it with 401, as it refuses a token that is not an access token.

use std::time::Duration;

use behaviour_tests::ext_authz::{
    Decision, ExtAuthzServer, checked_header, checked_metadata, checked_path, context_value,
};
use behaviour_tests::gateway::{ADMIN_PORT, API_KEY_HEADER, Gateway, LISTENER_PORT};
use behaviour_tests::issuer::{
    ACCESS_TOKEN_TYPE, DEFAULT_AUDIENCE, TokenIssuer, mint_with_public_key_as_secret,
};
use behaviour_tests::kserve::KServeServer;
use behaviour_tests::model_server::{INPUT_TOKENS, ModelServer, REPLY_TEXT};
use behaviour_tests::otlp::{OtlpLogsReceiver, int_attribute, string_attribute};
use behaviour_tests::wait::{Gate, poll_until};
use envoy_types::ext_authz::v3::pb::CheckRequest;
use opentelemetry_proto::tonic::logs::v1::LogRecord;
use reqwest::{RequestBuilder, StatusCode};
use serde_json::{Value, json};

use crate::api_key_metadata::sha256_reference;
use crate::kserve::{INFER_PATH, JSON_BODY, assert_inference_reply, binary_body};
use crate::report_support::{COST_FIELD, assert_cost, parse_cost, wait_for_otlp_records};
use crate::support::{open_once_out_of_rotation, send, with_long_eviction};

/// The header the gateway check sets to name the requested model's server group.
const GROUP_HEADER: &str = "x-agw-plus-model-group";

/// The metadata entry both checks put the requested model in.
const METADATA_ENTRY: &str = "agw-plus";

/// The metadata entry the checks get a verified token's claims in; `jwt` is null when the request
/// carries no verified token.
const TOKEN_ENTRY: &str = "agw-plus-token";

/// The metadata entry carrying a verified token's type header. agentgateway leaves it out when the
/// token has no type, so a token without a type still shows its claims in `TOKEN_ENTRY`.
const TOKEN_TYPE_ENTRY: &str = "agw-plus-token-type";

/// The metadata entry the checks get a verified API key's metadata in; `apiKey` is null when the
/// request carries no verified key.
const KEY_ENTRY: &str = "agw-plus-key";

/// The token type header, read from the raw token. `jwtAuth` has already verified the signature
/// whenever `jwt` is set.
const TOKEN_TYPE_EXPRESSION: &str =
    r#"unvalidatedJwtPayload("x." + jwt.rawToken.unredacted().split(".")[0] + ".x").typ"#;

/// The token types the gateway check accepts from an issuer unless that issuer is configured
/// otherwise: access tokens (RFC 9068). `None` stands for a token without a type.
const DEFAULT_ACCEPTED_TOKEN_TYPES: &[Option<&str>] = &[Some("at+jwt"), Some("application/at+jwt")];

/// The token types the gateway check accepts from `issuer`. The deployment sets this per issuer,
/// so an issuer that sets no type can be configured to accept `None`; every issuer in these tests
/// uses the default.
fn accepted_token_types(_issuer: &str) -> &'static [Option<&'static str>] {
    DEFAULT_ACCEPTED_TOKEN_TYPES
}

/// An API key the gateway accepts, stored only as its hash, with the team it is charged to.
const API_KEY: &str = "agw-plus-model-groups-test-key";
const API_KEY_TEAM: &str = "blue";

/// An API key agentgateway knows but whose metadata names no team; the gateway check refuses it.
const API_KEY_WITHOUT_TEAM: &str = "agw-plus-model-groups-key-without-team";

/// An API key whose metadata names an empty team; the gateway check refuses it too.
const API_KEY_WITH_EMPTY_TEAM: &str = "agw-plus-model-groups-key-with-empty-team";

/// The body the gateway check refuses a request without a verified identity with.
const SIGN_IN_BODY: &str = "sign in with an access token or an API key";

/// The check timeout this deployment uses.
const CHECK_TIMEOUT: &str = "300ms";

const MODEL_A: &str = "model-a";
const MODEL_B: &str = "model-b";
/// An embedding model, priced so its cost appears in the request's log record.
const MODEL_E: &str = "model-e";
/// A KServe model, named in the request path rather than the body.
const MODEL_K: &str = "fraud-detector";
const GROUP_A: &str = "group-a";
const GROUP_B: &str = "group-b";
const GROUP_E: &str = "group-e";
const GROUP_K: &str = "group-k";

/// The price of `MODEL_E` in dollars per million input tokens.
const MODEL_E_DOLLARS_PER_MILLION_INPUT_TOKENS: u64 = 2;

/// The header the gateway check sets to a new id for each request, which links the request's
/// cost report to the audit records of all its checks.
const REQUEST_ID_HEADER: &str = "x-agw-plus-request-id";

/// The access log field that carries the request id.
const REQUEST_ID_FIELD: &str = "agw_plus.request_id";

/// Labels of the servers, sent with each server check.
const A_PRIMARY: &str = "a-primary";
const A_FALLBACK: &str = "a-fallback";
const B_ONLY: &str = "b-only";
const E_ONLY: &str = "e-only";
const K_ONLY: &str = "k-only";

/// The body the gateway check refuses an unknown model with.
const UNKNOWN_MODEL_BODY: &str = "no server group serves this model";

/// The body the gateway check refuses a request that names no model with, unless its path is one
/// of `PATHS_WITHOUT_A_MODEL`.
const NO_MODEL_BODY: &str = "this request names no model";

/// The body the gateway check refuses a request with when its body is larger than the gateway
/// holds before choosing a route.
const BODY_TOO_LARGE_BODY: &str = "the request body is too large";

/// The exact paths a request may use without naming a model: the model lists and KServe's
/// server-level health and metadata paths. Each has an exact-path route to the companion service.
const PATHS_WITHOUT_A_MODEL: [&str; 5] = [
    "/v1/models",
    "/models",
    "/v2",
    "/v2/health/live",
    "/v2/health/ready",
];

/// KServe paths that name a model: `/v2/models/{name}` and everything under it, such as
/// `/v2/models/{name}/infer` and `/v2/models/{name}/versions/{version}/ready`.
const KSERVE_MODEL_PREFIX: &str = "/v2/models/";

/// What the gateway check does.
///
/// It first requires a verified identity: an access token or a known API key, not both. A request
/// without one, or with both, is refused with 401, and so is a verified token that is not an
/// access token. A request whose body was too large for the gateway to hold is then refused with
/// 413.
///
/// It then maps the requested model to its server group and names the group in a header,
/// replacing any value the caller sent, and gives the request a new id; or refuses a model that
/// has no group. The model comes from the body, or from the path for KServe.
///
/// A request that names no model is allowed only on the exact paths in `PATHS_WITHOUT_A_MODEL`,
/// and then with the group and request id headers removed, so a group header the caller forged
/// can never choose a group route.
fn gateway_check(check: &CheckRequest) -> Decision {
    if !has_verified_identity(check) {
        return Decision::Deny {
            status: 401,
            body: SIGN_IN_BODY.to_owned(),
        };
    }
    if checked_metadata(check, METADATA_ENTRY).is_some_and(|entry| entry["bodyTooLarge"] == true) {
        return Decision::Deny {
            status: 413,
            body: BODY_TOO_LARGE_BODY.to_owned(),
        };
    }
    let group = match requested_model(check).as_deref() {
        Some(MODEL_A) => GROUP_A,
        Some(MODEL_B) => GROUP_B,
        Some(MODEL_E) => GROUP_E,
        Some(MODEL_K) => GROUP_K,
        Some(_) => {
            return Decision::Deny {
                status: 404,
                body: UNKNOWN_MODEL_BODY.to_owned(),
            };
        }
        None if checked_path(check).is_some_and(|path| PATHS_WITHOUT_A_MODEL.contains(&path)) => {
            return Decision::AllowRemovingHeaders(vec![
                GROUP_HEADER.to_owned(),
                REQUEST_ID_HEADER.to_owned(),
            ]);
        }
        None => {
            return Decision::Deny {
                status: 400,
                body: NO_MODEL_BODY.to_owned(),
            };
        }
    };
    Decision::AllowWithHeadersAndNewId {
        headers: vec![(GROUP_HEADER.to_owned(), group.to_owned())],
        id_header: REQUEST_ID_HEADER.to_owned(),
    }
}

/// True when the check carries either a verified access token or a verified API key with a
/// team, but not both.
fn has_verified_identity(check: &CheckRequest) -> bool {
    let key = checked_metadata(check, KEY_ENTRY).filter(|key| key["apiKey"].is_object());
    if let Some(token) = verified_token(check) {
        // A token whose type its issuer is not configured to accept is refused.
        if key.is_some() {
            return false;
        }
        let issuer = token["claims"]["iss"].as_str().unwrap_or_default();
        let typ = checked_metadata(check, TOKEN_TYPE_ENTRY);
        let typ = typ.as_ref().and_then(|entry| entry["typ"].as_str());
        return accepted_token_types(issuer).contains(&typ);
    }
    // A key counts only with a non-empty team, because every charge needs a team to attribute.
    key.is_some_and(|key| {
        key["apiKey"]["team"]
            .as_str()
            .is_some_and(|team| !team.is_empty())
    })
}

/// The verified token's entry, if the request carries one: `jwt` is null without one.
fn verified_token(check: &CheckRequest) -> Option<Value> {
    checked_metadata(check, TOKEN_ENTRY).filter(|token| token["claims"].is_object())
}

/// The model a request names. Under `/v2/` (KServe) it comes only from the path
/// `/v2/models/{name}/...`, never from the body, so the gateway check and the server check, which
/// reads the same path segment, always see the same model; any other KServe path names no model.
/// Elsewhere it comes from the body.
fn requested_model(check: &CheckRequest) -> Option<String> {
    let path = checked_path(check).unwrap_or_default();
    if path == "/v2" || path.starts_with("/v2/") {
        let rest = path.strip_prefix(KSERVE_MODEL_PREFIX)?;
        let name = rest.split(['/', '?']).next().unwrap_or_default();
        return (!name.is_empty()).then(|| name.to_owned());
    }
    checked_model(check)
}

/// The requested model a check received in its metadata, if any.
fn checked_model(check: &CheckRequest) -> Option<String> {
    let metadata = checked_metadata(check, METADATA_ENTRY)?;
    metadata["model"].as_str().map(str::to_owned)
}

/// An `extAuthz` policy calling `authz` with the deployment's timeout, the static `context`, and
/// the requested model computed by the CEL expression `model`.
fn check_policy(authz: &ExtAuthzServer, context: Value, model: &str) -> Value {
    check_policy_at(&authz.address_from_gateway(), context, model)
}

/// Like [`check_policy`], calling the authorization service at `host` (`host:port`), with the
/// default failure mode, which refuses the request when the service fails.
///
/// Every check also gets the caller's verified identity: the gateway check to decide sign-in, and
/// the server check to apply Cedar policies and budgets for that caller on each attempt.
fn check_policy_at(host: &str, context: Value, model: &str) -> Value {
    check_policy_with_entry(host, context, &format!("{{'model': {model}}}"))
}

/// Like [`check_policy_at`], with the whole model entry written as the CEL expression `entry`.
fn check_policy_with_entry(host: &str, context: Value, entry: &str) -> Value {
    json!({
        "host": host,
        "protocol": {"grpc": {
            "context": context,
            "metadata": {
                METADATA_ENTRY: entry,
                TOKEN_ENTRY: "{'claims': jwt}",
                TOKEN_TYPE_ENTRY: format!("{{'typ': {TOKEN_TYPE_EXPRESSION}}}"),
                KEY_ENTRY: "{'apiKey': apiKey}",
            },
        }},
        "policies": {"http": {"requestTimeout": CHECK_TIMEOUT}},
    })
}

/// The gateway check's model entry, as in the example configuration: the model from the body,
/// or, when the body is larger than the gateway holds before choosing a route (`request.body` is
/// then left out), a mark that the body is too large.
const GATEWAY_MODEL_ENTRY: &str =
    "has(request.body) ? {'model': json(request.body).model} : {'bodyTooLarge': true}";

/// The gateway-level `extAuthz` policy: it sends the model from the body, or the mark that the
/// body is too large, and the verified identity, if any, in the check's metadata.
fn gateway_check_policy(host: &str) -> Value {
    check_policy_with_entry(host, json!({"check": "gateway"}), GATEWAY_MODEL_ENTRY)
}

/// One OpenAI-compatible server in a group that serves chat completions, with the server check
/// carrying its label.
fn provider(label: &str, server: &ModelServer, server_checks: &ExtAuthzServer) -> Value {
    provider_with_formats(label, server, server_checks, &["completions"])
}

/// Like [`provider`], for a server that accepts the API `formats` listed.
fn provider_with_formats(
    label: &str,
    server: &ModelServer,
    server_checks: &ExtAuthzServer,
    formats: &[&str],
) -> Value {
    let formats: Vec<Value> = formats
        .iter()
        .map(|format| json!({"type": format}))
        .collect();
    json!({
        "name": label,
        "provider": {"custom": {"formats": formats}},
        "hostOverride": server.address_from_gateway(),
        "policies": {"extAuthz": check_policy(
            server_checks,
            json!({"server": label}),
            // After a route is chosen, the gateway has parsed the body as an LLM request.
            "llm.requestModel",
        )},
    })
}

/// A route for one server group: it matches the group header, retries a failed attempt up to
/// twice, and sends requests to the group's servers. `priorities` lists the servers in order of preference;
/// a later entry is used only when the earlier ones fail.
fn group_route(group: &str, priorities: Vec<Vec<Value>>) -> Value {
    let groups: Vec<Value> = priorities
        .into_iter()
        .map(|providers| json!({"providers": providers}))
        .collect();
    json!({
        "name": group,
        "matches": [{
            "path": {"pathPrefix": "/v1/"},
            "headers": [{"name": GROUP_HEADER, "value": {"exact": group}}],
        }],
        // Two retries, because a failed server can still be chosen for the first retry; see
        // `server_check_runs_before_every_attempt_including_retries_and_failover`.
        "policies": {
            "retry": {"attempts": 2, "codes": [500, 502, 503, 504]},
            // Without these, an `ai` backend on a route parses every request as a chat
            // completion. Keys are path suffixes.
            "ai": {"routes": {
                "/v1/chat/completions": "completions",
                "/v1/embeddings": "embeddings",
            }},
        },
        "backends": [{"ai": {"groups": groups}}],
    })
}

/// A route for a KServe server group: it matches the group header under `/v2/` and passes
/// requests to the group's one server unchanged, with the server check carrying its label and
/// the model from the path.
fn kserve_group_route(
    group: &str,
    label: &str,
    server: &KServeServer,
    checks: &ExtAuthzServer,
) -> Value {
    json!({
        "name": group,
        "matches": [{
            "path": {"pathPrefix": "/v2/"},
            "headers": [{"name": GROUP_HEADER, "value": {"exact": group}}],
        }],
        "policies": {"retry": {"attempts": 2, "codes": [500, 502, 503, 504]}},
        "backends": [{"ai": {"groups": [{"providers": [{
            "name": label,
            "provider": {"custom": {}},
            "hostOverride": server.address_from_gateway(),
            "policies": {
                "ai": {"routes": {"*": "passthrough"}},
                // `/v2/models/{name}/...`: the name is the fourth part of the path.
                "extAuthz": check_policy(
                    checks,
                    json!({"server": label}),
                    "request.path.split('/')[3]",
                ),
            },
        }]}]}}],
    })
}

/// A gateway with four server groups behind one listener, and the fakes it calls.
struct Setup {
    gateway: Gateway,
    gateway_checks: ExtAuthzServer,
    server_checks: ExtAuthzServer,
    logs: OtlpLogsReceiver,
    a_primary: ModelServer,
    a_fallback: ModelServer,
    b_only: ModelServer,
    e_only: ModelServer,
    k_only: KServeServer,
    /// Stands in for the companion service, which serves the paths that name no model, behind
    /// exact-path routes.
    model_list: ModelServer,
    issuer: TokenIssuer,
    /// A valid access token from `issuer`, sent with every request unless a test says otherwise.
    token: String,
}

impl Setup {
    async fn start() -> Self {
        Self::start_with(json!({})).await
    }

    /// Starts the gateway with `frontend_policies` added to its `frontendPolicies` section.
    async fn start_with(frontend_policies: Value) -> Self {
        Self::start_with_gateway_check(frontend_policies, None).await
    }

    /// Starts the gateway with `frontend_policies` added to its `frontendPolicies` section. The
    /// gateway check calls `gateway_check_host` when given, instead of `gateway_checks`.
    async fn start_with_gateway_check(
        mut frontend_policies: Value,
        gateway_check_host: Option<String>,
    ) -> Self {
        let gateway_checks = ExtAuthzServer::start_answering(gateway_check)
            .await
            .expect("start gateway check service");
        let gateway_check_host =
            gateway_check_host.unwrap_or_else(|| gateway_checks.address_from_gateway());
        let server_checks = ExtAuthzServer::start()
            .await
            .expect("start server check service");
        let a_primary = ModelServer::start().await.expect("start a-primary");
        let a_fallback = ModelServer::start().await.expect("start a-fallback");
        let b_only = ModelServer::start().await.expect("start b-only");
        let e_only = ModelServer::start().await.expect("start e-only");
        let k_only = KServeServer::start().await.expect("start k-only");
        let model_list = ModelServer::start().await.expect("start model list server");
        let issuer = TokenIssuer::start().await.expect("start token issuer");
        let token = issuer.access_token("alice").expect("mint access token");
        let logs = OtlpLogsReceiver::start().await.expect("start log receiver");
        // Every request's log record carries the id the gateway check gave it.
        frontend_policies["accessLog"] = json!({
            "add": {REQUEST_ID_FIELD: format!("request.headers[\"{REQUEST_ID_HEADER}\"]")},
            "otlp": {"host": logs.url_from_gateway().trim_start_matches("http://"), "protocol": "grpc"},
        });
        let gateway = Gateway::start(json!({
            "config": {
                // Open to the test, so it can see when a failing server is out of rotation.
                "adminAddr": format!("0.0.0.0:{ADMIN_PORT}"),
                // Prices are per million tokens, as decimal text, under `custom`, the provider
                // name agentgateway reports for `custom` providers.
                "modelCatalog": [{"inline": {"providers": {"custom": {"models": {
                    MODEL_E: {
                        "endpoints": ["embeddings"],
                        "rates": {"input": MODEL_E_DOLLARS_PER_MILLION_INPUT_TOKENS.to_string()},
                    },
                }}}}}],
            },
            "frontendPolicies": frontend_policies,
            "gateways": {"default": {
                "port": LISTENER_PORT,
                // Sign-in runs before the check, which then sees the verified identity. See the
                // module comment for why these modes.
                "jwtAuth": {
                    "mode": "optional",
                    "issuer": issuer.issuer(),
                    "audiences": [DEFAULT_AUDIENCE],
                    "jwks": {"url": issuer.jwks_url_from_gateway()},
                },
                "apiKey": {
                    "mode": "optional",
                    "location": {"header": {"name": API_KEY_HEADER}},
                    "keys": [
                        {
                            "keyHash": sha256_reference(API_KEY),
                            "metadata": {"team": API_KEY_TEAM},
                        },
                        {
                            "keyHash": sha256_reference(API_KEY_WITHOUT_TEAM),
                            "metadata": {"name": "a key nobody assigned to a team"},
                        },
                        {
                            "keyHash": sha256_reference(API_KEY_WITH_EMPTY_TEAM),
                            "metadata": {"team": ""},
                        },
                    ],
                },
                // Runs before a route is chosen, so the header it sets can choose the route.
                "extAuthz": gateway_check_policy(&gateway_check_host),
            }},
            "routes": [
                {
                    "name": "model-list",
                    "matches": PATHS_WITHOUT_A_MODEL
                        .map(|path| json!({"path": {"exact": path}})),
                    "backends": [{"host": model_list.address_from_gateway()}],
                },
                group_route(GROUP_A, vec![
                    vec![with_long_eviction(provider(A_PRIMARY, &a_primary, &server_checks))],
                    vec![provider(A_FALLBACK, &a_fallback, &server_checks)],
                ]),
                group_route(GROUP_B, vec![
                    vec![provider(B_ONLY, &b_only, &server_checks)],
                ]),
                group_route(GROUP_E, vec![
                    vec![provider_with_formats(
                        E_ONLY,
                        &e_only,
                        &server_checks,
                        &["completions", "embeddings"],
                    )],
                ]),
                kserve_group_route(GROUP_K, K_ONLY, &k_only, &server_checks),
            ],
        }))
        .await
        .expect("start gateway");
        Self {
            gateway,
            gateway_checks,
            server_checks,
            logs,
            a_primary,
            a_fallback,
            b_only,
            e_only,
            k_only,
            model_list,
            issuer,
            token,
        }
    }

    /// A `method` request to `path` on the gateway, signed in with the default access token.
    fn request(&self, method: reqwest::Method, path: &str) -> RequestBuilder {
        self.anonymous(method, path).bearer_auth(&self.token)
    }

    /// A `method` request to `path` on the gateway without credentials.
    fn anonymous(&self, method: reqwest::Method, path: &str) -> RequestBuilder {
        self.gateway
            .client()
            .request(method, self.gateway.url(path))
    }

    fn get(&self, path: &str) -> RequestBuilder {
        self.request(reqwest::Method::GET, path)
    }

    fn post(&self, path: &str) -> RequestBuilder {
        self.request(reqwest::Method::POST, path)
    }

    /// Sends a chat completion request for `model`, optionally with a group header of the
    /// caller's own.
    async fn chat(&self, model: &str, group_header: Option<&str>) -> (StatusCode, String) {
        self.chat_with_message(model, "Hello", group_header).await
    }

    /// Sends a chat completion request for `model` built on `request`, which carries the
    /// credentials and headers under test.
    async fn chat_as(&self, request: RequestBuilder, model: &str) -> (StatusCode, String) {
        let body = json!({"model": model, "messages": [{"role": "user", "content": "Hello"}]});
        send(request.json(&body)).await
    }

    /// Sends a chat completion request for `model` with `message` as the user's message.
    async fn chat_with_message(
        &self,
        model: &str,
        message: &str,
        group_header: Option<&str>,
    ) -> (StatusCode, String) {
        let mut request = self.post("/v1/chat/completions").json(&json!({
            "model": model,
            "messages": [{"role": "user", "content": message}],
        }));
        if let Some(group) = group_header {
            request = request.header(GROUP_HEADER, group);
        }
        send(request).await
    }

    /// The `(server label, model)` pairs of the server checks so far, oldest first.
    fn server_checks(&self) -> Vec<(String, String)> {
        self.server_checks
            .checks()
            .iter()
            .map(|check| {
                (
                    context_value(check, "server")
                        .unwrap_or("(none)")
                        .to_owned(),
                    checked_model(check).unwrap_or_else(|| "(none)".to_owned()),
                )
            })
            .collect()
    }

    /// The number of requests each server has received: a-primary, a-fallback, b-only, e-only.
    fn server_requests(&self) -> [usize; 4] {
        [
            self.a_primary.request_count(),
            self.a_fallback.request_count(),
            self.b_only.request_count(),
            self.e_only.request_count(),
        ]
    }

    /// The request id each server check saw, oldest first.
    fn server_check_ids(&self) -> Vec<String> {
        self.server_checks
            .checks()
            .iter()
            .map(|check| {
                checked_header(check, REQUEST_ID_HEADER)
                    .unwrap_or("(none)")
                    .to_owned()
            })
            .collect()
    }
}

fn pair(label: &str, model: &str) -> (String, String) {
    (label.to_owned(), model.to_owned())
}

fn assert_reply(status: StatusCode, body: &str, what: &str) {
    assert_eq!(status, StatusCode::OK, "{what}; body: {body}");
    let reply: Value = serde_json::from_str(body).expect("reply is JSON");
    assert_eq!(
        reply["choices"][0]["message"]["content"], REPLY_TEXT,
        "{what}; body: {body}"
    );
}

/// Two models sent to the same address reach two different server groups, each server attempt
/// is checked once with the server's label and the model, and a model that belongs to no group
/// is refused before any server is called, even with a valid group header forged by the caller.
/// A group header sent by the caller is replaced, so a caller cannot pick another model's
/// servers.
#[tokio::test(flavor = "multi_thread")]
async fn each_model_reaches_its_own_server_group_through_one_entry_point() {
    let setup = Setup::start().await;

    let (status, body) = setup.chat(MODEL_A, None).await;
    assert_reply(status, &body, MODEL_A);
    assert_eq!(
        setup.server_requests(),
        [1, 0, 0, 0],
        "{MODEL_A} went elsewhere"
    );

    let (status, body) = setup.chat(MODEL_B, None).await;
    assert_reply(status, &body, MODEL_B);
    assert_eq!(
        setup.server_requests(),
        [1, 0, 1, 0],
        "{MODEL_B} went elsewhere"
    );

    // The caller names group A and sends its own request id, but the gateway check replaces both.
    let forged = setup
        .post("/v1/chat/completions")
        .header(GROUP_HEADER, GROUP_A)
        .header(REQUEST_ID_HEADER, "chosen-by-the-caller");
    let (status, body) = setup.chat_as(forged, MODEL_B).await;
    assert_reply(status, &body, "model B with a forged group header");
    assert_eq!(
        setup.server_requests(),
        [1, 0, 2, 0],
        "the caller's own group header chose the servers"
    );
    let forwarded = setup.b_only.requests();
    let forwarded_groups: Vec<_> = forwarded[1].headers.get_all(GROUP_HEADER).iter().collect();
    assert_eq!(
        forwarded_groups,
        vec![GROUP_B],
        "the caller's group header was kept alongside the check's"
    );
    let issued_id = setup.gateway_checks.issued_ids()[2].clone();
    let forwarded_ids: Vec<_> = forwarded[1]
        .headers
        .get_all(REQUEST_ID_HEADER)
        .iter()
        .collect();
    assert_eq!(
        forwarded_ids,
        vec![issued_id.as_str()],
        "the server should receive only the id the gateway check issued"
    );
    let records = wait_for_otlp_records(&setup.logs, 3).await;
    let ids_in_records: Vec<_> = records
        .iter()
        .filter_map(|record| string_attribute(record, REQUEST_ID_FIELD))
        .collect();
    assert!(
        ids_in_records.contains(&issued_id.as_str())
            && !ids_in_records.contains(&"chosen-by-the-caller"),
        "the log records should carry the issued id, not the caller's: {ids_in_records:?}"
    );

    let (status, body) = setup.chat("model-without-a-group", Some(GROUP_A)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown model; body: {body}");
    assert_eq!(body, UNKNOWN_MODEL_BODY);
    assert_eq!(
        setup.server_requests(),
        [1, 0, 2, 0],
        "a model without a group reached a server through a forged group header"
    );

    // One gateway check per request, each seeing the model the caller asked for.
    let gateway_checks = setup.gateway_checks.checks();
    let checked_models: Vec<_> = gateway_checks.iter().map(checked_model).collect();
    assert_eq!(
        checked_models,
        [MODEL_A, MODEL_B, MODEL_B, "model-without-a-group"]
            .map(|model| Some(model.to_owned()))
            .to_vec()
    );
    assert!(
        gateway_checks
            .iter()
            .all(|check| context_value(check, "check") == Some("gateway"))
    );

    // One server check per attempt, after the group header was set.
    assert_eq!(
        setup.server_checks(),
        vec![
            pair(A_PRIMARY, MODEL_A),
            pair(B_ONLY, MODEL_B),
            pair(B_ONLY, MODEL_B),
        ]
    );
    let server_checks = setup.server_checks.checks();
    let checked_groups: Vec<_> = server_checks
        .iter()
        .map(|check| checked_header(check, GROUP_HEADER))
        .collect();
    assert_eq!(
        checked_groups,
        vec![Some(GROUP_A), Some(GROUP_B), Some(GROUP_B)]
    );

    // The model each server received is the one its checks authorised, not just the right server.
    let delivered = |server: &ModelServer| -> Vec<String> {
        server
            .requests()
            .iter()
            .map(|request| {
                let body: serde_json::Value =
                    serde_json::from_slice(&request.body).expect("a JSON request body");
                body["model"].as_str().unwrap_or_default().to_owned()
            })
            .collect()
    };
    assert_eq!(delivered(&setup.a_primary), vec![MODEL_A]);
    assert_eq!(delivered(&setup.b_only), vec![MODEL_B, MODEL_B]);
}

/// A request that names no model cannot reach a server group, even with a valid group header
/// forged by the caller: the gateway check refuses it unless its exact path is one of the model
/// list or KServe server paths, and for those it removes the caller's group and request id
/// headers, so only the exact-path routes to the companion service match.
#[tokio::test(flavor = "multi_thread")]
async fn requests_without_a_model_cannot_reach_a_server_group() {
    let setup = Setup::start().await;

    // Paths under the group routes' prefixes, with no body and with a body that names no model.
    let forged = [
        setup.get("/v1/foo").header(GROUP_HEADER, GROUP_A),
        setup
            .get("/v2/repository/index")
            .header(GROUP_HEADER, GROUP_K),
        setup.get("/v2/models/").header(GROUP_HEADER, GROUP_K),
        setup
            .post("/v1/chat/completions")
            .json(&json!({"messages": [{"role": "user", "content": "Hello"}]}))
            .header(GROUP_HEADER, GROUP_A),
    ];
    let forged_count = forged.len();
    for request in forged {
        let (status, body) = send(request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert_eq!(body, NO_MODEL_BODY);
    }
    assert_eq!(
        setup.server_requests(),
        [0, 0, 0, 0],
        "a request without a model reached a server group"
    );
    assert_eq!(setup.server_checks.check_count(), 0);
    assert_eq!(setup.k_only.requests().len(), 0);
    assert_eq!(setup.model_list.request_count(), 0);

    // The model lists and the KServe server paths are allowed without a model, and the forged
    // group and request id headers are removed on the way.
    for path in PATHS_WITHOUT_A_MODEL {
        let group = if path.starts_with("/v2") {
            GROUP_K
        } else {
            GROUP_A
        };
        let request = setup
            .get(path)
            .header(GROUP_HEADER, group)
            .header(REQUEST_ID_HEADER, "chosen-by-the-caller");
        let (status, body) = send(request).await;
        assert_eq!(status, StatusCode::OK, "{path}; body: {body}");
    }
    let listed = setup.model_list.requests();
    let paths: Vec<&str> = listed.iter().map(|request| request.path.as_str()).collect();
    assert_eq!(paths, PATHS_WITHOUT_A_MODEL.to_vec());
    assert!(
        listed
            .iter()
            .all(|request| request.header(GROUP_HEADER).is_none()),
        "the caller's group header reached the companion service"
    );
    assert!(
        listed
            .iter()
            .all(|request| request.header(REQUEST_ID_HEADER).is_none()),
        "the caller's request id reached the companion service"
    );
    assert_eq!(setup.server_requests(), [0, 0, 0, 0]);
    assert_eq!(setup.k_only.requests().len(), 0);
    assert_eq!(setup.server_checks.check_count(), 0);
    assert_eq!(
        setup.gateway_checks.check_count(),
        forged_count + PATHS_WITHOUT_A_MODEL.len()
    );
}

/// The server check runs before every attempt, not once per request: a retry to the same server
/// is checked again, and so is a failover to the group's fallback server, each time with that
/// server's label and the model. The gateway check still runs once per request, and the id it
/// gives the request reaches every attempt's check and the request's log record, so the cost
/// charged after a failover links to the audit records of all its attempts.
///
/// A failed attempt does not take its server out of rotation at once: agentgateway does that in
/// background tasks after the attempt fails. A retry chosen before then still goes to the failed
/// server, so the first retry may go to a-primary again or to a-fallback, depending on timing;
/// on a heavily loaded machine every retry could be chosen that early. The test therefore holds
/// a-primary's answers after its first until the gateway reports it out of rotation (see
/// `open_once_out_of_rotation`), so a-primary gets one or two attempts and the request's last
/// attempt always goes to a-fallback. That is also why the group routes allow two retries. Once
/// out of rotation, a-primary gets no attempts from later requests.
#[tokio::test(flavor = "multi_thread")]
async fn server_check_runs_before_every_attempt_including_retries_and_failover() {
    let setup = Setup::start().await;

    // A retry: b-only fails once, and the retry goes to b-only again.
    setup.b_only.fail_next(1, StatusCode::SERVICE_UNAVAILABLE);
    let (status, body) = setup.chat(MODEL_B, None).await;
    assert_reply(status, &body, "model B after a retry");
    assert_eq!(setup.server_requests(), [0, 0, 2, 0]);
    assert_eq!(
        setup.server_checks(),
        vec![pair(B_ONLY, MODEL_B), pair(B_ONLY, MODEL_B)],
        "the retry was not checked"
    );

    // A failover within one request: a-primary fails once or twice, depending on whether the
    // first retry is chosen before it is out of rotation, then the next attempt goes to
    // a-fallback in the next priority group.
    setup.a_primary.fail_with(StatusCode::SERVICE_UNAVAILABLE);
    let out_of_rotation = Gate::default();
    setup.a_primary.hold_after_first(out_of_rotation.clone());
    let ((status, body), ()) = tokio::join!(
        setup.chat(MODEL_A, None),
        open_once_out_of_rotation(&setup.gateway, A_PRIMARY, &out_of_rotation),
    );
    assert_reply(status, &body, "model A after failover");
    let primary_attempts = setup.a_primary.request_count();
    assert!(
        (1..=2).contains(&primary_attempts),
        "a-primary should be tried once or twice before failover, not {primary_attempts} times"
    );
    assert_eq!(setup.server_requests(), [primary_attempts, 1, 2, 0]);
    let mut expected = vec![pair(A_PRIMARY, MODEL_A); primary_attempts];
    expected.push(pair(A_FALLBACK, MODEL_A));
    assert_eq!(
        setup.server_checks()[2..],
        expected[..],
        "an attempt was not checked with its server's label"
    );

    // a-primary is now out of rotation, so the next request goes straight to a-fallback.
    let (status, body) = setup.chat(MODEL_A, None).await;
    assert_reply(status, &body, "model A while a-primary is out of rotation");
    assert_eq!(setup.server_requests(), [primary_attempts, 2, 2, 0]);
    assert_eq!(
        setup.server_checks()[3 + primary_attempts..],
        [pair(A_FALLBACK, MODEL_A)]
    );

    assert_eq!(
        setup.gateway_checks.check_count(),
        3,
        "the gateway check should run once per request, not per attempt"
    );

    // Each request's id, from the gateway check, reached every check of its attempts and the
    // request's one log record.
    let ids = setup.gateway_checks.issued_ids();
    assert_eq!(ids.len(), 3, "one id per request: {ids:?}");
    let attempts_per_request = [2, primary_attempts + 1, 1];
    let expected_check_ids: Vec<String> = ids
        .iter()
        .zip(attempts_per_request)
        .flat_map(|(id, attempts)| std::iter::repeat_n(id.clone(), attempts))
        .collect();
    assert_eq!(setup.server_check_ids(), expected_check_ids);
    let records = wait_for_otlp_records(&setup.logs, ids.len()).await;
    for id in &ids {
        let matching: Vec<&LogRecord> = records
            .iter()
            .filter(|record| string_attribute(record, REQUEST_ID_FIELD) == Some(id.as_str()))
            .collect();
        assert_eq!(
            matching.len(),
            1,
            "request {id} should have one log record: {records:?}"
        );
    }
    let failover = records
        .iter()
        .find(|record| string_attribute(record, REQUEST_ID_FIELD) == Some(ids[1].as_str()))
        .expect("the failover request has a log record");
    assert_eq!(
        int_attribute(failover, "http.response.status_code"),
        Some(200),
        "the failover request's record should show its final answer: {failover:?}"
    );
    // Attempts are counted from 0, so the last one's number is the count of a-primary attempts.
    assert_eq!(
        int_attribute(failover, "retry.attempt"),
        i64::try_from(primary_attempts).ok(),
        "the failover request's record should show its last attempt: {failover:?}"
    );

    // Every attempt's check saw the caller's verified token, so per-attempt policies and budgets
    // apply to that caller.
    for check in setup.server_checks.checks() {
        let token = verified_token(&check).expect("an attempt saw no token");
        assert_eq!(token["claims"]["sub"], "alice", "{token}");
    }

    // The same for an API key: a retried request's attempts both see the key's team.
    let checks_before = setup.server_checks.check_count();
    setup.b_only.fail_next(1, StatusCode::SERVICE_UNAVAILABLE);
    let request = setup
        .anonymous(reqwest::Method::POST, "/v1/chat/completions")
        .header(API_KEY_HEADER, API_KEY);
    let (status, body) = setup.chat_as(request, MODEL_B).await;
    assert_reply(status, &body, "model B with an API key after a retry");
    let attempts = &setup.server_checks.checks()[checks_before..];
    assert_eq!(attempts.len(), 2, "the API key request was not retried");
    for check in attempts {
        let key = checked_metadata(check, KEY_ENTRY).expect("an attempt saw no API key");
        assert_eq!(key["apiKey"]["team"], API_KEY_TEAM, "{key}");
    }
}

/// Embedding requests take the same path: the gateway check sends `/v1/embeddings` to the
/// model's group, the server check runs with the server's label and the model, and the request's
/// log record carries the cost of the priced model and the request's id.
#[tokio::test(flavor = "multi_thread")]
async fn embedding_requests_reach_their_group_with_a_server_check_and_a_cost() {
    let setup = Setup::start().await;

    let request = setup
        .post("/v1/embeddings")
        .json(&json!({"model": MODEL_E, "input": "Hello"}));
    let (status, body) = send(request).await;
    assert_eq!(status, StatusCode::OK, "embedding request; body: {body}");
    let reply: Value = serde_json::from_str(&body).expect("reply is JSON");
    assert!(
        reply["data"][0]["embedding"].is_array(),
        "the reply carries no embedding: {body}"
    );
    assert_eq!(setup.server_requests(), [0, 0, 0, 1]);
    assert_eq!(setup.e_only.requests()[0].path, "/v1/embeddings");
    assert_eq!(setup.server_checks(), vec![pair(E_ONLY, MODEL_E)]);

    let ids = setup.gateway_checks.issued_ids();
    assert_eq!(setup.server_check_ids(), ids);
    let records = wait_for_otlp_records(&setup.logs, 1).await;
    let record = &records[0];
    assert_eq!(
        string_attribute(record, REQUEST_ID_FIELD),
        Some(ids[0].as_str())
    );
    assert_eq!(
        string_attribute(record, "gen_ai.operation.name"),
        Some("embeddings")
    );
    let cost = string_attribute(record, COST_FIELD)
        .unwrap_or_else(|| panic!("the priced embedding request has no cost: {record:?}"));
    let expected = (INPUT_TOKENS * MODEL_E_DOLLARS_PER_MILLION_INPUT_TOKENS) as f64 / 1_000_000.0;
    assert_cost(parse_cost(cost), expected, "embedding request");
}

/// The gateway check reads the model from the request body, which the gateway holds only up to
/// its frontend buffer limit (`frontendPolicies.http.maxBufferSize`, 2 MiB by default) before a
/// route is chosen. That limit is the deployment's one body size limit: a larger body leaves
/// `request.body` null, so the check's model entry marks the body as too large and the check
/// refuses it with 413, whatever the path, before any server is reached. A KServe request, which
/// names its model in the path, is refused the same way. A body-less request to a path that needs
/// no model is not marked. This test uses a 64 KiB limit to keep the bodies small.
#[tokio::test(flavor = "multi_thread")]
async fn bodies_over_the_buffer_limit_are_refused_with_413() {
    const LIMIT: usize = 64 * 1024;
    let setup = Setup::start_with(json!({"http": {"maxBufferSize": LIMIT}})).await;

    let (status, body) = setup
        .chat_with_message(MODEL_A, &"x".repeat(LIMIT / 2), None)
        .await;
    assert_reply(status, &body, "a body within the limit");
    assert_eq!(setup.server_requests(), [1, 0, 0, 0]);

    let (status, body) = setup
        .chat_with_message(MODEL_A, &"x".repeat(LIMIT * 2), None)
        .await;
    assert_eq!(
        status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "body over the limit: {body}"
    );
    assert_eq!(body, BODY_TOO_LARGE_BODY);
    let entries: Vec<_> = setup
        .gateway_checks
        .checks()
        .iter()
        .map(|check| checked_metadata(check, METADATA_ENTRY))
        .collect();
    assert_eq!(
        entries,
        vec![
            Some(json!({"model": MODEL_A})),
            Some(json!({"bodyTooLarge": true}))
        ],
        "the check should see the model within the limit and the mark beyond it"
    );

    // A KServe body over the limit is refused the same way and reaches no server.
    let mut large = vec![0x7f_u8; LIMIT * 2];
    large[..2].copy_from_slice(b"{}");
    let (status, body) = send(
        setup
            .post(INFER_PATH)
            .header("content-type", "application/octet-stream")
            .header("inference-header-content-length", "2")
            .body(large),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "KServe body over the limit: {body}"
    );
    assert!(setup.k_only.requests().is_empty());
    assert_eq!(setup.server_requests(), [1, 0, 0, 0]);
    assert_eq!(setup.server_checks.check_count(), 1);

    // A request without a body is not marked: the model list path is still served.
    let (status, body) = send(setup.get("/v1/models")).await;
    assert_eq!(status, StatusCode::OK, "the model list: {body}");
    let last = setup.gateway_checks.checks();
    let last = last.last().expect("checked");
    assert_ne!(
        checked_metadata(last, METADATA_ENTRY),
        Some(json!({"bodyTooLarge": true})),
        "a request without a body is not marked as too large"
    );
}

/// Sign-in happens before the gateway check, which sees the verified identity and refuses a
/// request without one. An invalid token or an unknown API key, including a credential sent in
/// the other's header, is refused by agentgateway before the check; a request with no
/// credential, with both a token and a key, or with a verified token that is not an access
/// token, is refused by the check. Nothing refused reaches a server
/// check or a server.
#[tokio::test(flavor = "multi_thread")]
async fn gateway_check_requires_a_verified_token_or_api_key() {
    let setup = Setup::start().await;
    let mut expired = setup.issuer.standard_claims("alice");
    expired["exp"] = json!(1_000_000);
    let expired = setup
        .issuer
        .mint(Some(ACCESS_TOKEN_TYPE), &expired)
        .expect("mint expired token");
    // Valid from five minutes from now, beyond the minute of clock difference agentgateway
    // allows; it expires later still.
    let mut not_yet_valid = setup.issuer.standard_claims("alice");
    not_yet_valid["nbf"] = json!(not_yet_valid["iat"].as_u64().expect("iat") + 300);
    let not_yet_valid = setup
        .issuer
        .mint(Some(ACCESS_TOKEN_TYPE), &not_yet_valid)
        .expect("mint token that is not yet valid");
    // The algorithm-confusion attack: HS256 with the issuer's published public key as the shared
    // secret, naming that key (see `mint_with_public_key_as_secret`).
    let public_key_as_secret = mint_with_public_key_as_secret(
        &setup.issuer.current_public_key(),
        ACCESS_TOKEN_TYPE,
        &setup.issuer.standard_claims("alice"),
    )
    .expect("mint token signed with the public key as a shared secret");
    let id_token = setup
        .issuer
        .mint(Some("JWT"), &setup.issuer.standard_claims("alice"))
        .expect("mint token of another type");
    let untyped = setup
        .issuer
        .mint(None, &setup.issuer.standard_claims("alice"))
        .expect("mint token without a type");
    // Well-formed, unexpired access tokens that must not count as verified: one signed by a key
    // the gateway does not trust (another issuer's key, with the same key id and this issuer's
    // claims), one from another issuer, and one for another audience.
    let foreign_issuer = TokenIssuer::start().await.expect("start untrusted issuer");
    let foreign_key = foreign_issuer
        .mint(
            Some(ACCESS_TOKEN_TYPE),
            &setup.issuer.standard_claims("alice"),
        )
        .expect("mint token signed by an untrusted key");
    let mut claims = setup.issuer.standard_claims("alice");
    claims["iss"] = json!("https://issuer.example.invalid");
    let wrong_issuer = setup
        .issuer
        .mint(Some(ACCESS_TOKEN_TYPE), &claims)
        .expect("mint token with another issuer");
    let mut claims = setup.issuer.standard_claims("alice");
    claims["aud"] = json!("another-audience");
    let wrong_audience = setup
        .issuer
        .mint(Some(ACCESS_TOKEN_TYPE), &claims)
        .expect("mint token for another audience");
    let application_type = setup
        .issuer
        .mint(
            Some("application/at+jwt"),
            &setup.issuer.standard_claims("alice"),
        )
        .expect("mint token of type application/at+jwt");
    // Tokens go in `Authorization: Bearer`, keys in their own header; either may be left out.
    let post = |token: Option<&str>, key: Option<&str>| {
        let mut request = setup.anonymous(reqwest::Method::POST, "/v1/chat/completions");
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if let Some(key) = key {
            request = request.header(API_KEY_HEADER, key);
        }
        request
    };
    let token = |token: &str| post(Some(token), None);
    let key = |key: &str| post(None, Some(key));

    // (what, request, refused before the check by agentgateway)
    let refused = [
        ("no credential", post(None, None), false),
        ("an expired token", token(&expired), true),
        ("a token that is not yet valid", token(&not_yet_valid), true),
        ("a malformed token", token("aaa.bbb.ccc"), true),
        (
            "a token signed with the public key as a shared secret",
            token(&public_key_as_secret),
            true,
        ),
        (
            "a token signed by an untrusted key",
            token(&foreign_key),
            true,
        ),
        ("a token from another issuer", token(&wrong_issuer), true),
        ("a token for another audience", token(&wrong_audience), true),
        ("an unknown API key", key("not-a-known-key"), true),
        // Each credential is checked only in its own header, so one sent in the other's header
        // is refused rather than tried the other way.
        ("a known API key sent as a token", token(API_KEY), true),
        ("a valid token sent as an API key", key(&setup.token), true),
        // Both verify, so both reach the check, which refuses a request signed in two ways.
        (
            "a valid token and a known API key",
            post(Some(&setup.token), Some(API_KEY)),
            false,
        ),
        // A bad credential is refused before the check even when the other one is valid.
        (
            "an expired token and a known API key",
            post(Some(&expired), Some(API_KEY)),
            true,
        ),
        (
            "a valid token and an unknown API key",
            post(Some(&setup.token), Some("not-a-known-key")),
            true,
        ),
        // The default accepted types, which every issuer in these tests uses.
        ("a token of type JWT", token(&id_token), false),
        ("a token without a type", token(&untyped), false),
        (
            "a known API key without a team",
            key(API_KEY_WITHOUT_TEAM),
            false,
        ),
        (
            "a known API key with an empty team",
            key(API_KEY_WITH_EMPTY_TEAM),
            false,
        ),
    ];
    for (what, request, before_the_check) in refused {
        let checks_before = setup.gateway_checks.check_count();
        let (status, body) = setup.chat_as(request, MODEL_B).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{what}; body: {body}");
        let checked = setup.gateway_checks.check_count() - checks_before;
        if before_the_check {
            assert_eq!(checked, 0, "{what} reached the gateway check");
        } else {
            assert_eq!(checked, 1, "{what} was not checked");
            assert_eq!(body, SIGN_IN_BODY, "{what}");
        }
    }
    assert_eq!(setup.server_requests(), [0, 0, 0, 0]);
    assert_eq!(setup.server_checks.check_count(), 0);

    // Both access token types in the default list are accepted.
    let (status, body) = setup.chat_as(token(&application_type), MODEL_B).await;
    assert_reply(status, &body, "an application/at+jwt token");
    let typ = setup
        .gateway_checks
        .checks()
        .last()
        .and_then(|check| checked_metadata(check, TOKEN_TYPE_ENTRY))
        .expect("the check sees the token's type");
    assert_eq!(typ["typ"], "application/at+jwt", "{typ}");

    // A valid at+jwt access token: both the gateway check and the server check see its claims
    // and type, and the token does not go upstream.
    let (status, body) = setup.chat_as(token(&setup.token), MODEL_B).await;
    assert_reply(status, &body, "a valid access token");
    let gateway_checks = setup.gateway_checks.checks();
    let server_checks = setup.server_checks.checks();
    for (which, check) in [
        ("gateway check", gateway_checks.last().expect("checked")),
        ("server check", server_checks.last().expect("checked")),
    ] {
        let token = verified_token(check)
            .unwrap_or_else(|| panic!("the {which} does not see the verified token"));
        assert_eq!(token["claims"]["sub"], "alice", "{which}: {token}");
        let typ = checked_metadata(check, TOKEN_TYPE_ENTRY).expect("the token's type");
        assert_eq!(typ["typ"], ACCESS_TOKEN_TYPE, "{which}: {typ}");
    }

    // A known API key: both checks see its team, and the key does not go upstream.
    let (status, body) = setup.chat_as(key(API_KEY), MODEL_B).await;
    assert_reply(status, &body, "a known API key");
    let gateway_checks = setup.gateway_checks.checks();
    let server_checks = setup.server_checks.checks();
    for (which, check) in [
        ("gateway check", gateway_checks.last().expect("checked")),
        ("server check", server_checks.last().expect("checked")),
    ] {
        let key = checked_metadata(check, KEY_ENTRY)
            .unwrap_or_else(|| panic!("the {which} does not see the API key"));
        assert_eq!(key["apiKey"]["team"], API_KEY_TEAM, "{which}: {key}");
        assert_eq!(key["apiKey"]["key"], "<redacted>", "{which}: {key}");
        assert_eq!(
            checked_header(check, API_KEY_HEADER),
            None,
            "{which}: agentgateway removes a verified key's header before the checks"
        );
        assert_eq!(verified_token(check), None, "{which}");
    }
    assert_eq!(setup.server_checks.check_count(), 3);

    assert_eq!(setup.server_requests(), [0, 0, 3, 0]);
    assert!(
        setup
            .b_only
            .requests()
            .iter()
            .all(|request| request.header("authorization").is_none()
                && request.header(API_KEY_HEADER).is_none()),
        "a caller's credential reached the model server"
    );
}

/// How long the rotation test waits for the gateway to refresh the issuer's key set. The fake
/// issuer asks for a refresh after one second, and agentgateway refreshes at most once a minute.
const KEY_REFRESH_TIMEOUT: Duration = Duration::from_secs(120);

/// The identity provider rotates its signing key: it publishes a new key, signs new tokens with
/// it, and stops publishing the old one. agentgateway fetches the key set again while it runs, so
/// without a restart a token signed with the new key comes to be accepted and one signed with the
/// old key comes to be refused.
#[tokio::test(flavor = "multi_thread")]
async fn signing_key_rotation_is_picked_up_without_a_restart() {
    let setup = Setup::start().await;
    let (status, body) = setup.chat(MODEL_B, None).await;
    assert_reply(status, &body, "a token signed with the first key");

    let old_key = setup.issuer.current_kid();
    let new_key = setup.issuer.rotate().expect("rotate the signing key");
    setup.issuer.retire(&old_key);
    let new_token = setup
        .issuer
        .access_token("alice")
        .expect("mint token with the new key");
    let header = jsonwebtoken::decode_header(&new_token).expect("token header");
    assert_eq!(header.kid.as_deref(), Some(new_key.as_str()));
    let post = |token: &str| {
        setup
            .anonymous(reqwest::Method::POST, "/v1/chat/completions")
            .bearer_auth(token)
    };
    // Tokens with the new key are refused until the gateway fetches the key set again, which
    // may already have happened.
    let accepted = poll_until(KEY_REFRESH_TIMEOUT, Duration::from_secs(1), || async {
        let (status, body) = setup.chat_as(post(&new_token), MODEL_B).await;
        (status != StatusCode::UNAUTHORIZED).then_some((status, body))
    })
    .await;
    let (status, body) = accepted
        .unwrap_or_else(|| panic!("the new key was not picked up within {KEY_REFRESH_TIMEOUT:?}"));
    assert_reply(status, &body, "a token signed with the new key");

    // A refresh after the old key was retired drops it. Publishing the new key and retiring the
    // old one are two steps, so a refresh between them can accept the new key while still holding
    // the old one; the next refresh drops it.
    let refused = poll_until(KEY_REFRESH_TIMEOUT, Duration::from_secs(1), || async {
        let (status, _) = setup.chat_as(post(&setup.token), MODEL_B).await;
        (status == StatusCode::UNAUTHORIZED).then_some(())
    })
    .await;
    assert!(
        refused.is_some(),
        "a token signed with the retired key was still accepted after {KEY_REFRESH_TIMEOUT:?}"
    );
}

/// KServe requests name their model in the path, not the body, and a binary tensor body has no
/// model field at all. The gateway check reads the model from `/v2/models/{name}/...`, so JSON and
/// binary inference requests reach the model's group, with the server check carrying the server's
/// label and the model; a KServe model in no group is refused.
#[tokio::test(flavor = "multi_thread")]
async fn kserve_requests_reach_their_group_by_the_model_in_the_path() {
    let setup = Setup::start().await;
    let (header_length, binary) = binary_body();

    let json_headers = vec![("content-type", "application/json".to_owned())];
    let binary_headers = vec![
        ("content-type", "application/octet-stream".to_owned()),
        ("inference-header-content-length", header_length.to_string()),
    ];
    let cases = [
        ("JSON body", JSON_BODY.to_vec(), json_headers),
        ("binary body", binary.clone(), binary_headers),
    ];
    for (what, body, headers) in &cases {
        let mut request = setup.post(INFER_PATH).body(body.clone());
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        let (status, reply) = send(request).await;
        assert_inference_reply(status, &reply, what);
    }
    // Each request was one attempt; it reached the server with its body and describing headers
    // exactly as sent, each header once.
    let received = setup.k_only.requests();
    assert_eq!(received.len(), cases.len());
    for ((what, body, headers), request) in cases.iter().zip(&received) {
        assert_eq!(request.path, INFER_PATH, "{what}");
        assert!(
            request.body.as_ref() == body.as_slice(),
            "{what}: the body did not reach the server unchanged"
        );
        for (name, value) in headers {
            let values: Vec<_> = request.headers.get_all(*name).iter().collect();
            assert!(
                values.len() == 1 && values[0].as_bytes() == value.as_bytes(),
                "{what}: header {name} should arrive once as {value:?}: {values:?}"
            );
        }
    }
    assert_eq!(
        setup.server_checks(),
        vec![pair(K_ONLY, MODEL_K), pair(K_ONLY, MODEL_K)]
    );

    // The path decides, not the body: a valid KServe path whose body names another grouped model
    // goes to the path's group, and both checks see the path's model.
    let gateway_checks_before = setup.gateway_checks.check_count();
    let request = setup
        .post(INFER_PATH)
        .json(&json!({"model": MODEL_A, "inputs": []}));
    let (status, body) = send(request).await;
    assert_inference_reply(
        status,
        &body,
        "a KServe path with another model in the body",
    );
    assert_eq!(setup.k_only.requests().len(), 3);
    assert_eq!(setup.server_requests(), [0, 0, 0, 0]);
    let gateway_check = &setup.gateway_checks.checks()[gateway_checks_before];
    assert_eq!(requested_model(gateway_check).as_deref(), Some(MODEL_K));
    assert_eq!(setup.server_checks()[2], pair(K_ONLY, MODEL_K));

    let (status, body) = send(
        setup
            .post("/v2/models/model-in-no-group/infer")
            .header("content-type", "application/json")
            .body(JSON_BODY.to_vec()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
    assert_eq!(body, UNKNOWN_MODEL_BODY);

    // Under `/v2/` the model comes only from `/v2/models/{name}`: a body naming a grouped model
    // does not count on any other KServe path, even with a forged group header.
    for (path, model, group) in [
        ("/v2/infer", MODEL_K, GROUP_K),
        (
            "/v2/repository/models/fraud-detector/load",
            MODEL_K,
            GROUP_K,
        ),
        ("/v2/chat/completions", MODEL_A, GROUP_A),
    ] {
        let request = setup
            .post(path)
            .header(GROUP_HEADER, group)
            .json(&json!({"model": model, "inputs": []}));
        let (status, body) = send(request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}; body: {body}");
        assert_eq!(body, NO_MODEL_BODY, "{path}");
    }

    assert_eq!(setup.k_only.requests().len(), 3);
    assert_eq!(setup.server_checks.check_count(), 3);
    assert_eq!(setup.server_requests(), [0, 0, 0, 0]);
}

/// The server check decides before the server is called: when it refuses an attempt, that server
/// receives nothing and the caller gets the check's answer. Here the fallback's check refuses the
/// failover attempt.
///
/// a-primary gets one or two attempts before failover, depending on whether the first retry is
/// chosen before agentgateway takes it out of rotation (see
/// `server_check_runs_before_every_attempt_including_retries_and_failover`), so the check refuses
/// by server label rather than by the order of attempts, and the test waits until a-primary is out
/// of rotation before the attempt that must fail over.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_server_check_keeps_the_request_from_that_server() {
    let setup = Setup::start().await;
    setup.a_primary.fail_with(StatusCode::SERVICE_UNAVAILABLE);
    let out_of_rotation = Gate::default();
    setup.a_primary.hold_after_first(out_of_rotation.clone());
    setup.server_checks.answer_with(|check| {
        if context_value(check, "server") == Some(A_FALLBACK) {
            Decision::Deny {
                status: 429,
                body: "budget used up".to_owned(),
            }
        } else {
            Decision::Allow
        }
    });

    let ((status, body), ()) = tokio::join!(
        setup.chat(MODEL_A, None),
        open_once_out_of_rotation(&setup.gateway, A_PRIMARY, &out_of_rotation),
    );
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert_eq!(body, "budget used up");
    let primary_attempts = setup.a_primary.request_count();
    assert!(
        (1..=2).contains(&primary_attempts),
        "a-primary should be tried once or twice before failover, not {primary_attempts} times"
    );
    let mut expected = vec![pair(A_PRIMARY, MODEL_A); primary_attempts];
    expected.push(pair(A_FALLBACK, MODEL_A));
    assert_eq!(setup.server_checks(), expected);
    assert_eq!(
        setup.server_requests(),
        [primary_attempts, 0, 0, 0],
        "the fallback server was called although its check refused the attempt"
    );
}

/// The gateway check is the identity gate, so when the service behind it is slow or unreachable
/// the request must be refused (403) with the deployment's 300 ms timeout and the default failure
/// mode, whether or not the caller signed in, and nothing after it runs: no server check, no
/// server, no companion route.
#[tokio::test(flavor = "multi_thread")]
async fn gateway_check_refuses_when_its_service_is_slow_or_unreachable() {
    /// Longer than agentgateway's built-in 2 second default, so a quick refusal shows the 300 ms
    /// setting applied.
    const SLOW_ANSWER: std::time::Duration = std::time::Duration::from_secs(3);
    /// The 300 ms timeout plus headroom, well under the built-in default.
    const REFUSAL_DEADLINE: std::time::Duration = std::time::Duration::from_millis(1500);

    let slow = ExtAuthzServer::start_with(Decision::Allow, SLOW_ANSWER)
        .await
        .expect("start slow check service");
    let (slow_setup, unreachable_setup) = tokio::join!(
        Setup::start_with_gateway_check(json!({}), Some(slow.address_from_gateway())),
        Setup::start_with_gateway_check(
            json!({}),
            Some(behaviour_tests::UNREACHABLE_FROM_GATEWAY.to_owned())
        ),
    );

    for (what, setup) in [("slow", &slow_setup), ("unreachable", &unreachable_setup)] {
        let requests = [
            ("with a valid token", setup.post("/v1/chat/completions")),
            (
                "without credentials",
                setup.anonymous(reqwest::Method::POST, "/v1/chat/completions"),
            ),
        ];
        for (who, request) in requests {
            let started = std::time::Instant::now();
            let (status, body) = setup.chat_as(request, MODEL_B).await;
            let elapsed = started.elapsed();
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{what} service, {who}; body: {body}"
            );
            assert!(
                elapsed < REFUSAL_DEADLINE,
                "{what} service, {who}: refused after {elapsed:?}, so the timeout did not apply"
            );
        }
        // The model-list path is refused too: no request gets past a failed gateway check.
        let (status, body) = send(setup.get("/v1/models")).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{what} service; body: {body}"
        );

        assert_eq!(setup.server_requests(), [0, 0, 0, 0], "{what} service");
        assert_eq!(setup.k_only.requests().len(), 0, "{what} service");
        assert_eq!(setup.model_list.request_count(), 0, "{what} service");
        assert_eq!(setup.server_checks.check_count(), 0, "{what} service");
        assert_eq!(
            setup.gateway_checks.check_count(),
            0,
            "{what} service: the configured check service was not the one called"
        );
    }
    assert!(
        slow.check_count() >= 3,
        "the slow service was not called, so the refusals have another cause"
    );
}
