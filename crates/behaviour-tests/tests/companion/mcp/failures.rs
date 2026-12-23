//! What callers and operators see when an MCP server fails, through the checked example with its
//! own time limits: the other servers keep working for both protocol generations, a call says
//! which server failed, and the checks are never skipped.

use std::time::{Duration, Instant};

use behaviour_tests::mcp_server::{EXPLANATION, Failure};
use behaviour_tests::wait::poll_until;

use super::generations::{
    OLDER_VERSIONS, client, connect, docs_without_a_credential, routes_from_readme,
    with_support_key,
};
use super::*;
use crate::mcp_client::{Answer, GATEWAY_MCP_PATH};

/// One client version of each generation.
const VERSIONS: [&str; 2] = [STATELESS_VERSION, OLDER_VERSIONS[0]];
const ALL_TOOLS: [&str; 3] = ["docs_search", "tickets_close", "tickets_read"];
const TICKETS_TOOLS: [&str; 2] = ["tickets_close", "tickets_read"];
/// How long the official clients wait for an answer to a list.
const CLIENTS_WAIT: Duration = Duration::from_secs(30);

/// How many calls of the docs server's `search` were allowed or refused in the audit log, and how
/// many reached that server.
async fn searches(slice: &Slice) -> (usize, usize) {
    let records = slice.audit().await;
    let recorded = records.iter().filter(|record| {
        record.action.as_deref() == Some("tools/call") && record.tool.as_deref() == Some("search")
    });
    (recorded.count(), slice.docs.tool_calls().len())
}

/// The gateway's own log lines about the calls that found the docs server stopped, once there are
/// `count` of them.
async fn logged_failed_calls(slice: &Slice, count: usize) -> Vec<String> {
    let find = async || {
        let log = slice.gateway.logs_now().await;
        let calls = log.lines().filter(|line| {
            line.contains("route=default/tool-calls ") && line.contains("Connection refused")
        });
        calls.map(str::to_owned).collect::<Vec<_>>()
    };
    let enough = poll_until(
        Duration::from_secs(20),
        Duration::from_millis(200),
        async || Some(find().await).filter(|lines| lines.len() >= count),
    );
    enough.await.expect("the gateway logs every failed call")
}

/// A slice whose tools have been listed once, as a client does first. Nobody has reviewed them.
async fn listed_slice() -> Slice {
    let slice = Slice::start(Transport::Dual).await;
    let token = slice.token("dave", "support");
    client(&slice, Some(&token), STATELESS_VERSION)
        .list_tools()
        .await;
    slice
}

/// A client of `version` that waits as long as the official ones.
fn patient_client<'a>(slice: &'a Slice, token: &str, version: &'static str) -> McpClient<'a> {
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(CLIENTS_WAIT)
        .build()
        .expect("a client");
    let url = slice.gateway.url(GATEWAY_MCP_PATH);
    if version == STATELESS_VERSION {
        McpClient::at(http, url, Some(token)).newest()
    } else {
        McpClient::at(http, url, Some(token))
    }
}

pub async fn gateway_metrics(slice: &Slice) -> String {
    reqwest::get(slice.gateway.stats_url("/metrics"))
        .await
        .expect("metrics")
        .text()
        .await
        .expect("readable")
}

async fn search(client: &mut McpClient<'_>) -> Answer {
    client.call_tool("docs_search", json!({"query": "x"})).await
}

async fn read(client: &mut McpClient<'_>) -> Answer {
    client.call_tool("tickets_read", json!({"id": "T-1"})).await
}

/// A call to the failed `server` says so in an answer to the caller's own request, without the
/// server's own sign-in challenge. (`Answer::result` finds only an answer with the caller's id.)
pub(super) fn assert_names(server: &str, answer: &Answer, version: &str, case: &str) {
    assert_eq!(answer.status, StatusCode::OK, "{case} {version}");
    assert_eq!(answer.result()["isError"], true, "{case} {version}");
    let text = answer.content_text();
    assert!(
        text.starts_with(&format!("The MCP server \"{server}\" "))
            && text.ends_with("Other servers are not affected."),
        "{case} {version}: {text}"
    );
    assert!(
        answer.header("www-authenticate").is_none(),
        "{case} {version}"
    );
    let complete = answer.result().get("resultType") == Some(&json!("complete"));
    assert_eq!(complete, version == STATELESS_VERSION, "{case}");
}

/// With docs failing, a client connects, sees and uses the tickets server. The list does not say
/// that docs is missing: operators see that, and callers do not.
async fn assert_tickets_usable(slice: &Slice, token: &str, version: &'static str, case: &str) {
    let mut dave = client(slice, Some(token), version);
    if (version, case) == (STATELESS_VERSION, "404") {
        // To the gateway this looks like a server that speaks only older versions, so a client
        // that can fall back does. `discovery_slice` shows the setup that prevents it.
        let answer = dave.request("server/discover", json!({})).await;
        assert_eq!(answer.error()["code"], -32601);
    } else {
        connect(&mut dave, version).await.result();
    }
    let list = dave.list_tools().await;
    assert_eq!(list.tool_names(), TICKETS_TOOLS, "{case} {version}");
    assert!(
        !list.body.contains("docs"),
        "{case} {version}: {}",
        list.body
    );
    // The tool that Dave may not use is still known as the tickets server's, although only one
    // server is left in the list.
    let calls = slice.tickets.tool_calls().len();
    let refused = dave.call_tool("tickets_delete", json!({"id": "T-1"})).await;
    assert_eq!(refused.refusal_code(), "unknown_tool", "{case} {version}");
    assert_eq!(slice.tickets.tool_calls().len(), calls, "{case} {version}");
    assert_eq!(
        read(&mut dave).await.tool_text(),
        slice.tickets.result_text("read"),
        "{case} {version}"
    );
}

/// The policy was asked about each tool by its own name and server, although only one server was
/// left in some lists. Otherwise a rule that forbids `delete` would not match `tickets_delete`.
/// `records` are those written while docs failed.
fn assert_tools_named_correctly(records: &[AuditRow]) {
    let tickets = counts("tickets", [3, 2, 1]);
    let lists: Vec<_> = records
        .iter()
        .filter(|record| record.point == "mcp_list")
        .collect();
    assert!(!lists.is_empty());
    for list in lists {
        let servers = list.tool_counts.as_array().expect("counts");
        assert!(servers.contains(&tickets), "{list:?}");
    }
    for tool in records.iter().filter_map(|record| record.tool.as_deref()) {
        assert!(
            ["search", "read", "close", "delete"].contains(&tool),
            "{tool}"
        );
    }
}

