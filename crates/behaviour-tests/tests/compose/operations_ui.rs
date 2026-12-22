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
    // A rejected tool stays in view until someone approves it after all.
    page.contains("Rejected tools").await;
    page.contains("Rejected, not usable").await;
    page.capture("rejected-tools").await;
    page.click("//tr[td[text()='find']]//a[text()='Compare']")
        .await;
    page.heading("Compare definitions").await;
    page.contains("until an admin approves it").await;
    page.click("//main//button[text()='Approve']").await;
    page.click("//dialog//button[@type='submit']").await;
    page.heading("Tool reviews").await;

    // A server returns to its approved definition while an admin compares the changed one.
    stack.sql(
        r#"INSERT INTO mcp_tool_reviews (server,tool,fingerprint,definition,last_approved)
           VALUES ('docs','list','third','{"title":"new"}','{"title":"old"}')"#,
    );
    page.screen("returned-tool", "reviews?server=docs", "Tool reviews")
        .await;
    page.click("//tr[td[text()='list']]//a[text()='Compare']")
        .await;
    page.heading("Compare definitions").await;
    stack.sql(
        "UPDATE mcp_tool_reviews SET id=DEFAULT, state='approved', definition=last_approved
         WHERE server='docs' AND tool='list'",
    );
    page.click("//main//button[text()='Approve']").await;
    page.save("The definition changed. This is where its review stands now.")
        .await;
    page.contains("docs / list · approved").await;

    // One action approves everything pending for a server, unless it has changed since.
    stack.sql(
        r#"INSERT INTO mcp_tool_reviews (server,tool,fingerprint,definition)
           SELECT 'tickets', 'tool'||n, 'print', '{}' FROM generate_series(1,3) AS n"#,
    );
    page.screen(
        "server-tool-reviews",
        "reviews?server=tickets",
        "Tool reviews",
    )
    .await;
    // The dialog opens only for what was pending when the page was loaded, whichever server and
    // state its list is filtered by.
    let changed =
        "The pending definitions changed since this page showed them. Here is what is pending now.";
    let button = "//tr[th[text()='tickets']]//button[text()='Approve all pending']";
    for (name, route, change) in [
        (
            "tickets",
            "reviews?server=tickets",
            "UPDATE mcp_tool_reviews SET id=DEFAULT WHERE server='tickets' AND tool='tool2'",
        ),
        (
            "all",
            "reviews",
            "INSERT INTO mcp_tool_reviews (server,tool,fingerprint,definition)
             VALUES ('tickets','tool4','print','{}')",
        ),
        (
            "rejected",
            "reviews?state=rejected",
            "DELETE FROM mcp_tool_reviews WHERE server='tickets' AND tool='tool4'",
        ),
    ] {
        page.screen(&format!("pending-of-{name}"), route, "Tool reviews")
            .await;
        page.contains("tickets").await;
        stack.sql(change);
        page.click(button).await;
        page.notice(changed).await;
    }
    page.screen("other-server", "reviews?server=docs", "Tool reviews")
        .await;
    page.click(button).await;
    page.dialog("tickets: 3 tools").await;
    page.capture("approve-all").await;
    stack.sql("UPDATE mcp_tool_reviews SET id=DEFAULT WHERE server='tickets' AND tool='tool1'");
    page.click("//dialog//button[@type='submit']").await;
    page.dialog("have changed since they were shown").await;
    page.click("//dialog//button[text()='Cancel']").await;
    page.click(button).await;
    page.notice(changed).await;
    // The notice appears while the page is still loading again, without its buttons.
    page.heading("Tool reviews").await;
    page.click(button).await;
    page.dialog("tickets: 3 tools").await;
    page.save("3 definitions approved.").await;
    page.contains("No pending definitions").await;
    page.click("//tr[th[text()='tickets']]//button[text()='Change mode']")
        .await;
    page.click("//dialog//option[@value='require']").await;
    page.save("Review mode changed.").await;
    page.contains("require (chosen by an admin)").await;
    // Callers go on using a tool whose text alone changed, and its comparison says what they see.
    stack.sql(
        r#"INSERT INTO mcp_tool_reviews (server,tool,fingerprint,definition,last_approved)
           VALUES ('tickets','edited','print','{"description":"new"}','{"description":"old"}')"#,
    );
    page.screen("edited-tool", "reviews?server=tickets", "Tool reviews")
        .await;
    page.click("//tr[td[text()='edited']]//a[text()='Compare']")
        .await;
    page.heading("Compare definitions").await;
    page.contains("Usable, approved text shown").await;
    // An approval that releases nothing, because the server lists two behaviours, says so.
    stack.sql(
        r#"INSERT INTO mcp_tool_reviews (server,tool,fingerprint,definition,change_not_recorded)
           VALUES ('tickets','twice','print','{}',true)"#,
    );
    page.screen(
        "tool-listed-twice",
        "reviews?server=tickets",
        "Tool reviews",
    )
    .await;
    page.click("//tr[td[text()='twice']]//a[text()='Compare']")
        .await;
    page.heading("Compare definitions").await;
    page.click("//main//button[text()='Approve']").await;
    page.save("Approved, but the tool stays held back. This page says why.")
        .await;
    page.contains("no approval releases the tool yet").await;
    // Approving everything says it too, and leads to the tools concerned.
    stack.sql(
        r#"INSERT INTO mcp_tool_reviews (server,tool,fingerprint,definition,change_not_recorded)
           VALUES ('tickets','repeated','print','{}',true)"#,
    );
    page.screen("some-stay-held-back", "reviews", "Tool reviews")
        .await;
    page.click(button).await;
    page.dialog("tickets: 2 tools").await;
    page.save(
        "2 definitions approved. The approval does not release 1 of them. Compare them here to see \
         why.",
    )
    .await;
    page.contains("Approved definitions").await;
    page.contains("Held back, another behaviour was listed")
        .await;
    page.screen("modes-again", "reviews", "Tool reviews").await;
    // A server has a mode of its own before it has listed any tool.
    page.click("//main//button[text()='Set a server’s mode']")
        .await;
    page.type_into("//dialog//input[@name='server']", "payments")
        .await;
    page.click("//dialog//option[@value='off']").await;
    page.save("Review mode changed.").await;
    page.contains("off (chosen by an admin)").await;
    page.capture("review-modes").await;
    // Somebody else changes the mode while the dialog is open.
    page.click("//tr[th[text()='payments']]//button[text()='Change mode']")
        .await;
    stack.sql("UPDATE mcp_review_modes SET mode='require' WHERE server='payments'");
    page.click("//dialog//option[@value='record']").await;
    page.click("//dialog//button[@type='submit']").await;
    page.dialog("have changed since you saw them").await;
    page.click("//dialog//button[text()='Cancel']").await;
    page.screen(
        "change-history",
        &format!("changes?actor_kind=person&admin={}", encoded(erin)),
        "Change history",
    )
    .await;
    page.contains(erin).await;
    page.contains("mcp_review_mode.change").await;
    page.contains("mcp_tool.approve").await;
    page.contains("mcp_tool.reject").await;
    page.click("//tr[td[contains(.,'mcp_tool.reject')]]//summary")
        .await;
    page.contains("pending").await;
    page.contains("rejected").await;
}
