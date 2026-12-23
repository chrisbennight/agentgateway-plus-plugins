//! Checking API keys in the companion service instead of at the gateway, on model routes.
//!
//! The gateway verifies access tokens. It does not know the API keys: it passes a key to the first
//! check unverified. The first check finds the caller, answers with the caller's identity as
//! metadata (`dynamic_metadata`, which agentgateway calls `extauthz`), and tells the gateway to
//! remove the key. Each later check reads the identity from `extauthz`, so it never reads a key
//! and never takes an identity from anything the caller sent. `identity_handoff_mcp` does the
//! same for MCP routes.

use std::time::Duration;

use behaviour_tests::ext_authz::{Decision, ExtAuthzServer, checked_header, checked_metadata};
use behaviour_tests::gateway::{API_KEY_HEADER, Gateway, LISTENER_PORT};
use behaviour_tests::issuer::{DEFAULT_AUDIENCE, TokenIssuer};
use behaviour_tests::kserve::KServeServer;
use behaviour_tests::media_server::{MediaServer, RealtimeServer};
use behaviour_tests::model_server::ModelServer;
use behaviour_tests::recording::RecordedRequest;
use behaviour_tests::wait::Gate;
use envoy_types::ext_authz::v3::pb::CheckRequest;
use futures_util::{SinkExt, StreamExt};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::report_support::random_hex;
use crate::support::{open_once_out_of_rotation, send, with_long_eviction};

/// The metadata entry in which a later check receives the identity.
pub const IDENTITY_ENTRY: &str = "agw-plus-identity";

/// How a later check reads the identity the first check answered with. It fails when there is
/// none, and agentgateway then leaves the entry out of the check.
pub const IDENTITY_EXPRESSION: &str = "extauthz.identity";

/// The metadata entry that holds the claims of a token the gateway verified.
const TOKEN_ENTRY: &str = "agw-plus-token";

/// The check that the first check's `context` marks, as the example configuration does.
const CHECK_KEY: &str = "check";

/// The `context` key that carries a server check's server label.
const SERVER_KEY: &str = "server";

/// The header a server policy sets from `extauthz` after its check has answered, so a test can
/// see that the server check's own metadata did replace the first check's for that attempt.
const SEEN_HEADER: &str = "x-seen-identity";

/// The id a server check puts in its own metadata.
const SERVER_CHECK_ID: &str = "key:written-by-a-server-check";

/// How long a live voice upgrade, and each answer on it, may take.
const SOCKET_WAIT: Duration = Duration::from_secs(10);

/// The identity of the caller with the test's key. It has the empty values and the list an
/// identity can hold, so a test sees that they arrive unchanged.
pub fn key_identity() -> Value {
    json!({
        "id": "key:ci-pipeline",
        "kind": "key",
        "team": null,
        "org": null,
        "roles": ["tool-user"],
    })
}

/// The identity of the caller with a token for `subject`.
pub fn person_identity(subject: &str) -> Value {
    json!({"id": format!("person:{subject}"), "kind": "person", "team": "blue", "roles": []})
}

/// A random API key that exists only in one test.
pub fn new_key() -> String {
    format!("agw-test-{}", random_hex())
}

/// The first check's answer: the identity of the caller with `key` or with a verified token, with
/// the key's headers removed, and a refusal for anyone else.
pub fn first_answer(check: &CheckRequest, key: &str) -> Decision {
    let bearer = format!("Bearer {key}");
    let subject = checked_metadata(check, TOKEN_ENTRY)
        .and_then(|entry| entry["claims"]["sub"].as_str().map(str::to_owned));
    let (identity, remove) = if checked_header(check, API_KEY_HEADER) == Some(key) {
        (key_identity(), vec![API_KEY_HEADER.to_owned()])
    } else if checked_header(check, "authorization") == Some(&bearer) {
        (key_identity(), vec!["authorization".to_owned()])
    } else if let Some(subject) = subject {
        (person_identity(&subject), Vec::new())
    } else {
        return Decision::Deny {
            status: 401,
            body: "unknown caller".to_owned(),
        };
    };
    Decision::AllowWithMetadata {
        metadata: json!({"identity": identity}),
        remove_headers: remove,
    }
}

