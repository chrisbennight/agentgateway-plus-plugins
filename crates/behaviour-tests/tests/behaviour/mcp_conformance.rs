//! The official MCP conformance suite (github.com/modelcontextprotocol/conformance), run through
//! the gateway against the suite's own reference server, for every protocol revision the suite
//! defines requirements for.
//!
//! The suite and its reference server are Node.js programs, so this test needs Node.js and a
//! checkout of the suite at the commit named in `deploy/mcp-conformance.ref`, with
//! `npm ci --ignore-scripts` and `npm run build` run in the checkout and
//! `npm ci --ignore-scripts` in `examples/servers/typescript`. Its absolute path goes in
//! `MCP_CONFORMANCE_DIR`. Without them the test cannot run, so it is ignored by default and CI's
//! conformance job runs it with `--ignored`. See the crate README for how to run it locally.
//!
//! Checks the gateway is known to fail are listed per revision in
//! `crates/behaviour-tests/mcp-conformance/`; the suite fails the run for any other failure, and
//! also when a listed check starts passing, so the lists stay current.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use behaviour_tests::address_from_gateway;
use behaviour_tests::gateway::Gateway;
use behaviour_tests::wait::poll_until;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde_json::json;
use tokio::process::{Child, Command};

use crate::mcp_client::GATEWAY_MCP_PATH;
use crate::support::config_with_routes;

/// The environment variable that names the checkout of the conformance suite.
const CONFORMANCE_DIR_VARIABLE: &str = "MCP_CONFORMANCE_DIR";

/// The protocol revisions the suite has requirement sets for, which the gateway supports.
const REVISIONS: [&str; 2] = ["2025-11-25", "2026-07-28"];

/// How long the reference server may take to start listening.
const SERVER_START_TIMEOUT: Duration = Duration::from_secs(60);

/// Starts the suite's reference server on `port`. It is stopped when the returned child is
/// dropped.
fn start_reference_server(checkout: &Path, port: u16) -> Child {
    let directory = checkout.join("examples/servers/typescript");
    Command::new(directory.join("node_modules/.bin/tsx"))
        .arg("everything-server.ts")
        .current_dir(&directory)
        .env("PORT", port.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("start the reference server; did `npm ci` run in examples/servers/typescript?")
}

/// Returns a port no process is listening on right now. Another process could take it before
/// the reference server does; the test then fails to start the server and can be run again.
fn unused_port() -> u16 {
    std::net::TcpListener::bind(("0.0.0.0", 0))
        .and_then(|listener| listener.local_addr())
        .expect("find an unused port")
        .port()
}

/// Where the relay sends requests: the reference server's port on this machine.
#[derive(Clone)]
struct Relay {
    client: Client<HttpConnector, Body>,
    port: u16,
}

/// The largest request body the relay reads to remove an empty `_meta`; the suite's requests are
/// far smaller.
const RELAY_BODY_LIMIT: usize = 1024 * 1024;

/// Passes one request on to the reference server with `Host: localhost:<port>` and without an
/// empty `params._meta` object, streaming the answer back so long-lived event streams keep
/// working.
async fn relay(State(relay): State<Relay>, request: Request) -> Response {
    let path = request
        .uri()
        .path_and_query()
        .map_or("/", |path| path.as_str())
        .to_owned();
    let (Ok(uri), Ok(host)) = (
        format!("http://127.0.0.1:{}{path}", relay.port).parse::<Uri>(),
        HeaderValue::from_str(&format!("localhost:{}", relay.port)),
    ) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let (mut parts, body) = request.into_parts();
    parts.uri = uri;
    parts.headers.insert(header::HOST, host);
    let Ok(bytes) = axum::body::to_bytes(body, RELAY_BODY_LIMIT).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let bytes = without_empty_meta(bytes);
    parts.headers.remove(header::CONTENT_LENGTH);
    if !bytes.is_empty() {
        parts
            .headers
            .insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
    }
    let request = Request::from_parts(parts, Body::from(bytes));
    match relay.client.request(request).await {
        Ok(response) => response.map(Body::new),
        Err(_) => StatusCode::BAD_GATEWAY.into_response(),
    }
}

/// Removes `params._meta` from a JSON-RPC message when it is an empty object, and returns any
/// other body unchanged.
///
/// agentgateway adds `"_meta": {}` to the params of every request it forwards. An empty `_meta`
/// means nothing in any protocol revision, but the reference server takes any `_meta` as a sign
/// of a 2026-07-28 request and then refuses it without an `MCP-Protocol-Version` header, which
/// 2025-11-25 clients do not send with `initialize`. Without this, every 2025-11-25 scenario fails
/// at `initialize` and the suite checks nothing else for that revision.
fn without_empty_meta(bytes: axum::body::Bytes) -> axum::body::Bytes {
    let Ok(mut message) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return bytes;
    };
    let Some(params) = message
        .get_mut("params")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return bytes;
    };
    let empty = params
        .get("_meta")
        .and_then(serde_json::Value::as_object)
        .is_some_and(serde_json::Map::is_empty);
    if !empty {
        return bytes;
    }
    params.remove("_meta");
    serde_json::to_vec(&message).map_or(bytes, axum::body::Bytes::from)
}

