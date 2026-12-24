//! Administering with an API key, with two companion instances sharing one Postgres: the command
//! that makes the first admin key, signing in to the dashboard with a key, the sessions that end
//! with the key's access, and what a key may do on the admin API and the MCP interface. Unless a
//! test says otherwise, no identity provider is configured.

use std::time::{Duration, Instant};

use companion::config::Config;
use companion::keys::KEY_PREFIX;
use reqwest::header::{CONTENT_TYPE, COOKIE, LOCATION, ORIGIN, SET_COOKIE, WWW_AUTHENTICATE};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::foundations::{Instance, Pair};
use crate::keys::{AGENT_ROLE, agent_with};
use crate::mcp_client::McpClient;
use crate::support::{Database, config_with};
use crate::upgrade::Captured;

/// The admin interface's public address.
const PUBLIC: &str = "https://admin.example";

const SESSION_COOKIE: &str = "__Host-agwp_session";

/// An admin interface with no identity provider.
const KEYS_ONLY: &str = r#"
    [admin]
    resource = "https://admin.example"
    listen = "127.0.0.1:0"
"#;

fn settings(database: &Database) -> Config {
    config_with(&database.url, KEYS_ONLY)
}

/// Runs what `companion --create-admin-key` runs; returns the key's id and secret.
async fn command(database: &Database, name: Option<&str>) -> (String, String) {
    companion::admin::keys::create_admin_key(&settings(database), name.map(str::to_owned))
        .await
        .expect("a key is created")
}

/// Two instances without an identity provider, and an admin key the command made.
struct Deployment {
    database: Database,
    instances: [Instance; 2],
    http: reqwest::Client,
    admin_id: String,
    admin: String,
}

/// A browser's session: its cookie and the page's CSRF token.
#[derive(Debug)]
struct Session {
    cookie: String,
    csrf: String,
}

/// How a request signs in.
#[derive(Clone, Copy, Debug)]
enum With<'a> {
    /// The key as the bearer token.
    Bearer(&'a str),
    /// The key in `x-api-key`.
    Header(&'a str),
    /// A browser session.
    Cookie(&'a Session),
}

impl Deployment {
    async fn start() -> Self {
        let database = Database::migrated().await;
        let first = Instance::start(settings(&database), &[]).await;
        let second = Instance::start(settings(&database), &[]).await;
        let (admin_id, admin) = command(&database, Some("first")).await;
        Self {
            database,
            instances: [first, second],
            http: browser(),
            admin_id,
            admin,
        }
    }

    fn url(&self, at: usize, path: &str) -> String {
        format!("{}{path}", self.instances[at].admin())
    }

    /// Sends a request to the admin API at instance `at`. A session's changes carry what a page
    /// of the admin interface sends.
    async fn send(
        &self,
        at: usize,
        with: With<'_>,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let method = Method::from_bytes(method.as_bytes()).expect("a method");
        let url = self.url(at, &format!("{}{path}", companion::admin::API));
        let mut request = self.http.request(method, url);
        request = match with {
            With::Bearer(secret) => request.bearer_auth(secret),
            With::Header(secret) => request.header("x-api-key", secret),
            With::Cookie(session) => request
                .header(COOKIE, format!("{SESSION_COOKIE}={}", session.cookie))
                .header(ORIGIN, PUBLIC)
                .header("x-csrf-token", &session.csrf),
        };
        if let Some(body) = body {
            request = request.json(&body);
        }
        answer(request.send().await.expect("the admin API answers")).await
    }

    /// A change by the admin key that must succeed.
    async fn admin_does(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, answer) = self
            .send(0, With::Bearer(&self.admin), method, path, Some(body))
            .await;
        assert!(status.is_success(), "{method} {path}: {status} {answer}");
        answer
    }

    /// Creates a key and returns its secret.
    async fn key(&self, body: Value) -> String {
        let created = self.admin_does("POST", "/keys", body).await;
        created["secret"].as_str().expect("a secret").to_owned()
    }

    /// The version of the key `name`, for a change to it.
    async fn version(&self, name: &str) -> i64 {
        let (status, key) = self
            .send(
                0,
                With::Bearer(&self.admin),
                "GET",
                &format!("/keys/{name}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{key}");
        key["version"].as_i64().expect("a version")
    }

    async fn change_key(&self, name: &str, mut change: Value) -> Value {
        change["version"] = self.version(name).await.into();
        self.admin_does("PATCH", &format!("/keys/{name}"), change)
            .await
    }

    /// Blocks or unblocks the user or team at `path`, such as `/users/key%3Aci`.
    async fn set_blocked(&self, path: &str, blocked: bool) {
        let (status, record) = self
            .send(0, With::Bearer(&self.admin), "GET", path, None)
            .await;
        assert_eq!(status, StatusCode::OK, "{record}");
        let action = if blocked { "block" } else { "unblock" };
        self.admin_does(
            "POST",
            &format!("{path}/{action}"),
            json!({"version": record["version"]}),
        )
        .await;
    }

    /// Posts `secret` in the sign-in page's form to instance `at`, from `origin`, by a browser
    /// that holds the session cookie `held`.
    async fn post_key(
        &self,
        at: usize,
        secret: &str,
        origin: Option<&str>,
        held: Option<&str>,
    ) -> reqwest::Response {
        let mut request = self
            .http
            .post(self.url(at, "/auth/key"))
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(format!("key={secret}"));
        if let Some(origin) = origin {
            request = request.header(ORIGIN, origin);
        }
        if let Some(held) = held {
            request = request.header(COOKIE, format!("{SESSION_COOKIE}={held}"));
        }
        request.send().await.expect("sign-in answers")
    }

    /// A page of the admin interface at instance `at`, as a browser with `cookie` sees it.
    async fn page(&self, at: usize, path: &str, cookie: Option<&str>) -> (StatusCode, String) {
        let mut request = self.http.get(self.url(at, path));
        if let Some(cookie) = cookie {
            request = request.header(COOKIE, format!("{SESSION_COOKIE}={cookie}"));
        }
        let response = request.send().await.expect("the page answers");
        (response.status(), response.text().await.expect("text"))
    }

    /// Signs in at instance `at` with `secret`, as the sign-in page does.
    async fn sign_in(&self, at: usize, secret: &str) -> Session {
        let response = self.post_key(at, secret, Some(PUBLIC), None).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[LOCATION], "/dashboard");
        let cookie = session_cookie(&response);
        let (status, page) = self.page(at, "/dashboard", Some(&cookie)).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let csrf = page
            .split_once("name=\"csrf\" value=\"")
            .and_then(|(_, rest)| rest.split_once('"'))
            .expect("the page holds the CSRF token")
            .0
            .to_owned();
        assert_eq!(csrf.len(), 64);
        Session { cookie, csrf }
    }

    /// Asserts that `session` is over at both instances.
    async fn assert_ended(&self, session: &Session, why: &str) {
        for at in [0, 1] {
            let (status, answer) = self
                .send(at, With::Cookie(session), "GET", "/me", None)
                .await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "{why}, instance {at}: {answer}"
            );
        }
    }

    /// Who `session` is at each instance, which must be the same.
    async fn me(&self, session: &Session) -> Value {
        let mut answers = Vec::new();
        for at in [0, 1] {
            let (status, me) = self
                .send(at, With::Cookie(session), "GET", "/me", None)
                .await;
            assert_eq!(status, StatusCode::OK, "instance {at}: {me}");
            answers.push(me);
        }
        assert_eq!(answers[0], answers[1]);
        answers.remove(0)
    }

    /// A time `seconds` from now by the database's clock.
    async fn in_seconds(&self, seconds: i32) -> String {
        self.text(&format!(
            "SELECT to_char((now() + make_interval(secs => {seconds})) AT TIME ZONE 'UTC',
                            'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')"
        ))
        .await
    }

    /// Waits until the database's clock has passed `time`.
    async fn pass(&self, time: &str) {
        let since = Instant::now();
        let passed = format!("SELECT (now() > '{time}'::timestamptz)::text");
        while self.text(&passed).await != "true" {
            assert!(since.elapsed() < Duration::from_secs(20), "{time} passes");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Waits until a statement that names `table` waits for a lock.
    async fn wait_for_a_lock(&self, table: &str) {
        let since = Instant::now();
        let waiting = format!(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock'
               AND query LIKE '%{table}%'"
        );
        while self.count(&waiting).await == 0 {
            assert!(
                since.elapsed() < Duration::from_secs(20),
                "a statement waits for {table}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn text(&self, sql: &str) -> String {
        let client = self.database.pool.get().await.expect("connection");
        client.query_one(sql, &[]).await.expect("a row").get(0)
    }

    async fn count(&self, sql: &str) -> i64 {
        count(&self.database, sql).await
    }
}

/// A client that keeps no cookies and follows no redirect, so a test sees every answer. It says
/// what a browser says over https, so a page asks it for a key.
fn browser() -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "sec-fetch-site",
        reqwest::header::HeaderValue::from_static("none"),
    );
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .build()
        .expect("a client")
}

async fn answer(response: reqwest::Response) -> (StatusCode, Value) {
    let status = response.status();
    let text = response.text().await.expect("body");
    let body = if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).expect("a JSON body")
    };
    (status, body)
}

