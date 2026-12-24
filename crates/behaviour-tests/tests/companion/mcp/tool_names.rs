//! The names in a tool list, and which tool the policy and the review are asked about. A list
//! must decide about the same tool as a call does.

use super::generations::{client, with_support_key};
use super::*;

/// The tools offered for review, as `server/tool`.
async fn reviewed(slice: &Slice) -> Vec<String> {
    let client = slice.database.pool.get().await.expect("connection");
    let rows = client
        .query(
            "SELECT server || '/' || tool AS name FROM mcp_tool_reviews ORDER BY name",
            &[],
        )
        .await
        .expect("reviews");
    rows.iter().map(|row| row.get(0)).collect()
}

/// The tools of the tickets server, for [`reviewed`].
const TICKETS: [&str; 3] = ["tickets/close", "tickets/delete", "tickets/read"];

/// One of two servers lists its tools one at a time, so the later pages come from that server
/// alone. Names and decisions are the same there as on the first page.
#[tokio::test(flavor = "multi_thread")]
async fn pages_from_one_server_are_decided_like_the_first() {
    for version in [STATELESS_VERSION, OLDER_VERSIONS[0]] {
        let slice = Slice::start(Transport::Dual).await;
        slice.tickets.set_page_size(1);
        let token = slice.token("dave", "support");
        let mut dave = client(&slice, Some(&token), version);
        let mut pages = Vec::new();
        let mut params = json!({});
        loop {
            let page = dave.request("tools/list", params).await;
            pages.push(page.tool_names());
            match page.result()["nextCursor"].as_str() {
                Some(cursor) => params = json!({"cursor": cursor}),
                None => break,
            }
        }
        // The last page holds only `delete`, which the policies forbid to everyone.
        let expected: [&[&str]; 3] = [&["docs_search", "tickets_read"], &["tickets_close"], &[]];
        assert_eq!(pages, expected, "{version}");
        let offered = [&["docs/search"][..], &TICKETS].concat();
        assert_eq!(reviewed(&slice).await, offered, "{version}");
        let arguments = json!({"id": "T-1", "reason": "done"});
        let close = dave.call_tool("tickets_close", arguments).await;
        assert_eq!(close.tool_text(), slice.tickets.result_text("close"));
    }
}

/// A gateway file that says names are prefixed but does not prefix them, on a route with one
/// server, hides nothing: the names are taken as the server's own.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_prefix_setting_hides_no_tool() {
    let key = new_key();
    let mut setup = with_support_key(&key);
    setup
        .gateway
        .push(("      prefixMode: always\n", String::new()));
    let transports = (Transport::Stateless, Transport::Stateless);
    let only_tickets = |config: &str| {
        let (before, rest) = config.split_once("      - name: docs\n").expect("docs");
        let (_, tickets) = rest.split_once("      - name: tickets\n").expect("tickets");
        format!("{before}      - name: tickets\n{tickets}")
    };
    let slice = Slice::start_set_up(transports, setup, only_tickets).await;
    let mut bot = slice.with_key(&key, None);
    assert_eq!(bot.list_tools().await.tool_names(), ["close", "read"]);
    let read = bot.call_tool("read", json!({"id": "T-1"})).await;
    assert_eq!(read.tool_text(), slice.tickets.result_text("read"));
    assert_eq!(reviewed(&slice).await, TICKETS);
}
