//! Dashboard journeys against a fresh Keycloak Compose stack. The browser shares the
//! gateway network namespace and opens the same public address as the example.

mod catalog;

use base64ct::{Base64, Encoding};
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
const PAGE_ORIGIN: &str = "http://127.0.0.1:9200";

/// The content security policy every answer of the admin port must carry: the page may load and
/// call only its own address, and cannot be framed. Written out here, not taken from the
/// companion service, so that loosening it fails this test.
const STRICT_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
     connect-src 'self'; img-src 'self'; font-src 'self'; base-uri 'none'; form-action 'none'; \
     frame-ancestors 'none'";

/// The key under which WebDriver returns a reference to an element of the page.
const ELEMENT: &str = "element-6066-11e4-a52e-4f735466cecf";

/// One browser session: a fresh profile with nothing stored, as a person opening the page.
pub(crate) struct Browser {
    driver: String,
    session: String,
}

impl Browser {
    async fn open(driver: &str, user: &str) -> Self {
        let page = Self::start_with(
            driver,
            &["127.0.0.1", "keycloak"],
            json!({"performance":"ALL","browser":"ALL"}),
        )
        .await;
        page.post("/window/rect", json!({"width":1440,"height":1080}))
            .await;
        page.go(&format!("{PAGE_ORIGIN}/dashboard")).await;
        crate::sign_in::keycloak_sign_in(&page, user).await;
        crate::sign_in::signed_in(&page).await;
        page.post("/se/log", json!({"type":"performance"})).await;
        page.post("/se/log", json!({"type":"browser"})).await;
        page
    }

    async fn start(driver: &str, host: &str, logging: Value) -> Self {
        Self::start_with(driver, &[host], logging).await
    }

    /// Opens a session for a server with a certificate that signs itself, at `host`, which the
    /// browser's container resolves.
    pub(crate) async fn start_secure(driver: &str, host: &str) -> Self {
        Self::open_session(driver, &[host], json!({}), true).await
    }

    /// Opens a session in which Chromium resolves no host name but `hosts`.
    pub(crate) async fn start_with(driver: &str, hosts: &[&str], logging: Value) -> Self {
        Self::open_session(driver, hosts, logging, false).await
    }

    async fn open_session(
        driver: &str,
        hosts: &[&str],
        logging: Value,
        accept_insecure_certificates: bool,
    ) -> Self {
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
            "acceptInsecureCerts": accept_insecure_certificates,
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
        let heading = self
            .script(
                "return document.querySelector('main h1')?.textContent",
                json!([]),
            )
            .await;
        panic!("waited for {what}; heading {heading}");
    }

