//! API keys, people and teams in the dashboard of the running stack. erin, an admin, makes a team
//! and a key, changes everything about the key on its page, and ends it, using the keyboard. A
//! team lead's key and frank, a viewer, see the same records without the actions.

use std::time::Duration;

use companion::admin::API;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::admin::browser::Browser;
use crate::admin::{api, encoded, send};
use crate::prices::sql_until;
use crate::provider::IdentityProvider;
use crate::sign_in::{
    PUBLIC, attach_dashboard, browser, keycloak_sign_in, requested, sign_in_with_key, signed_in,
};
use crate::{Credential, Stack, post, post_with, provider, write_file};

const TAB: &str = "\u{e004}";
const ENTER: &str = "\u{e007}";
const ESCAPE: &str = "\u{e00c}";
const SPACE: &str = "\u{e00d}";

/// Presses each character of `keys` in turn, in whatever has the focus.
async fn press(page: &Browser, keys: &str) {
    let actions: Vec<Value> = keys
        .chars()
        .flat_map(|key| {
            [
                json!({"type": "keyDown", "value": key}),
                json!({"type": "keyUp", "value": key}),
            ]
        })
        .collect();
    page.post(
        "/actions",
        json!({"actions": [{"type": "key", "id": "keyboard", "actions": actions}]}),
    )
    .await;
}

