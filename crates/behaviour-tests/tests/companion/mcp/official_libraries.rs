//! The official MCP client and server libraries through the checked example, as people use them:
//! no client is told which protocol version to use, except the one that is meant to be.
//!
//! The libraries are Node.js programs, so these tests need Node.js and `npm ci --ignore-scripts`
//! run in `crates/behaviour-tests/mcp-clients`, where their versions are pinned. Without them
//! the tests cannot run, so they are ignored by default and CI runs them with `--ignored`.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use behaviour_tests::mcp_server::Failure;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

use super::*;
use crate::mcp_client::GATEWAY_MCP_PATH;

fn programs() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("mcp-clients")
}

/// Starts the docs server of `kind` (see `server.mjs`) and returns it with its port. It stops
/// when dropped.
async fn start_docs(kind: &str) -> (Child, u16) {
    let mut server = Command::new("node")
        .args(["server.mjs", kind])
        .current_dir(programs())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("start the docs server; is Node.js installed?");
    let output = server.stdout.take().expect("its output");
    let port = BufReader::new(output)
        .lines()
        .next_line()
        .await
        .expect("readable output")
        .expect("the server prints its port; did `npm ci` run in mcp-clients?")
        .parse()
        .expect("a port");
    (server, port)
}

/// Runs the client of `kind` (see `client.mjs`) as the caller with `token`, and returns what it
/// saw.
async fn run_client(slice: &Slice, token: &str, kind: &str, ask: bool) -> Value {
    let connected = run_client_at(slice, GATEWAY_MCP_PATH, token, kind, ask).await;
    connected.unwrap_or_else(|error| panic!("the {kind} client failed: {error}"))
}

/// The same at another `path`. Returns what the client wrote about its failure if it failed.
async fn run_client_at(
    slice: &Slice,
    path: &str,
    token: &str,
    kind: &str,
    ask: bool,
) -> Result<Value, String> {
    let output = Command::new("node")
        .args(["client.mjs", &slice.gateway.url(path), kind])
        .args(ask.then_some("ask"))
        .env("MCP_TOKEN", token)
        .current_dir(programs())
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .expect("run the client");
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    // The library may print remarks of its own before it.
    let printed = String::from_utf8_lossy(&output.stdout);
    let seen = printed.lines().last().expect("the client prints a line");
    Ok(serde_json::from_str(seen).expect("the client prints JSON"))
}

/// A slice whose docs server is an official library's, listening on `port`.
async fn slice_with_docs(port: u16) -> Slice {
    slice_with_docs_and(port, str::to_owned).await
}

/// The same, with `edit` applied to the configuration afterwards.
async fn slice_with_docs_and(port: u16, edit: impl FnOnce(&str) -> String) -> Slice {
    Slice::start_with(Transport::Dual, Transport::Dual, |config| {
        let docs = config
            .lines()
            .find(|line| line.contains("mcp: {host: http://"))
            .expect("the docs server");
        let address = address_from_gateway(port);
        edit(&config.replace(
            docs,
            &format!("        mcp: {{host: http://{address}/mcp}}"),
        ))
    })
    .await
}

/// Every client connects, lists exactly the tools its caller may use, calls one on each server,
/// and is refused a hidden one, in the version `expected` names for it.
async fn assert_clients_work(slice: &Slice, expected: &[(&str, &str)]) {
    let tools = ["docs_search", "tickets_close", "tickets_read"];
    let search = json!({"text": "found budgets", "refused": false});
    assert_clients_see(slice, expected, &tools, &search).await;
}