/// The value of a metric of the companion service with `labels`, or 0 if it has none yet.
async fn metric(slice: &Slice, name: &str, labels: &[&str]) -> f64 {
    let text = reqwest::get(format!("http://{}/metrics", slice.companion_http))
        .await
        .expect("metrics")
        .text()
        .await
        .expect("readable");
    text.lines()
        .find(|line| {
            line.split_once('{').is_some_and(|(found, _)| found == name)
                && labels.iter().all(|label| line.contains(label))
        })
        .and_then(|line| line.rsplit(' ').next())
        .map_or(0.0, |value| value.parse().expect("a number"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_server_is_named_and_the_others_keep_working_until_it_recovers() {
    use Failure::{BreaksOff, Refuses, SendsOtherJson, SendsWebPage};
    let mut slice = listed_slice().await;
    let cases = [
        ("stopped", None),
        ("401", Some(Refuses(StatusCode::UNAUTHORIZED))),
        ("403", Some(Refuses(StatusCode::FORBIDDEN))),
        ("404", Some(Refuses(StatusCode::NOT_FOUND))),
        ("429", Some(Refuses(StatusCode::TOO_MANY_REQUESTS))),
        ("500", Some(Refuses(StatusCode::INTERNAL_SERVER_ERROR))),
        ("web page", Some(SendsWebPage)),
        ("other JSON", Some(SendsOtherJson)),
        ("broken off", Some(BreaksOff { stream: false })),
        ("exchange refused", None),
        ("exchange failing", None),
    ];
    let mut calls = Vec::new();
    for (case, failure) in cases {
        let recorded = slice.audit().await.len();
        slice.docs.fail(failure);
        match case {
            "stopped" => slice.docs.stop().await,
            "exchange refused" => slice
                .issuer
                .refuse_exchanges(StatusCode::BAD_REQUEST, "invalid_grant"),
            "exchange failing" => slice
                .issuer
                .refuse_exchanges(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable"),
            _ => {}
        }
        // agentgateway keeps exchanged tokens for a while, so each case has its own caller.
        let token = slice.token(&format!("dave-{}", case.replace(' ', "-")), "support");
        for version in VERSIONS {
            assert_tickets_usable(&slice, &token, version, case).await;
            let mut dave = client(&slice, Some(&token), version);
            let before = searches(&slice).await;
            let failed = search(&mut dave).await;
            let after = searches(&slice).await;
            calls.push((case, version, after.0 - before.0, after.1 - before.1));
            assert_names("docs", &failed, version, case);
            assert_eq!(
                failed.content_text().contains("refused the credential"),
                ["401", "403"].contains(&case),
                "{case}: {}",
                failed.content_text()
            );
        }
        assert_tools_named_correctly(&slice.audit().await[recorded..]);
        if case == "stopped" {
            // The gateway's log has both calls with their user. It names the server and the tool
            // only for the current client; for the older one it has just the failed greeting.
            let logged = logged_failed_calls(&slice, VERSIONS.len()).await;
            let [current, older] = logged.as_slice() else {
                panic!("{logged:#?}");
            };
            let user = "jwt.sub=dave-stopped";
            for part in [user, "mcp.target=docs", "gen_ai.tool.name=search"] {
                assert!(current.contains(part), "{part}: {current}");
            }
            for part in [user, "mcp.method.name=initialize"] {
                assert!(older.contains(part), "{part}: {older}");
            }
            assert!(!older.contains("docs"), "{older}");
        }
        // The next request finds the server again. Nothing is restarted but the server itself.
        slice.docs.fail(None);
        slice.issuer.accept_exchanges();
        if case == "stopped" {
            slice.docs.restart().await.expect("the port is free");
        }
        for version in VERSIONS {
            let mut dave = client(&slice, Some(&token), version);
            let list = dave.list_tools().await;
            assert_eq!(list.tool_names(), ALL_TOOLS, "after {case} {version}");
            assert_eq!(
                search(&mut dave).await.tool_text(),
                slice.docs.result_text("search")
            );
        }
    }
    // For a client of an older version, the gateway greets the server before it asks the companion.
    // When the greeting fails, the call is neither decided nor recorded, and it never gets to the
    // server. Only the server that breaks off answers the greeting. Every call that gets to a
    // server is recorded.
    for (case, version, recorded, reached) in &calls {
        let greeted = *version == STATELESS_VERSION || *case == "broken off";
        let expected = usize::from(greeted);
        assert_eq!(*recorded, expected, "{case} {version}: {calls:#?}");
        assert!(reached <= recorded, "{case} {version}: {calls:#?}");
    }
}

/// A server that never answers delays connecting and a list by less time than clients wait, even
/// when the healthy server beside it is slow, and the healthy server's tools can be called.
#[tokio::test(flavor = "multi_thread")]
async fn a_hung_server_delays_a_list_and_does_not_fail_it() {
    let slice = listed_slice().await;
    slice.docs.fail(Some(Failure::Hangs));
    slice
        .tickets
        .fail(Some(Failure::Slow(Duration::from_secs(5))));
    let token = slice.token("dave", "support");
    let connect_list_and_call = async |version: &'static str| {
        let mut dave = patient_client(&slice, &token, version);
        connect(&mut dave, version).await.result();
        let list = dave.list_tools().await;
        assert_eq!(list.tool_names(), TICKETS_TOOLS, "{version}");
        assert_eq!(
            read(&mut dave).await.tool_text(),
            slice.tickets.result_text("read"),
            "{version}"
        );
    };
    tokio::join!(
        connect_list_and_call(STATELESS_VERSION),
        connect_list_and_call(OLDER_VERSIONS[0])
    );
}

/// How long a server that has started its answer may be silent on the routes for lists:
/// `responseIdleTimeout` in the example.
const SILENCE_LIMIT: Duration = Duration::from_secs(20);

/// Sends one request as a client of `version` that waits as long as the official ones, and checks
/// that the gateway ends it at [`SILENCE_LIMIT`] without an answer. agentgateway closes the
/// connection, which clients report as a failed request.
async fn assert_fails_at_silence_limit(
    slice: &Slice,
    token: &str,
    version: &str,
    method: &str,
    mut params: Value,
) {
    let mut request = reqwest::Client::builder()
        .no_proxy()
        .timeout(CLIENTS_WAIT)
        .build()
        .expect("a client")
        .post(slice.gateway.url(GATEWAY_MCP_PATH))
        .bearer_auth(token)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", version);
    if version == STATELESS_VERSION {
        request = request.header("mcp-method", method);
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": version,
            "io.modelcontextprotocol/clientInfo": {"name": "behaviour-tests", "version": "1.0.0"},
            "io.modelcontextprotocol/clientCapabilities": {},
        });
    }
    let message = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let started = Instant::now();
    let answer = async { request.json(&message).send().await?.text().await }.await;
    let waited = started.elapsed();
    let error = answer.expect_err("a server is silent, so there is no answer");
    assert!(
        !error.is_timeout(),
        "{method} {version}: the gateway ends the request, not the client"
    );
    assert!(
        (SILENCE_LIMIT..SILENCE_LIMIT + Duration::from_secs(5)).contains(&waited),
        "{method} {version}: {waited:?}"
    );
}

/// What the gateway's metrics show while a request waits for docs or tickets: the server's position
/// under `targets`, counted from 0.
const WAITS_FOR_DOCS: &str =
    "agentgateway_requests_active{backend=\"/mcp//gateway/default/default/tools/backend0/0\"} 1";
const WAITS_FOR_TICKETS: &str =
    "agentgateway_requests_active{backend=\"/mcp//gateway/default/default/tools/backend0/1\"} 1";

/// The servers the gateway waits for ten seconds from now, from its metrics, in order.
async fn waited_for(slice: &Slice) -> Vec<String> {
    tokio::time::sleep(Duration::from_secs(10)).await;
    let mut lines: Vec<String> = gateway_metrics(slice)
        .await
        .lines()
        .filter(|line| line.contains("requests_active") && line.contains("/tools/backend0/"))
        .filter(|line| line.ends_with("} 1"))
        .map(str::to_owned)
        .collect();
    lines.sort();
    lines
}

/// A server that goes silent in its answer to a handshake keeps clients from connecting, like one
/// that goes silent in a list: agentgateway waits for every server to choose a version.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_goes_silent_in_the_handshake_fails_connecting_in_the_documented_time() {
    let slice = listed_slice().await;
    let token = slice.token("dave", "support");
    slice.docs.fail(Some(Failure::GoesSilentIn("initialize")));
    slice
        .tickets
        .fail(Some(Failure::GoesSilentIn("server/discover")));
    let older = json!({
        "protocolVersion": OLDER_VERSIONS[0],
        "capabilities": {},
        "clientInfo": {"name": "behaviour-tests", "version": "1.0.0"},
    });
    let ((), (), waiting) = tokio::join!(
        assert_fails_at_silence_limit(&slice, &token, OLDER_VERSIONS[0], "initialize", older),
        assert_fails_at_silence_limit(
            &slice,
            &token,
            STATELESS_VERSION,
            "server/discover",
            json!({})
        ),
        waited_for(&slice),
    );
    assert_eq!(waiting, [WAITS_FOR_DOCS, WAITS_FOR_TICKETS]);
    slice.docs.fail(None);
    slice.tickets.fail(None);
    for version in VERSIONS {
        connect(&mut client(&slice, Some(&token), version), version)
            .await
            .result();
    }
}