/// The value of `key` in the check's `context`.
pub fn context<'a>(check: &'a CheckRequest, key: &str) -> Option<&'a str> {
    check
        .attributes
        .as_ref()?
        .context_extensions
        .get(key)
        .map(String::as_str)
}

/// The identity a later check received, if any.
pub fn identity_in(check: &CheckRequest) -> Option<Value> {
    checked_metadata(check, IDENTITY_ENTRY)
}

/// A companion service that answers both kinds of check, as the real one does. Its server checks
/// answer with metadata of their own, which is the harder case.
async fn companion(key: &str) -> ExtAuthzServer {
    let key = key.to_owned();
    ExtAuthzServer::start_answering(move |check| {
        if context(check, SERVER_KEY).is_some() {
            Decision::AllowWithMetadata {
                metadata: json!({"identity": {"id": SERVER_CHECK_ID}}),
                remove_headers: Vec::new(),
            }
        } else {
            first_answer(check, &key)
        }
    })
    .await
    .expect("start companion")
}

/// The first check's gRPC settings, sending the verified token's claims as the example does.
fn first_check(address: &str) -> Value {
    json!({
        "host": address,
        "protocol": {"grpc": {
            "context": {CHECK_KEY: "gateway"},
            "metadata": {TOKEN_ENTRY: "{'claims': jwt}"},
        }},
    })
}

/// A later check's settings, for the server labelled `label`.
fn server_check(address: &str, label: &str) -> Value {
    json!({
        "host": address,
        "protocol": {"grpc": {
            "context": {SERVER_KEY: label},
            "metadata": {IDENTITY_ENTRY: IDENTITY_EXPRESSION},
        }},
    })
}

/// Listener sign-in for tokens of `issuer`, optional as in the example. There is no `apiKey`
/// policy.
fn optional_sign_in(issuer: &TokenIssuer) -> Value {
    json!({
        "mode": "optional",
        "issuer": issuer.issuer(),
        "audiences": [DEFAULT_AUDIENCE],
        "jwks": {"url": issuer.jwks_url_from_gateway()},
    })
}

/// A configuration whose listener has these `listener` policies and whose routes are `routes`.
fn listener_config(listener: Value, routes: Value) -> Value {
    let mut config = json!({"gateways": {"default": {"port": LISTENER_PORT}}, "routes": routes});
    if let (Some(gateway), Some(listener)) = (
        config["gateways"]["default"].as_object_mut(),
        listener.as_object(),
    ) {
        gateway.extend(listener.clone());
    }
    config
}

/// Adds to `config` the check relay of the example configuration, sending every check on to the
/// companion at `address`, and returns the address the checks then go to.
fn add_check_relay(config: &mut Value, address: &str) -> &'static str {
    config["gateways"]["checks"] = json!({"port": 9001, "bindAddress": "127.0.0.1"});
    if let Some(routes) = config["routes"].as_array_mut() {
        routes.push(json!({
            "name": "check-relay",
            "gateways": "checks",
            "matches": [{"path": {"pathPrefix": "/"}}],
            "backends": [{"host": address, "policies": {"http": {"version": "HTTP/2.0"}}}],
        }));
    }
    "127.0.0.1:9001"
}

/// The checks of `companion` made for the server labelled `label`.
fn server_checks(companion: &ExtAuthzServer, label: &str) -> Vec<CheckRequest> {
    companion
        .checks()
        .into_iter()
        .filter(|check| context(check, SERVER_KEY) == Some(label))
        .collect()
}

/// Checks that each of the `attempts` on the server `label` was checked once, with `identity`,
/// without the key, and without a key header.
fn assert_attempts_checked(
    companion: &ExtAuthzServer,
    label: &str,
    attempts: &[RecordedRequest],
    identity: &Value,
    key: &str,
) {
    let checks = server_checks(companion, label);
    assert_eq!(
        checks.len(),
        attempts.len(),
        "{label}: one check per attempt"
    );
    for check in &checks {
        assert_eq!(identity_in(check).as_ref(), Some(identity), "{label}");
        assert_eq!(checked_header(check, API_KEY_HEADER), None, "{label}");
        assert!(
            !format!("{check:?}").contains(key),
            "{label}: the key reached a server check"
        );
    }
    for attempt in attempts {
        assert_no_key(attempt, key, label);
        // The server check's own metadata replaced the first check's for this attempt, so the
        // identity each check above received was not simply the last one anyone wrote.
        assert_eq!(
            attempt.header(SEEN_HEADER),
            Some(SERVER_CHECK_ID),
            "{label}"
        );
    }
}