    pub(crate) async fn capture(&self, name: &str) {
        assert!(name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'));
        let root = crate::repository();
        let output = root.join("target/dashboard");
        std::fs::create_dir_all(&output).expect("screenshot directory");
        let image = self
            .command(reqwest::Method::GET, "/screenshot", None)
            .await;
        let bytes = Base64::decode_vec(image.as_str().expect("image")).expect("base64 screenshot");
        std::fs::write(output.join(format!("{name}.png")), bytes)
            .expect("save dashboard screenshot");
        self.assert_accessible(name).await;
    }

    /// The accessibility check alone, for a page that must not be pictured.
    pub(crate) async fn assert_accessible(&self, name: &str) {
        let root = crate::repository();
        // The browser test pins axe-core in its lockfile. Send that script unchanged.
        if self
            .script("return typeof axe === 'undefined'", json!([]))
            .await
            == true
        {
            let axe = std::fs::read_to_string(
                root.join("crates/behaviour-tests/dashboard/node_modules/axe-core/axe.min.js"),
            )
            .expect(
                "run npm ci --prefix crates/behaviour-tests/dashboard --ignore-scripts before the browser tests",
            );
            self.script(&axe, json!([])).await;
        }
        let violations=self.post("/execute/async",json!({"script":
            "const done=arguments[0]; axe.run(document,{runOnly:{type:'tag', values:['wcag2a','wcag2aa','wcag21a','wcag21aa','wcag22aa']}}).then(r=>done(r.violations.map(v=>[v.id,v.nodes.map(n=>n.target)])),()=>done('axe failed'));",
            "args":[]})).await;
        assert_eq!(violations, json!([]), "accessibility on {name}");
    }

    pub(crate) async fn heading(&self, heading: &str) {
        self.wait_for(
            heading,
            "return document.querySelector('main h1')?.textContent===arguments[0]",
            json!([heading]),
        )
        .await;
    }

    pub(crate) async fn screen(&self, name: &str, route: &str, heading: &str) {
        // Setting the address starts loading only once the page hears of it. Until then the page
        // shown before is still there, perhaps with the same heading.
        self.post(
            "/execute/async",
            json!({"script":
                "const [route,done]=arguments; const before=location.hash; location.hash='/'+route; \
                 if (location.hash===before) done(); \
                 else addEventListener('hashchange',()=>done(),{once:true});",
                "args":[route]}),
        )
        .await;
        self.heading(heading).await;
        self.capture(name).await;
    }

    pub(crate) async fn contains(&self, text: &str) {
        self.wait_for(
            text,
            "return document.querySelector('main').innerText.includes(arguments[0])",
            json!([text]),
        )
        .await;
    }

    /// Waits for `text` in the open dialog.
    pub(crate) async fn dialog(&self, text: &str) {
        self.wait_for(
            text,
            "return document.querySelector('dialog[open]')?.innerText.includes(arguments[0])",
            json!([text]),
        )
        .await;
    }

    pub(crate) async fn save(&self, message: &str) {
        self.click("//dialog//button[@type='submit']").await;
        self.notice(message).await;
    }

    /// Waits for `message` above the page.
    pub(crate) async fn notice(&self, message: &str) {
        self.wait_for(
            message,
            "return document.getElementById('notice').textContent===arguments[0]",
            json!([message]),
        )
        .await;
    }

    async fn wait_for_budget(&self, period: &str, limit: &str) {
        self.wait_for("budget and limit",
           "return [...document.querySelectorAll('tbody tr')].some(r=>r.cells[1]?.textContent===arguments[0] && r.cells[2]?.textContent===arguments[1])",
            json!([period,format!("${limit}")])).await;
    }

    async fn change_limit(&self, period: &str, limit: &str) {
        self.click(&format!(
            "//tr[td[1][normalize-space()='{period}']]//button[normalize-space()='Edit']"
        ))
        .await;
        self.type_into("//dialog//input[@name='limit']", limit)
            .await;
        self.save("Budget updated.").await;
    }

    /// Traverse actual focus stops and activate the link without a pointer.
    async fn keyboard_to(&self, route: &str) {
        for _ in 0..45 {
            let target = self
                .script(
                    "return document.activeElement.getAttribute('href')===('#/'+arguments[0])",
                    json!([route]),
                )
                .await
                == true;
            let key = if target { "\u{e007}" } else { "\u{e004}" };
            self.post("/actions",json!({"actions":[{"type":"key","id":"keyboard","actions":[{"type":"keyDown","value":key},{"type":"keyUp","value":key}]}]})).await;
            if target {
                return;
            }
        }
        panic!("could not reach {route} by keyboard");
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
            // Chromium paints the built-in date picker with an inline SVG. A data URL
            // has no destination server. Keep checking every network request.
            if url.starts_with("data:image/svg+xml") {
                continue;
            }
            let path = url.strip_prefix(PAGE_ORIGIN).unwrap_or_else(|| {
                panic!(
                    "unexpected browser origin {}",
                    reqwest::Url::parse(url).expect("valid URL").scheme()
                )
            });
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

/// Use the public dashboard to change budgets and access and verify the next real gateway
/// decision. Read the same deployment as a viewer, lead, developer and finance viewer.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds and starts the whole Compose stack; run with the compose CI job"]
async fn admins_and_viewers_use_the_admin_page_in_a_browser() {
    let mut stack = Stack::new("admin-page");
    if crate::provider::use_navikt() {
        return;
    }
    let settings = crate::write_file(
        &stack.project,
        "companion.toml",
        &crate::provider::companion_config(),
    );
    crate::sign_in::attach_dashboard(&mut stack, &settings);
    stack.build_and_pull();
    stack.up();
    let gateway = stack.published("agentgateway", "3000");
    let provider = IdentityProvider::discover(&stack).await;
    let admin = stack.published("companion-1", "9200");
    let driver = stack.published("agentgateway", "4444");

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

    // The overview uses completed spending roll-ups. Wait until both real requests are visible.
    poll_until(
        Duration::from_secs(30),
        Duration::from_millis(250),
        || async {
            let summary = api(
                &admin,
                &erin,
                "GET",
                "/spending?period=month",
                None,
                StatusCode::OK,
            )
            .await;
            (summary["totals"]["requests"] == 2).then_some(())
        },
    )
    .await
    .expect("the gateway requests reached the monthly report");
    let page = Browser::open(&driver, "erin").await;
    page.screen("overview", "overview", "Overview").await;
    page.contains("Spending by team").await;
    page.contains("general-chat").await;
    page.contains("ml-platform").await;
    page.contains("Spending by model").await;
    page.keyboard_to("spending").await;
    page.heading("Spending").await;
    page.capture("spending").await;
    page.click("//tr[td[1][normalize-space()='ml-platform']]//a")
        .await;
    page.heading("Charged requests").await;
    page.contains(&alice_id).await;
    page.capture("charged-requests").await;
    page.keyboard_to("budgets").await;
    page.heading("Budgets").await;
    for (period, limit) in [("hour", "5"), ("week", "100")] {
        page.click("//button[@id='new-budget']").await;
        page.type_into("//dialog//input[@name='id']", &alice_id)
            .await;
        page.click(&format!("//dialog//option[@value='{period}']"))
            .await;
        page.type_into("//dialog//input[@name='limit']", limit)
            .await;
        page.save("Created budget.").await;
        page.wait_for_budget(period, &format!("{limit}.00")).await;
    }
    page.capture("budgets").await;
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
    page.screen("people", "people", "People and teams").await;
    page.click(&format!("//main//a[normalize-space()='{dave_id}']"))
        .await;
    page.heading(&dave_id).await;
    page.click("//button[@id='block']").await;
    page.save(&format!("Blocked {dave_id}.")).await;
    let (status, body) = chat(&gateway, &dave).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "dave is blocked: {body}");
    assert_eq!(body["error"]["type"], "blocked", "{body}");
    page.contains("Unblock").await;
    page.click("//button[@id='block']").await;
    page.save(&format!("Unblocked {dave_id}.")).await;
    let (status, body) = chat(&gateway, &dave).await;
    assert_eq!(status, StatusCode::OK, "dave is unblocked: {body}");

    page.assert_only_own_address(&["/api/v1/me", "/api/v1/budgets", "/api/v1/users"])
        .await;
    page.close().await;

    // erin's changes, made on the page, are recorded under her name.
    let changes = api(&admin, &frank, "GET", "/changes", None, StatusCode::OK).await;
    let changes = super::by_people(&changes);
    let actions: Vec<(&str, &str)> = changes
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
        "{changes:?}"
    );

    // frank (viewer) signs in on a fresh page: he sees the lists, but no control that changes
    // anything.
    let page = Browser::open(&driver, "frank").await;
    page.screen("viewer-budgets", "budgets", "Budgets").await;
    page.wait_for_budget("hour", "0.00").await;
    page.wait_for_budget("week", "100.00").await;
    assert_eq!(
        page.script(
            "return document.getElementById('who').textContent",
            json!([])
        )
        .await,
        format!("Signed in as {frank_id} (viewer).")
    );
    assert_eq!(
        page.script(
            "return document.querySelectorAll('main button').length",
            json!([])
        )
        .await,
        0
    );
    page.screen("viewer-people", "people", "People and teams")
        .await;
    page.click(&format!("//main//a[normalize-space()='{dave_id}']"))
        .await;
    page.heading(&dave_id).await;
    assert_eq!(
        page.script("return !!document.getElementById('block')", json!([]))
            .await,
        false
    );
    let refusals=page.post("/execute/async",json!({"script":"const done=arguments[0]; Promise.all(['/budgets','/import'].map(path=>dashboard.api(path,{method:'POST',body:{}}).then(()=>false,e=>e.message.includes('roles')))).then(done);","args":[]})).await;
    assert_eq!(refusals, json!([true, true]));
    page.assert_only_own_address(&["/api/v1/users", "/api/v1/budgets", "/api/v1/import"])
        .await;
    page.close().await;
    let after = api(&admin, &frank, "GET", "/changes", None, StatusCode::OK).await;
    assert_eq!(
        super::by_people(&after),
        changes,
        "the viewer changed nothing"
    );

    for (user, role) in [
        ("bob", "team_lead"),
        ("carol", "finance_viewer"),
        ("alice", "developer"),
    ] {
        let id = provider.user_id(&provider.user_token(user).await);
        let mut mapping = json!({"issuer":provider.issuer(),"claim":"sub","value":id.split_once('#').expect("subject").1,"role":role});
        if role == "team_lead" {
            mapping["team_claim"] = json!("team")
        }
        api(
            &admin,
            &erin,
            "POST",
            "/role-mappings",
            Some(mapping),
            StatusCode::CREATED,
        )
        .await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let page = Browser::open(&driver, "bob").await;
    page.screen("lead-overview", "overview", "Overview").await;
    page.contains("Spending by member").await;
    page.contains(&alice_id).await;
    page.contains("Spending by model").await;
    page.screen("lead-budgets", "budgets", "Budgets").await;
    page.contains("Near or at a limit").await;
    page.contains("ml-platform").await;
    page.click(&format!("//main//a[normalize-space()='{alice_id}']"))
        .await;
    page.heading(&alice_id).await;
    page.contains("Refused").await;
    page.contains("used up").await;
    page.capture("member-refusal").await;
    crate::operations_ui::team_refusal(&page, &alice_id).await;
    page.script("location.hash='/people/team/support'", json!([]))
        .await;
    page.heading("Unable to open this page").await;
    page.contains("roles").await;
    page.close().await;
    let page = Browser::open(&driver, "erin").await;
    catalog::check(&page, &stack, &provider).await;
    page.assert_only_own_address(&[
        "/api/v1/models",
        "/api/v1/price-proposals",
        "/api/v1/prices",
    ])
    .await;
    page.close().await;

    let page = Browser::open(&driver, "carol").await;
    for by in ["team", "organization", "model"] {
        page.screen(
            &format!("finance-{by}"),
            &format!("spending?by={by}"),
            "Spending",
        )
        .await;
        page.contains(&format!("Spending by {by}")).await;
        assert_eq!(
            page.script(
                "return document.querySelectorAll('main button:not(#report button)').length",
                json!([])
            )
            .await,
            0
        );
        // The fixture names contain no commas. Compare each price on screen
        // against the matching downloaded record, including sub-cent amounts.
        let matches = page
            .post(
                "/execute/async",
                json!({"script":r#"
            const [by,done]=arguments;
            const rows=[...document.querySelectorAll('tbody tr')];
            fetch(document.querySelector('a[download]').href).then(r=>r.text()).then(s=>{
              const [header,...lines]=s.trim().split(/\r?\n/);
              done(header.includes(by) && lines.length>0 && lines.length===rows.length &&
                lines.every((line,i)=>{
                  const [,name,cost]=line.split(',');
                  return rows[i].cells[1].textContent===name &&
                    Number(rows[i].cells[3].textContent.slice(1))===Number(cost);
                }));
            });"#,"args":[by]}),
            )
            .await;
        assert_eq!(matches, true, "the finance CSV matches {by} spending");
    }
    catalog::finance(&page).await;
    page.close().await;
    let page = Browser::open(&driver, "alice").await;
    page.screen("my-usage", "usage", "My usage").await;
    for text in [
        "general-chat",
        "per million tokens",
        "ml-platform",
        "Resets",
        "Refused",
        "hour",
    ] {
        page.contains(text).await;
    }
    page.close().await;

    let page = Browser::open(&driver, "erin").await;
    crate::operations_ui::operations(&page, &stack, &erin_id).await;
    page.close().await;

    stack.compose_ok(&["down", "--volumes", "--remove-orphans"]);
    for kind in ["ps", "network", "volume"] {
        assert_eq!(stack.leftovers(kind), "", "no {kind} left");
    }
}