/// A server that starts its answer to a list and then sends nothing is the one failure that takes
/// the whole list with it, for both generations. It ends within the documented time, calls to the
/// other servers keep working, and lists return when the server recovers.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_goes_silent_fails_lists_but_not_calls_to_others() {
    let slice = listed_slice().await;
    let token = slice.token("dave", "support");
    slice.docs.fail(Some(Failure::GoesSilentIn("tools/list")));
    for version in VERSIONS {
        let asked = slice.docs.requests_for("tools/list").len();
        let failed =
            assert_fails_at_silence_limit(&slice, &token, version, "tools/list", json!({}));
        let ((), waiting) = tokio::join!(failed, waited_for(&slice));
        assert_eq!(waiting, [WAITS_FOR_DOCS], "{version}");
        // The server went silent in the list itself, not in a handshake before it.
        assert_eq!(
            slice.docs.requests_for("tools/list").len(),
            asked + 1,
            "{version}"
        );
        assert_eq!(
            read(&mut client(&slice, Some(&token), version))
                .await
                .tool_text(),
            slice.tickets.result_text("read")
        );
    }
    // Afterwards the metrics show only that lists failed.
    let metrics = gateway_metrics(&slice).await;
    let failures: Vec<&str> = metrics
        .lines()
        .filter(|line| line.contains("mcp_requests_total") && line.contains("gateway_error"))
        .collect();
    assert!(
        failures
            .iter()
            .all(|line| line.contains("method=\"tools/list\"")),
        "{failures:?}"
    );
    let count: f64 = failures
        .iter()
        .filter_map(|line| line.rsplit(' ').next())
        .map(|value| value.parse::<f64>().expect("a number"))
        .sum();
    assert_eq!(count, 2.0, "{failures:?}");
    slice.docs.fail(None);
    for version in VERSIONS {
        let list = client(&slice, Some(&token), version).list_tools().await;
        assert_eq!(list.tool_names(), ALL_TOOLS, "{version}");
    }
}

/// `config` with the README's gateway and routes of its own for the docs server.
pub(super) fn with_routes_of_its_own(config: &str) -> String {
    let readme = include_str!("../../../../../examples/agentgateway/README.md");
    let block = |start: &str| {
        let (_, rest) = readme.split_once(start).expect("the README's block");
        let (block, _) = rest.split_once("```").expect("the end of the block");
        format!("{start}{block}")
    };
    // The docs server is the only one of the example without TLS.
    let (_, address) = config
        .split_once("mcp: {host: http://")
        .expect("the docs server");
    let (address, _) = address.split_once('}').expect("its address");
    let address = format!("http://{address}");
    let routes = block("- name: docs-calls\n").replace("http://docs:8080/mcp", &address);
    let gateway = block("  servers:\n    port: 3001\n");
    let (gateways, rest) = config.split_once("routes:\n").expect("routes");
    let rest = rest.replace(&address, "http://127.0.0.1:3001/docs");
    format!("{gateways}{gateway}routes:\n{rest}{routes}")
}