/// Runs `script` until it returns true, for up to 30 seconds.
async fn until(page: &Browser, what: &str, script: &str) {
    for _ in 0..150 {
        if page.try_script(script).await == Some(Value::Bool(true)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("waited for {what}");
}

/// Moves the focus with Tab alone to the element `selector` names, once it is there.
async fn tab_to(page: &Browser, selector: &str) {
    until(
        page,
        selector,
        &format!("return !!document.querySelector(\"{selector}\");"),
    )
    .await;
    let focused = format!("return document.activeElement.matches(\"{selector}\");");
    for _ in 0..90 {
        if page.script(&focused, json!([])).await == true {
            return;
        }
        press(page, TAB).await;
    }
    panic!("could not reach {selector} by keyboard");
}

/// Reaches `selector` by keyboard and types `keys` into it. In a list of choices, typing the
/// start of a choice picks it.
async fn enter(page: &Browser, selector: &str, keys: &str) {
    tab_to(page, selector).await;
    press(page, keys).await;
}

/// Reaches the button `selector` names by keyboard and presses it.
async fn activate(page: &Browser, selector: &str) {
    enter(page, selector, ENTER).await;
}

/// Holds back the answer to the page's next `method` request for an address holding `path`, until
/// `window.answerNow` is called.
async fn hold(page: &Browser, method: &str, path: &str) {
    page.script(
        "const [method, path] = arguments; const send = window.fetch; \
         window.fetch = (address, options) => { \
           const answer = send(address, options); \
           if (options.method !== method || !address.includes(path)) return answer; \
           window.fetch = send; \
           return new Promise(done => { window.answerNow = () => done(answer); }); };",
        json!([method, path]),
    )
    .await;
}

/// Sends the open dialog by keyboard and waits for `message` above the page.
async fn send_dialog(page: &Browser, message: &str) {
    // An earlier change may have left the same message there.
    page.script(
        "document.getElementById('notice').textContent = '';",
        json!([]),
    )
    .await;
    activate(page, "#dialog button[type=submit]").await;
    page.notice(message).await;
}

async fn absent(page: &Browser, selector: &str) {
    assert_eq!(
        page.script(
            "return document.querySelectorAll(arguments[0]).length",
            json!([selector])
        )
        .await,
        0,
        "{selector}"
    );
}

/// The texts of the cells of the row of the table `title` whose first cell is `first`.
async fn row(page: &Browser, title: &str, first: &str) -> Value {
    page.script(
        "const [title, first] = arguments; \
         const row = [...document.querySelectorAll('main section')] \
             .filter(section => section.getAttribute('aria-label') === title) \
             .flatMap(section => [...section.querySelectorAll('tbody tr')]) \
             .find(row => row.cells[0].textContent === first); \
         return row ? [...row.cells].map(cell => cell.textContent.trim()) : null;",
        json!([title, first]),
    )
    .await
}

/// What the key's page says stops the key, or that nothing does.
async fn states(page: &Browser, expected: &str) {
    until(
        page,
        expected,
        &format!("return document.querySelector('main .states')?.textContent === '{expected}';"),
    )
    .await;
}

/// The status of `GET /me` with a key's secret, which is in no message of a failure.
async fn me(admin: &str, secret: &str) -> StatusCode {
    send(admin, "GET", &format!("{API}/me"), Some(secret), None)
        .await
        .0
}

/// Whether the page keeps `secret` anywhere a person or a script could find it again: its
/// document and fields, its address, its cookies, or the browser's storage.
async fn keeps(page: &Browser, secret: &str) -> bool {
    let kept = page
        .script(
            "return JSON.stringify([document.cookie, {...localStorage}, {...sessionStorage}, \
             location.href, document.documentElement.outerHTML, \
             [...document.querySelectorAll('input,textarea')].map(field => field.value)]);",
            json!([]),
        )
        .await;
    kept.as_str().expect("text").contains(secret)
}

/// Waits for the secret on screen to be the one `title` names.
async fn secret_titled(page: &Browser, title: &str) {
    until(
        page,
        title,
        &format!(
            "return document.querySelector('#secret-dialog[open] h2')?.textContent === '{title}';"
        ),
    )
    .await;
}

/// The value the open secret dialog's field holds.
async fn secret_field(page: &Browser) -> Value {
    page.script(
        "return document.querySelector('#secret-dialog input.secret')?.value ?? null",
        json!([]),
    )
    .await
}

/// Reads the secret the open dialog shows and checks its Copy button. With `picture`, the dialog
/// is pictured with the secret blanked out.
async fn secret_shown(page: &Browser, title: &str, picture: Option<&str>) -> String {
    secret_titled(page, title).await;
    let secret = secret_field(page).await;
    let secret = secret.as_str().expect("a secret").to_owned();
    assert!(
        secret.strip_prefix("agwp_").is_some_and(
            |random| random.len() == 64 && random.bytes().all(|byte| byte.is_ascii_hexdigit())
        ),
        "the dialog shows a key's secret"
    );
    // The test reads what the button hands to the clipboard, not the machine's clipboard.
    page.script(
        "navigator.clipboard.writeText = async text => { window.copied = text; };",
        json!([]),
    )
    .await;
    activate(page, "#secret-dialog [data-copy]").await;
    until(
        page,
        "Copied.",
        "return document.querySelector('#secret-dialog [role=status]').textContent === 'Copied.';",
    )
    .await;
    let copied = page
        .script(
            "const same = window.copied === document.querySelector('#secret-dialog input.secret').value; \
             delete window.copied; return same;",
            json!([]),
        )
        .await;
    assert_eq!(copied, true, "Copy takes the secret");
    if let Some(name) = picture {
        page.script(
            "document.querySelector('#secret-dialog input.secret').value = 'blanked for this picture';",
            json!([]),
        )
        .await;
        page.capture(name).await;
    }
    secret
}

/// The dialog with a secret has gone, with everything it held.
async fn secret_gone(page: &Browser, secret: &str) {
    until(
        page,
        "the dialog to empty",
        "const dialog = document.getElementById('secret-dialog'); \
         return !dialog.open && !dialog.childElementCount;",
    )
    .await;
    assert!(!keeps(page, secret).await, "the page keeps the secret");
}

/// What the page's own session downloads from `address`.
async fn downloaded(page: &Browser, address: &str) -> String {
    let text = page
        .post(
            "/execute/async",
            json!({"script":
                "const [address, done] = arguments; \
                 fetch(address).then(answer => answer.text()).then(done);",
                "args": [address]}),
        )
        .await;
    text.as_str().expect("a file").to_owned()
}

/// Stores a charged model request of a person without a team, as the gateway's checks and reports
/// would.
fn stored_request_without_team(stack: &Stack, user: &str, cost_nanos: u64) {
    stack.sql(&format!(
        "INSERT INTO audit_log (recorded_at, request_id, point, user_id, model, model_group,
                                allowed, status, reason)
         VALUES (now(), lpad('1', 32, 'f'), 'gateway', '{user}', 'general-chat', 'general-chat',
                 true, 200, 'stored by a test');
         INSERT INTO charges (request_id, cost_nanos, started_at)
         VALUES (lpad('1', 32, 'f'), {cost_nanos}, now())"
    ));
}

async fn rolled_up(stack: &Stack) {
    sql_until(stack, "SELECT count(*) FROM rollup_queue", "0").await;
}

fn hello() -> Value {
    json!({"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]})
}

/// Makes a model request through the gateway with a key's secret, and waits until the key has
/// `charges` charged requests and they are in the spending totals.
async fn charged_request(stack: &Stack, gateway: &str, id: &str, secret: &str, charges: u32) {
    let (status, answer) = post_with(
        gateway,
        "/v1/chat/completions",
        &[Credential::Key(secret)],
        hello(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    sql_until(
        stack,
        &format!("SELECT count(*) FROM charges WHERE user_id = '{id}'"),
        &charges.to_string(),
    )
    .await;
    rolled_up(stack).await;
}

async fn theme(page: &Browser, theme: &str) {
    page.script(
        "const select = document.getElementById('theme'); select.value = arguments[0]; \
         select.dispatchEvent(new Event('change', {bubbles: true}));",
        json!([theme]),
    )
    .await;
}

/// Answers that arrive late: none takes the place of a secret on screen or of a form opened
/// since. Returns the secrets it was shown.
async fn late_answers(page: &Browser, stack: &Stack) -> [String; 5] {
    // A secret that arrives after its form was closed opens over the form opened since.
    activate(page, "#new-key").await;
    page.dialog("New API key").await;
    hold(page, "POST", "/keys").await;
    enter(page, "#dialog input[name=name]", "slow-job").await;
    activate(page, "#dialog button[type=submit]").await;
    until(page, "the request", "return !!window.answerNow;").await;
    press(page, ESCAPE).await;
    activate(page, "#new-key").await;
    page.dialog("New API key").await;
    page.script("window.answerNow(); delete window.answerNow;", json!([]))
        .await;
    let late = secret_shown(page, "Secret of key:slow-job", None).await;
    activate(page, "#secret-dialog [data-done]").await;
    secret_gone(page, &late).await;
    page.dialog("New API key").await;
    press(page, ESCAPE).await;

    // A second secret does not take the place of one on screen: it follows it.
    activate(page, "#new-key").await;
    page.dialog("New API key").await;
    hold(page, "POST", "/keys").await;
    enter(page, "#dialog input[name=name]", "held-back").await;
    activate(page, "#dialog button[type=submit]").await;
    until(page, "the request", "return !!window.answerNow;").await;
    press(page, ESCAPE).await;
    activate(page, "#new-key").await;
    page.dialog("New API key").await;
    enter(page, "#dialog input[name=name]", "quick-job").await;
    activate(page, "#dialog button[type=submit]").await;
    let quick = secret_shown(page, "Secret of key:quick-job", None).await;
    page.script("window.answerNow(); delete window.answerNow;", json!([]))
        .await;
    // Nothing shows that the held answer was read, so give the page time to act on it.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(secret_field(page).await, quick.as_str());
    activate(page, "#secret-dialog [data-done]").await;
    let held = secret_shown(page, "Secret of key:held-back", None).await;
    assert_ne!(held, quick);
    activate(page, "#secret-dialog [data-done]").await;
    secret_gone(page, &held).await;

    // "Approve all", then off to a key's page to replace its secret before the list of tools has
    // arrived: the form it would open does not open over the secret.
    stack.sql(
        "INSERT INTO mcp_tool_reviews (server,tool,fingerprint,definition) \
         SELECT 'tickets', 'tool'||n, 'print', '{}' FROM generate_series(1,3) AS n",
    );
    page.screen("keys-reviews", "reviews?server=tickets", "Tool reviews")
        .await;
    hold(page, "GET", "limit=500").await;
    activate(page, "[data-bulk]").await;
    until(page, "the tools", "return !!window.answerNow;").await;
    page.script("location.hash = '#/people/key/slow-job';", json!([]))
        .await;
    activate(page, "[data-key=replace]").await;
    page.dialog("Replace the secret of key:slow-job").await;
    activate(page, "#dialog button[type=submit]").await;
    let kept = secret_shown(page, "New secret of key:slow-job", None).await;
    page.script("window.answerNow(); delete window.answerNow;", json!([]))
        .await;
    page.notice("Approve all pending definitions was not opened over another dialog.")
        .await;
    absent(page, "dialog[open]:not(#secret-dialog)").await;
    assert_eq!(secret_field(page).await, kept.as_str());
    activate(page, "#secret-dialog [data-done]").await;
    secret_gone(page, &kept).await;

    // Nor does a late answer that moves the page close it.
    page.script("location.hash = '#/people';", json!([])).await;
    activate(page, "#new-team").await;
    page.dialog("New team").await;
    hold(page, "POST", "/teams").await;
    enter(page, "#dialog input[name=id]", "slow-team").await;
    activate(page, "#dialog button[type=submit]").await;
    until(page, "the team", "return !!window.answerNow;").await;
    press(page, ESCAPE).await;
    page.script("location.hash = '#/people/key/slow-job';", json!([]))
        .await;
    activate(page, "[data-key=replace]").await;
    page.dialog("Replace the secret of key:slow-job").await;
    activate(page, "#dialog button[type=submit]").await;
    let still = secret_shown(page, "New secret of key:slow-job", None).await;
    page.script("window.answerNow(); delete window.answerNow;", json!([]))
        .await;
    page.heading("slow-team").await;
    assert_eq!(secret_field(page).await, still.as_str());
    activate(page, "#secret-dialog [data-done]").await;
    secret_gone(page, &still).await;

    // Nor does a form that is slow to arrive take the place of one opened since.
    page.script("location.hash = '#/people/key/slow-job';", json!([]))
        .await;
    page.heading("key:slow-job").await;
    hold(page, "GET", "/teams").await;
    activate(page, "[data-key=move]").await;
    until(page, "the teams", "return !!window.answerNow;").await;
    activate(page, "[data-key=access]").await;
    page.dialog("Change access of key:slow-job").await;
    page.script("window.answerNow(); delete window.answerNow;", json!([]))
        .await;
    page.notice("Move key:slow-job was not opened over another dialog.")
        .await;
    page.dialog("Change access of key:slow-job").await;
    press(page, ESCAPE).await;

    // Nor does a late team move the page away from a form opened since.
    page.script("location.hash = '#/people';", json!([])).await;
    activate(page, "#new-team").await;
    page.dialog("New team").await;
    hold(page, "POST", "/teams").await;
    enter(page, "#dialog input[name=id]", "later-team").await;
    activate(page, "#dialog button[type=submit]").await;
    until(page, "the team", "return !!window.answerNow;").await;
    press(page, ESCAPE).await;
    activate(page, "#new-key").await;
    page.dialog("New API key").await;
    page.script("window.answerNow(); delete window.answerNow;", json!([]))
        .await;
    page.notice("Created the team later-team.").await;
    page.dialog("New API key").await;
    press(page, ESCAPE).await;
    [late, quick, held, kept, still]
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds and starts the whole Compose stack; run with the compose CI job"]
async fn an_admin_manages_people_api_keys_and_teams_in_the_dashboard() {
    if provider::use_navikt() {
        eprintln!("the dashboard's keys page does not depend on the identity provider");
        return;
    }
    let mut stack = Stack::new("keys-ui");
    let settings = write_file(
        &stack.project,
        "companion.toml",
        &format!(
            "{}\n[log]\nlevel = \"debug\"\n",
            provider::companion_config()
        ),
    );
    attach_dashboard(&mut stack, &settings);
    stack.build_and_pull();
    stack.up();
    let gateway = stack.published("agentgateway", "3000");
    let admin = stack.published("companion-1", "9200");
    let driver = stack.published("agentgateway", "4444");
    let provider = IdentityProvider::discover(&stack).await;
    let erin = provider.admin_token("erin").await;

    // alice is in the team ml-platform by the identity provider. pat, from the same provider, has
    // no team; no demo person who may use a model is without one, so pat's request is stored.
    let alice_token = provider.user_token("alice").await;
    let alice = provider.user_id(&alice_token);
    let (status, answer) = post(&gateway, "/v1/chat/completions", &alice_token, hello()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    sql_until(&stack, "SELECT count(*) FROM charges", "1").await;
    let pat = format!("{}#pat", alice.rsplit_once('#').expect("an issuer").0);
    stack.sql(&format!("INSERT INTO users (id) VALUES ('{pat}')"));
    stored_request_without_team(&stack, &pat, 1_250_000_000);

    let page = browser(&driver).await;
    page.go(&format!("{PUBLIC}/dashboard")).await;
    keycloak_sign_in(&page, "erin").await;
    signed_in(&page).await;
    page.post("/window/rect", json!({"width": 1440, "height": 1080}))
        .await;
    let mut addresses = requested(&page).await;

    // A new team.
    page.screen("keys-people-before", "people", "People and teams")
        .await;
    activate(&page, "#new-team").await;
    page.dialog("New team").await;
    enter(&page, "#dialog input[name=id]", "research").await;
    send_dialog(&page, "Created the team research.").await;
    page.heading("research").await;
    page.contains("No members yet.").await;

    // A new key: its team, its budget and what it may reach.
    page.screen("keys-people-team", "people", "People and teams")
        .await;
    activate(&page, "#new-key").await;
    page.dialog("New API key").await;
    enter(&page, "#dialog input[name=name]", "ci-job").await;
    enter(&page, "#dialog select[name=team]", "ml").await;
    enter(&page, "#dialog select[name=period]", "Month").await;
    enter(&page, "#dialog input[name=limit]", "5").await;
    enter(&page, "#dialog input[name=tool_access]", SPACE).await;
    enter(&page, "#dialog select[name=admin_kind]", "Limited").await;
    enter(&page, "#dialog input[value=read]", SPACE).await;
    page.capture("keys-new").await;
    activate(&page, "#dialog button[type=submit]").await;
    let first = secret_shown(&page, "Secret of key:ci-job", Some("keys-secret")).await;
    activate(&page, "#secret-dialog [data-done]").await;
    page.heading("key:ci-job").await;
    page.notice("Created key:ci-job.").await;
    secret_gone(&page, &first).await;
    let key = api(&admin, &erin, "GET", "/keys/ci-job", None, StatusCode::OK).await;
    assert_eq!(key["team"], "ml-platform");
    assert_eq!(key["tool_access"], true);
    assert_eq!(key["model_access"], true);
    assert_eq!(key["permission_sets"], json!(["read"]));
    assert_eq!(key["dashboard_role"], Value::Null);
    assert_eq!(me(&admin, &first).await, StatusCode::OK);

    // Its own budget and spending, with its team's budget beside them.
    charged_request(&stack, &gateway, "key:ci-job", &first, 1).await;
    page.screen("keys-people-created", "people", "People and teams")
        .await;
    page.screen("keys-key", "people/key/ci-job", "key:ci-job")
        .await;
    page.contains("$0.00000585 this month").await;
    page.contains("$0.00000585 of $5.00").await;
    page.contains("Budgets of this key").await;
    page.contains("Budgets of the team ml-platform").await;
    page.contains("Models, MCP tools").await;
    page.contains("Permissions: read").await;
    states(&page, "Active").await;

    // Its limits.
    activate(&page, "button[aria-label='Edit month budget']").await;
    page.dialog("Edit budget").await;
    tab_to(&page, "#dialog input[name=limit]").await;
    page.type_into("//dialog//input[@name='limit']", "7").await;
    send_dialog(&page, "Budget updated.").await;
    activate(&page, "#add-budget").await;
    page.dialog("New budget for key:ci-job").await;
    enter(&page, "#dialog select[name=period]", "day").await;
    enter(&page, "#dialog input[name=limit]", "3").await;
    send_dialog(&page, "Created budget.").await;
    let budgets = api(
        &admin,
        &erin,
        "GET",
        &format!("/budgets?owner=user&owner_id={}", encoded("key:ci-job")),
        None,
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        budgets["items"].as_array().expect("budgets").len(),
        2,
        "{budgets}"
    );
    activate(&page, "button[aria-label='Remove day budget']").await;
    page.dialog("This limit will no longer apply.").await;
    send_dialog(&page, "Budget removed.").await;

    // A dashboard role, with what a full admin key can do in view, and limited permissions again.
    activate(&page, "[data-key=access]").await;
    page.dialog("Change access of key:ci-job").await;
    enter(&page, "#dialog select[name=admin_kind]", "Dashboard").await;
    enter(&page, "#dialog select[name=dashboard_role]", "Admin").await;
    page.dialog("A full admin key can do everything an admin can.")
        .await;
    page.capture("keys-full-admin-choice").await;
    send_dialog(&page, "Changed key:ci-job.").await;
    page.contains("A full admin key can do everything an admin can.")
        .await;
    page.capture("keys-full-admin").await;
    let key = api(&admin, &erin, "GET", "/keys/ci-job", None, StatusCode::OK).await;
    assert_eq!(key["dashboard_role"], "admin");
    assert_eq!(key["permission_sets"], json!([]));
    activate(&page, "[data-key=access]").await;
    page.dialog("Change access of key:ci-job").await;
    enter(&page, "#dialog select[name=admin_kind]", "Limited").await;
    enter(&page, "#dialog input[value=read]", SPACE).await;
    send_dialog(&page, "Changed key:ci-job.").await;
    let key = api(&admin, &erin, "GET", "/keys/ci-job", None, StatusCode::OK).await;
    assert_eq!(key["dashboard_role"], Value::Null);
    assert_eq!(key["permission_sets"], json!(["read"]));

    // Out of its team.
    activate(&page, "[data-key=move]").await;
    page.dialog("Move key:ci-job").await;
    enter(&page, "#dialog select[name=team]", "Personal").await;
    send_dialog(&page, "Moved key:ci-job to Personal.").await;
    page.heading("key:ci-job").await;
    until(
        &page,
        "the key without a team",
        "return document.querySelector('main dl.facts dd')?.textContent === 'Personal' && \
         !document.querySelector('main').innerText.includes('Budgets of the team');",
    )
    .await;
    page.capture("keys-key-personal").await;
    let key = api(&admin, &erin, "GET", "/keys/ci-job", None, StatusCode::OK).await;
    assert_eq!(key["team"], Value::Null);

    // A new secret. The old one stops.
    activate(&page, "[data-key=replace]").await;
    page.dialog("Replace the secret of key:ci-job").await;
    activate(&page, "#dialog button[type=submit]").await;
    let second = secret_shown(&page, "New secret of key:ci-job", None).await;
    activate(&page, "#secret-dialog [data-done]").await;
    page.notice("Replaced the secret of key:ci-job.").await;
    secret_gone(&page, &second).await;
    assert_eq!(me(&admin, &first).await, StatusCode::UNAUTHORIZED);
    assert_eq!(me(&admin, &second).await, StatusCode::OK);

    // What the key spends without a team is its own, and no team's.
    charged_request(&stack, &gateway, "key:ci-job", &second, 2).await;
    // Opening the page again reads the figures again.
    page.screen("keys-people-moved", "people", "People and teams")
        .await;
    page.screen(
        "keys-key-personal-spending",
        "people/key/ci-job",
        "key:ci-job",
    )
    .await;
    page.contains("$0.0000117 this month").await;
    page.contains("$0.0000117 of $7.00").await;

    // Moving about in the dashboard does not close a secret: only the person does.
    activate(&page, "[data-key=replace]").await;
    page.dialog("Replace the secret of key:ci-job").await;
    activate(&page, "#dialog button[type=submit]").await;
    let third = secret_shown(&page, "New secret of key:ci-job", None).await;
    page.script("location.hash = '#/people';", json!([])).await;
    page.heading("People and teams").await;
    assert_eq!(secret_field(&page).await, third.as_str());
    page.post("/back", json!({})).await;
    page.heading("key:ci-job").await;
    assert_eq!(secret_field(&page).await, third.as_str());
    activate(&page, "#secret-dialog [data-done]").await;
    secret_gone(&page, &third).await;

    // Blocked and unblocked.
    activate(&page, "#block").await;
    page.dialog("The next request will be refused.").await;
    send_dialog(&page, "Blocked key:ci-job.").await;
    states(&page, "Blocked").await;
    assert_ne!(me(&admin, &third).await, StatusCode::OK);
    activate(&page, "#block").await;
    page.dialog("Unblock key").await;
    send_dialog(&page, "Unblocked key:ci-job.").await;
    states(&page, "Active").await;
    assert_eq!(me(&admin, &third).await, StatusCode::OK);

    // Revoked, for good: nothing about it can be changed.
    activate(&page, "[data-key=revoke]").await;
    page.dialog("This cannot be undone").await;
    send_dialog(&page, "Revoked key:ci-job.").await;
    states(&page, "Revoked").await;
    absent(
        &page,
        "main [data-key], #block, #add-budget, main [data-edit]",
    )
    .await;
    page.capture("keys-key-revoked").await;
    assert_eq!(me(&admin, &third).await, StatusCode::UNAUTHORIZED);

    // Every list of keys says what state each is in.
    for body in [
        json!({"name": "held-job", "roles": ["researcher "]}),
        json!({"name": "old-job", "team": "research"}),
    ] {
        api(
            &admin,
            &erin,
            "POST",
            "/keys",
            Some(body),
            StatusCode::CREATED,
        )
        .await;
    }
    let bot = api(
        &admin,
        &erin,
        "POST",
        "/keys",
        Some(json!({"name": "bot", "team": "ml-platform"})),
        StatusCode::CREATED,
    )
    .await;
    let bot = bot["secret"].as_str().expect("a secret").to_owned();
    let held = api(
        &admin,
        &erin,
        "GET",
        "/users/key%3Aheld-job",
        None,
        StatusCode::OK,
    )
    .await;
    api(
        &admin,
        &erin,
        "POST",
        "/users/key%3Aheld-job/block",
        Some(json!({"version": held["version"]})),
        StatusCode::OK,
    )
    .await;
    stack.sql("UPDATE users SET expires_at = now() - interval '1 minute' WHERE id = 'key:old-job'");
    charged_request(&stack, &gateway, "key:bot", &bot, 1).await;
    page.screen("keys-people", "people", "People and teams")
        .await;
    for (id, team, state) in [
        ("key:ci-job", "Personal", "Revoked"),
        ("key:held-job", "Personal", "Blocked"),
        ("key:old-job", "research", "Expired"),
        ("key:bot", "ml-platform", "Active"),
    ] {
        let cells = row(&page, "API keys", id).await;
        assert_eq!(cells[1], team, "{id}: {cells}");
        assert_eq!(cells[2], state, "{id}: {cells}");
        assert_eq!(row(&page, "Users", id).await, Value::Null, "{id}");
    }
    theme(&page, "dark").await;
    page.capture("keys-people-dark").await;
    page.screen("keys-key-held-dark", "people/key/held-job", "key:held-job")
        .await;
    states(&page, "Blocked").await;
    activate(&page, "[data-key=access]").await;
    page.dialog("Change access of key:held-job").await;
    page.capture("keys-access-dark").await;
    activate(&page, "#dialog .actions button[type=button]").await;
    theme(&page, "light").await;

    // A change of something else leaves a key's roles as they are, spaces included, and so does
    // adding one.
    activate(&page, "[data-key=access]").await;
    page.dialog("Change access of key:held-job").await;
    enter(&page, "#dialog input[name=tool_access]", SPACE).await;
    send_dialog(&page, "Changed key:held-job.").await;
    let key = api(&admin, &erin, "GET", "/keys/held-job", None, StatusCode::OK).await;
    assert_eq!(key["tool_access"], true);
    assert_eq!(key["roles"], json!(["researcher "]));
    activate(&page, "[data-key=access]").await;
    page.dialog("Change access of key:held-job").await;
    let field = page.find("//dialog//textarea[@name='roles']").await;
    page.post(
        &format!("/element/{field}/value"),
        json!({"text": format!("{ENTER}auditor")}),
    )
    .await;
    send_dialog(&page, "Changed key:held-job.").await;
    let key = api(&admin, &erin, "GET", "/keys/held-job", None, StatusCode::OK).await;
    let mut roles: Vec<&str> = key["roles"]
        .as_array()
        .expect("roles")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    roles.sort_unstable();
    assert_eq!(roles, ["auditor", "researcher "]);

    // A role the field cannot keep, with a carriage return, leaves the field read-only, and a
    // change of something else does not send it.
    api(
        &admin,
        &erin,
        "PATCH",
        "/keys/held-job",
        Some(json!({"version": key["version"], "roles": ["researcher\r"]})),
        StatusCode::OK,
    )
    .await;
    page.screen("keys-key-expired", "people/key/old-job", "key:old-job")
        .await;
    states(&page, "Expired").await;
    page.screen("keys-key-held-again", "people/key/held-job", "key:held-job")
        .await;
    activate(&page, "[data-key=access]").await;
    page.dialog("Change access of key:held-job").await;
    page.dialog("Change its roles through the API.").await;
    let read_only = page
        .script(
            "return document.querySelector('#dialog textarea[name=roles]').readOnly",
            json!([]),
        )
        .await;
    assert_eq!(read_only, true);
    enter(&page, "#dialog input[name=tool_access]", SPACE).await;
    send_dialog(&page, "Changed key:held-job.").await;
    let key = api(&admin, &erin, "GET", "/keys/held-job", None, StatusCode::OK).await;
    assert_eq!(key["tool_access"], false);
    assert_eq!(key["roles"], json!(["researcher\r"]));

    // A team's members, people and keys.
    page.screen("keys-team", "people/team/ml-platform", "ml-platform")
        .await;
    let person = row(&page, "Team members", &alice).await;
    assert_eq!(person[1], "Person", "{person}");
    let member = row(&page, "Team members", "key:bot").await;
    assert_eq!(member[1], "API key", "{member}");
    assert_eq!(member[3], "Active", "{member}");

    // People of the identity provider: their team and role come from there.
    page.screen(
        "keys-person",
        &format!("people/user/{}", encoded(&alice)),
        &alice,
    )
    .await;
    page.contains("Their team and role come from the identity provider.")
        .await;
    page.contains("Budgets of this person").await;
    page.contains("Budgets of the team ml-platform").await;
    absent(
        &page,
        "main [data-key], main select, main input, main textarea",
    )
    .await;
    page.screen(
        "keys-person-personal",
        &format!("people/user/{}", encoded(&pat)),
        &pat,
    )
    .await;
    page.contains("Their team and role come from the identity provider.")
        .await;
    until(
        &page,
        "a person without a team",
        "return document.querySelector('main dl.facts dd')?.textContent === 'Personal';",
    )
    .await;
    page.contains("$1.25").await;

    // Spending by individual and by team, and no team called Personal.
    page.screen("keys-spending-individual", "spending?by=user", "Spending")
        .await;
    for id in ["key:ci-job", "key:bot", pat.as_str(), alice.as_str()] {
        let found = page
            .script(
                "return [...document.querySelectorAll('main tbody tr')] \
                 .some(row => row.querySelector('a')?.textContent === arguments[0]);",
                json!([id]),
            )
            .await;
        assert_eq!(found, true, "spending of {id}");
    }
    page.contains("Revoked").await;
    page.screen("keys-spending-team", "spending?by=team", "Spending")
        .await;
    // pat's $1.25 and the request the key made without a team.
    let personal = page
        .script(
            "const row = [...document.querySelectorAll('main tbody tr')] \
             .find(row => row.cells[1].textContent === 'Personal'); \
             return row?.cells[3].textContent ?? null;",
            json!([]),
        )
        .await;
    assert_eq!(personal, "$1.25000585");
    let shown = page
        .script(
            "return document.querySelector('main a[download]').getAttribute('href')",
            json!([]),
        )
        .await;
    let export = downloaded(&page, shown.as_str().expect("an address")).await;
    assert!(
        export
            .lines()
            .any(|line| line.split(',').any(|field| field == "Personal")),
        "{export}"
    );
    let by_key = downloaded(
        &page,
        "/api/v1/spending/export?by=user,team&user=key%3Aci-job",
    )
    .await;
    for team in ["Personal", "ml-platform"] {
        let row = format!("key:ci-job,{team},0.00000585,");
        assert!(by_key.lines().any(|line| line.contains(&row)), "{by_key}");
    }
    let teams = api(
        &admin,
        &erin,
        "GET",
        "/teams?limit=500",
        None,
        StatusCode::OK,
    )
    .await;
    assert!(
        !teams.to_string().to_lowercase().contains("personal"),
        "{teams}"
    );

    // Nobody types "Personal" as a team's name, however it is written.
    page.script("location.hash = '#/people';", json!([])).await;
    activate(&page, "#new-team").await;
    page.dialog("New team").await;
    enter(&page, "#dialog input[name=id]", " personal ").await;
    activate(&page, "#dialog button[type=submit]").await;
    page.dialog("so it cannot be typed as a team name").await;
    press(&page, ESCAPE).await;
    let teams = api(
        &admin,
        &erin,
        "GET",
        "/teams?limit=500",
        None,
        StatusCode::OK,
    )
    .await;
    assert!(
        !teams.to_string().to_lowercase().contains("personal"),
        "{teams}"
    );

    let [late, quick, held, kept, still] = Box::pin(late_answers(&page, &stack)).await;

    // A default budget is for owners yet to come: its form names none, least of all Personal.
    api(
        &admin,
        &erin,
        "POST",
        "/default-budgets",
        Some(json!({"owner": "team", "period": "week", "limit": "100"})),
        StatusCode::CREATED,
    )
    .await;
    page.screen("keys-budgets", "budgets", "Budgets").await;
    activate(&page, "[aria-label='Default budgets'] [data-edit]").await;
    page.dialog("Every new team").await;
    press(&page, ESCAPE).await;

    // A role mapping may name a team that really is called Personal, which is not no team.
    api(
        &admin,
        &erin,
        "POST",
        "/role-mappings",
        Some(
            json!({"issuer": alice.rsplit_once('#').expect("an issuer").0, "claim": "groups", "value": "leads",
            "role": "team_lead", "teams": ["Personal"]}),
        ),
        StatusCode::CREATED,
    )
    .await;
    page.screen("keys-role-mappings", "access", "Access").await;
    page.contains("Personal (team)").await;
    addresses.extend(requested(&page).await);
    page.close().await;

    // A team lead reads its team's members, with no action on a key or a team.
    let lead = api(
        &admin,
        &erin,
        "POST",
        "/keys",
        Some(json!({"name": "lead", "team": "ml-platform", "dashboard_role": "team_lead"})),
        StatusCode::CREATED,
    )
    .await;
    let lead = lead["secret"].as_str().expect("a secret").to_owned();
    let page = browser(&driver).await;
    page.go(&format!("{PUBLIC}/auth/sign-in")).await;
    sign_in_with_key(&page, &lead).await;
    page.screen("keys-lead-people", "people", "People and teams")
        .await;
    absent(&page, "#new-key, #new-team").await;
    page.screen("keys-lead-key", "people/key/bot", "key:bot")
        .await;
    page.contains("Budgets of the team ml-platform").await;
    states(&page, "Active").await;
    absent(
        &page,
        "main [data-key], #block, #add-budget, main [data-edit]",
    )
    .await;
    addresses.extend(requested(&page).await);
    page.close().await;

    // A finance viewer reads spending by individual, with nothing that leads where it may not go.
    let finance = api(
        &admin,
        &erin,
        "POST",
        "/keys",
        Some(json!({"name": "books", "dashboard_role": "finance_viewer"})),
        StatusCode::CREATED,
    )
    .await;
    let finance = finance["secret"].as_str().expect("a secret").to_owned();
    let page = browser(&driver).await;
    page.go(&format!("{PUBLIC}/auth/sign-in")).await;
    sign_in_with_key(&page, &finance).await;
    page.screen("keys-finance-spending", "spending?by=user", "Spending")
        .await;
    page.contains("key:bot").await;
    absent(&page, "main a[href^='#/people']").await;
    addresses.extend(requested(&page).await);
    page.close().await;

    // A viewer reads everything and changes nothing.
    let page = browser(&driver).await;
    page.go(&format!("{PUBLIC}/dashboard")).await;
    keycloak_sign_in(&page, "frank").await;
    signed_in(&page).await;
    page.screen("keys-viewer-people", "people", "People and teams")
        .await;
    absent(&page, "#new-key, #new-team").await;
    page.screen("keys-viewer-key", "people/key/bot", "key:bot")
        .await;
    page.contains("Budgets of this key").await;
    absent(
        &page,
        "main [data-key], #block, #add-budget, main [data-edit]",
    )
    .await;
    addresses.extend(requested(&page).await);
    page.close().await;

    let logs = stack.companion_logs();
    for secret in [
        &first, &second, &third, &late, &quick, &held, &kept, &still, &bot, &lead, &finance,
    ] {
        assert!(!logs.contains(secret.as_str()), "a secret in the log");
        assert!(
            !addresses
                .iter()
                .any(|address| address.contains(secret.as_str())),
            "a secret in an address"
        );
    }

    stack.compose_ok(&["down", "--volumes", "--remove-orphans"]);
    for kind in ["ps", "network", "volume"] {
        assert_eq!(stack.leftovers(kind), "", "no {kind} left");
    }
}
