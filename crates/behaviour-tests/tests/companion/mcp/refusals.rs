//! What a caller is told when a request is refused, as an MCP client receives it.

use companion::admin::store::decisions_of_request;
use companion::config::ReviewMode;

use super::*;
use crate::mcp_client::Answer;
use crate::tool_reviews::{decide, set_mode};

/// Checks that `answer` is the refusal `code`, that its text holds each of `says`, and that its
/// request id finds the refused call in the audit log.
async fn assert_refused(slice: &Slice, answer: &Answer, code: &str, says: &[&str]) {
    assert_recorded(slice, answer.refusal(), code, says).await;
}

async fn assert_recorded(slice: &Slice, (text, id): (String, String), code: &str, says: &[&str]) {
    assert!(text.starts_with(&format!("{code}: ")), "{text}");
    for part in says {
        assert!(text.contains(part), "{text}");
    }
    assert!(!text.contains(SECRET_ARGUMENT), "{text}");
    let decisions = decisions_of_request(&slice.database.pool, &id)
        .await
        .expect("a lookup");
    assert_eq!(decisions.len(), 1, "{text}");
    assert_eq!(decisions[0]["allowed"], false);
    assert_eq!(decisions[0]["action"], "tools/call");
}

/// Every cause has a code of its own and says what to do next, for clients of the current and of an
/// older protocol version, and an administrator finds each refusal by its request id.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_caller_is_told_why_and_what_to_do_next() {
    for version in [STATELESS_VERSION, OLDER_VERSIONS[0]] {
        // Beside the example's policies, which let support use the tickets server.
        let one_queue = r#"permit (principal in Team::"ml-platform",
            action == Action::"tickets/close", resource == McpServer::"tickets")
            when { context.input.queue == "general" };"#;
        let setup = Setup {
            policies: one_queue,
            ..Setup::default()
        };
        let mut slice = Slice::configured(Transport::Dual, setup).await;
        let support = slice.token("dave", "support");
        let platform = slice.token("alice", "ml-platform");
        // An ID token: agentgateway accepts its signature, and the companion refuses its type.
        let mut claims = slice.issuer.standard_claims("dave");
        claims["aud"] = json!(RESOURCE);
        let id_token = slice.issuer.mint(Some("JWT"), &claims).expect("token");

        let mut dave = generations::client(&slice, Some(&support), version);
        let secret = json!({"id": [SECRET_ARGUMENT], "reason": "done"});
        let wrong = dave.call_tool("tickets_close", secret).await;
        let says = ["\"id\"", "must be a string", "Correct it"];
        assert_refused(&slice, &wrong, "invalid_argument", &says).await;
        let security = json!({"id": "SEC-1", "reason": "done"});
        let security = dave.call_tool("tickets_close", security).await;
        let says = ["Do not repeat it unchanged"];
        assert_refused(&slice, &security, "not_permitted", &says).await;
        // agentgateway answers this one itself, before it asks the companion, and its error code
        // depends on the protocol version.
        let malformed = json!({"name": "tickets_close", "arguments": "T-1"});
        let malformed = dave.request("tools/call", malformed).await;
        let code = if version == STATELESS_VERSION {
            -32602
        } else {
            -32603
        };
        assert_eq!(malformed.error()["code"], code);

        let mut stranger = generations::client(&slice, Some(&id_token), version);
        let unusable = stranger.call_tool("docs_search", json!({})).await;
        assert_eq!(unusable.status, StatusCode::UNAUTHORIZED);
        let error = told(&unusable);
        let part = |part: &Value| part.as_str().expect("text").to_owned();
        let refusal = (part(&error["message"]), part(&error["data"]["requestId"]));
        assert_recorded(&slice, refusal, "credential_not_valid", &["Sign in"]).await;

        let mut alice = generations::client(&slice, Some(&platform), version);
        let close = json!({"id": "T-1", "reason": "done"});
        let missing = alice.call_tool("tickets_close", close).await;
        let says = ["\"queue\" is missing"];
        assert_refused(&slice, &missing, "invalid_argument", &says).await;

        // Review's part is told only to callers whom the policy would let use the tool.
        let read = json!({"id": "T-1"});
        let hidden = alice.call_tool("tickets_read", read.clone()).await;
        assert_refused(&slice, &hidden, "unknown_tool", &["List the tools again"]).await;
        set_mode(&slice, None, ReviewMode::Require).await;
        dave.list_tools().await;
        let waiting = dave.call_tool("tickets_read", read.clone()).await;
        let says = ["An administrator has to approve it"];
        assert_refused(&slice, &waiting, "awaiting_review", &says).await;
        let still_hidden = alice.call_tool("tickets_read", read).await;
        assert_eq!(still_hidden.refusal().0, hidden.refusal().0);
        decide(&slice, "docs", false).await;
        let rejected = dave.call_tool("docs_search", json!({})).await;
        let says = ["rejected this tool"];
        assert_refused(&slice, &rejected, "rejected_in_review", &says).await;

        let user = format!("{}#alice", slice.issuer.issuer());
        slice.set_blocked(Records::Users, &user, true).await;
        let blocked = alice.call_tool("tickets_read", json!({})).await;
        assert_refused(&slice, &blocked, "caller_blocked", &["Do not retry"]).await;

        slice.policy.stop().await;
        let mut dave = generations::client(&slice, Some(&support), version);
        let unavailable = dave.call_tool("docs_search", json!({})).await;
        let says = ["try again"];
        assert_refused(&slice, &unavailable, "temporarily_unavailable", &says).await;
        assert!(slice.docs.tool_calls().is_empty() && slice.tickets.tool_calls().is_empty());
        // A list has no tool result to carry the reason. It is in the error, for programs too.
        let list = dave.list_tools().await;
        let error = list.error();
        assert_eq!(error["code"], -32603);
        assert_eq!(error["data"]["code"], "temporarily_unavailable");
        let message = error["message"].as_str().expect("a message");
        let id = error["data"]["requestId"].as_str().expect("a request id");
        assert!(message.ends_with(id), "{message}");
        let listed = decisions_of_request(&slice.database.pool, id)
            .await
            .expect("a lookup");
        assert_eq!(listed.len(), 1);
    }
}