/// With routes of its own, a server that goes silent or lists a tool that breaks the protocol
/// costs callers only its own tools, and administrators see which server it is. While it works,
/// nothing differs for callers, the audit log or the server: tools keep their names, each request
/// is checked and recorded once, the server gets the caller's exchanged token, also when it needs
/// a session, and progress arrives.
#[tokio::test(flavor = "multi_thread")]
async fn a_troublesome_server_with_routes_of_its_own_costs_only_its_own_tools() {
    // Clients of 2026-07-28 do not see a server that knows only older versions, on any route.
    for (docs, versions) in [
        (Transport::Dual, &VERSIONS[..]),
        (Transport::Legacy, &VERSIONS[1..]),
    ] {
        let slice = Slice::start_with(docs, Transport::Dual, with_routes_of_its_own).await;
        let token = slice.token("dave", "support");
        // Callers reach the server only through the checks, never at the address of its own routes.
        let direct = reqwest::Client::new()
            .post(slice.gateway.url("/docs"))
            .bearer_auth(&token)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .send()
            .await
            .expect("an answer");
        assert_eq!(direct.status(), StatusCode::NOT_FOUND);
        assert!(slice.docs.requests().is_empty());
        for &version in versions {
            let mut dave = patient_client(&slice, &token, version);
            connect(&mut dave, version).await.result();
            for events in [false, true] {
                slice.docs.answer_in_events(events);
                let recorded = slice.audit().await.len();
                assert_eq!(dave.list_tools().await.tool_names(), ALL_TOOLS, "{version}");
                let found = search(&mut dave).await;
                assert_eq!(found.tool_text(), slice.docs.result_text("search"));
                let records = slice.audit().await.split_off(recorded);
                let lists: Vec<_> = records.iter().filter(|r| r.point == "mcp_list").collect();
                assert_eq!(lists.len(), 1, "{version}: {records:?}");
                let servers = lists[0].tool_counts.as_array().expect("counts");
                assert!(servers.contains(&counts("docs", [1, 1, 0])), "{servers:?}");
                let calls: Vec<_> = records.iter().filter(|r| r.tool.is_some()).collect();
                assert_eq!(calls.len(), 1, "{version}: {records:?}");
                assert_eq!(calls[0].server.as_deref(), Some("docs"));
                assert_eq!(calls[0].tool.as_deref(), Some("search"));
            }
            for request in slice.docs.requests() {
                let received = request.header("authorization").expect("a token");
                let received = received.trim_start_matches("Bearer ");
                assert_eq!(subject_of(received).as_deref(), Some("dave"), "{version}");
                assert_ne!(received, token, "the caller's own token");
            }
            generations::assert_progress_arrives(&slice.docs, &mut dave, "docs_search", version)
                .await;

            let search_tool = json!({"name": "search", "inputSchema": {"type": "object"}});
            slice
                .docs
                .set_tools(vec![search_tool.clone(), json!({"name": "broken"})]);
            for events in [true, false] {
                slice.docs.answer_in_events(events);
                let missing = async || {
                    let labels = ["server=\"docs\"", "outcome=\"missing\""];
                    metric(&slice, "companion_mcp_server_lists_total", &labels).await
                };
                let before = missing().await;
                let list = dave.list_tools().await;
                assert_eq!(list.tool_names(), TICKETS_TOOLS, "{version} {events}");
                assert!(missing().await > before, "{version} {events}");
            }
            let found = search(&mut dave).await;
            assert_eq!(found.tool_text(), slice.docs.result_text("search"));
            slice.docs.set_tools(vec![search_tool]);

            let handshake = if version == STATELESS_VERSION {
                "server/discover"
            } else {
                "initialize"
            };
            for method in ["tools/list", handshake] {
                slice.docs.fail(Some(Failure::GoesSilentIn(method)));
                let mut dave = patient_client(&slice, &token, version);
                connect(&mut dave, version).await.result();
                if method == "tools/list" {
                    let list = dave.list_tools().await;
                    assert_eq!(list.tool_names(), TICKETS_TOOLS, "{method} {version}");
                }
                let text = read(&mut dave).await;
                assert_eq!(text.tool_text(), slice.tickets.result_text("read"));
                slice.docs.fail(None);
            }

            slice
                .docs
                .fail(Some(Failure::Refuses(StatusCode::UNAUTHORIZED)));
            let refused = search(&mut patient_client(&slice, &token, version)).await;
            assert_names("docs", &refused, version, "401");
            slice.docs.fail(None);
            let list = dave.list_tools().await;
            assert_eq!(list.tool_names(), ALL_TOOLS, "{version}");
        }
    }
}

/// When no server answers, the client is told so, never to sign in: only the gateway's own
/// refusal of the caller's token may do that.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_gateway_asks_a_caller_to_sign_in() {
    let slice = listed_slice().await;
    let token = slice.token("dave", "support");
    // Passes sign-in, which allows for clocks that differ, and is then refused by the exchange.
    let mut claims = slice.issuer.standard_claims("late");
    claims["aud"] = json!(RESOURCE);
    claims["team"] = json!("support");
    claims["exp"] = json!(claims["iat"].as_i64().expect("a time") - 20);
    let expired = slice
        .issuer
        .mint(Some(ACCESS_TOKEN_TYPE), &claims)
        .expect("token");
    let connects = async |dave: &mut McpClient<'_>, version: &str| {
        if version == STATELESS_VERSION {
            dave.request("server/discover", json!({})).await
        } else {
            dave.initialize().await
        }
    };
    for version in VERSIONS {
        let mut late = client(&slice, Some(&expired), version);
        for answer in [
            connects(&mut late, version).await,
            late.list_tools().await,
            search(&mut late).await,
        ] {
            assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{version}");
            assert!(
                answer.header("www-authenticate").is_some_and(
                    |value| value.contains(&format!("resource_metadata=\"{METADATA_URL}\""))
                ),
                "{version}"
            );
        }
    }
    for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
        slice.docs.fail(Some(Failure::Refuses(status)));
        slice.tickets.fail(Some(Failure::Refuses(status)));
        for version in VERSIONS {
            let mut dave = client(&slice, Some(&token), version);
            for answer in [connects(&mut dave, version).await, dave.list_tools().await] {
                assert_eq!(answer.status, StatusCode::BAD_GATEWAY, "{version}");
                assert!(answer.header("www-authenticate").is_none(), "{version}");
                assert!(
                    answer.error()["message"]
                        .as_str()
                        .is_some_and(|text| text.starts_with("No MCP server is available."))
                );
            }
        }
    }
}

