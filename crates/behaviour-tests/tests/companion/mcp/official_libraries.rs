//! The official MCP client and server libraries through the checked example, as people use them:
//! no client is told which protocol version to use, except the one that is meant to be.
//!
//! The libraries are Node.js programs, so these tests need Node.js and `npm ci --ignore-scripts`
//! run in `crates/behaviour-tests/mcp-clients`, where their versions are pinned. Without them
//! the tests cannot run, so they are ignored by default and CI runs them with `--ignored`.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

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
    let output = Command::new("node")
        .args(["client.mjs", &slice.gateway.url(GATEWAY_MCP_PATH), kind])
        .args(ask.then_some("ask"))
        .env("MCP_TOKEN", token)
        .current_dir(programs())
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .expect("run the client");
    assert!(
        output.status.success(),
        "the {kind} client failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("the client prints JSON")
}

/// A slice whose docs server is an official library's, listening on `port`.
async fn slice_with_docs(port: u16) -> Slice {
    let slice = Slice::start_with(Transport::Dual, Transport::Dual, |config| {
        let docs = config
            .lines()
            .find(|line| line.contains("mcp: {host: http://"))
            .expect("the docs server");
        let address = address_from_gateway(port);
        config.replace(
            docs,
            &format!("        mcp: {{host: http://{address}/mcp}}"),
        )
    })
    .await;
    let token = slice.token("dave", "support");
    let mut dave = McpClient::new(&slice.gateway, Some(&token));
    dave.list_tools().await;
    slice.approve_all().await;
    slice
}

/// Every client connects, lists exactly the tools its caller may use, calls one on each server,
/// and is refused a hidden one, in the version `expected` names for it.
async fn assert_clients_work(slice: &Slice, expected: &[(&str, &str)]) {
    let token = slice.token("dave", "support");
    for (kind, version) in expected {
        let seen = run_client(slice, &token, kind, false).await;
        assert_eq!(
            seen,
            json!({
                "version": version,
                "session": null,
                "tools": ["docs_search", "tickets_close", "tickets_read"],
                "prompts": [],
                "resources": [],
                "search": {"text": "found budgets", "refused": false},
                "read": {"text": slice.tickets.result_text("read"), "refused": false},
                "hidden": {"text": REFUSED, "refused": true},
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