/// A caller learns nothing about tools it may not use: a tool the policy hides gets the same answer
/// as one that does not exist, whatever the arguments.
#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_tool_and_one_that_does_not_exist_get_the_same_answer() {
    let slice = Slice::start(Transport::Dual).await;
    let platform = slice.token("alice", "ml-platform");
    let mut alice = McpClient::stateless(&slice.gateway, Some(&platform));
    let mut texts = Vec::new();
    // Alice may not use the tickets server at all.
    for tool in ["tickets_read", "tickets_close", "tickets_made_up"] {
        for arguments in [json!({"id": "T-1"}), json!({"id": 7}), json!({})] {
            texts.push(alice.call_tool(tool, arguments).await.refusal().0);
        }
    }
    // Support may, but the policy forbids one tool by name. It gets the same answer once the server
    // no longer has it.
    let support = slice.token("dave", "support");
    let mut dave = McpClient::stateless(&slice.gateway, Some(&support));
    let delete = json!({"id": "T-1"});
    texts.push(
        dave.call_tool("tickets_delete", delete.clone())
            .await
            .refusal()
            .0,
    );
    slice.tickets.set_tools(Vec::new());
    texts.push(dave.call_tool("tickets_delete", delete).await.refusal().0);
    assert!(texts[0].starts_with("unknown_tool: "), "{}", texts[0]);
    assert!(texts.iter().all(|text| *text == texts[0]), "{texts:?}");
    // Where the server requires approval, that holds for every other name too.
    set_mode(&slice, None, ReviewMode::Require).await;
    let made_up = dave.call_tool("tickets_made_up", json!({})).await;
    assert_eq!(made_up.refusal().0, texts[0]);
    set_mode(&slice, None, ReviewMode::Record).await;
    assert!(slice.tickets.tool_calls().is_empty());

    // Two cases differ, as the guide says. On a server the caller may use, any other name goes to
    // the server, which answers for itself. A name of no server is answered by the gateway.
    let calls = slice.tickets.requests_for("tools/call").len();
    dave.call_tool("tickets_made_up", json!({})).await;
    assert_eq!(slice.tickets.requests_for("tools/call").len(), calls + 1);
    let nowhere = dave.call_tool("nowhere_read", json!({})).await;
    assert!(nowhere.error()["message"].is_string(), "{nowhere:?}");
}
