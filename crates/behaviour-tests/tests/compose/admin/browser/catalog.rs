//! The catalog screens in an administrator's signed-in browser.
use super::Browser;
use crate::{Stack, post, prices::sql_until, provider::IdentityProvider};
use reqwest::StatusCode;
use serde_json::json;
use std::time::Duration;

async fn save(page: &Browser) {
    page.click("//dialog//button[@type='submit']").await;
    let error = page
        .wait_for(
            "save or refusal",
            "return document.querySelector('dialog[open]') ? \
            document.querySelector('dialog [role=alert]').textContent || false : true;",
            json!([]),
        )
        .await;
    assert_eq!(error, true, "saving in the dashboard: {error}");
}

/// A real unpriced request, a price set in the dashboard, and the next request charged at it.
async fn add_rate(page: &Browser, stack: &Stack, provider: &IdentityProvider) {
    let gateway = stack.published("agentgateway", "3000");
    let dave = provider.user_token("dave").await;
    let speech = json!({"model":"general-chat","voice":"alloy","input":"abc"});
    let (status, _) = post(&gateway, "/v1/audio/speech", &dave, speech.clone()).await;
    assert_eq!(status, StatusCode::OK);
    sql_until(
        stack,
        "SELECT count(*) FROM unpriced_usage WHERE usage_kind = 'characters'",
        "1",
    )
    .await;
    page.screen("admin-unpriced", "unpriced", "Unpriced usage")
        .await;
    page.contains("characters").await;
    page.click("//a[text()='Set price']").await;
    page.contains("Price history").await;
    page.click("//button[text()='Edit price']").await;
    page.wait_for(
        "price editor",
        "return !!document.querySelector('dialog[open] [data-rate]')",
        json!([]),
    )
    .await;
    page.capture("admin-add-rate").await;
    page.type_into(
        "//dialog//fieldset[last()]//input[starts-with(@name,'amount-')]",
        "0.001",
    )
    .await;
    save(page).await;
    page.contains("$0.001").await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    // Stay on the same page while the scheduled price starts. The editor must
    // include the new rate when preparing another change.
    page.click("//button[text()='Propose price']").await;
    page.wait_for("current character rate", "return [...document.querySelectorAll('dialog[open] input')].some(input=>input.value==='0.001')",json!([])).await;
    page.type_into("//textarea[@id='evidence']", "Revised supplier quote")
        .await;
    page.type_into("//input[@id='f-url']", "https://example.org/pricing")
        .await;
    page.script(
        "document.querySelector('#f-read_at').value='2026-01-01T12:00';",
        json!([]),
    )
    .await;
    page.type_into("//input[@id='f-amount-0']", "2.50").await;
    save(page).await;
    page.screen("admin-manual-proposal", "proposals", "Price proposals")
        .await;
    // The signed-in admin made this proposal and may decide it, also in a bulk approval.
    page.find("//input[@type='checkbox'][contains(@aria-label,'general-chat · general-primary')]")
        .await;
    page.click("//a[text()='general-chat · general-primary']")
        .await;
    page.contains("Revised supplier quote").await;
    page.find("//button[text()='Approve']").await;
    page.find("//button[text()='Reject']").await;
    page.contains("2026-01-01 12:00:00 UTC").await;
    page.find("//tr[td[text()='changed'] and td[text()='$2.50']]")
        .await;
    let (status, _) = post(&gateway, "/v1/audio/speech", &dave, speech).await;
    assert_eq!(status, StatusCode::OK);
    sql_until(
        stack,
        "SELECT count(*) FROM charges c JOIN audit_log a ON a.request_id = c.request_id \
         WHERE a.point='gateway' AND a.action='speech' AND c.cost_nanos=3000000",
        "1",
    )
    .await;
}

/// Show the initial prices, then schedule a revision.
async fn prices(page: &Browser) {
    page.screen("admin-prices", "prices", "Prices").await;
    page.contains("compose-tests").await;
    page.click("//a[text()='general-chat · general-primary']")
        .await;
    page.heading("general-chat · general-primary").await;
    page.capture("admin-route").await;
    page.click("//button[text()='Edit price']").await;
    page.wait_for(
        "price editor",
        "return !!document.querySelector('dialog[open] [data-rate]')",
        json!([]),
    )
    .await;
    page.script(
        "document.querySelector('#f-effective_at').value='2099-01-01T12:00'; \
         document.querySelector('#f-amount-0').value='9.99';",
        json!([]),
    )
    .await;
    save(page).await;
    page.contains("$9.99").await;
    page.screen("admin-scheduled", "prices", "Prices").await;
    page.contains("scheduled").await;
    page.contains("2099").await;
}

