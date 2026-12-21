//! Additional checks on the dashboard sessions in the admin browser test.
use crate::{
    Stack,
    admin::{browser::Browser, encoded},
};
use serde_json::json;

pub(crate) async fn team_refusal(page: &Browser, alice: &str) {
    page.screen(
        "team-audit",
        &format!(
            "audit?team=ml-platform&user={}&outcome=refused",
            encoded(alice)
        ),
        "Audit log",
    )
    .await;
    page.contains("Refused").await;
    page.contains("used up").await;
    page.click("//main//a[text()='View trail']").await;
    page.heading("Decision trail").await;
    page.contains("used up").await;
    page.capture("team-decision-trail").await;
    page.script(
        "location.hash='/audit?team=support&view=decisions'",
        json!([]),
    )
    .await;
    page.heading("Unable to open this page").await;
}

pub(crate) async fn operations(page: &Browser, stack: &Stack, erin: &str) {
    page.screen("system-health", "health", "System health")
        .await;
    page.contains("Latest delay").await;
    assert!(
        page.script(
            "return document.querySelector('main table').rows.length >= 3",
            json!([])
        )
        .await
        .as_bool()
        .unwrap()
    );
    page.screen("access", "access", "Access").await;
    page.contains("Role mappings").await;
    page.contains("Agent permissions").await;
    page.screen(
        "audit",
        "audit?model=general-chat&outcome=refused",
        "Audit log",
    )
    .await;
    page.contains("Refused").await;
    page.click("//main//a[starts-with(text(),'Refusals by day')]")
        .await;
    page.contains("Day (UTC)").await;
    page.contains("budget").await;
    page.capture("refusals").await;

    // A new tool and a changed one, as observed by the tool registry.
    stack.sql(r#"INSERT INTO mcp_tool_reviews (server,tool,fingerprint,definition,last_approved)
       VALUES ('docs','find','first','{"name":"find"}',NULL),
              ('docs','read','second','{"name":"read","description":"<changed>"}','{"name":"read","description":"original"}')"#);
    page.screen("tool-reviews", "reviews", "Tool reviews").await;
    for (name, decision) in [("read", "Approve"), ("find", "Reject")] {
        page.click(&format!("//tr[td[text()='{name}']]//a[text()='Compare']"))
            .await;
        page.heading("Compare definitions").await;
        if name == "read" {
            page.contains("original").await;
            page.contains("<changed>").await;
            page.capture("tool-comparison").await;
        }
        page.click(&format!("//main//button[text()='{decision}']"))
            .await;
        page.click("//dialog//button[@type='submit']").await;
        page.heading("Tool reviews").await;
    }
    page.contains("No pending definitions").await;
    page.screen(
        "change-history",
        &format!("changes?actor_kind=person&admin={}", encoded(erin)),
        "Change history",
    )
    .await;
    page.contains(erin).await;
    page.contains("mcp_tool.approve").await;
    page.contains("mcp_tool.reject").await;
    page.click("//main//summary").await;
    page.contains("pending").await;
    page.contains("rejected").await;
}