/// A 2026-07-28 server that refuses a call with 400 or 422 can say what is wrong with it, and that
/// reaches the caller. For an older client the refusal names the server and the status. So does a
/// 404 for everyone, because a proxy or web framework may have sent it for a missing server.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_can_tell_a_newer_client_what_is_wrong_with_a_call() {
    let slice = listed_slice().await;
    let token = slice.token("dave", "support");
    for status in [
        StatusCode::BAD_REQUEST,
        StatusCode::NOT_FOUND,
        StatusCode::UNPROCESSABLE_ENTITY,
    ] {
        slice.docs.fail(Some(Failure::Explains(status)));
        let newer = search(&mut client(&slice, Some(&token), STATELESS_VERSION)).await;
        if status == StatusCode::NOT_FOUND {
            assert_names("docs", &newer, STATELESS_VERSION, "explains");
        } else {
            assert_eq!(newer.status, status);
            assert_eq!(newer.error()["message"], EXPLANATION);
        }
        let older = search(&mut client(&slice, Some(&token), OLDER_VERSIONS[0])).await;
        assert_names("docs", &older, OLDER_VERSIONS[0], "explains");
        assert!(older.content_text().contains(status.as_str()));
        assert!(older.content_text().contains("refused the arguments"));
    }
}

/// A failed server changes nothing for a caller who may not use it. Alice does not see the name
/// of tickets in a list, and her calls to it are refused as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_caller_is_not_told_about_a_failed_server_they_may_not_use() {
    let slice = listed_slice().await;
    let token = slice.token("alice", "ml-platform");
    slice
        .tickets
        .fail(Some(Failure::Refuses(StatusCode::INTERNAL_SERVER_ERROR)));
    for version in VERSIONS {
        let list = client(&slice, Some(&token), version).list_tools().await;
        assert_eq!(list.tool_names(), ["docs_search"]);
        assert!(!list.body.contains("tickets"), "{}", list.body);
    }
    let refused = read(&mut client(&slice, Some(&token), STATELESS_VERSION)).await;
    assert_eq!(refused.refusal_code(), "unknown_tool");
    // agentgateway greets the server before it asks about an older client's call, so the answer
    // is about the greeting. It holds only the server name the caller sent.
    let greeted = read(&mut client(&slice, Some(&token), OLDER_VERSIONS[0])).await;
    assert!(
        greeted
            .content_text()
            .starts_with("The MCP server \"tickets\" is unavailable")
    );
    assert!(slice.tickets.tool_calls().is_empty());
}

/// An operator can see which server is left out and since when.
#[tokio::test(flavor = "multi_thread")]
async fn metrics_and_logs_name_the_missing_server_and_since_when() {
    let mut slice = listed_slice().await;
    let token = slice.token("dave", "support");
    let count = async |slice: &Slice, server: &str, outcome: &str| {
        metric(
            slice,
            "companion_mcp_server_lists_total",
            &[
                &format!("server=\"{server}\""),
                &format!("outcome=\"{outcome}\""),
            ],
        )
        .await
    };
    let last = async |slice: &Slice, server: &str, what: &str| {
        metric(
            slice,
            &format!("companion_mcp_server_last_{what}_timestamp"),
            &[&format!("server=\"{server}\"")],
        )
        .await
    };
    assert_eq!(count(&slice, "docs", "missing").await, 0.0);
    assert_eq!(last(&slice, "docs", "missing").await, 0.0);
    let seen = last(&slice, "docs", "listed").await;
    assert!(seen > 0.0, "the time docs was last listed");
    slice.docs.stop().await;
    // The times are in seconds.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    client(&slice, Some(&token), STATELESS_VERSION)
        .list_tools()
        .await;
    assert_eq!(count(&slice, "docs", "missing").await, 1.0);
    assert_eq!(count(&slice, "tickets", "missing").await, 0.0);
    assert_eq!(last(&slice, "docs", "listed").await, seen);
    assert!(last(&slice, "docs", "missing").await > seen);
    assert!(last(&slice, "tickets", "listed").await > seen);
    let logs = slice.gateway.logs_now().await;
    assert!(
        logs.contains("upstream 'docs' failed during fanout, skipping"),
        "{logs}"
    );
}