/// A finance viewer can inspect rates, attribution, schedules and history without editing.
pub(super) async fn finance(page: &Browser) {
    page.screen("finance-prices", "prices", "Prices").await;
    page.contains("compose-tests").await;
    page.contains("2099").await;
    page.click("//a[text()='general-chat · general-primary']")
        .await;
    page.heading("general-chat · general-primary").await;
    page.contains("$9.99").await;
    assert_eq!(
        page.script(
            "return document.querySelectorAll('main button').length",
            json!([])
        )
        .await,
        0
    );
    page.click("//main//a[text()='Prices']").await;
    page.heading("Prices").await;
    page.script(
        "document.querySelector('#f-at').value='2001-01-01T12:00';",
        json!([]),
    )
    .await;
    page.click("//button[text()='Show prices']").await;
    page.contains("2001").await;
    page.wait_for(
        "the primary chat route had no price in 2001",
        "return [...document.querySelectorAll('main tbody tr')].some(row => \
         row.cells[0].innerText==='general-chat · general-primary' && \
         row.cells[2].innerText.includes('No price'));",
        json!([]),
    )
    .await;
    page.capture("finance-past-prices").await;
}

async fn proposals(page: &Browser) {
    page.screen("admin-proposals", "proposals", "Price proposals")
        .await;
    page.click("//button[text()='Import built-in prices']")
        .await;
    save(page).await;
    page.contains("demo-primary").await;
    page.capture("admin-pending-proposals").await;
    for (label, action, expected) in [
        ("demo-primary", "//button[text()='Approve']", "approved"),
        ("demo-backup", "//button[text()='Reject']", "rejected"),
    ] {
        page.click(&format!("//a[text()='demo-model · {label}']"))
            .await;
        page.heading(&format!("demo-model · {label}")).await;
        page.capture(&format!("admin-{label}")).await;
        page.contains("built_in").await;
        page.contains("added").await;
        page.click(action).await;
        save(page).await;
        page.contains(expected).await;
        page.capture(&format!("admin-{expected}")).await;
        page.click("//main//a[text()='Price proposals']").await;
        page.heading("Price proposals").await;
    }
}

pub(super) async fn check(page: &Browser, stack: &Stack, provider: &IdentityProvider) {
    // The example has no external price source. Seed completed runs so the browser sees
    // both application and failure without contacting a provider.
    stack.sql("INSERT INTO price_sources(name,kind,provider,url,interval_seconds,next_run_at,last_failure_at,last_error)
       VALUES ('demo-list','openrouter','openrouter','https://example.org/list',3600,now()+interval '1 hour',now(),'Listing unavailable');
       INSERT INTO provider_routes(model,server_label,upstream_provider,upstream_model)
       VALUES ('general-chat','demo-router','openrouter','demo-chat');
       INSERT INTO price_versions(route_id,effective_at,saved_at,set_by,set_by_kind,source_kind,source_url,source_read_at)
       SELECT id,now()-interval '59 minutes',now()-interval '1 hour','demo-list','source','provider_list','https://example.org/list',now()-interval '1 hour'
       FROM provider_routes WHERE model='general-chat' AND server_label='demo-router';
       INSERT INTO price_rates(version_id,rate_kind,rate)
       SELECT p.id,'input_text',1 FROM provider_routes r JOIN price_versions p ON p.route_id=r.id WHERE r.server_label='demo-router';
       UPDATE data_revisions SET revision=revision+1 WHERE area='prices';
       INSERT INTO price_source_runs(source,scheduled_for,started_at,finished_at,status,url,changed)
       SELECT 'demo-list',now()-interval '1 hour',now()-interval '1 hour',now()-interval '1 hour','succeeded','https://example.org/list',
       jsonb_build_array(jsonb_build_object('route_id',r.id,'model',r.model,'server_label',r.server_label,'price_version_id',p.id))
       FROM provider_routes r JOIN price_versions p ON p.route_id=r.id WHERE r.model='general-chat' AND r.server_label='demo-router';
       INSERT INTO price_source_runs(source,scheduled_for,finished_at,status,url,error)
       VALUES ('demo-list',now(),now(),'failed','https://example.org/list','Listing unavailable')");
    page.screen("admin-sources", "sources", "Price sources")
        .await;
    page.contains("Listing unavailable").await;
    page.contains("demo-router · version").await;

    let admin = stack.published("companion-1", "9200");
    let erin = provider.admin_token("erin").await;
    crate::admin::api(
        &admin,
        &erin,
        "POST",
        "/models",
        Some(json!({"name":"demo-model","group":"general"})),
        StatusCode::CREATED,
    )
    .await;
    for label in ["demo-primary", "demo-backup"] {
        crate::admin::api(
            &admin,
            &erin,
            "POST",
            "/models/demo-model/routes",
            Some(json!({"server_label":label, "upstream_provider":"openai",
                       "upstream_model":"gpt-4o-mini"})),
            StatusCode::CREATED,
        )
        .await;
    }
    page.screen("admin-models", "models", "Models").await;
    page.contains("pending").await;
    page.contains("per million tokens").await;
    page.click("//tr[contains(.,'demo-model')]//button[text()='Edit model']")
        .await;
    page.click("//select[@id='group']/option[@value='premium']")
        .await;
    save(page).await;
    page.contains("Registry").await;
    page.find("//tr[contains(.,'demo-model') and contains(.,'premium')]")
        .await;
    page.click("//tr[contains(.,'demo-model')]//button[text()='Approve']")
        .await;
    save(page).await;
    sql_until(
        stack,
        "SELECT status FROM models WHERE name='demo-model'",
        "approved",
    )
    .await;
    page.contains("Registry").await;
    page.capture("admin-approved-model").await;
    proposals(page).await;
    add_rate(page, stack, provider).await;
    prices(page).await;
}
