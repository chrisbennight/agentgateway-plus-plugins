//! The admin web page in a real browser: headless Chromium, driven over the WebDriver protocol
//! (plain JSON over HTTP, so no client library is needed) from the image pinned in
//! `deploy/browser-test.image`. The browser runs as an extra Compose service on the network that
//! publishes the admin port, and opens the page of the first companion instance at
//! `http://companion-1:9200/`, so the page's own address is the only one it may use.

use std::time::Duration;

use behaviour_tests::wait::poll_until;
use companion::admin::API;
use reqwest::StatusCode;
use serde_json::{Value, json};

use super::{api, chat, encoded, refused_for};
use crate::provider::IdentityProvider;
use crate::{Stack, client, write_config};

/// The image of the browser and its driver, pinned by digest in one file that Renovate updates.
const BROWSER_IMAGE: &str = include_str!("../../../../../deploy/browser-test.image");

/// The admin page's address as the browser sees it, inside the Compose network.
const PAGE_ORIGIN: &str = "http://companion-1:9200";

/// The content security policy every answer of the admin port must carry: the page may load and
/// call only its own address, and cannot be framed. Written out here, not taken from the
/// companion service, so that loosening it fails this test.
const STRICT_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
     connect-src 'self'; img-src 'self'; base-uri 'none'; form-action 'none'; \
     frame-ancestors 'none'";

/// The key under which WebDriver returns a reference to an element of the page.
const ELEMENT: &str = "element-6066-11e4-a52e-4f735466cecf";

/// One browser session: a fresh profile with nothing stored, as a person opening the page.
pub(crate) struct Browser {
    driver: String,
    session: String,
}

impl Browser {
    /// Waits until the driver at `driver` (`127.0.0.1:port`) is ready, then opens a session that
    /// records every network request the page makes and every message it logs. Chromium resolves
    /// no host name but `companion-1`, so a request elsewhere fails without leaving the machine,
    /// and still shows up in the network log this test checks.
    async fn open(driver: &str) -> Self {
        Self::start(
            driver,
            "companion-1",
            json!({"performance": "ALL", "browser": "ALL"}),
        )
        .await
    }

    async fn start(driver: &str, host: &str, logging: Value) -> Self {
        Self::start_with(driver, &[host], logging).await
    }