/// Checks that no header of `request` carries `key`.
fn assert_no_key(request: &RecordedRequest, key: &str, what: &str) {
    assert!(
        request
            .headers
            .values()
            .all(|value| !String::from_utf8_lossy(value.as_bytes()).contains(key)),
        "{what}: the server received the key"
    );
}

/// An `ai` provider at `host` with a server check labelled `label`, which also copies the identity
/// left on the request after that check into [`SEEN_HEADER`].
fn checked_provider(label: &str, host: &str, provider: Value, companion_address: &str) -> Value {
    let mut entry = json!({
        "name": label,
        "provider": provider,
        "hostOverride": host,
        "policies": {
            "extAuthz": server_check(companion_address, label),
            "transformations": {"request": {"set": {SEEN_HEADER: "extauthz.identity.id"}}},
        },
    });
    if label.starts_with("kserve") {
        entry["policies"]["ai"] = json!({"routes": {"*": "passthrough"}});
    }
    entry
}

/// A route at exact `path` that retries failed attempts twice on these priority groups.
fn retrying_route(name: &str, path: &str, groups: Value) -> Value {
    json!({
        "name": name,
        "matches": [{"path": {"exact": path}}],
        "policies": {"retry": {"attempts": 2, "codes": [503]}},
        "backends": [{"ai": {"groups": groups}}],
    })
}

async fn chat_at(gateway: &Gateway, path: &str, headers: &[(&str, &str)]) -> (StatusCode, String) {
    let mut request = gateway.client().post(gateway.url(path)).json(&json!({
        "model": "any-model",
        "messages": [{"role": "user", "content": "Hello"}],
    }));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    send(request).await
}

/// A route-less chat backend for the tests that only need the first check.
fn plain_chat_route(model: &ModelServer) -> Value {
    json!([{
        "name": "chat",
        "backends": [{"ai": {
            "name": "model",
            "provider": {"custom": {"formats": [{"type": "completions"}]}},
            "hostOverride": model.address_from_gateway(),
        }}],
    }])
}

