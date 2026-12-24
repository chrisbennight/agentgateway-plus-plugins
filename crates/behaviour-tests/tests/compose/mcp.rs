//! Both kinds of pre-registered client use one MCP resource. Only the issuer
//! runs in Compose. The checked listener reaches local test services.
//!
//! Tools also stay usable while either copy of the policy service is stopped. There the companion
//! and what it needs run in Compose.

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64ct::{Base64UrlUnpadded, Encoding};
use behaviour_tests::{
    address_from_gateway,
    gateway::Gateway,
    issuer::{ACCESS_TOKEN_TYPE, TokenIssuer},
    mcp_server::{McpServer, Transport},
    with_check_instances_at,
};
use reqwest::{Method, StatusCode, Url};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

use crate::{
    Stack,
    admin::browser,
    docker,
    mcp_client::McpClient,
    policy::PolicyService,
    provider::{IdentityProvider, token_request, use_navikt},
    support::{Database, config_with_policy, wait_until_ready},
    tls, write_config, write_file,
};

const RESOURCE: &str = "https://mcp.example.test/mcp";
const HUMAN: &str = "agw-plus-mcp-user";
const SERVICE: &str = "agw-plus-mcp-service";
const USER: &str = "mcp-reader";

fn random() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("random bytes");
    Base64UrlUnpadded::encode_string(&bytes)
}