    /// Opens a session in which Chromium resolves no host name but `hosts`.
    pub(crate) async fn start_with(driver: &str, hosts: &[&str], logging: Value) -> Self {
        let mut ready = false;
        for _ in 0..120 {
            if let Ok(response) = client().get(format!("http://{driver}/status")).send().await
                && let Ok(status) = response.json::<Value>().await
                && status["value"]["ready"] == true
            {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        assert!(ready, "the browser's driver became ready");
        let excluded: String = hosts
            .iter()
            .map(|host| format!(", EXCLUDE {host}"))
            .collect();
        let arguments = [
            "--headless=new".to_owned(),
            format!("--host-resolver-rules=MAP * ~NOTFOUND{excluded}"),
        ];
        let capabilities = json!({"capabilities": {"alwaysMatch": {
            "browserName": "chrome",
            "goog:loggingPrefs": logging,
            "goog:chromeOptions": {"args": arguments},
        }}});
        let response = client()
            .post(format!("http://{driver}/session"))
            .json(&capabilities)
            .send()
            .await
            .expect("the driver answers");
        let status = response.status();
        let answer: Value = response.json().await.expect("a JSON answer");
        assert_eq!(status, StatusCode::OK, "a browser session: {answer}");
        Self {
            driver: driver.to_owned(),
            session: answer["value"]["sessionId"]
                .as_str()
                .expect("a session id")
                .to_owned(),
        }
    }

    /// Keep sensitive form fields and redirect URLs out of failure messages.
    pub(crate) async fn command(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Value {
        let url = format!("http://{}/session/{}{path}", self.driver, self.session);
        let mut request = client().request(method.clone(), url);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.expect("the driver answers");
        let status = response.status();
        let answer: Value = response.json().await.expect("a JSON answer");
        assert_eq!(status, StatusCode::OK, "WebDriver {method} {path}");
        answer["value"].clone()
    }

    pub(crate) async fn post(&self, path: &str, body: Value) -> Value {
        self.command(reqwest::Method::POST, path, Some(body)).await
    }

    pub(crate) async fn go(&self, url: &str) {
        self.post("/url", json!({"url": url})).await;
    }

    /// The element at `xpath`, which must exist.
    pub(crate) async fn find(&self, xpath: &str) -> String {
        let found = self
            .post("/element", json!({"using": "xpath", "value": xpath}))
            .await;
        found[ELEMENT].as_str().expect("an element").to_owned()
    }

    /// Clicks the element at `xpath` as a person would: WebDriver refuses an element that is
    /// hidden or covered.
    pub(crate) async fn click(&self, xpath: &str) {
        let element = self.find(xpath).await;
        self.post(&format!("/element/{element}/click"), json!({}))
            .await;
    }

    /// Replaces the text of the input at `xpath` by typing `text` into it.
    pub(crate) async fn type_into(&self, xpath: &str, text: &str) {
        let element = self.find(xpath).await;
        self.post(&format!("/element/{element}/clear"), json!({}))
            .await;
        self.post(&format!("/element/{element}/value"), json!({"text": text}))
            .await;
    }

    /// Picks the option labelled `label` of the drop-down list with the id `select`.
    async fn choose(&self, select: &str, label: &str) {
        self.click(&format!(
            "//select[@id='{select}']/option[normalize-space()='{label}']"
        ))
        .await;
    }

    async fn displayed(&self, id: &str) -> bool {
        let element = self.find(&format!("//*[@id='{id}']")).await;
        self.command(
            reqwest::Method::GET,
            &format!("/element/{element}/displayed"),
            None,
        )
        .await
            == true
    }

    /// Runs `script` in the page and returns what it returns, or `None` if the driver refuses,
    /// as it does while a page is between two addresses.
    pub(crate) async fn try_script(&self, script: &str) -> Option<Value> {
        let response = client()
            .post(format!(
                "http://{}/session/{}/execute/sync",
                self.driver, self.session
            ))
            .json(&json!({"script": script, "args": []}))
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let answer: Value = response.json().await.ok()?;
        Some(answer["value"].clone())
    }

    /// Runs `script` in the page with `args` and returns what it returns.
    pub(crate) async fn script(&self, script: &str, args: Value) -> Value {
        self.post("/execute/sync", json!({"script": script, "args": args}))
            .await
    }

    /// Runs `script` until it returns something other than null or false, for up to 30
    /// seconds, and returns that.
    async fn wait_for(&self, what: &str, script: &str, args: Value) -> Value {
        for _ in 0..150 {
            let value = self.script(script, args.clone()).await;
            if !(value.is_null() || value == false) {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let shown = self
            .script(
                "return [document.getElementById('who').textContent, \
                 document.getElementById('message').textContent];",
                json!([]),
            )
            .await;
        panic!("waited for {what}; the page shows {shown}");
    }

    /// Waits until the page's status line reads exactly `text`.
    async fn wait_for_message(&self, text: &str) {
        self.wait_for(
            &format!("the message {text:?}"),
            "return document.getElementById('message').textContent === arguments[0];",
            json!([text]),
        )
        .await;
    }

    /// Waits until the page's status line shows a refusal by the API as an error, checks that a
    /// person can see it, and returns it.
    async fn wait_for_refusal(&self) -> String {
        let refusal = self
            .wait_for(
                "a refusal",
                "const m = document.getElementById('message'); \
                 return m.classList.contains('error') && m.textContent.startsWith('403: ') \
                     ? m.textContent : null;",
                json!([]),
            )
            .await
            .as_str()
            .expect("text")
            .to_owned();
        assert!(
            self.displayed("message").await,
            "the refusal is shown on screen: {refusal}"
        );
        refusal
    }

    /// Opens the page, pastes `token` into the sign-in box, signs in, and waits until the page
    /// shows who signed in, which it returns.
    async fn sign_in(&self, token: &str) -> String {
        self.go(&format!("{PAGE_ORIGIN}/")).await;
        self.type_into("//input[@id='token']", token).await;
        self.click("//button[@id='sign-in-button']").await;
        let who = self
            .wait_for(
                "the sign-in",
                "const who = document.getElementById('who').textContent; \
                 return !document.getElementById('signed-in').hidden && who ? who : null;",
                json!([]),
            )
            .await;
        // The page empties the box, so the token is not left on screen. Only whether it is empty
        // is read back, so a failure cannot print the token.
        let emptied = self
            .script(
                "return document.getElementById('token').value === '';",
                json!([]),
            )
            .await;
        assert!(emptied == true, "the token box is emptied after signing in");
        who.as_str().expect("text").to_owned()
    }

    /// The rows of the table with the id `table`, below its heading, each as the text of its
    /// cells; a cell holding an input shows the input's value, followed by the labels of the
    /// buttons it holds.
    async fn rows(&self, table: &str) -> Vec<Vec<String>> {
        let rows = self
            .script(
                "return [...document.getElementById(arguments[0]).rows].slice(1).map((row) =>
                   [...row.cells].map((cell) => {
                     const input = cell.querySelector('input');
                     const buttons = [...cell.querySelectorAll('button')]
                       .map((b) => '[' + b.textContent + ']').join('');
                     return input ? input.value + buttons : cell.textContent;
                   }));",
                json!([table]),
            )
            .await;
        serde_json::from_value(rows).expect("rows of text")
    }

    /// Lists the user `id` in the users table and waits until the table shows them.
    async fn list_user(&self, id: &str) -> Vec<String> {
        self.choose("records-kind", "Users").await;
        self.type_into("//input[@id='records-search']", id).await;
        self.click("//button[@id='records-list']").await;
        self.wait_for(
            "the user in the table",
            "return [...document.getElementById('records-table').rows]
               .some((row) => row.cells[0].textContent === arguments[0]);",
            json!([id]),
        )
        .await;
        self.rows("records-table")
            .await
            .into_iter()
            .find(|row| row[0] == id)
            .expect("the user's row")
    }

    /// Lists the budgets of the user `id`.
    async fn list_budgets(&self, id: &str) {
        self.choose("budgets-owner", "User").await;
        self.type_into("//input[@id='budgets-owner-id']", id).await;
        self.click("//button[@id='budgets-list']").await;
    }

    /// Waits until the budgets table shows the budget of `period` with the limit `limit` (in an
    /// input for an admin, as text for a viewer).
    async fn wait_for_budget(&self, period: &str, limit: &str) {
        self.wait_for(
            &format!("the {period} budget at {limit}"),
            "return [...document.getElementById('budgets-table').rows].some((row) =>
               row.cells.length > 2 && row.cells[1].textContent === arguments[0] &&
               (row.cells[2].querySelector('input')?.value ?? row.cells[2].textContent)
                 === arguments[1]);",
            json!([period, limit]),
        )
        .await;
    }

    /// Sets the limit of the listed budget of `period` to `limit` with its Save button.
    async fn change_limit(&self, period: &str, limit: &str) {
        let row = format!("//table[@id='budgets-table']//tr[td[2][normalize-space()='{period}']]");
        self.type_into(&format!("{row}//input"), limit).await;
        self.click(&format!("{row}//button[normalize-space()='Save']"))
            .await;
        self.wait_for_message(&format!("Changed the limit to {limit}."))
            .await;
    }

    /// Checks that every network request the page made went to its own address, that the log
    /// holds the page's requests for each of `expected` (with or without a query), so an empty
    /// log cannot pass, and that nothing broke a content security policy or failed in its script.
    async fn assert_only_own_address(&self, expected: &[&str]) {
        let entries = self.post("/se/log", json!({"type": "performance"})).await;
        let mut paths = Vec::new();
        for entry in entries.as_array().expect("log entries") {
            let message: Value =
                serde_json::from_str(entry["message"].as_str().expect("a message"))
                    .expect("a JSON message");
            let event = &message["message"];
            if event["method"] != "Network.requestWillBeSent" {
                continue;
            }
            let url = event["params"]["request"]["url"].as_str().expect("a URL");
            let path = url
                .strip_prefix(PAGE_ORIGIN)
                .unwrap_or_else(|| panic!("the page made a request to another address: {url}"));
            assert!(path.starts_with('/'), "{url}");
            paths.push(path.to_owned());
        }
        for path in expected {
            assert!(
                paths
                    .iter()
                    .any(|asked| asked == path || asked.starts_with(&format!("{path}?"))),
                "the network log holds the page's request for {path}: {paths:?}"
            );
        }
        let messages = self.post("/se/log", json!({"type": "browser"})).await;
        for message in messages.as_array().expect("log entries") {
            let text = message["message"].as_str().unwrap_or_default();
            assert!(
                !text.contains("Content Security Policy") && message["source"] != "javascript",
                "the page logged: {message}"
            );
        }
    }

    pub(crate) async fn close(self) {
        self.command(reqwest::Method::DELETE, "", None).await;
    }
}

pub(crate) fn attach_browser(stack: &mut Stack, network: &str) {
    let override_text = format!(
        "services:\n\
         \x20 browser:\n\
         \x20   image: {image}\n\
         \x20   shm_size: 2gb\n\
         \x20   environment:\n\
         \x20     SE_START_VNC: \"false\"\n\
         \x20     SE_OFFLINE: \"true\"\n\
         \x20   ports:\n\
         \x20     - 127.0.0.1:0:4444\n\
         \x20   networks: [{network}]\n",
        image = BROWSER_IMAGE.trim(),
    );
    stack.override_file = Some(write_config(&stack.project, "override", &override_text));
}

/// Use a fresh browser profile for the human grant. Neither the grant
/// redirect nor the login form belongs in a performance log.
pub(crate) async fn login(
    driver: &str,
    url: &str,
    redirect: &str,
    user: &str,
    password: &str,
) -> String {
    let browser = Browser::start(driver, "keycloak", json!({})).await;
    browser.go(url).await;
    browser.type_into("//input[@id='username']", user).await;
    browser.type_into("//input[@id='password']", password).await;
    browser.click("//*[@id='kc-login']").await;
    let callback = format!("{redirect}#");
    let location = poll_until(
        Duration::from_secs(30),
        Duration::from_millis(200),
        || async {
            let url = browser.command(reqwest::Method::GET, "/url", None).await;
            url.as_str()
                .filter(|value| value.starts_with(&callback))
                .map(str::to_owned)
        },
    )
    .await;
    browser.close().await;
    location.expect("the browser reached the registered callback")
}

/// The whole stack from a clean state, with a headless browser beside it. In the browser, erin
/// (admin) pastes her access token into the page and signs in, adds an hourly and a
/// weekly budget for alice, and alice's next request through the gateway is checked against
/// both; setting the weekly, then the hourly limit to zero on the page refuses her next request
/// naming that period. erin blocks dave on the page and his next request is refused; she
/// unblocks him and it is allowed. frank (viewer) sees the lists with no controls that change
/// anything; the hidden controls, used anyway, show the API's refusal and change nothing. Every
/// request either page made went to the admin address itself, nothing broke its content security
/// policy or failed in its script, and every answer carries the strict policy.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds and starts the whole Compose stack; run with the compose CI job"]
async fn admins_and_viewers_use_the_admin_page_in_a_browser() {
    let mut stack = Stack::new("admin-page");
    attach_browser(&mut stack, "admin-edge");
    stack.build_and_pull();
    stack.compose_ok(&["up", "--wait", "--wait-timeout", "600"]);
    let gateway = stack.published("agentgateway", "3000");
    let provider = IdentityProvider::discover(&stack).await;
    let admin = stack.published("companion-1", "9200");
    let driver = stack.published("browser", "4444");

    // Every answer of the admin port, the page and the API alike, carries the strict policy;
    // here without a token (the API's answer is a 401).
    for path in ["/", "/ui/app.js", "/ui/app.css", &format!("{API}/me")] {
        let response = client()
            .get(format!("http://{admin}{path}"))
            .send()
            .await
            .expect("the admin port answers");
        assert_eq!(
            response.headers()["content-security-policy"],
            STRICT_POLICY,
            "{path}"
        );
    }

    let erin = provider.admin_token("erin").await;
    let frank = provider.admin_token("frank").await;
    let alice = provider.user_token("alice").await;
    let dave = provider.user_token("dave").await;
    let erin_id = provider.user_id(&erin);
    let frank_id = provider.user_id(&frank);
    let alice_id = provider.user_id(&alice);
    let dave_id = provider.user_id(&dave);

    // A signed-in API answer carries the same policy as the refusal above.
    let response = client()
        .get(format!("http://{admin}{API}/me"))
        .bearer_auth(&erin)
        .send()
        .await
        .expect("the admin port answers");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["content-security-policy"],
        STRICT_POLICY,
        "a signed-in {API}/me"
    );

    // alice and dave chat once, so each has a record.
    for (who, token) in [("alice", &alice), ("dave", &dave)] {
        let (status, body) = chat(&gateway, token).await;
        assert_eq!(status, StatusCode::OK, "{who}'s first chat: {body}");
    }

    // erin signs in on the page with her token.
    let page = Browser::open(&driver).await;
    assert_eq!(
        page.sign_in(&erin).await,
        format!("Signed in as {erin_id} (admin).")
    );
    assert!(
        page.displayed("new-budget").await,
        "an admin can add budgets"
    );

    // She adds an hourly and a weekly budget for alice.
    page.type_into("//input[@id='new-owner-id']", &alice_id)
        .await;
    for (period, limit) in [("hour", "5"), ("week", "100")] {
        page.choose("new-owner", "User").await;
        page.choose("new-period", period).await;
        page.type_into("//input[@id='new-limit']", limit).await;
        page.click("//button[@id='new-budget']").await;
        page.wait_for_message(&format!("Added a {period} budget for user {alice_id}."))
            .await;
        page.wait_for_budget(period, &format!("{limit}.00")).await;
    }
    let listed = page.rows("budgets-table").await;
    let mut periods: Vec<&str> = listed.iter().map(|row| row[1].as_str()).collect();
    periods.sort_unstable();
    assert_eq!(periods, ["hour", "week"], "{listed:?}");
    for row in &listed {
        assert_eq!(row[0], format!("user {alice_id}"), "{row:?}");
        assert!(row[2].ends_with("[Save]") && row[7] == "Remove", "{row:?}");
    }

    // alice's next request is checked against both: its server check records both budgets.
    let stored = api(
        &admin,
        &frank,
        "GET",
        &format!("/budgets?owner=user&owner_id={}", encoded(&alice_id)),
        None,
        StatusCode::OK,
    )
    .await;
    let mut created: Vec<i64> = stored["items"]
        .as_array()
        .expect("budgets")
        .iter()
        .map(|item| item["id"].as_i64().expect("an id"))
        .collect();
    created.sort_unstable();
    assert_eq!(created.len(), 2, "{stored}");
    let (status, body) = chat(&gateway, &alice).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "alice's chat with both budgets: {body}"
    );
    let read = stack.sql(
        "SELECT array_to_string(budget_ids, ',') FROM audit_log \
         WHERE point = 'server' ORDER BY id DESC LIMIT 1",
    );
    let read: Vec<i64> = read
        .trim()
        .split(',')
        .map(|id| id.parse().expect("a budget id"))
        .collect();
    assert!(
        created.iter().all(|id| read.contains(id)),
        "the check read both budgets {created:?}: {read:?}"
    );

    // Each budget refuses her next request once erin sets its limit to zero on the page.
    page.change_limit("week", "0").await;
    page.wait_for_budget("week", "0.00").await;
    refused_for(&gateway, &alice, "week", "the weekly limit is zero").await;
    page.change_limit("week", "100").await;
    page.wait_for_budget("week", "100.00").await;
    page.change_limit("hour", "0").await;
    page.wait_for_budget("hour", "0.00").await;
    refused_for(&gateway, &alice, "hour", "the hourly limit is zero").await;

    // She blocks dave on the page, and his next request is refused; unblocking allows it again.
    let row = page.list_user(&dave_id).await;
    assert_eq!(row[2], "", "dave is not blocked yet: {row:?}");
    let dave_row =
        format!("//table[@id='records-table']//tr[td[1][normalize-space()='{dave_id}']]");
    page.click(&format!("{dave_row}//button[normalize-space()='Block']"))
        .await;
    page.wait_for_message(&format!("Blocked {dave_id}.")).await;
    let (status, body) = chat(&gateway, &dave).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "dave is blocked: {body}");
    assert_eq!(body["error"]["type"], "blocked", "{body}");
    page.wait_for(
        "dave shown as blocked",
        "return [...document.getElementById('records-table').rows].some((row) =>
           row.cells[0].textContent === arguments[0] && row.cells[2].textContent === 'blocked');",
        json!([dave_id]),
    )
    .await;
    page.click(&format!("{dave_row}//button[normalize-space()='Unblock']"))
        .await;
    page.wait_for_message(&format!("Unblocked {dave_id}."))
        .await;
    let (status, body) = chat(&gateway, &dave).await;
    assert_eq!(status, StatusCode::OK, "dave is unblocked: {body}");

    page.assert_only_own_address(&[
        "/",
        "/ui/app.js",
        "/ui/app.css",
        "/api/v1/me",
        "/api/v1/budgets",
        "/api/v1/users",
    ])
    .await;
    page.close().await;

    // erin's changes, made on the page, are recorded under her name.
    let changes = api(&admin, &frank, "GET", "/changes", None, StatusCode::OK).await;
    let actions: Vec<(&str, &str)> = changes["items"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|change| {
            assert_eq!(change["admin"], erin_id, "{change}");
            (
                change["action"].as_str().expect("an action"),
                change["target_kind"].as_str().expect("a kind"),
            )
        })
        .collect();
    assert_eq!(
        actions,
        [
            ("user.unblock", "user"),
            ("user.block", "user"),
            ("budget.change", "budget"),
            ("budget.change", "budget"),
            ("budget.change", "budget"),
            ("budget.create", "budget"),
            ("budget.create", "budget"),
        ],
        "{changes}"
    );

    // frank (viewer) signs in on a fresh page: he sees the lists, but no control that changes
    // anything.
    let page = Browser::open(&driver).await;
    assert_eq!(
        page.sign_in(&frank).await,
        format!("Signed in as {frank_id} (viewer).")
    );
    for control in ["new-budget", "new-default", "import"] {
        assert!(
            !page.displayed(control).await,
            "the viewer sees no {control} control"
        );
    }
    let row = page.list_user(&dave_id).await;
    assert_eq!(row[3], "Budgets", "only the read-only action: {row:?}");
    page.list_budgets(&alice_id).await;
    page.wait_for_budget("hour", "0.00").await;
    page.wait_for_budget("week", "100.00").await;
    for row in page.rows("budgets-table").await {
        assert!(
            !row[2].contains('[') && row[7].is_empty(),
            "a limit shown as text, with no Save or Remove: {row:?}"
        );
    }

    // The hidden controls, used anyway, show the API's refusal and change nothing.
    page.script(
        "document.getElementById('new-owner-id').value = arguments[0];
         document.getElementById('new-limit').value = '1';
         document.getElementById('new-budget').click();",
        json!([alice_id]),
    )
    .await;
    let refusal = page.wait_for_refusal().await;
    assert!(
        refusal.len() > "403: ".len(),
        "the refusal is explained: {refusal}"
    );
    page.click("//button[@id='export']").await;
    page.wait_for(
        "the export",
        "return document.getElementById('message').textContent.startsWith('Exported ');",
        json!([]),
    )
    .await;
    page.script("document.getElementById('import').click();", json!([]))
        .await;
    page.wait_for_refusal().await;
    page.assert_only_own_address(&[
        "/",
        "/ui/app.js",
        "/ui/app.css",
        "/api/v1/me",
        "/api/v1/users",
        "/api/v1/budgets",
        "/api/v1/export",
        "/api/v1/import",
    ])
    .await;
    page.close().await;
    let after = api(&admin, &frank, "GET", "/changes", None, StatusCode::OK).await;
    assert_eq!(after, changes, "the viewer changed nothing");

    stack.compose_ok(&["down", "--volumes", "--remove-orphans"]);
    for kind in ["ps", "network", "volume"] {
        assert_eq!(stack.leftovers(kind), "", "no {kind} left");
    }
}
