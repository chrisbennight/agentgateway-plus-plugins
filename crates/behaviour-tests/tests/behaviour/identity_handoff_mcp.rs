//! Checking API keys in the companion service on MCP routes (see `identity_handoff`).
//!
//! A route-level `extAuthz` check is the first check: it runs after the route's token sign-in and
//! before the MCP policy hook. The hook (`mcpGuardrails`) reads the identity from `extauthz`.
//! The routes here follow `examples/agentgateway/mcp.yaml`, with one route for tokens and keys:
//! optional token sign-in, the route check, and a route of its own for tool calls.

use std::time::{Duration, Instant};

use behaviour_tests::ext_authz::{Decision, ExtAuthzServer, checked_header, checked_metadata};
use behaviour_tests::ext_mcp::ExtMcpServer;
use behaviour_tests::gateway::{API_KEY_HEADER, Gateway, LISTENER_PORT};
use behaviour_tests::issuer::{DEFAULT_AUDIENCE, TokenIssuer};
use behaviour_tests::mcp_server::{McpServer, STATELESS_VERSION, Transport};
use behaviour_tests::wait::poll_until;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::identity_handoff::{
    IDENTITY_EXPRESSION, first_answer, key_identity, new_key, person_identity,
};
use crate::mcp_client::{GATEWAY_MCP_PATH, METADATA_PATH, McpClient, mcp_sign_in};

/// The protocol versions that start with `initialize`.
const OLDER_VERSIONS: [&str; 3] = ["2025-03-26", "2025-06-18", "2025-11-25"];

/// The route's first check, sending the verified token's claims.
fn route_check(address: &str) -> Value {
    json!({
        "host": address,
        "protocol": {"grpc": {
            "context": {"check": "gateway"},
            "metadata": {"agw-plus-token": "{'claims': jwt}"},
        }},
    })
}

/// The policy hook as `mcp.yaml` sets it, reading the identity from the route check's answer.
fn guardrails(address: &str) -> Value {
    guardrails_sending(address, json!({"identity": IDENTITY_EXPRESSION}))
}

/// The policy hook as `mcp.yaml` sets it, sending `metadata`.
fn guardrails_sending(address: &str, metadata: Value) -> Value {
    let processor = |methods: Value| {
        json!({
            "kind": "remote",
            "host": address,
            "failureMode": "failClosed",
            "methods": methods,
            "metadata": metadata,
        })
    };
    json!({"processors": [
        processor(json!({"tools/call": "request"})),
        processor(json!({"initialize": "request", "server/discover": "request", "tools/list": "full"})),
    ]})
}

/// The two MCP routes over `servers`: one for tool calls and one for everything else, both with
/// these `policies`.
fn mcp_config(servers: &[&McpServer], policies: Value) -> Value {
    let targets: Vec<Value> = servers
        .iter()
        .map(|server| json!({"name": server.name(), "mcp": {"host": server.url_from_gateway()}}))
        .collect();
    let backends = json!([{"mcp": {
        "statefulMode": "stateless",
        "prefixMode": "always",
        "failureMode": "failOpen",
        "targets": targets,
    }}]);
    json!({
        "gateways": {"default": {
            "port": LISTENER_PORT,
            "transformations": {"request": {"set": {
                "x-agw-plus-mcp-method": "coalesce(json(request.body).method, '')",
            }}},
        }},
        "routes": [
            {
                "name": "tools",
                "matches": [{"path": {"exact": GATEWAY_MCP_PATH}}, {"path": {"exact": METADATA_PATH}}],
                "policies": policies,
                "backends": backends,
            },
            {
                "name": "tool-calls",
                "matches": [{
                    "path": {"exact": GATEWAY_MCP_PATH},
                    "headers": [{"name": "x-agw-plus-mcp-method", "value": {"exact": "tools/call"}}],
                }],
                "policies": policies,
                "backends": backends,
            },
        ],
    })
}