async fn count(database: &Database, sql: &str) -> i64 {
    let client = database.pool.get().await.expect("connection");
    client.query_one(sql, &[]).await.expect("count").get(0)
}

/// The value of the session cookie the answer sets, which must be set as sessions are.
fn session_cookie(response: &reqwest::Response) -> String {
    let set = response.headers()[SET_COOKIE].to_str().expect("a cookie");
    let (value, attributes) = set
        .strip_prefix(&format!("{SESSION_COOKIE}="))
        .and_then(|rest| rest.split_once("; "))
        .expect("the session cookie");
    assert_eq!(
        attributes,
        "HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=43200"
    );
    assert_eq!(value.len(), 64);
    value.to_owned()
}

/// Every row of every table, as text.
async fn whole_database(database: &Database) -> String {
    let client = database.pool.get().await.expect("connection");
    let tables = client
        .query(
            "SELECT tablename::text FROM pg_tables WHERE schemaname = 'public'",
            &[],
        )
        .await
        .expect("tables");
    let mut text = String::new();
    for table in tables {
        let table: String = table.get(0);
        let rows = client
            .query(&format!("SELECT t::text FROM \"{table}\" t"), &[])
            .await
            .expect("rows");
        for row in rows {
            text.push_str(row.get::<_, &str>(0));
            text.push('\n');
        }
    }
    text
}

/// Neither the secret nor its random part is in `text`.
fn assert_absent(text: &str, secret: &str, place: &str) {
    let random = &secret[KEY_PREFIX.len()..];
    assert!(!text.contains(random), "the secret is in {place}");
}

/// The command makes a new admin key each time it runs, on a database no instance has started on
/// and beside running ones. Each is recorded in the change history, and the database holds no
/// secret.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_makes_an_admin_key_each_time_with_or_without_the_service() {
    let database = Database::empty().await;
    let (first_id, first) = command(&database, None).await;
    let (second_id, second) = command(&database, None).await;
    assert_ne!(first_id, second_id);
    assert_ne!(first, second);
    for (id, secret) in [(&first_id, &first), (&second_id, &second)] {
        assert!(id.starts_with("key:admin-"), "{id}");
        let found = companion::keys::find(&database.pool, secret)
            .await
            .expect("looked up")
            .expect("the key");
        assert_eq!(&found.id, id);
        assert!(found.usable());
        assert_eq!(
            found.dashboard_role,
            Some(companion::config::AdminRole::Admin)
        );
        assert!(!found.model_access && !found.tool_access);
        assert_eq!(found.team, None);
    }
    // A name of one's own, once.
    let (named, _) = command(&database, Some("ops")).await;
    assert_eq!(named, "key:ops");
    let taken =
        companion::admin::keys::create_admin_key(&settings(&database), Some("ops".to_owned()))
            .await;
    assert!(taken.is_err(), "a name is used once");

    assert_eq!(
        count(
            &database,
            "SELECT count(*) FROM admin_changes
             WHERE action = 'key.create' AND admin = 'command-line' AND interface = 'settings'"
        )
        .await,
        3
    );
    let stored = whole_database(&database).await;
    for secret in [&first, &second] {
        assert_absent(&stored, secret, "the database");
    }

    let instance = Instance::start(settings(&database), &[]).await;
    let (beside_id, beside) = command(&database, None).await;
    for (id, secret) in [(&first_id, &first), (&beside_id, &beside)] {
        let response = browser()
            .get(format!("{}/api/v1/me", instance.admin()))
            .bearer_auth(secret)
            .send()
            .await
            .expect("answers");
        let (status, me) = answer(response).await;
        assert_eq!(status, StatusCode::OK, "{me}");
        assert_eq!(&me["admin"], id);
        assert_eq!(me["roles"], json!(["admin"]));
    }
}