/// With optional token sign-in on the listener and no `apiKey` policy, a key the gateway has never
/// heard of reaches the first check as the caller sent it. Tokens are still verified by the gateway
/// before any check. The gateway forwards the key to the server unless the check removes it, so
/// every answer that allows a request must remove it.
#[tokio::test(flavor = "multi_thread")]
async fn an_unverified_key_reaches_the_first_check_beside_optional_oauth() {
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let model = ModelServer::start().await.expect("start model server");
    let check = ExtAuthzServer::start().await.expect("start check service");
    let gateway = Gateway::start(listener_config(
        json!({
            "jwtAuth": optional_sign_in(&issuer),
            "extAuthz": first_check(&check.address_from_gateway()),
        }),
        plain_chat_route(&model),
    ))
    .await
    .expect("start gateway");
    let key = new_key();
    let path = "/v1/chat/completions";

    // The check allows without removing anything: the server receives the key.
    let (status, body) = chat_at(&gateway, path, &[(API_KEY_HEADER, &key)]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let seen = check.checks().pop().expect("a check");
    assert_eq!(checked_header(&seen, API_KEY_HEADER), Some(key.as_str()));
    let claims = checked_metadata(&seen, TOKEN_ENTRY).map(|entry| entry["claims"].clone());
    assert!(claims.is_none_or(|claims| claims.is_null()));
    assert_eq!(
        model.requests()[0].header(API_KEY_HEADER),
        Some(key.as_str()),
        "without headers_to_remove the key is forwarded"
    );

    // The check removes it: the server does not.
    check.set_decision(Decision::AllowRemovingHeaders(vec![
        API_KEY_HEADER.to_owned(),
    ]));
    let (status, body) = chat_at(&gateway, path, &[(API_KEY_HEADER, &key)]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_no_key(&model.requests()[1], &key, "chat");

    // A token is verified and removed as before.
    let token = issuer.access_token("alice").expect("mint token");
    let bearer = format!("Bearer {token}");
    let (status, body) = chat_at(&gateway, path, &[("authorization", &bearer)]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let seen = check.checks().pop().expect("a check");
    let entry = checked_metadata(&seen, TOKEN_ENTRY).expect("claims entry");
    assert_eq!(entry["claims"]["sub"], "alice");
    assert_eq!(model.requests()[2].header("authorization"), None);

    // A verified token beside a key the gateway has never heard of reaches the check with both, so
    // refusing a request that signs in twice is the check's job.
    let unknown_key = new_key();
    let both = [
        ("authorization", bearer.as_str()),
        (API_KEY_HEADER, unknown_key.as_str()),
    ];
    let (status, body) = chat_at(&gateway, path, &both).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let seen = check.checks().pop().expect("a check");
    let entry = checked_metadata(&seen, TOKEN_ENTRY).expect("claims entry");
    assert_eq!(entry["claims"]["sub"], "alice");
    assert_eq!(
        checked_header(&seen, API_KEY_HEADER),
        Some(unknown_key.as_str())
    );

    // Anything else in `Authorization` is refused before any check, even beside a key. So with
    // token sign-in on, a key sent as `Authorization: Bearer` never reaches the check.
    let checks = check.check_count();
    let bearer_key = format!("Bearer {key}");
    for headers in [
        vec![("authorization", bearer_key.as_str())],
        vec![("authorization", "Bearer not-a-token")],
        vec![
            ("authorization", "Bearer not-a-token"),
            (API_KEY_HEADER, key.as_str()),
        ],
    ] {
        let (status, body) = chat_at(&gateway, path, &headers).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    }
    assert_eq!(check.check_count(), checks, "a refused token was checked");
    assert_eq!(model.request_count(), 4);
}

/// Without token sign-in on the listener, a key sent as `Authorization: Bearer` reaches the first
/// check, which can remove the header.
#[tokio::test(flavor = "multi_thread")]
async fn a_bearer_key_reaches_the_first_check_when_oauth_is_off() {
    let model = ModelServer::start().await.expect("start model server");
    let key = new_key();
    let check = companion(&key).await;
    let gateway = Gateway::start(listener_config(
        json!({"extAuthz": first_check(&check.address_from_gateway())}),
        plain_chat_route(&model),
    ))
    .await
    .expect("start gateway");

    let bearer = format!("Bearer {key}");
    let (status, body) = chat_at(
        &gateway,
        "/v1/chat/completions",
        &[("authorization", &bearer)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        checked_header(&check.checks()[0], "authorization"),
        Some(bearer.as_str())
    );
    assert_no_key(&model.requests()[0], &key, "chat");
}

/// The identity the first check answered with reaches the check before every attempt: each retry on
/// the same server and the fallback after it, on chat and on KServe, through the check relay the
/// deployment uses. A server check that answers with metadata of its own replaces the identity for
/// the rest of its own attempt only: the next attempt starts again from the first check's answer.
/// Neither model servers nor KServe servers receive the key.
#[tokio::test(flavor = "multi_thread")]
async fn identity_reaches_every_attempt_on_chat_and_kserve() {
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let lone = ModelServer::start().await.expect("start lone server");
    let primary = ModelServer::start().await.expect("start primary server");
    let fallback = ModelServer::start().await.expect("start fallback server");
    let kserve_lone = KServeServer::start()
        .await
        .expect("start lone KServe server");
    let kserve_primary = KServeServer::start().await.expect("start KServe primary");
    let kserve_fallback = KServeServer::start().await.expect("start KServe fallback");
    lone.fail_with(StatusCode::SERVICE_UNAVAILABLE);
    primary.fail_with(StatusCode::SERVICE_UNAVAILABLE);
    kserve_primary.fail_with(StatusCode::SERVICE_UNAVAILABLE);
    kserve_lone.fail_with(StatusCode::SERVICE_UNAVAILABLE);
    let (chat_gate, kserve_gate) = (Gate::default(), Gate::default());
    primary.hold_after_first(chat_gate.clone());
    kserve_primary.hold_after_first(kserve_gate.clone());

    let key = new_key();
    let companion = companion(&key).await;
    let checks_at = "127.0.0.1:9001";
    let chat_format = json!({"custom": {"formats": [{"type": "completions"}]}});
    let chat = |label: &str, server: &ModelServer| {
        checked_provider(
            label,
            &server.address_from_gateway(),
            chat_format.clone(),
            checks_at,
        )
    };
    let kserve = |label: &str, server: &KServeServer| {
        checked_provider(
            label,
            &server.address_from_gateway(),
            json!({"custom": {}}),
            checks_at,
        )
    };
    let mut config = listener_config(
        json!({
            "jwtAuth": optional_sign_in(&issuer),
            "extAuthz": first_check(checks_at),
        }),
        json!([
            retrying_route(
                "retry",
                "/retry",
                json!([{"providers": [chat("lone", &lone)]}])
            ),
            retrying_route(
                "failover",
                "/failover",
                json!([
                    {"providers": [with_long_eviction(chat("primary", &primary))]},
                    {"providers": [chat("fallback", &fallback)]},
                ])
            ),
            retrying_route(
                "kserve-retry",
                "/v2/models/credit-scorer/infer",
                json!([{"providers": [kserve("kserve-lone", &kserve_lone)]}])
            ),
            retrying_route(
                "kserve",
                "/v2/models/fraud-detector/infer",
                json!([
                    {"providers": [with_long_eviction(kserve("kserve-primary", &kserve_primary))]},
                    {"providers": [kserve("kserve-fallback", &kserve_fallback)]},
                ])
            ),
        ]),
    );
    add_check_relay(&mut config, &companion.address_from_gateway());
    config["config"] = json!({"adminAddr": "0.0.0.0:15000"});
    let gateway = Gateway::start(config).await.expect("start gateway");
    let with_key = [(API_KEY_HEADER, key.as_str())];
    let identity = key_identity();

    let (status, body) = chat_at(&gateway, "/retry", &with_key).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(lone.request_count(), 3, "two retries on the same server");
    assert_attempts_checked(&companion, "lone", &lone.requests(), &identity, &key);

    let (status, body) = chat_at(&gateway, "/v2/models/credit-scorer/infer", &with_key).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let attempts = kserve_lone.requests();
    assert_eq!(attempts.len(), 3, "two retries on the same KServe server");
    assert_attempts_checked(&companion, "kserve-lone", &attempts, &identity, &key);

    let ((status, body), ()) = tokio::join!(
        chat_at(&gateway, "/failover", &with_key),
        open_once_out_of_rotation(&gateway, "primary", &chat_gate),
    );
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fallback.request_count(), 1);
    assert_attempts_checked(&companion, "primary", &primary.requests(), &identity, &key);
    assert_attempts_checked(
        &companion,
        "fallback",
        &fallback.requests(),
        &identity,
        &key,
    );

    let ((status, body), ()) = tokio::join!(
        chat_at(&gateway, "/v2/models/fraud-detector/infer", &with_key),
        open_once_out_of_rotation(&gateway, "kserve-primary", &kserve_gate),
    );
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(kserve_fallback.requests().len(), 1);
    for (label, server) in [
        ("kserve-primary", &kserve_primary),
        ("kserve-fallback", &kserve_fallback),
    ] {
        assert_attempts_checked(&companion, label, &server.requests(), &identity, &key);
    }

    // A person with a token is passed on the same way.
    lone.recover();
    let token = issuer.access_token("alice").expect("mint token");
    let bearer = format!("Bearer {token}");
    let (status, body) = chat_at(&gateway, "/retry", &[("authorization", &bearer)]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let last = server_checks(&companion, "lone").pop().expect("a check");
    assert_eq!(identity_in(&last), Some(person_identity("alice")));

    // Five requests, and the first check was asked five times: the retries and fallbacks used the
    // answer it had given and did not ask it again.
    let first_checks = companion
        .checks()
        .iter()
        .filter(|check| context(check, CHECK_KEY) == Some("gateway"))
        .count();
    assert_eq!(first_checks, 5);
}

/// Later checks take the identity only from the first check's answer. Headers, body fields and
/// query parameters that look like an identity change nothing, and when the first check answers
/// without an identity they do not put one there.
#[tokio::test(flavor = "multi_thread")]
async fn a_caller_cannot_supply_or_replace_the_identity() {
    let model = ModelServer::start().await.expect("start model server");
    let key = new_key();
    let companion = companion(&key).await;
    let address = companion.address_from_gateway();
    let gateway = Gateway::start(listener_config(
        json!({"extAuthz": first_check(&address)}),
        json!([{
            "name": "chat",
            "backends": [{"ai": {"groups": [{"providers": [checked_provider(
                "only",
                &model.address_from_gateway(),
                json!({"custom": {"formats": [{"type": "completions"}]}}),
                &address,
            )]}]}}],
        }]),
    ))
    .await
    .expect("start gateway");

    let forged = json!({"id": "key:forged", "team": "forged"});
    let forge = || {
        let mut request = gateway
            .client()
            .post(gateway.url(
                "/v1/chat/completions?identity=key:forged&agw-plus-identity=key:forged\
                 &extauthz.identity=key:forged",
            ))
            .header(API_KEY_HEADER, &key)
            .json(&json!({
                "model": "any-model",
                "messages": [{"role": "user", "content": "Hello"}],
                "identity": forged,
                "extauthz": {"identity": forged},
                "metadata": {"identity": "key:forged", IDENTITY_ENTRY: "key:forged"},
            }));
        for name in [
            "identity",
            "extauthz",
            IDENTITY_ENTRY,
            "x-agw-plus-identity",
            "x-agw-plus-user",
            SEEN_HEADER,
        ] {
            request = request.header(name, forged.to_string());
        }
        request
    };

    let (status, body) = send(forge()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let check = server_checks(&companion, "only").pop().expect("a check");
    assert_eq!(identity_in(&check), Some(key_identity()));
    assert_eq!(
        model.requests()[0].header(SEEN_HEADER),
        Some(SERVER_CHECK_ID),
        "the caller's header of the same name was replaced"
    );

    // A first check that allows without naming anyone leaves later checks with no identity.
    companion.answer_with(|_| Decision::Allow);
    let (status, body) = send(forge()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let check = server_checks(&companion, "only").pop().expect("a check");
    assert_eq!(identity_in(&check), None);
}

/// A live voice upgrade with a key: the server check receives the identity and the server receives
/// no key. The example configuration sends this path straight to the companion, with no server
/// check, and the key is removed there too.
#[tokio::test(flavor = "multi_thread")]
async fn a_live_voice_upgrade_carries_the_identity_and_not_the_key() {
    let checked = RealtimeServer::start().await.expect("start checked server");
    let relay = RealtimeServer::start().await.expect("start relay server");
    let key = new_key();
    let companion = companion(&key).await;
    let address = companion.address_from_gateway();
    let gateway = Gateway::start(listener_config(
        json!({"extAuthz": first_check(&address)}),
        json!([
            {
                "name": "with-server-check",
                "matches": [{"path": {"exact": "/v1/realtime"}}],
                "policies": {"ai": {"routes": {"/v1/realtime": "realtime"}}},
                "backends": [{"ai": {"groups": [{"providers": [checked_provider(
                    "voice",
                    &checked.address_from_gateway(),
                    json!({"custom": {"formats": [{"type": "realtime"}]}}),
                    &address,
                )]}]}}],
            },
            {
                "name": "as-in-the-example",
                "matches": [{"path": {"exact": "/relay"}}],
                "backends": [{"host": relay.address_from_gateway()}],
            },
        ]),
    ))
    .await
    .expect("start gateway");

    for (path, server) in [("/v1/realtime", &checked), ("/relay", &relay)] {
        let url = gateway
            .url(&format!("{path}?model=voice-model"))
            .replacen("http", "ws", 1);
        let mut upgrade = url.into_client_request().expect("a WebSocket request");
        upgrade
            .headers_mut()
            .insert(API_KEY_HEADER, key.parse().expect("a header value"));
        let (mut socket, _) =
            tokio::time::timeout(SOCKET_WAIT, tokio_tungstenite::connect_async(upgrade))
                .await
                .expect("the upgrade is answered in time")
                .expect("the gateway accepts the upgrade");
        socket
            .send(Message::text(r#"{"type":"response.create"}"#))
            .await
            .expect("send an event");
        let answer = tokio::time::timeout(SOCKET_WAIT, socket.next())
            .await
            .expect("an answer in time")
            .expect("an answer")
            .expect("a frame");
        assert!(
            answer.to_text().expect("text").contains("response.done"),
            "{path}: {answer}"
        );
        socket.close(None).await.expect("close");

        let headers = server.handshake_headers().pop().expect("a handshake");
        assert!(
            headers
                .values()
                .all(|value| !String::from_utf8_lossy(value.as_bytes()).contains(&key)),
            "{path}: the server received the key"
        );
    }
    let checks = server_checks(&companion, "voice");
    assert_eq!(checks.len(), 1);
    assert_eq!(identity_in(&checks[0]), Some(key_identity()));
}

const BOUNDARY: &str = "identity-handoff-boundary";

/// A multipart upload for `model` with one small file.
fn upload(model: &str) -> Vec<u8> {
    format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n\
         --{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
         Content-Type: audio/wav\r\n\r\nnot really audio\r\n--{BOUNDARY}--\r\n"
    )
    .into_bytes()
}

/// The body the check received.
fn checked_body(check: &CheckRequest) -> Vec<u8> {
    let http = check
        .attributes
        .as_ref()
        .and_then(|attributes| attributes.request.as_ref())
        .and_then(|request| request.http.as_ref())
        .expect("an HTTP request");
    if http.raw_body.is_empty() {
        http.body.clone().into_bytes()
    } else {
        http.raw_body.to_vec()
    }
}

/// The metadata entry that stands for the example's model entry, which reads speech text and image
/// options only when its condition on the caller holds.
const BILLING_ENTRY: &str = "agw-plus";

/// A gateway in front of `media` whose first check receives upload bodies, and reads billing
/// details, when `signed_in` holds.
async fn upload_gateway(
    signed_in: &str,
    issuer: &TokenIssuer,
    companion: &ExtAuthzServer,
    media: &MediaServer,
) -> Gateway {
    let address = companion.address_from_gateway();
    let mut plain = first_check(&address);
    plain["protocol"]["grpc"]["metadata"][BILLING_ENTRY] = json!(format!(
        "({signed_in}) ? {{'billing': 'read'}} : {{'billing': 'skipped'}}"
    ));
    let mut with_body = plain.clone();
    with_body["includeRequestBody"] = json!({
        "maxRequestBytes": 16_777_216,
        "packAsBytes": true,
        "allowPartialMessage": false,
    });
    let condition = format!(
        "({signed_in}) && request.path in ['/v1/audio/transcriptions', '/v1/images/edits'] && \
         'content-type' in request.headers && \
         request.headers['content-type'].matches('(?i)^multipart/form-data[[:space:]]*;')"
    );
    with_body["condition"] = json!(condition);
    let mut provider = checked_provider(
        "media",
        &media.address_from_gateway(),
        json!({"custom": {"formats": [{"type": "responses"}]}}),
        &address,
    );
    provider["policies"]["ai"] = json!({"routes": {
        "/v1/audio/speech": "detect",
        "/v1/audio/transcriptions": "detect",
        "/v1/images/edits": "detect",
    }});
    Gateway::start(listener_config(
        json!({
            "jwtAuth": optional_sign_in(issuer),
            "extAuthz": {"conditional": [with_body, plain]},
        }),
        json!([{"name": "media", "backends": [{"ai": {"groups": [{"providers": [provider]}]}}]}]),
    ))
    .await
    .expect("start gateway")
}

/// What the first check received for one request.
struct FirstCheck {
    status: StatusCode,
    body: Vec<u8>,
    billing: Value,
}

async fn post_media(
    gateway: &Gateway,
    companion: &ExtAuthzServer,
    path: &str,
    headers: &[(&str, &str)],
    content_type: &str,
    body: Vec<u8>,
) -> FirstCheck {
    let before = companion.check_count();
    let mut request = gateway
        .client()
        .post(gateway.url(path))
        .header("content-type", content_type)
        .body(body);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let (status, _) = send(request).await;
    let check = companion.checks().swap_remove(before);
    assert_eq!(context(&check, CHECK_KEY), Some("gateway"));
    FirstCheck {
        status,
        body: checked_body(&check),
        billing: checked_metadata(&check, BILLING_ENTRY).expect("a billing entry")["billing"]
            .clone(),
    }
}

/// The example sends the body of a transcription or image edit to the first check only when the
/// gateway has verified the caller (`jwt != null || apiKey != null`). A key the gateway does not
/// verify satisfies neither, so the check gets no body, and could not read the model from it; the
/// same condition hides speech text and image options. A condition that asks whether a credential
/// was sent delivers them, and then anyone who sends any value in the key header can make the
/// gateway send a body of up to 16 MiB to the check before being refused.
#[tokio::test(flavor = "multi_thread")]
async fn upload_bodies_reach_the_check_only_when_the_condition_counts_an_unverified_key() {
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let token = issuer.access_token("alice").expect("mint token");
    let bearer = format!("Bearer {token}");
    let media = MediaServer::start().await.expect("start media server");
    let key = new_key();
    let unknown_key = new_key();
    let companion = companion(&key).await;
    let multipart = format!("multipart/form-data; boundary={BOUNDARY}");
    let speech = br#"{"model": "any-model", "input": "Hello", "voice": "a"}"#.to_vec();
    let with_token = [("authorization", bearer.as_str())];
    let with_key = [(API_KEY_HEADER, key.as_str())];

    // As the example is written.
    let gateway =
        upload_gateway("jwt != null || apiKey != null", &issuer, &companion, &media).await;
    for path in ["/v1/audio/transcriptions", "/v1/images/edits"] {
        let sent = upload("any-model");
        let token = post_media(
            &gateway,
            &companion,
            path,
            &with_token,
            &multipart,
            sent.clone(),
        )
        .await;
        assert_eq!(token.status, StatusCode::OK, "{path}");
        assert_eq!(token.body, sent, "{path}: a verified caller's body is sent");

        let with = post_media(
            &gateway,
            &companion,
            path,
            &with_key,
            &multipart,
            sent.clone(),
        )
        .await;
        assert_eq!(
            with.body, b"",
            "{path}: an unverified key's body is not sent"
        );
        // The fake allows it all the same, and the upload reaches the server without the key.
        assert_eq!(with.status, StatusCode::OK, "{path}");
        let received = media.requests().pop().expect("an upload");
        assert_eq!(received.body.as_ref(), sent, "{path}");
        assert_no_key(&received, &key, path);
    }
    for (headers, billing) in [(&with_token, "read"), (&with_key, "skipped")] {
        let seen = post_media(
            &gateway,
            &companion,
            "/v1/audio/speech",
            headers,
            "application/json",
            speech.clone(),
        )
        .await;
        assert_eq!(seen.billing, billing);
    }
    drop(gateway);

    // With the condition on the credential headers instead.
    let gateway = upload_gateway(
        "jwt != null || 'x-api-key' in request.headers",
        &issuer,
        &companion,
        &media,
    )
    .await;
    for path in ["/v1/audio/transcriptions", "/v1/images/edits"] {
        let sent = upload("any-model");
        let checks = companion.check_count();
        let with = post_media(
            &gateway,
            &companion,
            path,
            &with_key,
            &multipart,
            sent.clone(),
        )
        .await;
        assert_eq!(with.status, StatusCode::OK, "{path}");
        assert_eq!(with.body, sent, "{path}");
        assert_eq!(with.billing, "read", "{path}");
        let server = companion.checks().swap_remove(checks + 1);
        assert_eq!(identity_in(&server), Some(key_identity()), "{path}");
        let received = media.requests().pop().expect("an upload");
        assert_eq!(received.body.as_ref(), sent, "{path}");
        assert_no_key(&received, &key, path);

        let unknown = post_media(
            &gateway,
            &companion,
            path,
            &[(API_KEY_HEADER, &unknown_key)],
            &multipart,
            sent.clone(),
        )
        .await;
        assert_eq!(unknown.status, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(
            unknown.body, sent,
            "{path}: an unknown key's body is sent too"
        );

        let nobody = post_media(&gateway, &companion, path, &[], &multipart, sent.clone()).await;
        assert_eq!(nobody.status, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(nobody.body, b"", "{path}: no credential, no body");
    }
}