/// Skipping a failed server never lets a list or a call past a check that cannot be made.
#[tokio::test(flavor = "multi_thread")]
async fn lists_and_calls_are_refused_when_they_cannot_be_checked_or_recorded() {
    for broken in ["audit log", "policy service", "database", "companion"] {
        let mut slice = listed_slice().await;
        let token = slice.token("dave", "support");
        slice.docs.stop().await;
        assert_tickets_usable(&slice, &token, STATELESS_VERSION, broken).await;
        match broken {
            "audit log" => {
                let database = slice.database.pool.get().await.expect("connection");
                database
                    .batch_execute("ALTER TABLE audit_log RENAME TO audit_log_unavailable")
                    .await
                    .expect("the audit log is gone");
            }
            "policy service" => slice.policy.stop().await,
            "database" => slice.database.stop().await,
            _ => stop_companion(&mut slice.stop_companion, &mut slice.companion).await,
        }
        let reached = || {
            (
                slice.tickets.tool_calls().len(),
                slice.tickets.requests_for("tools/list").len(),
            )
        };
        let before = reached();
        for version in VERSIONS {
            let mut dave = client(&slice, Some(&token), version);
            let list = dave.list_tools().await;
            let call = read(&mut dave).await;
            let listing = list.error()["message"].as_str().expect("a message");
            assert_eq!(list.error()["code"], -32603, "{broken} {version}");
            if broken == "companion" {
                for answer in [&list, &call] {
                    let message = &answer.error()["message"];
                    assert_eq!(message, "guardrail check failed", "{version}");
                }
                continue;
            }
            // The companion says that a retry may work, and gives a request id where there is a
            // record to find with it.
            assert_eq!(call.result()["isError"], true, "{broken} {version}");
            for text in [listing, &call.content_text()] {
                let unavailable = text.starts_with("temporarily_unavailable: ");
                assert!(unavailable, "{broken} {version}: {text}");
                let recorded = text.contains("Request ID: ");
                assert_eq!(recorded, broken == "policy service", "{text}");
            }
        }
        assert_eq!(reached().0, before.0, "{broken}");
        if broken == "companion" {
            // The other checks record or decide a list once the servers have answered.
            assert_eq!(reached().1, before.1);
        }
        // The alerts go by these outcomes. Only the policy service is asked after the servers. The
        // other failures stop an older client's list at the gateway's own `initialize`, which
        // agentgateway counts instead of the list, so the companion's own count has to show them.
        let expected = if broken == "policy service" {
            ("protocol_error", 2.0)
        } else {
            ("gateway_error", 1.0)
        };
        assert_eq!(failed_lists(&slice).await, [expected], "{broken}");
        if broken != "companion" {
            let failed = ["point=\"mcp\"", "outcome=\"failed\""];
            let failed = metric(&slice, "companion_checks_total", &failed).await;
            assert!(failed >= 4.0, "{broken}: {failed}");
        }
    }
    // A list for a caller who may not use the gateway counts like one that could not be checked.
    let slice = listed_slice().await;
    let token = slice.token("dave", "support");
    let dave = format!("{}#dave", slice.issuer.issuer());
    slice.set_blocked(Records::Users, &dave, true).await;
    let list = client(&slice, Some(&token), STATELESS_VERSION)
        .list_tools()
        .await;
    assert_eq!(list.error()["data"]["code"], "caller_blocked");
    assert_eq!(failed_lists(&slice).await, [("gateway_error", 1.0)]);
}

/// How many tool lists agentgateway counts as failed, by the outcomes that the alerts go by.
async fn failed_lists(slice: &Slice) -> Vec<(&'static str, f64)> {
    let metrics = gateway_metrics(slice).await;
    let count = |outcome: &str| -> f64 {
        metrics
            .lines()
            .filter(|line| {
                line.starts_with("agentgateway_mcp_requests_total{")
                    && line.contains("method=\"tools/list\"")
                    && line.contains(&format!("outcome=\"{outcome}\""))
            })
            .filter_map(|line| line.rsplit(' ').next())
            .map(|value| value.parse::<f64>().expect("a number"))
            .sum()
    };
    ["gateway_error", "protocol_error"]
        .map(|outcome| (outcome, count(outcome)))
        .into_iter()
        .filter(|(_, count)| *count > 0.0)
        .collect()
}

/// A tool may run longer than agentgateway's own limit of 10 seconds, although it sends nothing
/// until it is done.
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_may_take_longer_than_a_list() {
    let slice = listed_slice().await;
    let token = slice.token("dave", "support");
    slice
        .tickets
        .fail(Some(Failure::Slow(Duration::from_secs(12))));
    let answer = read(&mut client(&slice, Some(&token), STATELESS_VERSION)).await;
    assert_eq!(answer.tool_text(), slice.tickets.result_text("read"));
}

/// A server that worked for hours can fail in the middle of an answer. When its connection
/// closes, a list leaves the server out, and only the call it was answering fails. When it goes
/// silent in one call, lists still have its tools. Calls already running, on that server or
/// another, finish either way.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_fails_partway_through_an_answer_affects_only_that_answer() {
    let slice = listed_slice().await;
    let token = slice.token("dave", "support");
    for version in VERSIONS {
        let new_client = || client(&slice, Some(&token), version);
        let mut on_docs = new_client();
        let on_docs = on_docs
            .call_tool_with_progress("docs_search", json!({"query": "x"}))
            .await;
        let mut on_tickets = new_client();
        let on_tickets = on_tickets
            .call_tool_with_progress("tickets_read", json!({"id": "T-1"}))
            .await;

        let recorded = slice.audit().await.len();
        slice.docs.fail(Some(Failure::BreaksOff { stream: true }));
        let started = Instant::now();
        assert_tickets_usable(&slice, &token, version, "broken off").await;
        assert_tools_named_correctly(&slice.audit().await[recorded..]);
        // The answer has begun, so its status is sent and the gateway cannot name the server.
        let failed = search(&mut new_client()).await;
        assert_eq!(failed.error()["message"], "upstream stream failed");
        // The gateway's log can.
        let logs = slice.gateway.logs_now().await;
        assert!(
            logs.lines()
                .any(|line| line.contains("mcp.target=docs") && line.contains("mcp.error.code=")),
            "{logs}"
        );
        assert!(started.elapsed() < Duration::from_secs(5), "{version}");

        slice.docs.fail(Some(Failure::GoesSilentIn("tools/call")));
        let mut waiting = new_client();
        let silent = tokio::time::timeout(Duration::from_secs(4), search(&mut waiting));
        let others = async {
            let list = new_client().list_tools().await;
            assert_eq!(list.tool_names(), ALL_TOOLS, "{version}");
            let answer = read(&mut new_client()).await;
            assert_eq!(answer.tool_text(), slice.tickets.result_text("read"));
            Instant::now()
        };
        let started = Instant::now();
        let (silent, others_done) = tokio::join!(silent, others);
        assert!(silent.is_err(), "the silent call is still waiting");
        assert!(others_done - started < Duration::from_secs(4), "{version}");

        slice.docs.finish_call();
        slice.tickets.finish_call();
        for (answer, server, tool) in [
            (on_docs, &slice.docs, "search"),
            (on_tickets, &slice.tickets, "read"),
        ] {
            let text = answer.text().await.expect("readable");
            assert!(
                text.contains(&server.result_text(tool)),
                "{version}: {text}"
            );
        }

        slice.docs.fail(None);
        assert_eq!(new_client().list_tools().await.tool_names(), ALL_TOOLS);
        assert_eq!(
            search(&mut new_client()).await.tool_text(),
            slice.docs.result_text("search")
        );
    }
}