/// A key pasted into the sign-in page starts an ordinary session: the browser gets the session
/// cookie and nothing else of the key, which reaches neither the database, the log, nor a page.
#[tokio::test(flavor = "current_thread")]
async fn a_key_signs_in_and_only_the_session_cookie_stays() {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    // With a single subscriber in the process, `tracing` lets whichever thread reaches a line
    // first decide whether it is ever logged, so another test's thread could switch one off. A
    // second one makes it ask every subscriber.
    let _asked_too = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _logging = tracing::subscriber::set_default(subscriber);
    let deployment = Deployment::start().await;
    let key = deployment.admin.clone();

    // Without a session the dashboard is the sign-in page: there is no provider to go to.
    for path in ["/dashboard", "/auth/sign-in", "/auth/signed-out"] {
        let (status, page) = deployment.page(0, path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {page}");
        assert!(page.contains("action=\"/auth/key\""), "{path}: {page}");
        assert!(page.contains("type=\"password\""), "{path}: {page}");
        assert!(!page.contains("/auth/login"), "{path}: {page}");
    }
    let (status, _) = deployment.page(0, "/auth/login", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = deployment
        .page(0, "/.well-known/oauth-protected-resource", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A form from another site, or one that does not say where it is from, starts no session.
    for origin in [None, Some("https://elsewhere.example"), Some("null")] {
        let response = deployment.post_key(0, &key, origin, None).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{origin:?}");
        assert!(response.headers().get(SET_COOKIE).is_none(), "{origin:?}");
        assert_absent(
            &response.text().await.expect("text"),
            &key,
            "the refusal of another site",
        );
    }
    assert_eq!(deployment.count("SELECT count(*) FROM sessions").await, 0);

    // Programs' requests with the key, logged in full like the rest.
    for with in [With::Bearer(&key), With::Header(&key)] {
        let (status, me) = deployment.send(0, with, "GET", "/me", None).await;
        assert_eq!(status, StatusCode::OK, "{me}");
        assert_absent(&me.to_string(), &key, "the answer");
    }

    let session = deployment.sign_in(0, &key).await;
    assert_absent(&session.cookie, &key, "the cookie");
    let me = deployment.me(&session).await;
    assert_eq!(me["admin"], deployment.admin_id.as_str());
    assert_eq!(me["roles"], json!(["admin"]));
    let (_, page) = deployment
        .page(1, "/dashboard", Some(&session.cookie))
        .await;
    assert_absent(&page, &key, "the dashboard page");
    assert_eq!(
        deployment
            .count("SELECT count(*) FROM sessions WHERE key_id = 'key:first'")
            .await,
        1
    );

    // A change in the dashboard is checked like any session's and recorded under the key's id.
    let (status, refused) = deployment
        .send(
            0,
            With::Cookie(&Session {
                cookie: session.cookie.clone(),
                csrf: "0".repeat(64),
            }),
            "POST",
            "/teams",
            Some(json!({"id": "red"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    let (status, made) = deployment
        .send(
            1,
            With::Cookie(&session),
            "POST",
            "/teams",
            Some(json!({"id": "blue"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(
        deployment
            .count(
                "SELECT count(*) FROM admin_changes WHERE target_id = 'blue'
                 AND admin = 'key:first' AND actor_kind = 'person' AND interface = 'dashboard'"
            )
            .await,
        1
    );

    // Signing in starts a new session and ends the one the browser held; a cookie planted
    // before signing in never becomes a session.
    let planted = "ab".repeat(32);
    let response = deployment
        .post_key(1, &key, Some(PUBLIC), Some(&planted))
        .await;
    assert_ne!(session_cookie(&response), planted);
    let response = deployment
        .post_key(1, &key, Some(PUBLIC), Some(&session.cookie))
        .await;
    let replaced = session_cookie(&response);
    assert_ne!(replaced, session.cookie);
    deployment.assert_ended(&session, "signed in again").await;

    // Signing out ends the session at both instances, without going to any provider.
    let session = deployment.sign_in(0, &key).await;
    let response = deployment
        .http
        .post(deployment.url(1, "/auth/logout"))
        .header(ORIGIN, PUBLIC)
        .header(COOKIE, format!("{SESSION_COOKIE}={}", session.cookie))
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(format!("csrf={}", session.csrf))
        .send()
        .await
        .expect("sign-out answers");
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[LOCATION], "/auth/signed-out");
    assert!(
        response.headers()[SET_COOKIE]
            .to_str()
            .expect("a cookie")
            .contains("Max-Age=0")
    );
    deployment.assert_ended(&session, "signed out").await;

    assert_absent(
        &whole_database(&deployment.database).await,
        &key,
        "the database",
    );
    let logged = captured.text();
    assert!(
        logged.contains("signed in with a key"),
        "the logs were captured:\n{logged}"
    );
    assert_absent(&logged, &key, "the logs");
}

/// Every key that may not sign in gets one answer, which says nothing of the key.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_that_may_not_sign_in_answers_as_an_unknown_one() {
    let deployment = Deployment::start().await;
    let without_role = deployment.key(json!({"name": "models-only"})).await;
    let limited = deployment
        .key(json!({"name": "limited", "permission_sets": ["read"]}))
        .await;
    let revoked = deployment
        .key(json!({"name": "revoked", "dashboard_role": "admin"}))
        .await;
    deployment
        .admin_does("POST", "/keys/revoked/revoke", json!({"version": 1}))
        .await;
    let blocked = deployment
        .key(json!({"name": "blocked", "dashboard_role": "admin"}))
        .await;
    deployment.set_blocked("/users/key%3Ablocked", true).await;
    let soon = deployment.in_seconds(2).await;
    let expired = deployment
        .key(json!({"name": "expired", "dashboard_role": "admin", "expires_at": soon}))
        .await;
    deployment.pass(&soon).await;
    let unknown = format!("{KEY_PREFIX}{}", "0".repeat(64));

    let mut answers = Vec::new();
    for (name, secret) in [
        ("unknown", unknown.as_str()),
        ("no dashboard role", &without_role),
        ("permission sets only", &limited),
        ("revoked", &revoked),
        ("blocked", &blocked),
        ("expired", &expired),
        ("not a key", "hunter2"),
        ("nothing", ""),
    ] {
        let response = deployment.post_key(0, secret, Some(PUBLIC), None).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{name}");
        assert!(response.headers().get(SET_COOKIE).is_none(), "{name}");
        answers.push((name, response.text().await.expect("text")));
    }
    for (name, answer) in &answers {
        assert_eq!(answer, &answers[0].1, "{name}");
    }
    assert_eq!(deployment.count("SELECT count(*) FROM sessions").await, 0);
}

/// A key's sessions end at both instances as soon as the key loses the access they were started
/// with, and do not come back when the key gets it again. A change that takes no access keeps
/// them, and they follow the key as it is now.
#[tokio::test(flavor = "multi_thread")]
async fn a_keys_sessions_end_with_its_access() {
    let deployment = Deployment::start().await;
    let admin_key = |name: &str| json!({"name": name, "dashboard_role": "admin"});

    // Revoked.
    let secret = deployment.key(admin_key("revoked")).await;
    let session = deployment.sign_in(0, &secret).await;
    deployment.me(&session).await;
    let version = deployment.version("revoked").await;
    deployment
        .admin_does("POST", "/keys/revoked/revoke", json!({"version": version}))
        .await;
    deployment.assert_ended(&session, "revoked").await;

    // Blocked, and unblocked again before any request.
    let secret = deployment.key(admin_key("blocked")).await;
    let session = deployment.sign_in(0, &secret).await;
    deployment.set_blocked("/users/key%3Ablocked", true).await;
    deployment.assert_ended(&session, "blocked").await;
    let session = {
        deployment.set_blocked("/users/key%3Ablocked", false).await;
        deployment.sign_in(1, &secret).await
    };
    deployment.set_blocked("/users/key%3Ablocked", true).await;
    deployment.set_blocked("/users/key%3Ablocked", false).await;
    deployment
        .assert_ended(&session, "blocked and unblocked")
        .await;

    // Its dashboard role changed, and changed back before any request.
    let secret = deployment.key(admin_key("moved")).await;
    let session = deployment.sign_in(0, &secret).await;
    deployment
        .change_key("moved", json!({"dashboard_role": "viewer"}))
        .await;
    deployment
        .change_key("moved", json!({"dashboard_role": "admin"}))
        .await;
    deployment.assert_ended(&session, "role changed").await;

    // Its dashboard role removed, or replaced by limited permissions.
    for (name, change) in [
        ("removed", json!({"dashboard_role": null})),
        (
            "limited",
            json!({"dashboard_role": null, "permission_sets": ["read"]}),
        ),
    ] {
        let secret = deployment.key(admin_key(name)).await;
        let session = deployment.sign_in(0, &secret).await;
        deployment.change_key(name, change).await;
        deployment.assert_ended(&session, name).await;
    }

    // Expired.
    let secret = deployment.key(admin_key("expiring")).await;
    let session = deployment.sign_in(0, &secret).await;
    let soon = deployment.in_seconds(3).await;
    deployment
        .change_key("expiring", json!({"expires_at": soon}))
        .await;
    deployment.me(&session).await;
    deployment.pass(&soon).await;
    deployment.assert_ended(&session, "expired").await;

    // Expired, then given a later expiry before any request.
    let secret = deployment.key(admin_key("revived")).await;
    let session = deployment.sign_in(0, &secret).await;
    let soon = deployment.in_seconds(2).await;
    deployment
        .change_key("revived", json!({"expires_at": soon}))
        .await;
    deployment.pass(&soon).await;
    deployment
        .change_key("revived", json!({"expires_at": null}))
        .await;
    deployment
        .assert_ended(&session, "expired and then extended")
        .await;
    deployment.sign_in(0, &secret).await;

    // The secret replaced: the old secret's sessions end when it stops, at once or later.
    for (name, seconds) in [("swapped-now", None), ("swapped-later", Some(3))] {
        let secret = deployment.key(admin_key(name)).await;
        let session = deployment.sign_in(0, &secret).await;
        let mut body = json!({"version": deployment.version(name).await});
        let ends = match seconds {
            Some(seconds) => Some(deployment.in_seconds(seconds).await),
            None => None,
        };
        if let Some(ends) = &ends {
            body["old_secret_ends_at"] = json!(ends);
        }
        let replaced = deployment
            .admin_does("POST", &format!("/keys/{name}/secret"), body)
            .await;
        let new = replaced["secret"].as_str().expect("a new secret");
        let fresh = deployment.sign_in(1, new).await;
        if let Some(ends) = &ends {
            deployment.me(&session).await;
            deployment.pass(ends).await;
        }
        deployment.assert_ended(&session, name).await;
        deployment.me(&fresh).await;
    }

    // Changes that take no access keep the session, which holds what the key holds now.
    let secret = deployment
        .key(json!({"name": "lead", "dashboard_role": "team_lead", "team": "blue"}))
        .await;
    let session = deployment.sign_in(0, &secret).await;
    assert_eq!(deployment.me(&session).await["teams"], json!(["blue"]));
    deployment
        .change_key(
            "lead",
            json!({"team": "red", "expires_at": "2100-01-01T00:00:00Z", "model_access": false}),
        )
        .await;
    assert_eq!(deployment.me(&session).await["teams"], json!(["red"]));
}

/// A request whose session is read just before a change ends it does not take what the key holds
/// after that change.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_ended_while_it_is_being_read_gets_nothing_new() {
    let deployment = Deployment::start().await;
    let secret = deployment
        .key(json!({"name": "rising", "dashboard_role": "viewer"}))
        .await;
    let session = deployment.sign_in(0, &secret).await;

    // Holds the lookup of the key, which comes after the session is read, while a change that
    // ends the session and widens the key is committed.
    let mut change = deployment.database.pool.get().await.expect("connection");
    let change = change.transaction().await.expect("transaction");
    change
        .batch_execute("LOCK TABLE key_secrets IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("locked");
    let (answered, ()) = tokio::join!(
        deployment.send(0, With::Cookie(&session), "GET", "/me", None),
        async {
            deployment.wait_for_a_lock("key_secrets").await;
            change
                .batch_execute(
                    "DELETE FROM sessions WHERE key_id = 'key:rising';
                     UPDATE users SET dashboard_role = 'admin' WHERE id = 'key:rising'",
                )
                .await
                .expect("changed");
            change.commit().await.expect("committed");
        }
    );
    assert_eq!(answered.0, StatusCode::UNAUTHORIZED, "{}", answered.1);
}

/// A session that ends while its key is being looked up gets nothing from the lookup.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_ends_while_it_is_being_read_gets_nothing() {
    let deployment = Deployment::start().await;
    let secret = deployment
        .key(json!({"name": "ending", "dashboard_role": "viewer"}))
        .await;
    let session = deployment.sign_in(0, &secret).await;

    // Holds the lookup of the key, which comes after the session is read, until the session is
    // over.
    let mut held = deployment.database.pool.get().await.expect("connection");
    let held = held.transaction().await.expect("transaction");
    held.batch_execute("LOCK TABLE key_secrets IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("locked");
    let (answered, ()) = tokio::join!(
        deployment.send(0, With::Cookie(&session), "GET", "/me", None),
        async {
            deployment.wait_for_a_lock("key_secrets").await;
            held.batch_execute(
                "UPDATE sessions SET idle_expires_at = now(), expires_at = now()
                 WHERE key_id = 'key:ending'",
            )
            .await
            .expect("ended");
            held.commit().await.expect("committed");
        }
    );
    assert_eq!(answered.0, StatusCode::UNAUTHORIZED, "{}", answered.1);
}

/// A key with another dashboard role than at sign-in has ended its sessions, also when whoever
/// changed the role left them in place.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_ends_when_its_key_has_another_role_however_that_happened() {
    let deployment = Deployment::start().await;
    let secret = deployment
        .key(json!({"name": "promoted", "dashboard_role": "viewer"}))
        .await;
    let session = deployment.sign_in(0, &secret).await;
    deployment.me(&session).await;

    let client = deployment.database.pool.get().await.expect("connection");
    client
        .execute(
            "UPDATE users SET dashboard_role = 'admin' WHERE id = 'key:promoted'",
            &[],
        )
        .await
        .expect("changed");
    deployment.assert_ended(&session, "another role").await;
    // Signing in again gives the role the key has now.
    let session = deployment.sign_in(0, &secret).await;
    deployment.me(&session).await;
}

/// A change that began before a key expired, and finishes after, does not bring back the key's
/// sessions with a later expiry.
#[tokio::test(flavor = "multi_thread")]
async fn an_expiry_extended_too_late_brings_no_session_back() {
    let deployment = Deployment::start().await;
    let secret = deployment
        .key(json!({"name": "lapsing", "dashboard_role": "viewer"}))
        .await;
    let session = deployment.sign_in(0, &secret).await;
    let soon = deployment.in_seconds(4).await;
    deployment
        .change_key("lapsing", json!({"expires_at": soon}))
        .await;
    let version = deployment.version("lapsing").await;

    // Holds the keys' data revision, the last thing a change writes, so the extension has done
    // all the rest and waits to finish until the key has expired.
    let mut held = deployment.database.pool.get().await.expect("connection");
    let held = held.transaction().await.expect("transaction");
    held.batch_execute("SELECT 1 FROM data_revisions WHERE area = 'keys' FOR UPDATE")
        .await
        .expect("locked");
    let (_, ()) = tokio::join!(
        deployment.admin_does(
            "PATCH",
            "/keys/lapsing",
            json!({"version": version, "expires_at": null}),
        ),
        async {
            deployment.wait_for_a_lock("data_revisions").await;
            deployment.pass(&soon).await;
            held.commit().await.expect("released");
        }
    );
    deployment
        .assert_ended(&session, "extended after it expired")
        .await;
}

/// A session never lasts past an expiry its key has had since it began: neither one the key had
/// at sign-in nor one set later is lengthened by a later expiry, or none.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_expiry_does_not_lengthen_a_session() {
    let deployment = Deployment::start().await;
    for (name, expiry_at_sign_in) in [("set-before", true), ("set-after", false)] {
        let secret = deployment
            .key(json!({"name": name, "dashboard_role": "viewer"}))
            .await;
        let soon = deployment.in_seconds(4).await;
        let expiring = json!({"expires_at": soon});
        if expiry_at_sign_in {
            deployment.change_key(name, expiring.clone()).await;
        }
        let session = deployment.sign_in(0, &secret).await;
        if !expiry_at_sign_in {
            deployment.change_key(name, expiring).await;
        }
        deployment
            .change_key(name, json!({"expires_at": null}))
            .await;
        deployment.me(&session).await;
        deployment.pass(&soon).await;
        deployment.assert_ended(&session, name).await;
        let fresh = deployment.sign_in(1, &secret).await;
        deployment.me(&fresh).await;
    }
}

/// A browser says nothing of `Sec-Fetch-Site` over plain HTTP to another computer, whatever the
/// configured address, so the sign-in page asks it for no key: the key would cross the network
/// for others to read.
#[tokio::test(flavor = "multi_thread")]
async fn no_key_is_asked_for_over_an_unprotected_connection() {
    let deployment = Deployment::start().await;
    let plain = reqwest::Client::new();
    for path in ["/dashboard", "/auth/sign-in", "/auth/signed-out"] {
        let response = plain
            .get(deployment.url(0, path))
            .send()
            .await
            .expect("answers");
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let page = response.text().await.expect("text");
        assert!(page.contains("needs an https:// address"), "{path}: {page}");
        assert!(!page.contains("<input"), "{path}: {page}");
        let (_, page) = deployment.page(0, path, None).await;
        assert!(page.contains("id=\"key\""), "{path}: {page}");
    }
}

/// A form that cannot be read is not reported as a key that may not sign in.
#[tokio::test(flavor = "multi_thread")]
async fn a_form_that_cannot_be_read_is_not_a_refused_key() {
    let deployment = Deployment::start().await;
    let long = "x".repeat(8 * 1024);
    let response = deployment.post_key(0, &long, Some(PUBLIC), None).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let page = response.text().await.expect("text");
    assert!(page.contains("The form could not be read."), "{page}");
    assert!(!page.contains("This key cannot sign in."), "{page}");
}

/// A sign-in that is stored still gives the browser its cookie when removing other, expired
/// sessions then fails.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_cleanup_does_not_lose_the_new_session() {
    let deployment = Deployment::start().await;
    deployment.sign_in(0, &deployment.admin).await;
    deployment
        .database
        .execute(
            "UPDATE sessions SET idle_expires_at = now() - interval '1 minute';
             CREATE FUNCTION no_cleanup() RETURNS trigger LANGUAGE plpgsql AS
                 $$ BEGIN RAISE EXCEPTION 'cannot remove'; END $$;
             CREATE TRIGGER no_cleanup BEFORE DELETE ON sessions
                 FOR EACH ROW EXECUTE FUNCTION no_cleanup()",
        )
        .await;
    let session = deployment.sign_in(0, &deployment.admin).await;
    deployment.me(&session).await;
    assert_eq!(deployment.count("SELECT count(*) FROM sessions").await, 2);
}

/// The command refuses a name no key can have before it writes anything, also on a database no
/// instance has started on.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_with_a_bad_name_writes_nothing() {
    let database = Database::empty().await;
    let refused = companion::admin::keys::create_admin_key(
        &settings(&database),
        Some("not a name".to_owned()),
    )
    .await
    .expect_err("refused");
    assert!(refused.to_string().contains("name must be"), "{refused}");
    assert_eq!(
        count(
            &database,
            "SELECT count(*) FROM information_schema.tables WHERE table_schema = 'public'"
        )
        .await,
        0
    );
}

/// A `team_lead` key reads its own team only, and none if it has no team.
#[tokio::test(flavor = "multi_thread")]
async fn a_team_lead_key_reads_only_its_own_team() {
    let deployment = Deployment::start().await;
    for team in ["blue", "red"] {
        deployment
            .key(json!({"name": format!("in-{team}"), "team": team}))
            .await;
        deployment
            .admin_does(
                "POST",
                "/budgets",
                json!({"owner": "team", "id": team, "period": "day", "limit": "5.00"}),
            )
            .await;
    }
    let lead = deployment
        .key(json!({"name": "lead", "dashboard_role": "team_lead", "team": "blue"}))
        .await;
    let nobody = deployment
        .key(json!({"name": "lead-without", "dashboard_role": "team_lead"}))
        .await;
    for (secret, teams, budgets) in [(&lead, json!(["blue"]), 1), (&nobody, json!([]), 0)] {
        let session = deployment.sign_in(0, secret).await;
        for with in [With::Cookie(&session), With::Bearer(secret)] {
            let (_, me) = deployment.send(1, with, "GET", "/me", None).await;
            assert_eq!(me["teams"], teams, "{with:?}: {me}");
            let (status, listed) = deployment.send(1, with, "GET", "/budgets", None).await;
            assert_eq!(status, StatusCode::OK, "{listed}");
            let listed = listed["items"].as_array().expect("items");
            assert_eq!(listed.len(), budgets, "{listed:?}");
            assert!(
                listed.iter().all(|budget| budget["owner_id"] == "blue"),
                "{listed:?}"
            );
            let (status, red) = deployment
                .send(1, with, "GET", "/team-members?team=red", None)
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{red}");
            let (status, blue) = deployment
                .send(1, with, "GET", "/team-members?team=blue", None)
                .await;
            let own = if budgets == 1 {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            };
            assert_eq!(status, own, "{blue}");
        }
    }
}

/// A team's members are the people seen on its requests and the keys assigned to it: a new key at
/// once, with what tells its state, and no longer once it moves. A team lead reads a key of its
/// own team, also before its first request, and no other.
#[tokio::test(flavor = "multi_thread")]
async fn a_team_lists_its_people_and_its_keys() {
    let deployment = Deployment::start().await;
    for (name, team) in [("new", "blue"), ("gone", "blue"), ("elsewhere", "red")] {
        deployment.key(json!({"name": name, "team": team})).await;
    }
    let version = deployment.version("gone").await;
    deployment
        .admin_does("POST", "/keys/gone/revoke", json!({"version": version}))
        .await;
    let lead = deployment
        .key(json!({"name": "lead", "dashboard_role": "team_lead", "team": "blue"}))
        .await;
    deployment
        .admin_does(
            "POST",
            "/budgets",
            json!({"owner": "user", "id": "key:new", "period": "day", "limit": "0"}),
        )
        .await;
    let person = "https://issuer.example#pat";
    deployment
        .database
        .execute(&format!(
            "INSERT INTO audit_log (recorded_at, request_id, point, user_id, team_id, allowed,
                                    status, reason)
             VALUES (now(), lpad('1', 32, '0'), 'gateway', '{person}', 'blue', true, 200, 'test')"
        ))
        .await;
    let members = async |query: &str| {
        let path = format!("/team-members?team=blue{query}");
        let (status, listed) = deployment
            .send(1, With::Bearer(&lead), "GET", &path, None)
            .await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        listed
    };
    let ids = |listed: &Value| {
        listed["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|member| member["id"].as_str().expect("an id").to_owned())
            .collect::<Vec<_>>()
    };
    let listed = members("").await;
    assert_eq!(
        ids(&listed),
        [person, "key:gone", "key:lead", "key:new"],
        "{listed}"
    );
    assert_eq!(listed["items"][0].get("key"), None, "{listed}");
    assert!(
        listed["items"][1]["key"]["revoked_at"].is_string(),
        "{listed}"
    );
    assert_eq!(
        listed["items"][3]["key"],
        json!({"blocked": false, "expires_at": null, "revoked_at": null})
    );
    // A lead learns that a member's own budget is nearly used up, and nothing more about it: a
    // key is no different from a person here.
    assert_eq!(listed["items"][3]["near_limit"], true, "{listed}");

    // People and keys page as one list.
    let first = members("&limit=2").await;
    assert_eq!(ids(&first), [person, "key:gone"]);
    assert_eq!(first["next_after"], "key:gone");
    let rest = members("&limit=2&after=key:gone").await;
    assert_eq!(ids(&rest), ["key:lead", "key:new"]);

    let read = async |path: &str| {
        deployment
            .send(1, With::Bearer(&lead), "GET", path, None)
            .await
            .0
    };
    for path in ["/requests?user=key:new", "/spending?user=key:new"] {
        assert_eq!(read(path).await, StatusCode::OK, "{path}");
    }
    for path in ["/budgets?owner=user&owner_id=key:new", "/keys/new"] {
        assert_eq!(read(path).await, StatusCode::FORBIDDEN, "{path}");
    }
    assert_eq!(
        read("/requests?user=key:elsewhere").await,
        StatusCode::FORBIDDEN
    );
    deployment.change_key("new", json!({"team": "red"})).await;
    assert_eq!(ids(&members("").await), [person, "key:gone", "key:lead"]);
    assert_eq!(read("/requests?user=key:new").await, StatusCode::FORBIDDEN);
}

/// A blocked team stops its members' requests to models and tools. It does not affect
/// administration, for a key in the team as for a person in it.
#[tokio::test(flavor = "multi_thread")]
async fn a_blocked_team_administers_with_a_key_as_a_person_in_it_does() {
    let pair = Pair::start().await;
    let ada = pair.token("ada", &["gateway-admin"]);
    let mut claims = pair.issuer.standard_claims("vera");
    claims["roles"] = json!(["gateway-viewer"]);
    claims["team"] = json!("blue");
    let vera = pair
        .issuer
        .mint(Some(behaviour_tests::issuer::ACCESS_TOKEN_TYPE), &claims)
        .expect("token");
    let (status, created) = pair
        .send(
            0,
            &ada,
            "POST",
            "/keys",
            None,
            Some(json!({"name": "blue-viewer", "team": "blue", "dashboard_role": "viewer"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let key = created["secret"].as_str().expect("a secret");
    let (_, team) = pair.send(0, &ada, "GET", "/teams/blue", None, None).await;
    let (status, blocked) = pair
        .send(
            0,
            &ada,
            "POST",
            "/teams/blue/block",
            None,
            Some(json!({"version": team["version"]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{blocked}");

    for credential in [vera.as_str(), key] {
        let (status, me) = pair.send(1, credential, "GET", "/me", None, None).await;
        assert_eq!(status, StatusCode::OK, "{me}");
        assert_eq!(me["roles"], json!(["viewer"]));
    }
    let response = browser()
        .post(format!("{}/auth/key", pair.instances[1].admin()))
        .header(ORIGIN, PUBLIC)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(format!("key={key}"))
        .send()
        .await
        .expect("sign-in answers");
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
}

/// Beside an identity provider, a key works as it does alone, its `roles` grant nothing even
/// where a role mapping names them, and a request with a token and a key is refused.
#[tokio::test(flavor = "multi_thread")]
async fn keys_beside_an_identity_provider() {
    let pair = Pair::start().await;
    let ada = pair.token("ada", &["gateway-admin"]);
    let create = async |body: Value| {
        let (status, created) = pair.send(0, &ada, "POST", "/keys", None, Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        created["secret"].as_str().expect("a secret").to_owned()
    };
    // The deployment's mappings give the claim value `gateway-admin` the admin role.
    let viewer = create(json!({"name": "viewer", "dashboard_role": "viewer",
                               "roles": ["gateway-admin"]}))
    .await;
    let roles_only = create(json!({"name": "roles-only", "roles": ["gateway-admin"]})).await;
    let (status, me) = pair.send(1, &viewer, "GET", "/me", None, None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["roles"], json!(["viewer"]));
    let (status, refused) = pair.send(1, &roles_only, "GET", "/me", None, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");

    let me_url = format!("{}/api/v1/me", pair.instances[0].admin());
    let http = browser();
    let request = || http.get(&me_url);
    for (name, request) in [
        (
            "a token and a key",
            request().bearer_auth(&ada).header("x-api-key", &viewer),
        ),
        (
            "a key twice",
            request().bearer_auth(&viewer).header("x-api-key", &viewer),
        ),
        (
            "two keys",
            request()
                .header("x-api-key", &viewer)
                .header("x-api-key", &viewer),
        ),
        (
            "a key and another scheme",
            request()
                .header("authorization", "Basic dXNlcjpwYXNz")
                .header("x-api-key", &viewer),
        ),
    ] {
        let response = request.send().await.expect("answers");
        let (status, refused) = answer(response).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{name}: {refused}");
        assert_eq!(
            refused["error"]["message"], "Send an access token or an API key, not both.",
            "{name}"
        );
    }
    let response = http
        .post(format!("{}/mcp", pair.instances[0].admin()))
        .bearer_auth(&ada)
        .header("x-api-key", &viewer)
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .send()
        .await
        .expect("answers");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    // With providers, the MCP interface still names them to a client that has not signed in.
    let challenge = response.headers()[WWW_AUTHENTICATE]
        .to_str()
        .expect("a challenge")
        .to_owned();
    assert!(challenge.contains("resource_metadata"), "{challenge}");
}

/// A key with limited permissions works on the admin API and the MCP interface like an OAuth
/// agent with the same permission sets: it sees the same tools, and can neither change role
/// mappings, grant permissions, nor touch a key with admin access. What it does is recorded
/// under its id.
#[tokio::test(flavor = "multi_thread")]
async fn a_limited_key_works_like_an_agent_with_the_same_permissions() {
    let pair = Pair::start().await;
    let ada = pair.token("ada", &["gateway-admin"]);
    let sets = json!(["read", "manage_keys", "block_callers"]);
    let send = async |token: &str, method: &str, path: &str, body: Option<Value>| {
        pair.send(1, token, method, path, None, body).await
    };
    let create = async |body: Value| {
        let (status, created) = send(&ada, "POST", "/keys", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        created["secret"].as_str().expect("a secret").to_owned()
    };
    let limited = create(json!({"name": "clerk", "permission_sets": sets,
                                "model_access": false}))
    .await;
    create(json!({"name": "boss", "dashboard_role": "admin"})).await;
    let models_only = create(json!({"name": "models-only"})).await;

    // An OAuth agent given the same sets.
    let (status, mapped) = send(
        &ada,
        "POST",
        "/role-mappings",
        Some(
            json!({"issuer": pair.issuer.issuer(), "claim": "roles", "value": AGENT_ROLE,
                    "role": "agent"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{mapped}");
    let agent = agent_with(&pair, &ada, "robot", sets.clone()).await;

    let (status, me) = send(&limited, "GET", "/me", None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["admin"], "key:clerk");
    assert_eq!(me["roles"], json!(["agent"]));
    let (_, robot) = send(&agent, "GET", "/me", None).await;
    assert_eq!(me["permissions"], robot["permissions"]);

    let endpoint = format!("{}/mcp", pair.instances[0].admin());
    let mcp = |token: &str| McpClient::at(reqwest::Client::new(), endpoint.clone(), Some(token));
    let mut as_key = mcp(&limited);
    let tools = as_key.list_tools().await.tool_names();
    assert_eq!(tools, mcp(&agent).list_tools().await.tool_names());
    for (tool, listed) in [
        ("create_key", true),
        ("block_user", true),
        ("create_role_mapping", false),
        ("change_agent", false),
        ("create_budget", false),
    ] {
        assert_eq!(tools.iter().any(|name| name == tool), listed, "{tool}");
    }
    // The same with the key in its own header.
    let mut with_header = McpClient::at(reqwest::Client::new(), endpoint.clone(), None);
    with_header.api_key = Some(limited.clone());
    assert_eq!(with_header.list_tools().await.tool_names(), tools);

    let made = as_key
        .call_tool("create_key", json!({"body": {"name": "made-by-clerk"}}))
        .await;
    assert_eq!(made.result()["isError"], false, "{}", made.body);
    for (tool, arguments) in [
        (
            "create_role_mapping",
            json!({"body": {"issuer": pair.issuer.issuer(), "claim": "roles",
                            "value": "x", "role": "admin"}}),
        ),
        (
            "create_key",
            json!({"body": {"name": "sets", "permission_sets": ["read"]}}),
        ),
        (
            "create_key",
            json!({"body": {"name": "role", "dashboard_role": "admin"}}),
        ),
        (
            "change_key",
            json!({"name": "made-by-clerk",
                   "body": {"version": 1, "dashboard_role": "viewer"}}),
        ),
        (
            "replace_key_secret",
            json!({"name": "boss", "body": {"version": 1}}),
        ),
        (
            "revoke_key",
            json!({"name": "boss", "body": {"version": 1}}),
        ),
        (
            "block_user",
            json!({"id": "key:boss", "body": {"version": 1}}),
        ),
    ] {
        let refused = as_key.call_tool(tool, arguments).await;
        assert_eq!(
            refused.result()["isError"],
            true,
            "{tool}: {}",
            refused.body
        );
    }
    // And on the API.
    for (method, path, body) in [
        ("PATCH", "/keys/boss", json!({"version": 1, "team": "red"})),
        ("POST", "/keys/boss/secret", json!({"version": 1})),
        (
            "POST",
            "/role-mappings",
            json!({"issuer": pair.issuer.issuer(), "claim": "roles", "value": "x",
                   "role": "admin"}),
        ),
    ] {
        let (status, refused) = send(&limited, method, path, Some(body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {refused}");
    }

    // The model list is the key's own: empty without model access, and listed with it.
    let (status, models) = send(&limited, "GET", "/my/models", None).await;
    assert_eq!(status, StatusCode::OK, "{models}");
    assert_eq!(models["data"], json!([]), "{models}");
    let reader = create(json!({"name": "reader", "permission_sets": ["read"],
                               "model_access": true}))
    .await;
    let listed = mcp(&reader).call_tool("list_my_models", json!({})).await;
    assert_eq!(listed.result()["isError"], false, "{}", listed.body);

    // A key without a dashboard role or permissions is refused, even one that may use models.
    let (status, refused) = send(&models_only, "GET", "/me", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    let response = browser()
        .post(&endpoint)
        .bearer_auth(&models_only)
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .send()
        .await
        .expect("answers");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let database = &pair.database;
    for (sql, expected) in [
        (
            "SELECT count(*) FROM admin_changes WHERE target_id = 'key:made-by-clerk'
             AND admin = 'key:clerk' AND actor_kind = 'agent' AND interface = 'mcp'",
            1,
        ),
        (
            "SELECT count(*) FROM agent_calls WHERE actor = 'key:clerk'
             AND actor_kind = 'agent'",
            8,
        ),
    ] {
        assert_eq!(count(database, sql).await, expected, "{sql}");
    }
}

/// A key with the admin role administers everything, without anyone else: it creates further
/// admin keys and approves what it proposed itself. A dashboard role given without model access
/// lists no models.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_admin_key_needs_nobody_else() {
    let deployment = Deployment::start().await;
    let admin = deployment.admin.clone();
    let second = deployment
        .key(json!({"name": "second", "dashboard_role": "admin"}))
        .await;
    let (status, me) = deployment
        .send(1, With::Header(&second), "GET", "/me", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["roles"], json!(["admin"]));

    let route = deployment
        .admin_does(
            "POST",
            "/models/model-a/routes",
            json!({"server_label": "a-primary", "upstream_provider": "custom"}),
        )
        .await;
    let proposal = deployment
        .admin_does(
            "POST",
            "/price-proposals",
            json!({"route_id": route["id"], "rates": [{"kind": "output", "rate": "1.00"}]}),
        )
        .await;
    assert_eq!(proposal["proposed_by"], deployment.admin_id.as_str());
    let approved = deployment
        .admin_does(
            "POST",
            &format!("/price-proposals/{}/approve", proposal["id"]),
            json!({"version": proposal["version"]}),
        )
        .await;
    assert_eq!(
        approved["proposal"]["decided_by"],
        deployment.admin_id.as_str()
    );

    let developer = deployment
        .key(json!({"name": "dev", "dashboard_role": "developer", "model_access": false}))
        .await;
    let models = deployment
        .key(json!({"name": "dev-models", "dashboard_role": "developer"}))
        .await;
    for (secret, listed) in [(&developer, 0), (&models, 2)] {
        let session = deployment.sign_in(0, secret).await;
        let (status, list) = deployment
            .send(0, With::Cookie(&session), "GET", "/my/models", None)
            .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(
            list["data"].as_array().map(Vec::len),
            Some(listed),
            "{list}"
        );
        for path in ["/my/budgets", "/my/requests", "/my/spending/requests"] {
            let (status, own) = deployment
                .send(0, With::Cookie(&session), "GET", path, None)
                .await;
            assert_eq!(status, StatusCode::OK, "{path}: {own}");
        }
        let (status, refused) = deployment
            .send(0, With::Cookie(&session), "GET", "/keys", None)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    }
    // Over MCP too, with an operation only the admin role may run.
    let endpoint = format!("{}/mcp", deployment.instances[0].admin());
    let made = McpClient::at(reqwest::Client::new(), endpoint, Some(&admin))
        .call_tool(
            "create_key",
            json!({"body": {"name": "third", "dashboard_role": "admin"}}),
        )
        .await;
    assert_eq!(made.result()["isError"], false, "{}", made.body);
    assert_eq!(
        count(
            &deployment.database,
            "SELECT count(*) FROM admin_changes WHERE target_id = 'key:third'
             AND admin = 'key:first' AND interface = 'mcp'"
        )
        .await,
        1
    );

    let changed = count(
        &deployment.database,
        "SELECT count(*) FROM admin_changes WHERE admin = 'key:first' AND interface = 'api'",
    )
    .await;
    assert!(changed >= 5, "{changed}");
    let history = deployment
        .send(1, With::Bearer(&admin), "GET", "/changes?limit=1", None)
        .await;
    assert_eq!(history.1["items"][0]["admin"], "key:first", "{}", history.1);
}
