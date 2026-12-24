//! OAuth token exchange (RFC 8693) for chat model server groups, and what callers get when an
//! exchange fails.
//!
//! A server group that needs the caller's identity gets, in place of the caller's token, a token
//! the identity provider issued for that group's own audience. The KServe tests in `kserve` check
//! the same for KServe groups, with failover between groups.

use behaviour_tests::UNREACHABLE_FROM_GATEWAY;
use behaviour_tests::ext_authz::{Decision, ExtAuthzServer};
use behaviour_tests::gateway::Gateway;
use behaviour_tests::issuer::{DEFAULT_AUDIENCE, TOKEN_PATH, TokenExchangeRequest, TokenIssuer};
use behaviour_tests::model_server::ModelServer;
use behaviour_tests::recording::RecordedRequest;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::support::{config_with_routes, send};

/// Reads the caller's token for token exchange. `jwt.rawToken` is redacted unless unwrapped with
/// `unredacted()`.
pub(crate) const CALLER_TOKEN_EXPRESSION: &str = "jwt.rawToken.unredacted()";

/// The header the test routes match, standing in for the group header the companion service sets.
const GROUP_HEADER: &str = "x-test-group";

/// A backend policy that exchanges the token read by `expression` at the token endpoint at
/// `host` for one with `audience`.
pub(crate) fn token_exchange_policy_at(host: &str, expression: &str, audience: &str) -> Value {
    json!({"backendAuth": {"oauthTokenExchange": {
        "host": host,
        "path": TOKEN_PATH,
        "subjectToken": {"source": {"expression": expression}},
        "audiences": [audience],
    }}})
}

/// A backend policy that exchanges the token read by `expression` at `issuer` for one with
/// `audience`.
pub(crate) fn token_exchange_policy(
    issuer: &TokenIssuer,
    expression: &str,
    audience: &str,
) -> Value {
    token_exchange_policy_at(&issuer.address_from_gateway(), expression, audience)
}

/// A strict-mode `jwtAuth` policy that trusts `issuer`.
pub(crate) fn strict_jwt_auth(issuer: &TokenIssuer) -> Value {
    json!({
        "mode": "strict",
        "issuer": issuer.issuer(),
        "audiences": [DEFAULT_AUDIENCE],
        "jwks": {"url": issuer.jwks_url_from_gateway()},
    })
}

/// Checks that every request `name`'s server received carries exactly one authorization header,
/// holding a token the issuer minted in an exchange for `audience`, and that no header holds the
/// caller's token. Tokens are compared without `assert_eq!`, so a failure does not print them.
pub(crate) fn assert_only_exchanged_tokens(
    requests: &[RecordedRequest],
    exchanges: &[TokenExchangeRequest],
    caller_token: &str,
    audience: &str,
    name: &str,
) {
    assert!(!requests.is_empty(), "the {name} server was never tried");
    for request in requests {
        for value in request.headers.values() {
            let value = String::from_utf8_lossy(value.as_bytes());
            assert!(
                !value.contains(caller_token),
                "the caller's token reached the {name} server"
            );
        }
        let authorizations: Vec<_> = request.headers.get_all("authorization").iter().collect();
        assert_eq!(
            authorizations.len(),
            1,
            "the {name} server should receive exactly one authorization header"
        );
        let presented = authorizations[0]
            .to_str()
            .ok()
            .and_then(|value| value.strip_prefix("Bearer "))
            .unwrap_or_else(|| panic!("the {name} server received no bearer token"));
        let exchange = exchanges
            .iter()
            .find(|exchange| exchange.issued_token.as_deref() == Some(presented))
            .unwrap_or_else(|| {
                panic!("the {name} server received a token the issuer did not mint")
            });
        assert_eq!(
            exchange.audiences,
            vec![audience.to_owned()],
            "the {name} server received a token for another audience"
        );
    }
}