/// Callers with an API key get the same errors and time limits as callers with a token. A wrong
/// key still gets the gateway's own refusal.
#[tokio::test(flavor = "multi_thread")]
async fn callers_with_a_key_are_told_about_a_failed_server_too() {
    let key = random_hex();
    let slice = Slice::configured(Transport::Dual, with_support_key(&key)).await;
    let with_key = |key: &str, version: &'static str| {
        let mut bot = client(&slice, None, version);
        bot.api_key = Some(key.to_owned());
        bot
    };
    with_key(&key, STATELESS_VERSION).list_tools().await;
    let read =
        async |mut bot: McpClient<'_>| bot.call_tool("tickets_read", json!({"id": "T-1"})).await;
    slice
        .tickets
        .fail(Some(Failure::Refuses(StatusCode::UNAUTHORIZED)));
    for version in VERSIONS {
        let list = with_key(&key, version).list_tools().await;
        assert_eq!(list.status, StatusCode::BAD_GATEWAY, "{version}");
        assert!(list.header("www-authenticate").is_none(), "{version}");
        assert_names(
            "tickets",
            &read(with_key(&key, version)).await,
            version,
            "key",
        );
        let wrong = random_hex();
        for refused in [
            with_key(&wrong, version).list_tools().await,
            read(with_key(&wrong, version)).await,
        ] {
            assert_eq!(refused.status, StatusCode::UNAUTHORIZED, "{version}");
            assert!(!refused.body.contains("MCP server"), "{}", refused.body);
        }
    }
    slice
        .tickets
        .fail(Some(Failure::Slow(Duration::from_secs(12))));
    let slow = read(with_key(&key, STATELESS_VERSION)).await;
    assert_eq!(slow.tool_text(), slice.tickets.result_text("read"));
}

/// The two paths of `discovery_slice`.
const PATHS: [&str; 2] = [GATEWAY_MCP_PATH, "/mcp/current"];

/// Two servers that speak only the newest version, on the main path and on the README's second
/// path, for callers with a token or with `key`. On the second path the gateway answers
/// `server/discover` itself, and with `on_main_path` it does so on the main one too, as the
/// README describes.
pub(super) async fn discovery_slice(key: &str, on_main_path: bool) -> Slice {
    let mut setup = with_support_key(key);
    if on_main_path {
        setup.gateway.push((
            "request.path in ['/mcp/current']",
            "request.path in ['/mcp', '/mcp/current']".to_owned(),
        ));
    }
    let transports = (Transport::Stateless, Transport::Stateless);
    let slice = Slice::start_set_up(transports, setup, |config| {
        let routes = routes_from_readme();
        let (before, rest) = routes.split_once("      - name: notes\n").expect("notes");
        let (_, after) = rest
            .split_once("- name: current-tool-calls\n")
            .expect("the calls");
        format!(
            "{}{before}      - *docs\n      - *tickets\n- name: current-tool-calls\n{after}",
            docs_without_a_credential(config)
        )
    })
    .await;
    let token = slice.token("dave", "support");
    client(&slice, Some(&token), STATELESS_VERSION)
        .list_tools()
        .await;
    slice
}

/// A 2026-07-28 client at `path` with a token or an API key.
fn client_at<'a>(
    slice: &'a Slice,
    path: &str,
    token: Option<&str>,
    key: Option<&str>,
) -> McpClient<'a> {
    let url = slice.gateway.url(path);
    let mut client = McpClient::at(slice.gateway.client().clone(), url, token).newest();
    client.api_key = key.map(str::to_owned);
    client
}

/// What the gateway answers to `server/discover` itself: only what it serves.
fn own_discovery_answer() -> Value {
    json!({
        "resultType": "complete",
        "supportedVersions": [STATELESS_VERSION],
        "capabilities": {"tools": {}},
        "ttlMs": 0,
        "cacheScope": "private",
    })
}

/// A proxy answers 404 for a stopped app. agentgateway takes that for a server that does not know
/// the newest version, and then no client can connect to servers that speak only that. Where the
/// gateway answers discovery itself, clients connect and use the other server.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_answers_404_does_not_stop_clients_where_the_gateway_answers_discovery() {
    let key = random_hex();
    for on_main_path in [false, true] {
        let slice = discovery_slice(&key, on_main_path).await;
        let token = slice.token("dave", "support");
        for status in [
            StatusCode::NOT_FOUND,
            StatusCode::BAD_REQUEST,
            StatusCode::METHOD_NOT_ALLOWED,
        ] {
            slice.docs.fail(Some(Failure::Refuses(status)));
            for (token, key) in [(Some(&*token), None), (None, Some(&*key))] {
                for path in PATHS {
                    let case = format!("{status} at {path}, with a key: {}", key.is_some());
                    let mut caller = client_at(&slice, path, token, key);
                    let connected = connect(&mut caller, STATELESS_VERSION).await;
                    if path == GATEWAY_MCP_PATH && !on_main_path {
                        assert_eq!(connected.error()["code"], -32601, "{case}");
                        // Falling back does not help, because no server speaks an older version.
                        let mut older = client(&slice, token, OLDER_VERSIONS[0]);
                        older.api_key = key.map(str::to_owned);
                        let refused = older.initialize().await;
                        assert!(!refused.status.is_success(), "{case}: {}", refused.body);
                        continue;
                    }
                    assert_eq!(connected.result(), &own_discovery_answer(), "{case}");
                    let list = caller.list_tools().await;
                    assert_eq!(list.tool_names(), TICKETS_TOOLS, "{case}");
                    assert_eq!(
                        read(&mut caller).await.tool_text(),
                        slice.tickets.result_text("read"),
                        "{case}"
                    );
                }
            }
        }
    }
}