// Keycloak assigns the audience by client. The mock provider uses the
// resource parameter in its mapping. Neither registers clients on demand.
async fn provision(provider: &IdentityProvider, redirect: &str, password: &str, secret: &str) {
    let Some(admin) = provider.keycloak_admin() else {
        return;
    };
    let (status, _) = admin
        .request(
            Method::POST,
            "/users",
            Some(json!({
                "username": USER, "enabled": true, "firstName": "MCP", "lastName": "Reader",
                "email": "reader@example.test", "emailVerified": true,
                "credentials": [{"type":"password", "value":password, "temporary":false}]
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    for client in [HUMAN, SERVICE] {
        let human = client == HUMAN;
        let mut settings = json!({
            "clientId": client, "protocol":"openid-connect", "publicClient":human,
            "standardFlowEnabled":human, "serviceAccountsEnabled":!human,
            "directAccessGrantsEnabled":false, "defaultClientScopes":[],
            "attributes":{"access.token.header.type.rfc9068":"true"},
            "protocolMappers":[
                {"name":"Subject", "protocol":"openid-connect", "protocolMapper":"oidc-sub-mapper",
                 "config":{"access.token.claim":"true"}},
                {"name":"MCP resource", "protocol":"openid-connect",
                 "protocolMapper":"oidc-audience-mapper",
                 "config":{"included.custom.audience":RESOURCE, "access.token.claim":"true"}},
                {"name":"Support team", "protocol":"openid-connect",
                 "protocolMapper":"oidc-hardcoded-claim-mapper",
                 "config":{"claim.name":"team", "claim.value":"support",
                           "jsonType.label":"String", "access.token.claim":"true"}}
            ]
        });
        if human {
            settings["redirectUris"] = json!([redirect]);
            settings["attributes"]["pkce.code.challenge.method"] = json!("S256");
        } else {
            settings["secret"] = json!(secret);
        }
        let (status, _) = admin
            .request(Method::POST, "/clients", Some(settings))
            .await;
        assert_eq!(status, StatusCode::CREATED);
    }
}

async fn grants(stack: &Stack, provider: &IdentityProvider) -> [String; 2] {
    let password = random();
    let secret = random();
    // The headless browser stays on the local issuer. The authorization
    // code is a URL fragment and never reaches the callback's HTTP server.
    let redirect = if provider.is_keycloak() {
        format!("{}/protocol/openid-connect/certs", provider.issuer())
    } else {
        "http://127.0.0.1:3000/callback".into()
    };
    provision(provider, &redirect, &password, &secret).await;
    let verifier = random();
    let state = random();
    let challenge = Base64UrlUnpadded::encode_string(&Sha256::digest(verifier.as_bytes()));
    let mut url = Url::parse(provider.authorization_url()).expect("authorization URL");
    url.query_pairs_mut().extend_pairs([
        ("client_id", HUMAN),
        ("response_type", "code"),
        ("redirect_uri", &redirect),
        ("code_challenge_method", "S256"),
        ("code_challenge", &challenge),
        ("state", &state),
        ("resource", RESOURCE),
    ]);
    let location = if provider.is_keycloak() {
        url.query_pairs_mut()
            .append_pair("response_mode", "fragment");
        browser::login(
            &stack.published("browser", "4444"),
            url.as_str(),
            &redirect,
            USER,
            &password,
        )
        .await
    } else {
        let result = provider
            .request(Method::GET, url.as_str())
            .send()
            .await
            .expect("authorization");
        assert!(result.status().is_redirection());
        result.headers()[reqwest::header::LOCATION]
            .to_str()
            .expect("redirect")
            .to_owned()
    };
    let delimiter = if provider.is_keycloak() { '#' } else { '?' };
    let params = location
        .strip_prefix(&redirect)
        .and_then(|suffix| suffix.strip_prefix(delimiter))
        .expect("registered callback");
    let mut fields = form_urlencoded::parse(params.as_bytes());
    assert!(fields.clone().any(|(k, v)| k == "state" && v == state));
    let code = fields
        .find(|(key, _)| key == "code")
        .expect("authorization code")
        .1;
    let user = token_request(
        provider.request(Method::POST, provider.token_url()),
        &[
            ("grant_type", "authorization_code"),
            ("client_id", HUMAN),
            ("redirect_uri", &redirect),
            ("code", &code),
            ("code_verifier", &verifier),
            ("resource", RESOURCE),
        ],
        "MCP authorization code",
    )
    .await;
    let service = token_request(
        provider.request(Method::POST, provider.token_url()),
        &[
            ("grant_type", "client_credentials"),
            ("client_id", SERVICE),
            ("client_secret", &secret),
            ("resource", RESOURCE),
        ],
        "MCP client credentials",
    )
    .await;
    [user, service]
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs a local provider with Docker Compose"]
async fn human_and_service_grants_reach_the_same_tool() {
    let mut stack = Stack::new("mcp-sign-in");
    if use_navikt() {
        stack.compose_ok(&["up", "--wait", "--wait-timeout", "600", "oauth"]);
    } else {
        browser::attach_browser(&mut stack, "edge");
        stack.compose_ok(&[
            "up",
            "--wait",
            "--wait-timeout",
            "600",
            "keycloak",
            "browser",
        ]);
    }
    let provider = IdentityProvider::discover(&stack).await;
    let tokens = grants(&stack, &provider).await;
    let mut keys = serde_json::Map::new();
    for token in &tokens {
        let payload = token.split('.').nth(1).expect("JWT");
        let claims: Value =
            serde_json::from_slice(&Base64UrlUnpadded::decode_vec(payload).expect("base64url"))
                .expect("claims");
        assert!(claims["iss"] == provider.issuer());
        assert!(
            claims["aud"] == RESOURCE
                || claims["aud"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v == RESOURCE)),
            "issuer returned the wrong MCP audience"
        );
        let kid = jsonwebtoken::decode_header(token)
            .expect("header")
            .kid
            .expect("key ID");
        keys.insert(kid.clone(), json!(provider.public_key(&kid).await));
    }
    assert!(provider.user_id(&tokens[0]) != provider.user_id(&tokens[1]));
    let jwks = json!({"keys":keys.values().collect::<Vec<_>>()}).to_string();
    let database = Database::empty().await;
    let mut policy = PolicyService::start().await;
    let shared = format!(
        r#"
        [policy]
        kind = "cedar"
        url = "http://{}"
        timeout_ms = 150
        [sign_in]
        model_resource = "http://127.0.0.1:3000"
        mcp_resource = "{RESOURCE}"
        [[sign_in.issuers]]
        issuer = "{}"
        "#,
        policy.address,
        provider.issuer()
    );
    let settings = config_with_policy(&database.url, &shared);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let started = companion::server::start(settings, async {
        let _ = stopped.await;
    })
    .await
    .expect("companion");
    wait_until_ready(&started).await;
    let check = address_from_gateway(started.checks.port());
    let tickets = McpServer::with_transport("tickets", &["read"], Transport::Stateless)
        .await
        .expect("tickets");
    let server = tls::Listener::start(tickets.port()).await;
    // The provider's public keys come from discovery and the gateway checks the signature on
    // each call.
    let gateway = checked_gateway(provider.issuer(), &jwks, &check, &server, "").await;
    for token in &tokens {
        let mut client = McpClient::stateless(&gateway, Some(token));
        assert_eq!(client.list_tools().await.tool_names(), ["tickets_read"]);
        assert_eq!(
            client
                .call_tool("tickets_read", json!({"id":"T-1"}))
                .await
                .tool_text(),
            tickets.result_text("read")
        );
    }
    assert_eq!(tickets.tool_calls().len(), 2);
    stop.send(()).expect("shutdown");
    started
        .finished
        .await
        .expect("task")
        .expect("companion stops");
    policy.stop().await;
}

/// A gateway with the example's MCP configuration and of its servers only the one with a stored key,
/// `server`, after the targets in `before_it`.
async fn checked_gateway(
    issuer: &str,
    jwks: &str,
    check: &str,
    server: &tls::Listener,
    before_it: &str,
) -> Gateway {
    let example = include_str!("../../../../examples/agentgateway/mcp.yaml");
    let (before, targets) = example.split_once("      - name: docs").expect("docs");
    let (_, tickets_config) = targets
        .split_once("      - name: tickets")
        .expect("tickets");
    let config = format!("{before}{before_it}      - name: tickets{tickets_config}")
        .replace(
            "url: https://identity.example.test/jwks",
            "file: /etc/agentgateway/jwks.json",
        )
        .replace("https://identity.example.test", issuer)
        .replace("https://tickets.example.test/mcp", &server.url);
    let config = with_check_instances_at(&config, check);
    let key = random();
    Gateway::start_with_text(
        &config,
        &[
            ("tickets.key", key.as_bytes()),
            ("tickets.crt", server.certificate.as_bytes()),
            ("jwks.json", jwks.as_bytes()),
        ],
    )
    .await
    .expect("checked gateway")
}

/// Lists the tools and calls one, over and over, until `running` is false. Every request has to
/// succeed. Returns how often it did both.
async fn use_tools(gateway: &Gateway, token: &str, expected: &str, running: &AtomicBool) -> usize {
    let mut client = McpClient::stateless(gateway, Some(token));
    let mut rounds = 0;
    while running.load(Ordering::Relaxed) {
        let list = client.list_tools().await;
        assert_eq!(
            list.tool_names(),
            ["docs_search", "tickets_read"],
            "round {rounds}: {list:?}"
        );
        let call = client.call_tool("tickets_read", json!({"id": "T-1"})).await;
        assert_eq!(call.tool_text(), expected, "round {rounds}: {call:?}");
        rounds += 1;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    rounds
}

/// The companion and the example's two copies of the policy service as they ship, in Compose, with
/// the example's gateway and two servers in front.
struct Shipped {
    stack: Stack,
    gateway: Arc<Gateway>,
    docs: McpServer,
    tickets: McpServer,
    /// For a person in the support team, who may use every tool of both except `delete`.
    token: String,
    _issuer: TokenIssuer,
    _tickets_tls: tls::Listener,
    _relay: JoinSet<()>,
}

const UP: [&str; 4] = ["up", "--wait", "--wait-timeout", "600"];

async fn shipped(name: &str) -> Shipped {
    let mut stack = Stack::new(name);
    let issuer = TokenIssuer::start().await.expect("issuer");
    let settings = format!(
        r#"
        [listen]
        checks = "0.0.0.0:9000"
        cost_reports = "0.0.0.0:4317"
        http = "0.0.0.0:9100"
        [database]
        url = "postgres://companion@postgres:5432/companion"
        [model_groups]
        general = ["general-chat"]
        [policy]
        kind = "cedar"
        url = "http://cedar-pdp:8180"
        timeout_ms = 150
        [sign_in]
        model_resource = "http://127.0.0.1:3000"
        mcp_resource = "{RESOURCE}"
        [[sign_in.issuers]]
        issuer = "{}"
        "#,
        issuer.issuer()
    );
    let settings = write_file(&stack.project, "mcp.toml", &settings);
    let services = format!(
        "services:\n\
         \x20 companion-1:\n\
         \x20   ports: [\"127.0.0.1:0:9000\"]\n\
         \x20   volumes: [\"{}:/etc/companion/companion.toml:ro\"]\n",
        settings.display()
    );
    stack.override_file = Some(write_config(&stack.project, "override", &services));
    stack.build_and_pull();
    stack.compose_ok(&[&UP[..], &["postgres", "cedar-pdp", "companion-1"]].concat());

    // The gateway runs outside the stack, so the test passes its checks on.
    let (check, relay) = relay(stack.published("companion-1", "9000")).await;
    let docs = McpServer::with_transport("docs", &["search"], Transport::Dual)
        .await
        .expect("docs");
    let tickets = McpServer::with_transport("tickets", &["read"], Transport::Dual)
        .await
        .expect("tickets");
    let tickets_tls = tls::Listener::start(tickets.port()).await;
    let jwks = json!({"keys": [issuer.current_public_key()]}).to_string();
    let docs_target = format!(
        "      - name: docs\n        mcp: {{host: \"{}\"}}\n",
        docs.url_from_gateway()
    );
    let gateway =
        checked_gateway(&issuer.issuer(), &jwks, &check, &tickets_tls, &docs_target).await;
    let mut claims = issuer.standard_claims("dave");
    claims["aud"] = json!(RESOURCE);
    claims["team"] = json!("support");
    let token = issuer
        .mint(Some(ACCESS_TOKEN_TYPE), &claims)
        .expect("token");
    Shipped {
        stack,
        gateway: Arc::new(gateway),
        docs,
        tickets,
        token,
        _issuer: issuer,
        _tickets_tls: tickets_tls,
        _relay: relay,
    }
}

/// Prints a figure also when the test passes, and shows it with the CI run.
fn report(text: &str) {
    let mut output = std::io::stdout();
    let _ = if std::env::var_os("GITHUB_ACTIONS").is_some() {
        // GitHub reads this only at the start of a line, and the test's name may be before it.
        writeln!(output, "\n::notice title=Large MCP tool lists::{text}")
    } else {
        writeln!(output, "{text}")
    };
}

/// Where the time of a list went that began at `began` and took `took` milliseconds, by the times at
/// which Postgres logged the companion's statements. Both read the clock of one machine.
fn time_spent(stack: &Stack, began: f64, took: f64) -> String {
    let log = stack.compose_ok(&["logs", "--no-color", "--no-log-prefix", "postgres"]);
    // When each statement began and ended, in milliseconds after the list began.
    let statements: Vec<(f64, f64, &str)> = log
        .lines()
        .filter_map(|line| {
            let (ended, rest) = line.split_once(" ms-epoch ")?;
            let (duration, text) = rest.split_once("duration: ")?.1.split_once(" ms ")?;
            let ended = ended.parse::<f64>().ok()? * 1000.0 - began;
            Some((ended - duration.parse::<f64>().ok()?, ended, text))
        })
        .filter(|(started, ..)| *started >= 0.0)
        .collect();
    // Postgres logs a statement when it ends, in whole milliseconds, so the order of the log says
    // better than the times which came after which.
    let after = |position: usize, texts: [&str; 2]| {
        (position..statements.len())
            .find(|at| texts.iter().all(|text| statements[*at].2.contains(text)))
            .unwrap_or_else(|| panic!("no {texts:?} in {statements:?}"))
    };
    let review = after(0, ["execute", "FROM mcp_review_modes"]);
    let written = after(review, ["execute", "UPDATE mcp_tool_reviews"]);
    let committed = after(written, ["statement", "COMMIT"]);
    let audit = after(committed, ["execute", "INTO audit_log"]);
    let (review, recorded) = (statements[review].0, statements[committed].1);
    let audit = statements[audit];
    format!(
        "{review:.0} ms until the companion had the servers' answers and read the review modes, \
         {:.0} ms recording the definitions, {:.0} ms for the policy service's answer, {:.0} ms \
         writing the audit record, {:.0} ms sending the list to the client",
        recorded - review,
        audit.0 - recorded,
        audit.1 - audit.0,
        took - audit.1,
    )
}

/// The programs as they ship pass on a list of thousands of tools and several megabytes, complete
/// and filtered. When one server hangs, a common older client has 6 seconds left for the check of
/// the list, so each list must take less.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs the companion and two policy service copies with Docker Compose"]
async fn a_list_of_thousands_of_tools_arrives_complete_and_in_time() {
    const TOOLS: usize = 1_500;
    let shipped = shipped("large-lists").await;
    let description = "d".repeat(2_000);
    let mut tools: Vec<Value> = (0..TOOLS)
        .map(|n| {
            json!({"name": format!("tool{n}"), "description": description,
                   "inputSchema": {"type": "object"}})
        })
        .collect();
    shipped.docs.set_tools(tools.clone());
    // One more, which nobody may use.
    tools.push(json!({"name": "delete", "inputSchema": {"type": "object"}}));
    shipped.tickets.set_tools(tools);
    let mut expected: Vec<String> = ["docs", "tickets"]
        .iter()
        .flat_map(|server| (0..TOOLS).map(move |n| format!("{server}_tool{n}")))
        .collect();
    expected.sort();
    // Postgres then logs how long each statement took, without the values.
    for setting in [
        "log_line_prefix = '%n ms-epoch '",
        "log_parameter_max_length = 0",
        "log_min_duration_statement = 0",
    ] {
        shipped.stack.sql(&format!("ALTER SYSTEM SET {setting}"));
    }
    shipped.stack.sql("SELECT pg_reload_conf()");
    for older in [false, true] {
        // The first list of all records every definition for review.
        shipped.stack.sql("TRUNCATE mcp_tool_reviews");
        let mut client = if older {
            McpClient::older(&shipped.gateway, Some(&shipped.token), "2025-11-25")
        } else {
            McpClient::stateless(&shipped.gateway, Some(&shipped.token))
        };
        if older {
            client.initialize().await.result();
        }
        for round in 0..4 {
            let began = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("a time after 1970");
            let started = Instant::now();
            let list = client.list_tools().await;
            let took = started.elapsed();
            assert!(list.tool_names() == expected, "a tool is missing");
            let spent = if round == 0 {
                let spent = time_spent(
                    &shipped.stack,
                    began.as_secs_f64() * 1000.0,
                    took.as_secs_f64() * 1000.0,
                );
                format!(" with every definition new: {spent}")
            } else {
                String::new()
            };
            report(&format!(
                "{} tools, {:.1} MB, for {} client, {} ms{spent}",
                expected.len(),
                list.body.len() as f64 / 1e6,
                if older { "an older" } else { "a current" },
                took.as_millis()
            ));
            assert!(took < Duration::from_secs(6), "{took:?}");
        }
    }
}

/// The example runs two copies of the policy service. Either one can stop, or crash, and no tool
/// list and no call is refused. With both stopped, every one is.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs the companion and two policy service copies with Docker Compose"]
async fn tools_stay_usable_while_either_policy_service_copy_is_stopped() {
    let Shipped {
        stack,
        gateway,
        docs: _docs,
        tickets,
        token,
        _issuer,
        _tickets_tls,
        _relay,
    } = shipped("policy-copies").await;
    let copies = stack.compose_ok(&["ps", "--quiet", "cedar-pdp"]);
    assert_eq!(copies.lines().count(), 2, "{copies}");

    // The clients run in tasks of their own, so they go on while a Docker command runs here.
    let running = Arc::new(AtomicBool::new(true));
    let mut using = JoinSet::new();
    for _ in 0..2 {
        let (gateway, running) = (gateway.clone(), running.clone());
        let (token, expected) = (token.clone(), tickets.result_text("read"));
        using.spawn(async move { use_tools(&gateway, &token, &expected, &running).await });
    }
    // One copy finishes what it is doing, and the other is cut off.
    for (copy, how) in copies.lines().zip(["stop", "kill"]) {
        tokio::time::sleep(Duration::from_secs(3)).await;
        docker(&[how, copy]);
        tokio::time::sleep(Duration::from_secs(5)).await;
        docker(&["start", copy]);
        stack.compose_ok(&[&UP[..], &["--no-recreate", "--no-deps", "cedar-pdp"]].concat());
    }
    running.store(false, Ordering::Relaxed);
    let rounds = using.join_all().await;
    assert!(rounds.iter().all(|rounds| *rounds > 50), "{rounds:?}");

    stack.compose_ok(&["stop", "cedar-pdp"]);
    let calls = tickets.tool_calls().len();
    let mut client = McpClient::stateless(&gateway, Some(&token));
    let list = client.list_tools().await;
    assert!(list.error()["message"].is_string(), "{list:?}");
    let call = client.call_tool("tickets_read", json!({"id": "T-1"})).await;
    assert_eq!(call.refusal_code(), "temporarily_unavailable");
    assert_eq!(
        tickets.tool_calls().len(),
        calls,
        "no call reached the server"
    );
}

/// Passes connections on to `address`, until the tasks are dropped. Returns where the gateway
/// reaches it.
async fn relay(address: String) -> (String, JoinSet<()>) {
    let listener = TcpListener::bind(("0.0.0.0", 0)).await.expect("a port");
    let port = listener.local_addr().expect("an address").port();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let mut connections = JoinSet::new();
        while let Ok((mut socket, _)) = listener.accept().await {
            let address = address.clone();
            connections.spawn(async move {
                // An error closes the connection, and the check fails.
                let mut upstream = TcpStream::connect(address).await?;
                tokio::io::copy_bidirectional(&mut socket, &mut upstream).await
            });
        }
    });
    (address_from_gateway(port), tasks)
}