/// Starts a relay in front of the reference server on `port` and returns the relay's port.
///
/// The reference server protects itself against DNS rebinding: it refuses any request whose
/// `Host` is not a local name such as `localhost`. The gateway reaches the test machine under
/// another name and sends that name, and agentgateway does not let an MCP target's `Host` be
/// changed (`requestHeaderModifier` on the target has no effect), so the relay sets it. It also
/// removes the empty `_meta` agentgateway adds (see [`without_empty_meta`]). It changes nothing
/// else, so every other difference the suite sees comes from the gateway.
async fn start_relay(port: u16) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", 0))
        .await
        .expect("bind the relay");
    let relay_port = listener.local_addr().expect("relay address").port();
    let state = Relay {
        client: Client::builder(TokioExecutor::new()).build_http(),
        port,
    };
    let app = axum::Router::new().fallback(relay).with_state(state);
    let task = tokio::spawn(async move {
        // The relay only stops when the test ends, so a serve error fails the suite's requests
        // and the test reports that.
        let _ = axum::serve(listener, app).await;
    });
    (relay_port, task)
}

/// The suite, through a gateway that serves the reference server as its only MCP target, passes
/// every check each revision requires, apart from the checks listed as known failures.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node.js and a checkout of the MCP conformance suite in MCP_CONFORMANCE_DIR"]
async fn the_official_conformance_suite_passes_through_the_gateway() {
    let checkout =
        PathBuf::from(std::env::var(CONFORMANCE_DIR_VARIABLE).unwrap_or_else(|_| {
            panic!("{CONFORMANCE_DIR_VARIABLE} must name the suite's checkout")
        }));
    // Cargo runs tests from the crate's directory, not the caller's, so a relative path would
    // name the wrong place.
    assert!(
        checkout.is_absolute(),
        "{CONFORMANCE_DIR_VARIABLE} must be an absolute path"
    );
    let port = unused_port();
    let mut server = start_reference_server(&checkout, port);
    let listening = poll_until(SERVER_START_TIMEOUT, Duration::from_millis(200), || async {
        tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .ok()
            .map(|_| ())
    })
    .await;
    assert!(listening.is_some(), "the reference server did not start");
    // Something listens on the port; make sure it is the reference server, which would have
    // exited had another process taken the port first.
    assert!(
        matches!(server.try_wait(), Ok(None)),
        "the reference server exited; was port {port} taken?"
    );

    let (relay_port, relay_task) = start_relay(port).await;
    let target = format!("http://{}/mcp", address_from_gateway(relay_port));
    let mut config = config_with_routes(json!([{
        "name": "conformance",
        "matches": [{"path": {"exact": GATEWAY_MCP_PATH}}],
        "backends": [{"mcp": {"targets": [{"name": "everything", "mcp": {"host": target}}]}}],
    }]));
    // The key only has to last for this test; it keeps the gateway's session ids encrypted, as
    // a deployment's would be.
    config["config"] = json!({"session": {"key": "c0f0c0f0".repeat(8)}});
    let gateway = Gateway::start(config).await.expect("start gateway");

    let known_failures = Path::new(env!("CARGO_MANIFEST_DIR")).join("mcp-conformance");
    let mut failed = Vec::new();
    for revision in REVISIONS {
        let output = Command::new("node")
            .arg(checkout.join("dist/index.js"))
            .args(["server", "--url", &gateway.url(GATEWAY_MCP_PATH)])
            .args(["--requirements", revision])
            .arg("--expected-failures")
            .arg(known_failures.join(format!("{revision}.yaml")))
            .current_dir(&checkout)
            .output()
            .await
            .expect("run the conformance suite; is Node.js installed?");
        let report = format!(
            "--- conformance suite, revision {revision} ---\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        println!("{report}");
        if !output.status.success() {
            failed.push(revision);
        }
    }
    relay_task.abort();
    assert!(
        failed.is_empty(),
        "unexpected results for revisions {failed:?}; see the reports above"
    );
}