/// A route for chat requests carrying `group` in [`GROUP_HEADER`], sent to the chat model server
/// `server` with the backend `policies` (such as token exchange), behind strict sign-in at
/// `issuer` and the example's retry policy.
fn chat_route(group: &str, server: &ModelServer, policies: Value, issuer: &TokenIssuer) -> Value {
    json!({
        "name": group,
        "matches": [{
            "path": {"pathPrefix": "/v1/"},
            "headers": [{"name": GROUP_HEADER, "value": {"exact": group}}],
        }],
        "policies": {
            "jwtAuth": strict_jwt_auth(issuer),
            "retry": {"attempts": 2, "codes": [500, 502, 503, 504]},
        },
        "backends": [{"ai": {"groups": [{"providers": [{
            "name": group,
            "provider": {"custom": {"formats": [{"type": "completions"}]}},
            "hostOverride": server.address_from_gateway(),
            "policies": policies,
        }]}]}}],
    })
}

/// Sends a chat request with `token` to the route for `group`.
async fn chat(gateway: &Gateway, group: &str, token: &str) -> (StatusCode, String) {
    let request = gateway
        .client()
        .post(gateway.url("/v1/chat/completions"))
        .bearer_auth(token)
        .header(GROUP_HEADER, group)
        .json(&json!({"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]}));
    send(request).await
}

/// Each chat server group exchanges the caller's token for one with the group's own audience,
/// and the caller's token never reaches a chat server.
#[tokio::test(flavor = "multi_thread")]
async fn chat_groups_exchange_the_caller_token_for_their_own_audience() {
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let first = ModelServer::start().await.expect("start first server");
    let second = ModelServer::start().await.expect("start second server");
    let exchange =
        |audience: &str| token_exchange_policy(&issuer, CALLER_TOKEN_EXPRESSION, audience);
    let gateway = Gateway::start(config_with_routes(json!([
        chat_route("first", &first, exchange("chat-first"), &issuer),
        chat_route("second", &second, exchange("chat-second"), &issuer),
    ])))
    .await
    .expect("start gateway");

    let caller_token = issuer.access_token("alice").expect("mint token");
    for group in ["first", "second"] {
        let (status, body) = chat(&gateway, group, &caller_token).await;
        assert_eq!(status, StatusCode::OK, "{group}: {body}");
    }

    let exchanges = issuer.exchanges();
    assert_eq!(exchanges.len(), 2, "one exchange per group: {exchanges:?}");
    assert!(
        exchanges
            .iter()
            .all(|exchange| exchange.subject_token.as_deref() == Some(caller_token.as_str())),
        "an exchange's subject token is not the caller's token"
    );
    for (server, audience, name) in [
        (&first, "chat-first", "first"),
        (&second, "chat-second", "second"),
    ] {
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "the {name} server answers once");
        assert_only_exchanged_tokens(&requests, &exchanges, &caller_token, audience, name);
    }
}

/// The example configuration, read as it is shipped.
const EXAMPLE_CONFIG: &str = include_str!("../../../../examples/agentgateway/config.yaml");

/// The example's routes with token exchange, whose `transformations` policy explains a failed
/// exchange to the caller.
const EXAMPLE_EXCHANGE_ROUTES: [&str; 2] = ["group-premium", "group-kserve-fraud"];

/// Converts a YAML value to JSON. The example uses only maps with string or integer keys (port
/// numbers, written as JSON strings), lists, strings, integers, and booleans; aliases are already
/// resolved by the loader.
fn yaml_to_json(yaml: &yaml_rust2::Yaml) -> Value {
    use yaml_rust2::Yaml;
    match yaml {
        Yaml::Hash(map) => Value::Object(
            map.iter()
                .map(|(key, value)| {
                    let key = match key {
                        Yaml::String(key) => key.clone(),
                        Yaml::Integer(key) => key.to_string(),
                        other => panic!("unexpected key in the example: {other:?}"),
                    };
                    (key, yaml_to_json(value))
                })
                .collect(),
        ),
        Yaml::Array(items) => Value::Array(items.iter().map(yaml_to_json).collect()),
        Yaml::String(text) => Value::String(text.clone()),
        Yaml::Integer(number) => json!(number),
        Yaml::Boolean(flag) => json!(flag),
        Yaml::Null => Value::Null,
        other => panic!("unexpected YAML value in the example: {other:?}"),
    }
}

/// The example's `transformations` policy for failed token exchanges, the same on every route
/// with token exchange.
fn example_exchange_errors() -> Value {
    let documents =
        yaml_rust2::YamlLoader::load_from_str(EXAMPLE_CONFIG).expect("the example is YAML");
    let routes = yaml_to_json(&documents[0])["routes"].clone();
    let policies: Vec<Value> = EXAMPLE_EXCHANGE_ROUTES
        .iter()
        .map(|name| {
            routes
                .as_array()
                .expect("routes")
                .iter()
                .find(|route| route["name"] == *name)
                .unwrap_or_else(|| panic!("the example has the route {name}"))["policies"]
                ["transformations"]
                .clone()
        })
        .collect();
    assert!(
        policies[0].is_object(),
        "the example explains failed exchanges"
    );
    assert!(
        policies.iter().all(|policy| *policy == policies[0]),
        "every route with token exchange explains failed exchanges the same way"
    );
    policies[0].clone()
}

/// Adds the example's explanation of failed exchanges to `route`.
fn explaining_exchange_errors(mut route: Value) -> Value {
    route["policies"]["transformations"] = example_exchange_errors();
    route
}

/// Checks that an answer is the example's JSON explanation of a failed exchange, of `kind`.
fn assert_explained(
    status: StatusCode,
    content_type: &str,
    body: &str,
    expected: (StatusCode, &str),
    what: &str,
) {
    assert_eq!(status, expected.0, "{what}: status; body: {body}");
    assert_eq!(
        content_type, "application/json",
        "{what}: content type; body: {body}"
    );
    let error: Value =
        serde_json::from_str(body).unwrap_or_else(|_| panic!("{what}: JSON body: {body}"));
    assert_eq!(error["error"]["type"], expected.1, "{what}: {body}");
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("identity provider")),
        "{what}: the message names the identity provider: {body}"
    );
}