/// The same with other `tools` in the list and another answer to a `search` at the docs server.
/// That call comes first, so the others show that the client's connection survived it.
async fn assert_clients_see(
    slice: &Slice,
    expected: &[(&str, &str)],
    tools: &[&str],
    search: &Value,
) {
    let token = slice.token("dave", "support");
    for (kind, version) in expected {
        let mut seen = run_client(slice, &token, kind, false).await;
        // What the library hands the program for a refused call holds the reason.
        let refusal = seen["hidden"]["text"].take();
        assert!(
            refusal.as_str().is_some_and(|text| {
                text.starts_with("unknown_tool: ") && text.contains(" Request ID: ")
            }),
            "the {kind} client: {refusal}"
        );
        assert_eq!(
            seen,
            json!({
                "version": version,
                "session": null,
                "tools": tools,
                "prompts": [],
                "resources": [],
                "search": search,
                "read": {"text": slice.tickets.result_text("read"), "refused": false},
                "hidden": {"text": null, "refused": true},
            }),
            "the {kind} client"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node.js and `npm ci --ignore-scripts` in crates/behaviour-tests/mcp-clients"]
async fn official_clients_reach_a_current_server_without_choosing_a_version() {
    let (_docs, port) = start_docs("current").await;
    let slice = slice_with_docs(port).await;
    assert_clients_work(
        &slice,
        &[
            ("automatic", "2026-07-28"),
            ("pinned", "2026-07-28"),
            ("default", "2025-11-25"),
            ("older", "2025-11-25"),
        ],
    )
    .await;
    // A tool that asks the person for something: the client answers and the call finishes.
    let token = slice.token("dave", "support");
    let seen = run_client(&slice, &token, "automatic", true).await;
    assert_eq!(
        seen["asked"],
        json!({"text": "found answered", "refused": false})
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node.js and `npm ci --ignore-scripts` in crates/behaviour-tests/mcp-clients"]
async fn official_clients_reach_an_older_server_with_sessions_beside_a_newer_one() {
    let (_docs, port) = start_docs("older").await;
    let slice = slice_with_docs(port).await;
    assert_clients_work(
        &slice,
        &[
            // Falls back by itself, because the docs server does not speak the newest version.
            ("automatic", "2025-11-25"),
            ("default", "2025-11-25"),
            ("older", "2025-11-25"),
        ],
    )
    .await;
    // Asking the person for something needs the server to reach the client during the call, which
    // these versions do through a session. The call must end and say so, not wait for an answer.
    let token = slice.token("dave", "support");
    let seen = tokio::time::timeout(
        Duration::from_secs(20),
        run_client(&slice, &token, "default", true),
    )
    .await
    .expect("the call ends");
    assert_eq!(
        seen["asked"],
        json!({"text": "Client does not support form elicitation.", "refused": true})
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node.js and `npm ci --ignore-scripts` in crates/behaviour-tests/mcp-clients"]
async fn official_clients_go_on_after_calling_a_stopped_server() {
    let (docs, port) = start_docs("current").await;
    let slice = slice_with_docs(port).await;
    drop(docs);
    assert_clients_see(
        &slice,
        &[
            ("automatic", "2026-07-28"),
            ("pinned", "2026-07-28"),
            ("default", "2025-11-25"),
            ("older", "2025-11-25"),
        ],
        &["tickets_close", "tickets_read"],
        &json!({
            "text": "The MCP server \"docs\" is unavailable or did not answer correctly \
                     (HTTP status 500). The tool may not have run. Other servers are not affected.",
            "refused": true,
        }),
    )
    .await;
}

/// While a server answers 404, the official clients can connect only where the gateway answers
/// discovery itself, and they accept its answer.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node.js and `npm ci --ignore-scripts` in crates/behaviour-tests/mcp-clients"]
async fn official_clients_connect_while_a_server_answers_404() {
    for on_main_path in [false, true] {
        let slice = failures::discovery_slice(&random_hex(), on_main_path).await;
        let token = slice.token("dave", "support");
        slice
            .docs
            .fail(Some(Failure::Refuses(StatusCode::NOT_FOUND)));
        // The automatic client falls back to `initialize`, which no server here accepts.
        for (kind, failure) in [
            ("automatic", "Error POSTing to endpoint"),
            ("pinned", "Version negotiation failed"),
        ] {
            for (path, connects) in [(GATEWAY_MCP_PATH, on_main_path), ("/mcp/current", true)] {
                let seen = run_client_at(&slice, path, &token, kind, false).await;
                if !connects {
                    let error = seen.expect_err("no version in common");
                    assert!(error.contains(failure), "{kind} {path}: {error}");
                    continue;
                }
                let seen = seen.unwrap_or_else(|error| panic!("{kind} {path}: {error}"));
                assert_eq!(seen["version"], STATELESS_VERSION, "{kind} {path}");
                assert_eq!(seen["tools"], json!(["tickets_close", "tickets_read"]));
                assert_eq!(
                    seen["read"],
                    json!({"text": slice.tickets.result_text("read"), "refused": false})
                );
                assert_eq!(seen["search"]["refused"], true, "{kind} {path}");
                assert!(
                    seen["search"]["text"]
                        .as_str()
                        .is_some_and(|text| text.starts_with("The MCP server \"docs\" ")),
                    "{kind} {path}: {seen}"
                );
            }
        }
    }
}

/// The README's gateway and routes for the docs server, which listens on `port`, put into
/// `config` as the README says.
fn with_routes_of_its_own(config: &str, port: u16) -> String {
    let readme = include_str!("../../../../../examples/agentgateway/README.md");
    let block = |start: &str| {
        let (_, rest) = readme.split_once(start).expect("the README's block");
        let (block, _) = rest.split_once("```").expect("the end of the block");
        format!("{start}{block}")
    };
    let address = address_from_gateway(port);
    let routes = block("- name: docs-calls\n").replace("docs:8080", &address);
    let gateway = block("  servers:\n    port: 3001\n");
    let (gateways, rest) = config.split_once("routes:\n").expect("routes");
    let rest = rest.replace(
        &format!("http://{address}/mcp"),
        "http://127.0.0.1:3001/docs",
    );
    format!("{gateways}{gateway}routes:\n{rest}{routes}")
}

/// A server built with the older official library starts its answer to a list and never finishes
/// it. With the README's routes of its own, every client still gets the other servers' tools and
/// can still call the silent server's.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node.js and `npm ci --ignore-scripts` in crates/behaviour-tests/mcp-clients"]
async fn a_silent_official_server_with_routes_of_its_own_does_not_stop_the_others() {
    let (_docs, port) = start_docs("silent").await;
    let slice = slice_with_docs_and(port, |config| with_routes_of_its_own(config, port)).await;
    let clients = [
        ("automatic", "2025-11-25"),
        ("default", "2025-11-25"),
        ("older", "2025-11-25"),
    ];
    assert_clients_work(&slice, &clients).await;
    let token = slice.token("dave", "support");
    McpClient::new(&slice.gateway, Some(&token))
        .call_tool("docs_search", json!({"query": "silence"}))
        .await
        .tool_text();
    assert_clients_see(
        &slice,
        &clients,
        &["tickets_close", "tickets_read"],
        &json!({"text": "found budgets", "refused": false}),
    )
    .await;
}