/// Optional token sign-in, the route check and the policy hook.
fn mcp_policies(issuer: &TokenIssuer, check: &ExtAuthzServer, hook: &ExtMcpServer) -> Value {
    let mut sign_in = mcp_sign_in(issuer, DEFAULT_AUDIENCE, json!({}));
    sign_in["mode"] = json!("optional");
    json!({
        "mcpAuthentication": sign_in,
        "extAuthz": route_check(&check.address_from_gateway()),
        "mcpGuardrails": guardrails(&hook.address_from_gateway()),
    })
}

async fn start_check(key: &str) -> ExtAuthzServer {
    let key = key.to_owned();
    ExtAuthzServer::start_answering(move |check| first_answer(check, &key))
        .await
        .expect("start check service")
}

/// How many sessions the gateway has opened with `server`, and how many it has ended.
fn sessions(server: &McpServer) -> (usize, usize) {
    let ended = server
        .requests()
        .iter()
        .filter(|request| request.method == Method::DELETE)
        .count();
    (server.requests_for("initialize").len(), ended)
}

/// Every header value the servers have received, as text.
fn received_headers(servers: &[&McpServer]) -> Vec<String> {
    servers
        .iter()
        .flat_map(|server| server.requests())
        .flat_map(|request| {
            request
                .headers
                .values()
                .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The route check's identity reaches the policy hook for `initialize` or `server/discover`,
/// `tools/list` (before and after the servers answer) and `tools/call`, for current and older
/// protocol versions, with a key and with a token, and for the hook's extra question about the
/// gateway's own handshake. No server receives the caller's key or token in any request, the
/// gateway's own handshake and the end of the session included.
#[tokio::test(flavor = "multi_thread")]
async fn identity_reaches_the_mcp_hook_on_every_protocol_version() {
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let alpha = McpServer::with_transport("alpha", &["search"], Transport::Dual)
        .await
        .expect("start alpha");
    let beta = McpServer::with_transport("beta", &["fetch"], Transport::Dual)
        .await
        .expect("start beta");
    let servers = [&alpha, &beta];
    let key = new_key();
    let check = start_check(&key).await;
    let hook = ExtMcpServer::start().await.expect("start policy service");
    let gateway = Gateway::start(mcp_config(&servers, mcp_policies(&issuer, &check, &hook)))
        .await
        .expect("start gateway");
    let token = issuer.access_token("alice").expect("mint token");

    let versions = OLDER_VERSIONS.into_iter().chain([STATELESS_VERSION]);
    for version in versions {
        for (credential, identity) in [("key", key_identity()), ("token", person_identity("alice"))]
        {
            let what = format!("{version} with a {credential}");
            let token = (credential == "token").then_some(token.as_str());
            let (requests, responses, checks) = (
                hook.requests().len(),
                hook.responses().len(),
                check.check_count(),
            );
            let before = servers.map(sessions);
            let mut client = if version == STATELESS_VERSION {
                McpClient::stateless(&gateway, token)
            } else {
                McpClient::older(&gateway, token, version)
            };
            client.api_key = (credential == "key").then(|| key.clone());

            let first = if version == STATELESS_VERSION {
                client.request("server/discover", json!({})).await;
                "server/discover"
            } else {
                client.initialize().await.result();
                "initialize"
            };
            assert_eq!(
                client.list_tools().await.tool_names(),
                ["alpha_search", "beta_fetch"],
                "{what}"
            );
            let call = client.call_tool("alpha_search", json!({})).await;
            assert_eq!(call.tool_text(), alpha.result_text("search"), "{what}");

            // One route check for each request of the client. The hook is asked once for each
            // too, and for an older client once more: about the handshake the gateway makes with
            // the servers before it lists their tools. It is not asked about the handshake before
            // a tool call.
            assert_eq!(check.check_count() - checks, 3, "{what}");
            let seen = hook.requests().split_off(requests);
            let methods: Vec<&str> = seen.iter().map(|call| call.method.as_str()).collect();
            let expected: &[&str] = if version == STATELESS_VERSION {
                &[first, "tools/list", "tools/call"]
            } else {
                &[first, "initialize", "tools/list", "tools/call"]
            };
            assert_eq!(methods, expected, "{what}");
            for call in &seen {
                assert_eq!(call.metadata(), json!({"identity": identity}), "{what}");
                assert_eq!(call.header(API_KEY_HEADER), None, "{what}");
                assert_eq!(call.header("authorization"), None, "{what}");
            }
            let answered = hook.responses().split_off(responses);
            assert_eq!(answered.len(), 1, "{what}: one list result");
            assert_eq!(answered[0].method, "tools/list", "{what}");
            assert_eq!(
                answered[0].metadata(),
                json!({"identity": identity}),
                "{what}"
            );

            if version != STATELESS_VERSION {
                assert!(
                    sessions(&alpha).0 - before[0].0 > 1,
                    "{what}: the gateway sent no handshake of its own"
                );
                // The gateway ends the sessions it opened, with requests of its own. Wait for
                // them here, so that each caller's are among the requests checked below.
                for (server, (opened, ended)) in servers.into_iter().zip(before) {
                    let all_ended = poll_until(
                        Duration::from_secs(10),
                        Duration::from_millis(100),
                        || async {
                            let now = sessions(server);
                            (now.1 - ended >= now.0 - opened).then_some(())
                        },
                    )
                    .await;
                    assert!(
                        all_ended.is_some(),
                        "{what}: {}: {:?} from {:?}",
                        server.name(),
                        sessions(server),
                        (opened, ended)
                    );
                }
            }
        }
    }

    assert!(sessions(&alpha).1 > 0, "the gateway ended no session");
    let headers = received_headers(&servers);
    assert!(!headers.is_empty());
    assert!(
        headers
            .iter()
            .all(|value| !value.contains(&key) && !value.contains(&token)),
        "a server received the caller's credential"
    );
}

/// On MCP routes too the identity comes only from the route check's answer, whatever the caller
/// sends in headers, in the body or in the URL. A caller with no credential is refused by the
/// route check, and a bearer value that is not a token is refused by sign-in before it. Sign-in
/// answers the protected resource metadata path, so the route check is not asked about it and
/// need not allow it.
#[tokio::test(flavor = "multi_thread")]
async fn an_mcp_caller_cannot_supply_or_replace_the_identity() {
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let alpha = McpServer::with_transport("alpha", &["search"], Transport::Dual)
        .await
        .expect("start alpha");
    let key = new_key();
    let check = start_check(&key).await;
    let hook = ExtMcpServer::start().await.expect("start policy service");
    let gateway = Gateway::start(mcp_config(&[&alpha], mcp_policies(&issuer, &check, &hook)))
        .await
        .expect("start gateway");

    let forged = json!({"id": "key:forged"});
    let call = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {
        "name": "alpha_search",
        "arguments": {"identity": forged},
        "identity": forged,
        "_meta": {"identity": forged, "extauthz": {"identity": forged}},
    }});
    let url = format!(
        "{}?identity=key:forged&extauthz.identity=key:forged",
        gateway.url(GATEWAY_MCP_PATH)
    );
    let send = || async {
        let mut request = gateway
            .client()
            .post(&url)
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-11-25")
            .header(API_KEY_HEADER, &key)
            .json(&call);
        for name in [
            "identity",
            "extauthz",
            "agw-plus-identity",
            "x-agw-plus-identity",
        ] {
            request = request.header(name, forged.to_string());
        }
        let response = request.send().await.expect("request reaches the gateway");
        assert_eq!(response.status(), StatusCode::OK);
        response.text().await.expect("an answer")
    };
    send().await;
    let seen = hook.requests().pop().expect("a hook request");
    assert_eq!(seen.metadata(), json!({"identity": key_identity()}));
    let has_key = || {
        received_headers(&[&alpha])
            .iter()
            .any(|value| value.contains(&key))
    };
    assert!(!has_key(), "the server received the key");

    // A check that allows without naming anyone leaves the hook with no identity. It removes
    // no header either, and the server then receives the key.
    check.answer_with(|_| Decision::Allow);
    send().await;
    let seen = hook.requests().pop().expect("a hook request");
    assert_eq!(seen.metadata(), json!({}));
    assert!(has_key(), "without headers_to_remove the key is forwarded");
    let key_again = key.clone();
    check.answer_with(move |request| first_answer(request, &key_again));

    let calls = hook.requests().len();
    let mut anonymous = McpClient::older(&gateway, None, "2025-11-25");
    assert_eq!(
        anonymous.list_tools().await.status,
        StatusCode::UNAUTHORIZED
    );
    let last = check.checks().pop().expect("the route check");
    assert_eq!(checked_header(&last, API_KEY_HEADER), None);
    assert!(
        checked_metadata(&last, "agw-plus-token").is_none_or(|entry| entry["claims"].is_null())
    );

    let checks = check.check_count();
    let mut bearer_key = McpClient::older(&gateway, Some(&key), "2025-11-25");
    assert_eq!(
        bearer_key.list_tools().await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        check.check_count(),
        checks,
        "sign-in refuses before the check"
    );
    assert_eq!(hook.requests().len(), calls);

    // The metadata a caller reads before it has a credential.
    let response = gateway
        .client()
        .get(gateway.url(METADATA_PATH))
        .send()
        .await
        .expect("request reaches the gateway");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(check.check_count(), checks, "the check was asked");
}

/// A refusal by the route check reaches the caller with its status, body and headers, so the check
/// can tell a client where to sign in. The addresses a client needs for that are answered before
/// the route check, which is not asked about any of them.
#[tokio::test(flavor = "multi_thread")]
async fn the_route_check_can_start_a_sign_in() {
    const SIGN_IN_PATH: &str = "/.well-known/oauth-authorization-server/mcp";
    const CHALLENGE: &str = "Bearer resource_metadata=\"https://mcp.example.test/.well-known/oauth-protected-resource/mcp\"";
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let alpha = McpServer::with_transport("alpha", &["search"], Transport::Dual)
        .await
        .expect("start alpha");
    let check = ExtAuthzServer::start_answering(|_| Decision::DenyWithHeaders {
        status: 401,
        body: "sign in first".to_owned(),
        headers: vec![("www-authenticate".to_owned(), CHALLENGE.to_owned())],
    })
    .await
    .expect("start check service");
    let hook = ExtMcpServer::start().await.expect("start policy service");
    let mut config = mcp_config(&[&alpha], mcp_policies(&issuer, &check, &hook));
    if let Some(matches) = config["routes"][0]["matches"].as_array_mut() {
        for path in ["", "/authorize", "/token", "/client-registration"] {
            matches.push(json!({"path": {"exact": format!("{SIGN_IN_PATH}{path}")}}));
        }
    }
    let gateway = Gateway::start(config).await.expect("start gateway");

    for version in OLDER_VERSIONS {
        let mut client = McpClient::older(&gateway, None, version);
        for answer in [client.initialize().await, client.list_tools().await] {
            assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
            assert_eq!(answer.header("www-authenticate"), Some(CHALLENGE));
            assert_eq!(answer.body, "sign in first");
        }
    }
    let refused = McpClient::stateless(&gateway, None)
        .call_tool("alpha_search", json!({}))
        .await;
    assert_eq!(refused.header("www-authenticate"), Some(CHALLENGE));

    let checks = check.check_count();
    let ask = |method: Method, path: String| {
        let request = gateway
            .client()
            .request(method, gateway.url(&path))
            .json(&json!({"redirect_uris": ["http://127.0.0.1/callback"]}));
        async move { request.send().await.expect("answered").status() }
    };
    for (method, path, status) in [
        (Method::GET, METADATA_PATH.to_owned(), StatusCode::OK),
        (Method::GET, SIGN_IN_PATH.to_owned(), StatusCode::OK),
        // Used only with a provider that needs them. Without one, both answer with the metadata.
        (
            Method::GET,
            format!("{SIGN_IN_PATH}/authorize"),
            StatusCode::OK,
        ),
        (
            Method::POST,
            format!("{SIGN_IN_PATH}/token"),
            StatusCode::OK,
        ),
        (
            Method::POST,
            format!("{SIGN_IN_PATH}/client-registration"),
            StatusCode::CREATED,
        ),
    ] {
        assert_eq!(ask(method, path.clone()).await, status, "{path}");
    }
    assert_eq!(check.check_count(), checks, "the check was asked");
    assert!(alpha.requests().is_empty());
}

/// How many timed calls of each kind.
const SAMPLES: usize = 500;

/// Calls made before timing, so connections are open.
const WARM_UP: usize = 50;

/// Measures what the route check adds to an MCP tool call, against today's setup for key callers:
/// the key checked by the gateway, then the policy hook, which receives the key's metadata. The
/// new setup has no key list at the gateway, and a route check that goes through the check relay
/// as in the deployment. The fake services answer at once, so this is the gateway's own added time
/// and one more gRPC call; it does not include the companion's key lookup. Run by hand:
///
/// ```sh
/// cargo test --release -p behaviour-tests --locked --test behaviour \
///     identity_handoff_mcp::the_time_the_route_check_adds -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement, not a check"]
async fn the_time_the_route_check_adds_to_an_mcp_call() {
    let server = McpServer::with_transport("alpha", &["search"], Transport::Dual)
        .await
        .expect("start alpha");
    let key = new_key();
    let check = start_check(&key).await;
    let hook = ExtMcpServer::start().await.expect("start policy service");
    let digest = crate::api_key_metadata::sha256_reference(&key);
    let today = mcp_config(
        &[&server],
        json!({
            "apiKey": {
                "mode": "strict",
                "location": {"header": {"name": API_KEY_HEADER}},
                "keys": [{"keyHash": digest, "metadata": {"team": "blue", "name": "ci"}}],
            },
            "mcpGuardrails": guardrails_sending(
                &hook.address_from_gateway(),
                json!({"claims": "jwt", "apiKey": "apiKey"}),
            ),
        }),
    );
    let mut checked = mcp_config(
        &[&server],
        json!({
            "extAuthz": route_check("127.0.0.1:9001"),
            "mcpGuardrails": guardrails(&hook.address_from_gateway()),
        }),
    );
    checked["gateways"]["checks"] = json!({"port": 9001, "bindAddress": "127.0.0.1"});
    if let Some(routes) = checked["routes"].as_array_mut() {
        routes.push(json!({
            "name": "check-relay",
            "gateways": "checks",
            "matches": [{"path": {"pathPrefix": "/"}}],
            "backends": [{
                "host": check.address_from_gateway(),
                "policies": {"http": {"version": "HTTP/2.0"}},
            }],
        }));
    }
    let today = Gateway::start(today).await.expect("start gateway");
    let checked = Gateway::start(checked).await.expect("start gateway");

    for version in ["2025-11-25", STATELESS_VERSION] {
        let client = |gateway| {
            let mut client = if version == STATELESS_VERSION {
                McpClient::stateless(gateway, None)
            } else {
                McpClient::older(gateway, None, version)
            };
            client.api_key = Some(key.clone());
            client
        };
        let mut clients = [client(&today), client(&checked)];
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..WARM_UP + SAMPLES {
            // Alternate which goes first, so neither has the better half of a slow moment.
            for side in [round % 2, (round + 1) % 2] {
                let started = Instant::now();
                clients[side]
                    .call_tool("alpha_search", json!({}))
                    .await
                    .result();
                if round >= WARM_UP {
                    times[side].push(started.elapsed());
                }
            }
        }
        let [before, after] = times.map(|mut times| {
            times.sort();
            [times[SAMPLES / 2], times[SAMPLES * 95 / 100]]
        });
        println!(
            "{version}: tools/call median {:?} then {:?}, 95th percentile {:?} then {:?}",
            before[0], after[0], before[1], after[1]
        );
    }
    assert!(check.check_count() >= 2 * (WARM_UP + SAMPLES));
    // Each side told the hook who was calling: the last two calls are one of each.
    let last: Vec<Value> = hook
        .requests()
        .iter()
        .rev()
        .take(2)
        .map(|call| call.metadata())
        .collect();
    assert!(
        last.iter().any(|sent| sent["apiKey"]["team"] == "blue"),
        "{last:?}"
    );
    assert!(
        last.iter().any(|sent| sent["identity"] == key_identity()),
        "{last:?}"
    );
}