/// Sends a request and returns its status, content type, and body.
async fn send_with_type(request: reqwest::RequestBuilder) -> (StatusCode, String, String) {
    let response = request.send().await.expect("request reaches the gateway");
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    (status, content_type, response.text().await.expect("body"))
}

/// A chat request with `token`, if any, to the route for `group`.
fn chat_request(gateway: &Gateway, group: &str, token: Option<&str>) -> reqwest::RequestBuilder {
    let mut request = gateway
        .client()
        .post(gateway.url("/v1/chat/completions"))
        .header(GROUP_HEADER, group)
        .json(&json!({"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]}));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    request
}

/// When the exchange fails, the request is refused and never reaches the server; the caller's
/// token is never sent in its place. With the example's `transformations` policy on the route,
/// the caller gets a JSON error saying which case happened, with agentgateway's status:
///
/// - the identity provider refuses the exchange (400, such as Keycloak's "Requested audience not
///   available"): 400 `token_exchange_refused`;
/// - it refuses the gateway's own client credentials (401): 500 `token_exchange_unavailable`;
/// - it answers with a server error (503), or cannot be reached: 502 `token_exchange_unavailable`.
///
/// Without the policy agentgateway answers in plain text: 400 `invalid request` for the first and
/// 500 or 502 `backend authentication failed` for the others. A request without a token to
/// exchange (as from an API-key caller, whom sign-in lets through) makes no call to the token
/// endpoint; agentgateway answers it 400 `invalid request`, which the policy turns into 400
/// `token_required`.
///
/// The route retries 502 answers, as the example's do, but a failed exchange is not retried: the
/// token endpoint is asked once per request. Only the failures with a 5xx status are logged at
/// agentgateway's default log level, in the request's log entry with the cause; a refusal by the
/// identity provider is logged there only as `invalid request`.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_token_exchange_refuses_the_request_and_tells_refusal_from_unavailability() {
    let caller_issuer = TokenIssuer::start().await.expect("start caller issuer");
    let refusing = TokenIssuer::start().await.expect("start refusing issuer");
    refusing.refuse_exchanges(StatusCode::BAD_REQUEST, "invalid_request");
    let refusing_client = TokenIssuer::start().await.expect("start issuer");
    refusing_client.refuse_exchanges(StatusCode::UNAUTHORIZED, "invalid_client");
    let failing = TokenIssuer::start().await.expect("start failing issuer");
    failing.refuse_exchanges(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable");
    let working = TokenIssuer::start().await.expect("start working issuer");
    let server = ModelServer::start().await.expect("start model server");

    let exchange_at = |host: &str| token_exchange_policy_at(host, CALLER_TOKEN_EXPRESSION, "chat");
    const REFUSED: &str = "token_exchange_refused";
    const UNAVAILABLE: &str = "token_exchange_unavailable";
    // (group, token endpoint, issuer to count exchanges at, status, agentgateway's own body,
    // error type with the example's policy)
    type Case<'a> = (
        &'a str,
        String,
        Option<&'a TokenIssuer>,
        StatusCode,
        &'a str,
        &'a str,
    );
    let cases: [Case; 4] = [
        (
            "refused",
            refusing.address_from_gateway(),
            Some(&refusing),
            StatusCode::BAD_REQUEST,
            "invalid request",
            REFUSED,
        ),
        (
            "client-refused",
            refusing_client.address_from_gateway(),
            Some(&refusing_client),
            StatusCode::INTERNAL_SERVER_ERROR,
            "backend authentication failed",
            UNAVAILABLE,
        ),
        (
            "failing",
            failing.address_from_gateway(),
            Some(&failing),
            StatusCode::BAD_GATEWAY,
            "backend authentication failed",
            UNAVAILABLE,
        ),
        (
            "unreachable",
            UNREACHABLE_FROM_GATEWAY.to_owned(),
            None,
            StatusCode::BAD_GATEWAY,
            "backend authentication failed",
            UNAVAILABLE,
        ),
    ];
    // Each case twice: as agentgateway answers by itself, and with the example's policy.
    let mut routes = Vec::new();
    for (group, host, ..) in &cases {
        routes.push(chat_route(
            group,
            &server,
            exchange_at(host),
            &caller_issuer,
        ));
        routes.push(explaining_exchange_errors(chat_route(
            &format!("{group}-explained"),
            &server,
            exchange_at(host),
            &caller_issuer,
        )));
    }
    // Sign-in that lets a request without a token through, as the example's does for API keys.
    let mut no_token = explaining_exchange_errors(chat_route(
        "no-token",
        &server,
        exchange_at(&working.address_from_gateway()),
        &caller_issuer,
    ));
    no_token["policies"]["jwtAuth"]["mode"] = json!("optional");
    routes.push(no_token);
    let gateway = Gateway::start(config_with_routes(Value::Array(routes)))
        .await
        .expect("start gateway");

    let caller_token = caller_issuer.access_token("alice").expect("mint token");
    for (group, _, issuer, status, plain, kind) in &cases {
        let (got_status, got_body) = chat(&gateway, group, &caller_token).await;
        assert_eq!(
            (got_status, got_body.as_str()),
            (*status, *plain),
            "{group}: what agentgateway answers by itself"
        );
        let explained = format!("{group}-explained");
        let (got_status, content_type, got_body) =
            send_with_type(chat_request(&gateway, &explained, Some(&caller_token))).await;
        assert_explained(
            got_status,
            &content_type,
            &got_body,
            (*status, kind),
            &explained,
        );
        if let Some(issuer) = issuer {
            assert_eq!(
                issuer.exchanges().len(),
                2,
                "{group}: the token endpoint is asked once per request, without retries"
            );
        }
    }

    let (status, content_type, body) =
        send_with_type(chat_request(&gateway, "no-token", None)).await;
    assert_eq!(
        (status, content_type.as_str()),
        (StatusCode::BAD_REQUEST, "application/json"),
        "no token to exchange: {body}"
    );
    let error: Value = serde_json::from_str(&body).expect("a JSON body");
    assert_eq!(error["error"]["type"], "token_required", "{body}");
    assert!(
        working.exchanges().is_empty(),
        "the token endpoint was asked to exchange no token: {:?}",
        working.exchanges()
    );

    assert!(
        server.requests().is_empty(),
        "a request whose exchange failed reached the model server"
    );

    // What an operator sees at the default log level: the request log entries of the 5xx
    // failures name the cause; the refused exchange's entry says only `invalid request`.
    let logs = gateway.logs_now().await;
    for cause in [
        "token exchange returned status 401",
        "token exchange returned status 503",
        "token exchange request failed",
    ] {
        assert!(logs.contains(cause), "the logs name {cause:?}:\n{logs}");
    }
    assert!(
        !logs.contains("token exchange returned status 400"),
        "the refusal's cause is logged at the default level after all:\n{logs}"
    );
}

/// The example's explanation of failed exchanges changes nothing else: on two otherwise identical
/// routes with token exchange and a server check, one with the policy and one without, the caller
/// gets the same status, content type, and body for a successful chat, a streamed chat, a model
/// server's 400 and 503 answers, and a server check's 400 and 403 refusals.
#[tokio::test(flavor = "multi_thread")]
async fn explaining_failed_exchanges_leaves_every_other_answer_unchanged() {
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let server = ModelServer::start().await.expect("start model server");
    let check = ExtAuthzServer::start().await.expect("start server check");
    let policies = || {
        let mut policies = token_exchange_policy(&issuer, CALLER_TOKEN_EXPRESSION, "chat");
        policies["extAuthz"] = json!({"host": check.address_from_gateway()});
        policies
    };
    let gateway = Gateway::start(config_with_routes(json!([
        chat_route("plain", &server, policies(), &issuer),
        explaining_exchange_errors(chat_route("explained", &server, policies(), &issuer)),
    ])))
    .await
    .expect("start gateway");
    let token = issuer.access_token("alice").expect("mint token");

    let refusal = |status: u16| Decision::Deny {
        status,
        body: format!(r#"{{"error":{{"type":"refused-by-check","code":{status}}}}}"#),
    };
    // (what, set-up before each request, expected status)
    type Setup<'a> = Box<dyn Fn() + 'a>;
    let scenarios: [(&str, Setup, StatusCode); 5] = [
        ("a successful chat", Box::new(|| {}), StatusCode::OK),
        (
            "a model server's 400",
            Box::new(|| server.fail_next(1, StatusCode::BAD_REQUEST)),
            StatusCode::BAD_REQUEST,
        ),
        (
            "a model server's 503 on every attempt",
            Box::new(|| server.fail_next(3, StatusCode::SERVICE_UNAVAILABLE)),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            "a server check's 400",
            Box::new(|| check.set_decision(refusal(400))),
            StatusCode::BAD_REQUEST,
        ),
        (
            "a server check's 403",
            Box::new(|| check.set_decision(refusal(403))),
            StatusCode::FORBIDDEN,
        ),
    ];
    for (what, setup, status) in &scenarios {
        let mut answers = Vec::new();
        for group in ["plain", "explained"] {
            setup();
            answers.push(send_with_type(chat_request(&gateway, group, Some(&token))).await);
            server.recover();
            check.set_decision(Decision::Allow);
        }
        assert_eq!(answers[0].0, *status, "{what}: {:?}", answers[0]);
        assert_eq!(
            answers[0], answers[1],
            "{what}: the policy changed the answer"
        );
    }

    let mut streamed = Vec::new();
    for group in ["plain", "explained"] {
        let request = gateway
            .client()
            .post(gateway.url("/v1/chat/completions"))
            .header(GROUP_HEADER, group)
            .bearer_auth(&token)
            .json(&json!({"model": "general-chat", "stream": true, "messages": []}));
        streamed.push(send_with_type(request).await);
    }
    assert_eq!(
        streamed[0].0,
        StatusCode::OK,
        "a streamed chat: {:?}",
        streamed[0]
    );
    assert!(
        streamed[0].2.contains("[DONE]"),
        "a streamed chat: {:?}",
        streamed[0]
    );
    assert_eq!(
        streamed[0], streamed[1],
        "a streamed chat: the policy changed the answer"
    );
}