/// The gateway's own answer to discovery comes after the sign-in and before the companion. So it
/// tells a blocked caller nothing that others do not get, and their lists and calls are still
/// refused and recorded.
#[tokio::test(flavor = "multi_thread")]
async fn the_gateways_discovery_answer_needs_a_sign_in_and_tells_everyone_the_same() {
    let key = random_hex();
    let slice = discovery_slice(&key, true).await;
    let mut claims = slice.issuer.standard_claims("dave");
    claims["aud"] = json!(RESOURCE);
    claims["team"] = json!("support");
    claims["exp"] = json!(claims["iat"].as_i64().expect("a time") - 3600);
    let expired = slice
        .issuer
        .mint(Some(ACCESS_TOKEN_TYPE), &claims)
        .expect("token");
    let dave = format!("{}#dave", slice.issuer.issuer());
    slice.set_blocked(Records::Users, &dave, true).await;
    let token = slice.token("dave", "support");
    let wrong_key = random_hex();
    let at_servers = || (slice.docs.requests().len(), slice.tickets.requests().len());
    let before = at_servers();
    for path in PATHS {
        for token in [None, Some(&*expired)] {
            let answer =
                connect(&mut client_at(&slice, path, token, None), STATELESS_VERSION).await;
            assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{path}");
            assert!(
                answer
                    .header("www-authenticate")
                    .is_some_and(|value| value.contains("resource_metadata=")),
                "{path}"
            );
        }
        let mut wrong = client_at(&slice, path, None, Some(&wrong_key));
        let answer = connect(&mut wrong, STATELESS_VERSION).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{path}");

        let recorded = slice.audit().await.len();
        for (token, key) in [(Some(&*token), None), (None, Some(&*key))] {
            let mut caller = client_at(&slice, path, token, key);
            let answer = connect(&mut caller, STATELESS_VERSION).await;
            assert_eq!(answer.result(), &own_discovery_answer(), "{path}");
        }
        assert_eq!(slice.audit().await.len(), recorded, "{path}");
        let mut blocked = client_at(&slice, path, Some(&token), None);
        blocked.list_tools().await.error();
        let refused = read(&mut blocked).await;
        assert_eq!(refused.result()["isError"], true, "{path}");
        let records = slice.audit().await;
        let refusals: Vec<_> = records[recorded..]
            .iter()
            .map(|row| (row.user.as_deref(), row.action.as_deref(), row.allowed))
            .collect();
        assert_eq!(
            refusals,
            [
                (Some(&*dave), Some("tools/list"), false),
                (Some(&*dave), Some("tools/call"), false),
            ],
            "{path}"
        );
    }
    assert_eq!(at_servers(), before, "no request reached a server");
}

/// A client can connect while every server is down when the gateway answers discovery itself. The
/// list must then fail, because an empty one would say that there are no tools.
#[tokio::test(flavor = "multi_thread")]
async fn a_list_fails_when_every_server_is_down() {
    let key = random_hex();
    let mut slice = discovery_slice(&key, true).await;
    let token = slice.token("dave", "support");
    for case in ["404", "stopped"] {
        if case == "stopped" {
            slice.docs.stop().await;
            slice.tickets.stop().await;
        } else {
            let not_found = Failure::Refuses(StatusCode::NOT_FOUND);
            slice.docs.fail(Some(not_found));
            slice.tickets.fail(Some(not_found));
        }
        for path in PATHS {
            for (token, key) in [(Some(&*token), None), (None, Some(&*key))] {
                let mut caller = client_at(&slice, path, token, key);
                connect(&mut caller, STATELESS_VERSION).await.result();
                let list = caller.list_tools().await;
                assert!(!list.status.is_success(), "{case} {path}: {}", list.body);
                assert!(list.header("www-authenticate").is_none(), "{case} {path}");
            }
        }
    }
}

/// The example's four MCP routes, and the four the README adds for a second path, each have the
/// same rules, checks and limits as the others of their kind. The ninth route is the check relay.
#[test]
fn the_routes_stay_in_step() {
    let example = include_str!("../../../../../examples/agentgateway/mcp.yaml");
    let text = format!("{example}{}", routes_from_readme());
    let config = yaml_rust2::YamlLoader::load_from_str(&text).expect("YAML");
    let routes = config[0]["routes"].as_vec().expect("routes");
    let named = |name: &str| {
        routes
            .iter()
            .find(|route| route["name"].as_str() == Some(name))
            .unwrap_or_else(|| panic!("no route {name}"))
    };
    assert_eq!(routes.len(), 9);
    let (first_list, first_call) = (named("tools"), named("tool-calls"));
    for (list, call, sign_in) in [
        ("tools", "tool-calls", "mcpAuthentication"),
        ("tools-api-key", "tool-calls-api-key", "apiKey"),
        ("current-tools", "current-tool-calls", "mcpAuthentication"),
        (
            "current-tools-api-key",
            "current-tool-calls-api-key",
            "apiKey",
        ),
    ] {
        let (list, call) = (named(list), named(call));
        assert!(!list["policies"][sign_in].is_badvalue());
        assert_eq!(list["policies"][sign_in], call["policies"][sign_in]);
        assert_eq!(list["backends"][0]["mcp"], call["backends"][0]["mcp"]);
        for (route, first) in [(list, first_list), (call, first_call)] {
            for rule in ["authorization", "directResponse", "mcpGuardrails"] {
                assert_eq!(route["policies"][rule], first_list["policies"][rule]);
            }
            for rule in ["transformations", "timeout"] {
                assert_eq!(route["policies"][rule], first["policies"][rule]);
            }
            assert_eq!(
                route["backends"][0]["policies"],
                first["backends"][0]["policies"]
            );
            if sign_in == "apiKey" {
                assert_eq!(
                    route["policies"]["requestHeaderModifier"]["remove"][0].as_str(),
                    Some("authorization")
                );
            }
        }
    }
}

/// A client keeps the version it agreed on while a server was down. If that server knows only an
/// older one, its tools come back when the client reconnects, and until then only the other
/// servers work.
#[tokio::test(flavor = "multi_thread")]
async fn a_recovered_server_of_an_older_version_needs_the_client_to_reconnect() {
    let (newer, older) = (OLDER_VERSIONS[0], OLDER_VERSIONS[1]);
    let transports = (Transport::Dual, Transport::LegacyOnly(older));
    let mut slice = Slice::start_set_up(transports, Setup::default(), str::to_owned).await;
    let token = slice.token("dave", "support");
    client(&slice, Some(&token), older).list_tools().await;
    slice.tickets.stop().await;
    let mut dave = client(&slice, Some(&token), newer);
    let connected = dave.initialize().await;
    assert_eq!(connected.result()["protocolVersion"], newer);
    drop(dave);
    slice.tickets.restart().await.expect("the port is free");

    let mut dave = client(&slice, Some(&token), newer);
    assert_eq!(dave.list_tools().await.tool_names(), ["docs_search"]);
    let reconnected = dave.initialize().await;
    assert_eq!(reconnected.result()["protocolVersion"], older);
    let mut dave = client(&slice, Some(&token), older);
    assert_eq!(dave.list_tools().await.tool_names(), ALL_TOOLS);
}
