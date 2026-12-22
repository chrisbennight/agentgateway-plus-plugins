//! The admin interface against Postgres, with a fake identity provider: sign-in with access tokens
//! verified against the provider's published keys, the role every endpoint needs, budget and
//! default budget changes made only at the version read, blocking, the record of every change
//! with who made it and the target before and after, the spending, requests, and decisions views,
//! and export and import.

use std::time::Duration;

use behaviour_tests::issuer::{DEFAULT_AUDIENCE, TokenIssuer, mint_with_public_key_as_secret};
use companion::admin::operations::Permission;
use companion::admin::{API, OPERATIONS};
use companion::callers::record_caller;
use companion::check::identity::{Caller, CallerKind};
use companion::config::AdminRole;
use companion::ledger::{Owners, budgets_for};
use companion::period::Zone;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::support::{Database, config_with};

/// The issuer of a second identity provider whose key set cannot be fetched: nothing listens on
/// port 1 of the loopback interface, so connections are refused at once.
const UNREACHABLE_ISSUER: &str = "http://127.0.0.1:1";

/// The admin interface's settings for `issuer`: its tokens are accepted, `gateway-admin` in their
/// `roles` grants the admin role and `gateway-viewer` the viewer role. A second issuer's keys
/// cannot be fetched.
pub(crate) fn admin_settings(issuer: &TokenIssuer) -> String {
    let name = issuer.issuer();
    let port = issuer.port();
    format!(
        r#"
        [sign_in]
        model_resource = "https://models.example"
        [admin]
        resource = "https://admin.example"
        listen = "127.0.0.1:0"

        [[admin.issuers]]
        issuer = "{name}"
        jwks_url = "http://127.0.0.1:{port}/.well-known/jwks.json"
        audiences = ["{DEFAULT_AUDIENCE}"]
        allow_insecure_http_for_demo = true

        [[admin.issuers]]
        issuer = "{UNREACHABLE_ISSUER}"
        jwks_url = "{UNREACHABLE_ISSUER}/keys"
        audiences = ["{DEFAULT_AUDIENCE}"]
        allow_insecure_http_for_demo = true

        [[sign_in.admin_claims]]
        issuer = "{name}"
        claim = "roles"
        value = "gateway-admin"
        role = "admin"

        [[sign_in.admin_claims]]
        issuer = "{name}"
        claim = "roles"
        value = "gateway-viewer"
        role = "viewer"
        "#
    )
}

/// A running companion service with an admin interface, its database, and the identity provider.
struct Admin {
    database: Database,
    issuer: TokenIssuer,
    base: String,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for Admin {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

impl Admin {
    async fn start() -> Self {
        let database = Database::migrated().await;
        let issuer = TokenIssuer::start().await.expect("issuer");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let started = companion::server::start(
            config_with(&database.url, &admin_settings(&issuer)),
            async {
                let _ = stopped.await;
            },
        )
        .await
        .expect("starts");
        let admin = started.admin.expect("an admin interface");
        let http = started.http.port();
        let ready = behaviour_tests::wait::poll_until(
            Duration::from_secs(30),
            Duration::from_millis(100),
            || async move {
                let answer = reqwest::get(format!("http://127.0.0.1:{http}/readyz"))
                    .await
                    .ok()?;
                (answer.status() == StatusCode::OK).then_some(())
            },
        )
        .await;
        assert!(ready.is_some(), "the service became ready");
        Self {
            database,
            issuer,
            base: format!("http://127.0.0.1:{}", admin.port()),
            stop: Some(stop),
        }
    }

    /// An access token of `subject` with `roles`.
    fn token(&self, subject: &str, roles: &[&str]) -> String {
        let mut claims = self.issuer.standard_claims(subject);
        claims["roles"] = json!(roles);
        self.issuer.mint(Some("at+jwt"), &claims).expect("token")
    }

    /// `issuer#subject` of a token of this issuer.
    fn admin_id(&self, subject: &str) -> String {
        format!("{}#{subject}", self.issuer.issuer())
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value, reqwest::header::HeaderMap) {
        let method = reqwest::Method::from_bytes(method.as_bytes()).expect("a method");
        let mut request = reqwest::Client::new().request(method, format!("{}{path}", self.base));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.expect("the admin interface answers");
        let status = response.status();
        let headers = response.headers().clone();
        let text = response.text().await.expect("body");
        let body = if text.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or(Value::String(text))
        };
        (status, body, headers)
    }

    /// Sends an API request that must succeed with `expected`, and returns the answer.
    async fn api(
        &self,
        token: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
        expected: StatusCode,
    ) -> Value {
        let (status, answer, _) = self
            .send(method, &format!("{API}{path}"), Some(token), body)
            .await;
        assert_eq!(status, expected, "{method} {path}: {answer}");
        answer
    }
}

/// Every API operation the OpenAPI document lists, with its path filled in: a user or team id
/// that does not exist, and a budget id that does not exist.
fn every_operation() -> Vec<(&'static str, String, Permission)> {
    OPERATIONS
        .iter()
        .map(|operation| {
            let (method, path) = (operation.method, operation.path);
            let id = if path.contains("budgets") || path.contains("tool-reviews") {
                "987654"
            } else {
                "nobody"
            };
            (
                method,
                format!(
                    "{API}{}",
                    path.replace("{id}", id)
                        .replace("{name}", id)
                        .replace("{model}", id)
                ),
                operation.permission,
            )
        })
        .collect()
}

/// A body for a changing request: empty, so a request that got past sign-in is refused as
/// invalid, never carried out.
fn body_for(method: &str) -> Option<Value> {
    matches!(method, "POST" | "PATCH").then(|| json!({}))
}

/// Every endpoint refuses a request without a valid access token with 401, a valid token without
/// a listed claim with 403, and a viewer's token with 403 on every changing endpoint; the viewer
/// may read and the admin may do everything. Each way a token can be invalid is refused with 401,
/// and a token whose issuer's keys cannot be fetched with 503. The page, its script and style,
/// and the OpenAPI document are served without a token.
#[tokio::test(flavor = "multi_thread")]
async fn every_endpoint_needs_a_valid_token_with_the_role_it_names() {
    let admin = Admin::start().await;
    let admin_token = admin.token("ada", &["gateway-admin"]);
    let viewer_token = admin.token("vic", &["gateway-viewer", "other"]);
    let plain_token = admin.token("pat", &["researcher"]);
    let operations = every_operation();
    assert!(operations.len() >= 20, "{operations:?}");
    for (method, path, permission) in &operations {
        let body = body_for(method);
        let (status, answer, headers) = admin.send(method, path, None, body.clone()).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{method} {path}: {answer}"
        );
        assert_eq!(
            headers
                .get("www-authenticate")
                .map(|value| value.as_bytes()),
            Some(&b"Bearer"[..]),
            "{method} {path}"
        );
        let (status, answer, _) = admin
            .send(method, path, Some(&plain_token), body.clone())
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {answer}");
        assert_eq!(answer["error"]["type"], "forbidden", "{method} {path}");
        let (status, answer, _) = admin
            .send(method, path, Some(&viewer_token), body.clone())
            .await;
        if AdminRole::Viewer.permits(*permission) {
            assert!(
                ![StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN].contains(&status),
                "the viewer may {method} {path}: {status} {answer}"
            );
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {answer}");
        }
        let (status, answer, _) = admin.send(method, path, Some(&admin_token), body).await;
        assert!(
            ![StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN].contains(&status),
            "the admin may {method} {path}: {status} {answer}"
        );
    }
    // Nothing was changed by any of those requests.
    let changes = admin
        .api(&viewer_token, "GET", "/changes", None, StatusCode::OK)
        .await;
    assert_eq!(changes["items"], json!([]));

    // Each way a token can be invalid, on a read the viewer may make.
    let issuer = &admin.issuer;
    let claims = |subject: &str| {
        let mut claims = issuer.standard_claims(subject);
        claims["roles"] = json!(["gateway-admin"]);
        claims
    };
    let with = |changes: Value| {
        let mut changed = claims("ada");
        for (name, value) in changes.as_object().expect("changes") {
            changed[name] = value.clone();
        }
        issuer.mint(Some("at+jwt"), &changed).expect("token")
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    // Another provider's key, named as this provider's key.
    let other = TokenIssuer::start().await.expect("issuer");
    let other_key = other.mint(Some("at+jwt"), &claims("ada")).expect("token");
    // A key this provider does not publish.
    other.rotate().expect("rotated");
    let unknown_key = other.mint(Some("at+jwt"), &claims("ada")).expect("token");
    let public_key_as_secret =
        mint_with_public_key_as_secret(&issuer.current_public_key(), "at+jwt", &claims("ada"))
            .expect("token");
    let mut no_subject = claims("ada");
    no_subject.as_object_mut().expect("claims").remove("sub");
    let mut no_expiry = claims("ada");
    no_expiry.as_object_mut().expect("claims").remove("exp");
    let invalid = [
        ("garbage", "not-a-token".to_owned()),
        (
            "expired",
            with(json!({"iat": now - 3900, "exp": now - 3600})),
        ),
        (
            "not yet valid",
            with(json!({"nbf": now + 600, "exp": now + 900})),
        ),
        ("another audience", with(json!({"aud": "someone-else"}))),
        (
            "an issuer not accepted",
            with(json!({"iss": "http://elsewhere"})),
        ),
        (
            "the type JWT",
            issuer.mint(Some("JWT"), &claims("ada")).expect("token"),
        ),
        ("no type", issuer.mint(None, &claims("ada")).expect("token")),
        ("another provider's key", other_key),
        ("an unknown key", unknown_key),
        ("HS256 with the public key as secret", public_key_as_secret),
        (
            "no subject",
            issuer.mint(Some("at+jwt"), &no_subject).expect("token"),
        ),
        (
            "no expiry",
            issuer.mint(Some("at+jwt"), &no_expiry).expect("token"),
        ),
    ];
    for (what, token) in &invalid {
        let (status, answer, _) = admin
            .send("GET", &format!("{API}/me"), Some(token), None)
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{what}: {answer}");
    }
    // A token from an issuer whose keys cannot be fetched cannot be checked.
    let unreachable = with(json!({"iss": UNREACHABLE_ISSUER}));
    let (status, answer, _) = admin
        .send("GET", &format!("{API}/me"), Some(&unreachable), None)
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{answer}");

    let me = admin
        .api(&admin_token, "GET", "/me", None, StatusCode::OK)
        .await;
    assert_eq!(
        me,
        json!({"admin": admin.admin_id("ada"), "role": "admin", "roles": ["admin"]})
    );
    let me = admin
        .api(&viewer_token, "GET", "/me", None, StatusCode::OK)
        .await;
    assert_eq!(me["role"], "viewer");

    // The page, its script and style, and the API description need no token, and the page may
    // load nothing from elsewhere.
    for (path, kind) in [
        ("/", "text/html"),
        ("/ui/app.js", "text/javascript"),
        ("/ui/app.css", "text/css"),
        ("/api/v1/openapi.json", "application/json"),
    ] {
        let (status, _, headers) = admin.send("GET", path, None, None).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        let content_type = headers["content-type"].to_str().expect("text");
        assert!(content_type.starts_with(kind), "{path}: {content_type}");
        let policy = headers["content-security-policy"].to_str().expect("text");
        if path == "/ui/app.js" {
            let (_, script, _) = admin.send("GET", path, None, None).await;
            assert!(
                script
                    .as_str()
                    .is_some_and(|text| text.contains("next_after")),
                "the page follows the lists' next page"
            );
        }
        assert!(policy.contains("default-src 'none'"), "{policy}");
        assert!(policy.contains("script-src 'self'"), "{policy}");
    }
}

/// Every budget of a user, as the budget check reads it: (period, limit in nano-dollars).
async fn checked_budgets(database: &Database, user: &str) -> Vec<(String, i64)> {
    let owners = Owners {
        user: Some(user.to_owned()),
        ..Owners::default()
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    budgets_for(
        &database.pool,
        &owners,
        i64::try_from(now).expect("time"),
        &Zone::utc(),
    )
    .await
    .expect("budgets")
    .into_iter()
    .map(|budget| (budget.period.name().to_owned(), budget.limit_nanos))
    .collect()
}

/// Budgets: an admin sets an hourly and a weekly budget for a user, and the budget check reads
/// both at once; changes and removals are made only at the version read; a second budget with
/// the same periods is refused; default budgets go to records created afterwards; blocking and
/// unblocking a user or team is what the next gateway check reads; every change is recorded with
/// who made it and the target before and after; export and import give the budgets back; and the
/// record of changes cannot be altered.
#[tokio::test(flavor = "multi_thread")]
async fn admins_change_budgets_and_blocks_and_every_change_is_recorded() {
    let admin = Admin::start().await;
    let ada = admin.token("ada", &["gateway-admin"]);
    let ada_id = admin.admin_id("ada");
    let user = "https://issuer#alice";
    let encoded = "https%3A%2F%2Fissuer%23alice";

    // An hourly and a weekly budget for alice, who has not made a request yet.
    let hourly = admin
        .api(
            &ada,
            "POST",
            "/budgets",
            Some(json!({"owner": "user", "id": user, "period": "hour", "limit": "0.50"})),
            StatusCode::CREATED,
        )
        .await;
    assert_eq!(hourly["owner_id"], user);
    assert_eq!(hourly["limit"], "0.50");
    assert_eq!(hourly["version"], 1);
    assert_eq!(
        hourly.get("spent"),
        None,
        "the budget as written, without spending"
    );
    let weekly = admin
        .api(
            &ada,
            "POST",
            "/budgets",
            Some(json!({"owner": "user", "id": user, "period": "week", "limit": "10"})),
            StatusCode::CREATED,
        )
        .await;
    let mut checked = checked_budgets(&admin.database, user).await;
    checked.sort();
    assert_eq!(
        checked,
        [
            ("hour".to_owned(), 500_000_000),
            ("week".to_owned(), 10_000_000_000)
        ],
        "the next check reads both budgets"
    );
    // A second hourly budget is refused; change the first instead.
    let (status, answer, _) = admin
        .send(
            "POST",
            &format!("{API}/budgets"),
            Some(&ada),
            Some(json!({"owner": "user", "id": user, "period": "hour", "limit": "1"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    // Invalid budgets are refused without repeating the value.
    for broken in [
        json!({"owner": "user", "id": user, "period": "fortnight", "limit": "1"}),
        json!({"owner": "group", "id": user, "period": "day", "limit": "1"}),
        json!({"owner": "user", "id": user, "period": "day", "limit": "SecretValue9"}),
        json!({"owner": "user", "period": "day", "limit": "1"}),
        json!({"owner": "user", "id": user, "period": "day", "limit": "1", "extra": 1}),
    ] {
        let (status, answer, _) = admin
            .send(
                "POST",
                &format!("{API}/budgets"),
                Some(&ada),
                Some(broken.clone()),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{broken}: {answer}");
        assert!(!answer.to_string().contains("SecretValue9"), "{answer}");
    }

    // alice's record shows both budgets with their spending and reset times.
    let record = admin
        .api(
            &ada,
            "GET",
            &format!("/users/{encoded}"),
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(record["id"], user);
    assert_eq!(record["blocked"], false);
    let budgets = record["budgets"].as_array().expect("budgets");
    assert_eq!(budgets.len(), 2);
    assert!(budgets.iter().all(|budget| budget["resets_at"].is_string()));

    // A change at a stale version is refused and shows the budget as it is.
    let path = format!("/budgets/{}", hourly["id"]);
    let changed = admin
        .api(
            &ada,
            "PATCH",
            &path,
            Some(json!({"version": 1, "limit": "0.75"})),
            StatusCode::OK,
        )
        .await;
    assert_eq!(changed["limit"], "0.75");
    assert_eq!(changed["version"], 2);
    assert_eq!(changed["changed"], true);
    let (status, answer, _) = admin
        .send(
            "PATCH",
            &format!("{API}{path}"),
            Some(&ada),
            Some(json!({"version": 1, "limit": "9"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["current"]["limit"], "0.75");
    let (status, _, _) = admin
        .send(
            "DELETE",
            &format!("{API}{path}?version=1"),
            Some(&ada),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _, _) = admin
        .send(
            "DELETE",
            &format!("{API}{path}?version=2"),
            Some(&ada),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        checked_budgets(&admin.database, user).await,
        [("week".to_owned(), 10_000_000_000)]
    );

    // A default budget goes to users created from now on.
    let default = admin
        .api(
            &ada,
            "POST",
            "/default-budgets",
            Some(json!({"owner": "user", "period": "day", "limit": "2"})),
            StatusCode::CREATED,
        )
        .await;
    let standing = record_caller(
        &admin.database.pool,
        &Caller {
            kind: CallerKind::Token,
            user: Some("https://issuer#bob".to_owned()),
            team: Some("blue".to_owned()),
            org: None,
            roles: Vec::new(),
        },
    )
    .await
    .expect("recorded");
    assert_eq!(standing.created, 2);
    assert_eq!(
        checked_budgets(&admin.database, "https://issuer#bob").await,
        [("day".to_owned(), 2_000_000_000)]
    );
    admin
        .api(
            &ada,
            "PATCH",
            &format!("/default-budgets/{}", default["id"]),
            Some(json!({"version": 1, "limit": "3"})),
            StatusCode::OK,
        )
        .await;

    // Blocking bob and his team is what the next gateway check reads; unblocking undoes it.
    let bob = Caller {
        kind: CallerKind::Token,
        user: Some("https://issuer#bob".to_owned()),
        team: Some("blue".to_owned()),
        org: None,
        roles: Vec::new(),
    };
    let blocked = admin
        .api(
            &ada,
            "POST",
            "/users/https%3A%2F%2Fissuer%23bob/block",
            Some(json!({"version":1})),
            StatusCode::OK,
        )
        .await;
    assert_eq!(blocked["changed"], true);
    assert_eq!(blocked["version"], 2);
    admin
        .api(
            &ada,
            "POST",
            "/users/https%3A%2F%2Fissuer%23bob/unblock",
            Some(json!({"version":1})),
            StatusCode::CONFLICT,
        )
        .await;
    let standing = record_caller(&admin.database.pool, &bob)
        .await
        .expect("read");
    assert!(standing.user_blocked && !standing.team_blocked);
    // Blocking again changes nothing and records nothing.
    let again = admin
        .api(
            &ada,
            "POST",
            "/users/https%3A%2F%2Fissuer%23bob/block",
            Some(json!({"version":2})),
            StatusCode::OK,
        )
        .await;
    assert_eq!(again["changed"], false);
    admin
        .api(
            &ada,
            "POST",
            "/users/https%3A%2F%2Fissuer%23bob/unblock",
            Some(json!({"version":2})),
            StatusCode::OK,
        )
        .await;
    admin
        .api(
            &ada,
            "POST",
            "/teams/blue/block",
            Some(json!({"version":1})),
            StatusCode::OK,
        )
        .await;
    let standing = record_caller(&admin.database.pool, &bob)
        .await
        .expect("read");
    assert!(!standing.user_blocked && standing.team_blocked);
    admin
        .api(
            &ada,
            "POST",
            "/teams/blue/unblock",
            Some(json!({"version":2})),
            StatusCode::OK,
        )
        .await;
    let (status, _, _) = admin
        .send(
            "POST",
            &format!("{API}/teams/nobody/block"),
            Some(&ada),
            Some(json!({"version":1})),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "only a team seen can be blocked"
    );
    let teams = admin
        .api(&ada, "GET", "/teams?search=BLU", None, StatusCode::OK)
        .await;
    assert_eq!(
        teams["items"],
        json!([{"id": "blue", "blocked": false,"version":3,
                                        "created_at": teams["items"][0]["created_at"]}])
    );

    // Every change is recorded, newest first, by ada, with the target before and after.
    let changes = admin
        .api(&ada, "GET", "/changes", None, StatusCode::OK)
        .await;
    let summary: Vec<String> = changes["items"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|change| {
            assert_eq!(change["admin"], ada_id, "{change}");
            format!(
                "{} {} {}",
                change["action"].as_str().expect("action"),
                change["target_kind"].as_str().expect("kind"),
                change["target_id"].as_str().expect("id"),
            )
        })
        .collect();
    let hourly_id = hourly["id"].to_string();
    let weekly_id = weekly["id"].to_string();
    let default_id = default["id"].to_string();
    assert_eq!(
        summary,
        [
            "team.unblock team blue".to_owned(),
            "team.block team blue".to_owned(),
            "user.unblock user https://issuer#bob".to_owned(),
            "user.block user https://issuer#bob".to_owned(),
            format!("default_budget.change default_budget {default_id}"),
            format!("default_budget.create default_budget {default_id}"),
            format!("budget.remove budget {hourly_id}"),
            format!("budget.change budget {hourly_id}"),
            format!("budget.create budget {weekly_id}"),
            format!("budget.create budget {hourly_id}"),
            format!("user.create user {user}"),
        ]
    );
    let items = changes["items"].as_array().expect("changes");
    let change = &items[7];
    assert_eq!(change["before"]["limit"], "0.50");
    assert_eq!(change["before"]["version"], 1);
    assert_eq!(change["after"]["limit"], "0.75");
    assert_eq!(change["after"]["version"], 2);
    assert_eq!(items[6]["after"], Value::Null, "a removal has no after");
    assert_eq!(items[9]["before"], Value::Null, "a creation has no before");
    assert_eq!(items[3]["before"]["blocked"], false);
    assert_eq!(items[3]["after"]["blocked"], true);
    // alice was first named by the budget, so her record was created as on her first request,
    // with the default budgets there were then: none.
    assert_eq!(
        items[10]["after"],
        json!({"id": user, "default_budgets": []})
    );
    let filtered = admin
        .api(
            &ada,
            "GET",
            &format!("/changes?target_kind=budget&target_id={hourly_id}"),
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(filtered["items"].as_array().expect("changes").len(), 3);

    // The record of changes only grows.
    let client = admin.database.pool.get().await.expect("connection");
    for statement in [
        "UPDATE admin_changes SET admin = 'someone else'",
        "DELETE FROM admin_changes",
        "TRUNCATE admin_changes",
    ] {
        let error = client.batch_execute(statement).await.expect_err(statement);
        assert_eq!(
            error.as_db_error().map(|error| error.code().code()),
            Some("42501"),
            "{statement}"
        );
    }

    // Export, remove a budget, change another, and import the file again: the removed one is
    // back, the changed one has the file's limit again, and each is recorded.
    let file = admin
        .api(&ada, "GET", "/export", None, StatusCode::OK)
        .await;
    assert_eq!(file["format"], "agentgateway-plus budgets 1");
    assert_eq!(file["time_zone"], "UTC");
    assert_eq!(
        file["defaults"],
        json!([{"owner": "user", "period": "day", "limit": "3.00"}])
    );
    let budgets = file["budgets"].as_array().expect("budgets");
    assert!(
        budgets.contains(&json!({"owner": "user", "id": user, "period": "week", "limit": "10.00"})),
        "{file}"
    );
    let weekly_path = format!("/budgets/{weekly_id}");
    admin
        .api(
            &ada,
            "PATCH",
            &weekly_path,
            Some(json!({"version": 1, "limit": "20"})),
            StatusCode::OK,
        )
        .await;
    let bob_budget = admin
        .api(
            &ada,
            "GET",
            "/budgets?owner=user&owner_id=https%3A%2F%2Fissuer%23bob",
            None,
            StatusCode::OK,
        )
        .await;
    let bob_budget = &bob_budget["items"][0];
    admin
        .api(
            &ada,
            "DELETE",
            &format!(
                "/budgets/{}?version={}",
                bob_budget["id"], bob_budget["version"]
            ),
            None,
            StatusCode::NO_CONTENT,
        )
        .await;
    let imported = admin
        .api(&ada, "POST", "/import", Some(file.clone()), StatusCode::OK)
        .await;
    assert_eq!(
        imported,
        json!({"budgets_created": 1, "budgets_changed": 1, "budgets_unchanged": 0,
               "defaults_replaced": false})
    );
    assert_eq!(
        admin
            .api(&ada, "GET", "/export", None, StatusCode::OK)
            .await,
        file,
        "the import gives back what was exported"
    );
    let again = admin
        .api(&ada, "POST", "/import", Some(file), StatusCode::OK)
        .await;
    assert_eq!(again["budgets_unchanged"], 2);
    let imports = admin
        .api(&ada, "GET", "/changes?limit=2", None, StatusCode::OK)
        .await;
    assert!(
        imports["items"]
            .as_array()
            .expect("changes")
            .iter()
            .all(|change| change["action"] == "budget.import"),
        "{imports}"
    );
    // A file in another format or with two budgets of one owner and period is refused whole.
    let (status, _, _) = admin
        .send(
            "POST",
            &format!("{API}/import"),
            Some(&ada),
            Some(json!({"format": "something else", "time_zone": "UTC", "budgets": []})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let twice = json!({"owner": "team", "id": "blue", "period": "day", "limit": "1"});
    let (status, answer, _) = admin
        .send(
            "POST",
            &format!("{API}/import"),
            Some(&ada),
            Some(
                json!({"format": "agentgateway-plus budgets 1", "time_zone": "UTC",
                        "budgets": [twice, twice]}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    let teams_budgets = admin
        .api(
            &ada,
            "GET",
            "/budgets?owner=team&owner_id=blue",
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(
        teams_budgets["items"],
        json!([]),
        "nothing of it was imported"
    );

    // A user first named by an admin's budget gets the default budgets, as on a first request
    // (the default is a daily $3.00 now); a default with the same periods as the new budget takes
    // its limit instead of being doubled.
    let carol = "https://issuer#carol";
    let created = admin
        .api(
            &ada,
            "POST",
            "/budgets",
            Some(json!({"owner": "user", "id": carol, "period": "day", "limit": "7"})),
            StatusCode::CREATED,
        )
        .await;
    assert_eq!(created["limit"], "7.00");
    assert_eq!(created["version"], 2, "the default's copy, changed once");
    assert_eq!(
        checked_budgets(&admin.database, carol).await,
        [("day".to_owned(), 7_000_000_000)]
    );
    let dan = "https://issuer#dan";
    admin
        .api(
            &ada,
            "POST",
            "/budgets",
            Some(json!({"owner": "user", "id": dan, "period": "hour", "limit": "1"})),
            StatusCode::CREATED,
        )
        .await;
    let mut dans = checked_budgets(&admin.database, dan).await;
    dans.sort();
    assert_eq!(
        dans,
        [
            ("day".to_owned(), 3_000_000_000),
            ("hour".to_owned(), 1_000_000_000)
        ]
    );
    let created_records = admin
        .api(
            &ada,
            "GET",
            "/changes?target_kind=user",
            None,
            StatusCode::OK,
        )
        .await;
    let dan_created = &created_records["items"][0];
    assert_eq!(dan_created["action"], "user.create");
    assert_eq!(dan_created["target_id"], dan);
    assert_eq!(dan_created["after"]["default_budgets"][0]["limit"], "3.00");

    // A custom budget whose periods start in the hour New York's clocks repeat (01:30 on
    // 2026-11-01, the second time, at -05:00) is exported with its offset and imported again
    // without moving its boundaries or adding a second budget.
    let night = json!({"format": "agentgateway-plus budgets 1", "time_zone": "America/New_York",
                       "budgets": [{"owner": "team", "id": "night", "period": "custom",
                                    "length": "2h", "start": "2026-11-01T01:30:00-05:00",
                                    "limit": "1"}]});
    let imported = admin
        .api(&ada, "POST", "/import", Some(night.clone()), StatusCode::OK)
        .await;
    assert_eq!(imported["budgets_created"], 1);
    // The import created the night team, and recorded that.
    let team_changes = admin
        .api(
            &ada,
            "GET",
            "/changes?target_kind=team&target_id=night",
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(team_changes["items"][0]["action"], "team.create");
    assert_eq!(
        team_changes["items"][0]["after"],
        json!({"id": "night", "default_budgets": []})
    );
    let exported = admin
        .api(&ada, "GET", "/export", None, StatusCode::OK)
        .await;
    let entry = exported["budgets"]
        .as_array()
        .expect("budgets")
        .iter()
        .find(|entry| entry["id"] == "night")
        .expect("the night team's budget")
        .clone();
    assert_eq!(entry["start"], "2026-11-01T06:30:00Z", "{entry}");
    for file in [night, exported] {
        let again = admin
            .api(&ada, "POST", "/import", Some(file), StatusCode::OK)
            .await;
        assert_eq!(again["budgets_created"], 0, "{again}");
        assert_eq!(again["budgets_changed"], 0, "{again}");
    }
}

/// A caller's recent requests show each request's decisions and its cost once charged, and the
/// audit log can be looked up by request id or by caller.
#[tokio::test(flavor = "multi_thread")]
async fn a_callers_requests_and_decisions_can_be_looked_up() {
    let admin = Admin::start().await;
    let viewer = admin.token("vic", &["gateway-viewer"]);
    let (charged, refused, other) = (
        "0123456789abcdef0123456789abcdef",
        "fedcba9876543210fedcba9876543210",
        "00000000000000000000000000000001",
    );
    admin
        .database
        .execute(&format!(
            "INSERT INTO audit_log (recorded_at, request_id, point, server_label, user_id, team_id,
                                    model, allowed, status, reason)
             VALUES (now(), '{charged}', 'gateway', NULL, 'https://issuer#alice', 'blue',
                     'model-a', true, 200, 'allowed'),
                    (now(), '{charged}', 'server', 'a-primary', 'https://issuer#alice', 'blue',
                     'model-a', true, 200, 'allowed'),
                    (now(), '{refused}', 'gateway', NULL, 'https://issuer#alice', 'blue',
                     'model-a', true, 200, 'allowed'),
                    (now(), '{refused}', 'server', 'a-primary', 'https://issuer#alice', 'blue',
                     'model-a', false, 429, 'budget 1 is used up'),
                    (now(), '{other}', 'gateway', NULL, 'https://issuer#bob', 'blue',
                     'model-a', true, 200, 'allowed');
             INSERT INTO charges (request_id, cost_nanos, started_at)
             VALUES ('{charged}', 5850, now());"
        ))
        .await;
    let page = admin.api(&viewer,"GET","/decisions?view=decisions&user=https%3A%2F%2Fissuer%23alice&team=blue&model=model-a&outcome=refused&server=a-primary&reason=budget+1+is+used+up&from=0&until=4102444800",None,StatusCode::OK).await;
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["items"][0]["request_id"], refused);
    let grouped = admin
        .api(
            &viewer,
            "GET",
            "/decisions?view=refusals&team=blue",
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(grouped["refusals"][0]["reason"], "budget");
    assert_eq!(grouped["refusals"][0]["count"], 1);
    let trail = admin
        .api(
            &viewer,
            "GET",
            &format!("/decisions?request_id={charged}"),
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(trail["charges"][0]["request_id"], charged);
    let requests = admin
        .api(
            &viewer,
            "GET",
            "/requests?user=https%3A%2F%2Fissuer%23alice",
            None,
            StatusCode::OK,
        )
        .await;
    let items = requests["items"].as_array().expect("requests");
    assert_eq!(items.len(), 2, "{requests}");
    assert_eq!(items[0]["request_id"], refused);
    assert_eq!(items[0]["outcome"], "refused");
    assert_eq!(items[0]["last_decision"]["status"], 429);
    assert_eq!(items[0]["last_decision"]["point"], "server");
    assert_eq!(items[0]["cost"], Value::Null);
    assert_eq!(items[1]["request_id"], charged);
    assert_eq!(items[1]["outcome"], "allowed");
    assert_eq!(items[1]["cost"], "0.00000585");
    let team = admin
        .api(&viewer, "GET", "/requests?team=blue", None, StatusCode::OK)
        .await;
    assert_eq!(team["items"].as_array().expect("requests").len(), 3);

    // Model lists record their decisions at point `list` under the request's id: a refused list
    // makes the request refused; a served list, even with a model hidden, leaves it allowed.
    let (list_refused, list_served) = (
        "00000000000000000000000000000002",
        "00000000000000000000000000000003",
    );
    admin
        .database
        .execute(&format!(
            "INSERT INTO audit_log (recorded_at, request_id, point, user_id, team_id, model,
                                    allowed, status, reason)
             VALUES (now(), '{list_refused}', 'gateway', 'https://issuer#carol', 'red', NULL,
                     true, 200, 'allowed'),
                    (now(), '{list_refused}', 'list', 'https://issuer#carol', 'red', NULL,
                     false, 405, 'the model list request does not read the list'),
                    (now(), '{list_served}', 'gateway', 'https://issuer#carol', 'red', NULL,
                     true, 200, 'allowed'),
                    (now(), '{list_served}', 'list', 'https://issuer#carol', 'red', 'model-a',
                     true, 200, 'shown in the model list'),
                    (now(), '{list_served}', 'list', 'https://issuer#carol', 'red', 'model-b',
                     false, 200, 'hidden from the model list');"
        ))
        .await;
    let lists = admin
        .api(
            &viewer,
            "GET",
            "/requests?user=https%3A%2F%2Fissuer%23carol",
            None,
            StatusCode::OK,
        )
        .await;
    let outcomes: Vec<(&str, &str, i64)> = lists["items"]
        .as_array()
        .expect("requests")
        .iter()
        .map(|item| {
            (
                item["request_id"].as_str().expect("an id"),
                item["outcome"].as_str().expect("an outcome"),
                item["last_decision"]["status"].as_i64().expect("a status"),
            )
        })
        .collect();
    assert_eq!(
        outcomes,
        [
            (list_served, "allowed", 200),
            (list_refused, "refused", 405)
        ]
    );
    assert_eq!(lists["items"][1]["last_decision"]["point"], "list");

    let decisions = admin
        .api(
            &viewer,
            "GET",
            &format!("/decisions?request_id={refused}"),
            None,
            StatusCode::OK,
        )
        .await;
    let points: Vec<(&str, i64)> = decisions["items"]
        .as_array()
        .expect("decisions")
        .iter()
        .map(|item| {
            (
                item["point"].as_str().expect("point"),
                item["status"].as_i64().expect("status"),
            )
        })
        .collect();
    assert_eq!(points, [("gateway", 200), ("server", 429)]);
    let by_caller = admin
        .api(
            &viewer,
            "GET",
            "/decisions?user=https%3A%2F%2Fissuer%23alice&limit=1",
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(
        by_caller["items"].as_array().expect("decisions").len(),
        2,
        "the latest request's two decisions"
    );
    let (status, _, _) = admin
        .send(
            "GET",
            &format!("{API}/requests?user=a&team=b"),
            Some(&viewer),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_history_keeps_each_requests_decisions_together() {
    let admin = Admin::start().await;
    let viewer = admin.token("vic", &["gateway-viewer"]);
    let model = "00000000000000000000000000000001";
    let call = "00000000000000000000000000000002";
    let list = "00000000000000000000000000000003";
    let refused = "00000000000000000000000000000004";
    admin
        .database
        .pool
        .get()
        .await
        .expect("connection")
        .execute(
            "INSERT INTO audit_log (recorded_at, request_id, point, user_id, team_id, model,
                                server_label, tool, action, allowed, status, reason, policy_version)
         VALUES (now(), $1, 'gateway', 'alice', 'blue', 'model-a', NULL, NULL,
                 'chat', true, 200, 'allowed', 'v1'),
                (now(), $1, 'server', 'alice', 'blue', 'model-a', 'primary', NULL,
                 'chat', true, 200, 'allowed', 'v1'),
                (now(), $2, 'mcp', 'alice', 'blue', NULL, 'tickets', 'read',
                 'tools/call', true, 200, 'allowed', 'v1'),
                (now(), $3, 'mcp_list', 'alice', 'blue', NULL, 'tickets', 'create',
                 'tools/list', false, 200, 'hidden', 'v2'),
                (now(), $3, 'mcp_list', 'alice', 'blue', NULL, 'tickets', 'close',
                 'tools/list', false, 200, 'hidden', 'v2'),
                (now(), $4, 'mcp', 'bob', 'blue', NULL, 'tickets', 'close',
                 'tools/call', false, 403, 'refused', 'v2')",
            &[&model, &call, &list, &refused],
        )
        .await
        .expect("history");

    let get = async |path: &str| admin.api(&viewer, "GET", path, None, StatusCode::OK).await;
    let first = get("/requests?team=blue&limit=2").await;
    let items = first["items"].as_array().expect("requests");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["request_id"], refused);
    assert_eq!(items[0]["outcome"], "refused");
    assert_eq!(items[0]["gateway"], Value::Null);
    assert_eq!(items[0]["last_decision"]["tool"], "close");
    assert_eq!(items[0]["last_decision"]["status"], 403);
    assert_eq!(items[1]["request_id"], list);
    assert_eq!(items[1]["outcome"], "allowed");
    assert_eq!(items[1]["last_decision"]["allowed"], false);
    let before = &first["next_before"];
    let next = get(&format!("/requests?team=blue&before={before}")).await;
    assert_eq!(next["items"].as_array().expect("requests").len(), 2);
    assert_eq!(next["items"][0]["request_id"], call);
    assert_eq!(next["items"][0]["outcome"], "allowed");
    assert_eq!(next["items"][1]["request_id"], model);
    assert_eq!(next["items"][1]["gateway"]["allowed"], true);
    let by_user = get("/requests?user=alice").await;
    assert_eq!(by_user["items"].as_array().expect("requests").len(), 3);

    let tools = get("/decisions?user=alice&limit=1").await;
    assert_eq!(tools, get(&format!("/decisions?request_id={list}")).await);
    let rows = tools["items"].as_array().expect("tools");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], *before);
    assert_eq!(rows[0]["tool"], "create");
    assert_eq!(rows[1]["tool"], "close");
    for tool in rows {
        assert_eq!(tool["point"], "mcp_list");
        assert_eq!(tool["action"], "tools/list");
        assert_eq!(tool["allowed"], false);
    }
    let page = get(&format!("/decisions?team=blue&before={before}&limit=2")).await;
    let rows = page["items"].as_array().expect("decisions");
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["request_id"], call);
    assert_eq!(rows[1]["point"], "gateway");
    assert_eq!(rows[2]["point"], "server");
    assert_eq!(rows[2]["tool"], Value::Null);
    for (id, tool, allowed, version) in
        [(call, "read", true, "v1"), (refused, "close", false, "v2")]
    {
        let result = get(&format!("/decisions?request_id={id}")).await;
        let decision = &result["items"][0];
        assert_eq!(decision["point"], "mcp");
        assert_eq!(decision["server"], "tickets");
        assert_eq!(decision["tool"], tool);
        assert_eq!(decision["action"], "tools/call");
        assert_eq!(decision["allowed"], allowed);
        assert_eq!(decision["policy_version"], version);
        assert!(decision.get("arguments").is_none() && decision.get("result").is_none());
    }
}

/// What a review says of one tool, for comparing: state, change, rejected before, withheld.
fn standing(review: &Value) -> Value {
    json!([
        review["state"],
        review["change"],
        review["rejected_before"],
        review["withheld"]
    ])
}

/// Tool definitions are recorded and stay usable by default. An admin decides only what they saw,
/// a rejection lasts until an admin approves, a decision can be reversed, one action approves a
/// server's whole pending set, and the mode changes at once without touching a decision; through
/// the admin API and the example command, each change recorded with who made it.
#[tokio::test(flavor = "multi_thread")]
async fn an_admin_reviews_tool_definitions_and_chooses_how_strictly() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    use companion::mcp::Records;
    use companion::mcp::reviews::{Definition, Reviewed, Reviews, Withheld};

    let admin = Admin::start().await;
    let token = admin.token("ada", &["gateway-admin"]);
    let metrics = std::sync::Arc::new(companion::metrics::Metrics::default());
    let records = Records {
        pool: admin.database.pool.clone(),
        reviews: Default::default(),
        metrics: metrics.clone(),
    };
    for (method, path, body) in [
        ("GET", "/tool-reviews/invalid", None),
        ("GET", "/tool-reviews?state=lost", None),
        ("POST", "/tool-reviews/9223372036854775808/approve", None),
        ("POST", "/tool-reviews/invalid/reject", None),
        (
            "PATCH",
            "/tool-review-modes",
            Some(json!({"mode": "strict", "version": "any"})),
        ),
        (
            "PATCH",
            "/tool-review-modes",
            Some(json!({"server": "", "mode": "off", "version": "any"})),
        ),
    ] {
        let response = admin
            .api(&token, method, path, body, StatusCode::BAD_REQUEST)
            .await;
        assert_eq!(response["error"]["type"], "invalid");
    }
    // A change that does not name the modes it was decided on is refused, also one that only
    // removes a choice, and the answer says where to read them.
    for mode in ["off", "inherit"] {
        let response = admin
            .api(
                &token,
                "PATCH",
                "/tool-review-modes",
                Some(json!({"mode": mode})),
                StatusCode::BAD_REQUEST,
            )
            .await;
        let error = &response["error"];
        assert_eq!(error["type"], "invalid");
        let message = error["message"].as_str().expect("a message");
        assert!(message.contains("GET /tool-review-modes"), "{message}");
    }
    let run = |args: &[&str]| {
        let mut child = Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../examples/clients/mcp-review.py"
            ))
            .args(["--url", &admin.base])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start CLI");
        writeln!(child.stdin.take().unwrap(), "{token}").expect("send token");
        child.wait_with_output().expect("CLI")
    };
    let cli = |args: &[&str]| {
        let output = run(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).expect("review")
    };
    let list = async |server: &str, tools: &[&Value]| -> Vec<Reviewed> {
        let mut values: Vec<Value> = tools.iter().map(|tool| (*tool).clone()).collect();
        let names: Vec<String> = tools
            .iter()
            .map(|tool| tool["name"].as_str().expect("name").to_owned())
            .collect();
        let definitions: Vec<_> = values
            .iter_mut()
            .zip(&names)
            .map(|(value, name)| Definition::new(server, name, value))
            .collect();
        records.review(&definitions).await.expect("review")
    };
    let withheld = async || records.withheld("docs", "search").await.expect("review");
    let set_mode = |server: Option<&str>, mode: &str| {
        let modes = cli(&["modes"]);
        let version = modes["version"].as_str().expect("version");
        let mut args = vec!["mode", mode, version];
        args.extend(server.iter().flat_map(|server| ["--server", server]));
        cli(&args)
    };
    let first = json!({
        "name": "search", "description": "Search", "inputSchema": {"type": "object"}
    });

    // By default a tool nobody has listed is usable, and so is one nobody has reviewed.
    assert_eq!(withheld().await, None);
    assert_eq!(list("docs", &[&first]).await, [Reviewed::AsListed]);
    assert_eq!(withheld().await, None);
    let pending = cli(&["pending"]);
    assert_eq!(
        standing(&pending["items"][0]),
        json!(["pending", "new", false, null])
    );
    let id = pending["items"][0]["id"].to_string();
    list("docs", &[&first]).await;
    assert_eq!(
        cli(&["pending"]),
        pending,
        "the same definition is one review"
    );
    let comparison = cli(&["compare", &id]);
    assert_eq!(comparison["definition"], first);
    assert!(comparison["last_approved"].is_null());
    assert_eq!(cli(&["approve", &id])["state"], "approved");

    // A change is a new review, compared with what was approved. A decision about the version
    // seen before is refused.
    let mut reworded = first.clone();
    reworded["description"] = json!("Different wording");
    assert_eq!(list("docs", &[&reworded]).await, [Reviewed::AsListed]);
    let review = cli(&["pending"])["items"][0].clone();
    assert_eq!(
        standing(&review),
        json!(["pending", "wording", false, null])
    );
    let stale = review["id"].to_string();
    assert_ne!(stale, id);
    let mut changed = reworded.clone();
    changed["inputSchema"]["required"] = json!(["query"]);
    assert_eq!(list("docs", &[&changed]).await, [Reviewed::AsListed]);
    let refused = run(&["approve", &stale]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("Nothing changed"));
    let review = cli(&["pending"])["items"][0].clone();
    assert_eq!(
        standing(&review),
        json!(["pending", "behaviour", false, null])
    );
    let changed_id = review["id"].to_string();
    let comparison = cli(&["compare", &changed_id]);
    assert_eq!(comparison["last_approved"], first);
    assert_eq!(comparison["definition"], changed);

    // A rejection stops the tool, also when the server changes it again or returns to the
    // approved definition, until an admin approves.
    let rejected = Reviewed::Withheld(Withheld::Rejected);
    assert_eq!(cli(&["reject", &changed_id])["withheld"], "rejected");
    assert_eq!(withheld().await, Some(Withheld::Rejected));
    for definition in [&changed, &reworded, &first] {
        assert_eq!(
            list("docs", &[definition]).await,
            std::slice::from_ref(&rejected)
        );
        assert_eq!(withheld().await, Some(Withheld::Rejected));
    }
    let listed = cli(&["rejected", "--server", "docs"]);
    assert_eq!(
        standing(&listed["items"][0]),
        json!(["pending", "wording", true, "rejected"])
    );
    assert_eq!(cli(&["modes"])["servers"][0]["rejected"], 1);
    let again = listed["items"][0]["id"].to_string();
    assert_eq!(cli(&["approve", &again])["state"], "approved");
    assert_eq!(withheld().await, None);

    // A decision can be reversed, by an admin who has seen it.
    let conflict = admin
        .api(
            &token,
            "POST",
            &format!("/tool-reviews/{again}/reject"),
            None,
            StatusCode::CONFLICT,
        )
        .await;
    let current = &conflict["error"]["current"];
    assert_eq!(current["state"], "approved");
    let version = current["version"].to_string();
    let rejected_at = cli(&["reject", "--version", &version, &again])["version"].to_string();
    assert_eq!(withheld().await, Some(Withheld::Rejected));
    let approved = cli(&["approve", "--version", &rejected_at, &again]);
    assert_eq!(approved["state"], "approved");
    assert_eq!(withheld().await, None);
    // Someone rejects it again. The first rejection was seen, this one was not.
    let version = approved["version"].to_string();
    cli(&["reject", "--version", &version, &again]);
    let stale = run(&["approve", "--version", &rejected_at, &again]);
    assert!(!stale.status.success(), "the newer rejection stays");
    assert_eq!(withheld().await, Some(Withheld::Rejected));
    let newest = cli(&["compare", &again])["version"].to_string();
    cli(&["approve", "--version", &newest, &again]);
    assert_eq!(withheld().await, None);

    // Where approval is required: other text stands back for the approved one, another schema
    // waits, and what the approved definition said needs no second approval. The changes of mode
    // apply to the next request and leave the decisions alone.
    let mode = set_mode(None, "require");
    assert_eq!(
        mode,
        json!({"server": null, "mode": "require", "source": "admin"})
    );
    assert_eq!(list("docs", &[&first]).await, [Reviewed::AsListed]);
    let mut spaced = first.clone();
    spaced["description"] = json!(" Search\n");
    spaced["icons"] = json!([{"src": "https://docs.example/icon.png"}]);
    assert_eq!(list("docs", &[&spaced]).await, [Reviewed::AsListed]);
    assert_eq!(cli(&["pending"])["items"], json!([]));
    assert_eq!(
        list("docs", &[&reworded]).await,
        [Reviewed::AsApproved(first.clone())]
    );
    assert_eq!(withheld().await, None);
    let waiting = Reviewed::Withheld(Withheld::AwaitingReview);
    assert_eq!(
        list("docs", &[&changed]).await,
        std::slice::from_ref(&waiting)
    );
    assert_eq!(withheld().await, Some(Withheld::AwaitingReview));
    assert_eq!(list("docs", &[&first]).await, [Reviewed::AsListed]);
    assert_eq!(cli(&["pending"])["items"], json!([]));
    assert_eq!(
        list("docs", &[&changed, &first]).await,
        [waiting.clone(), waiting.clone()],
        "a list that repeats a name is judged by the definition nobody approved"
    );
    // A change made on an old view of the modes is refused, also when the mode it would replace is
    // the same again: what `inherit` leads to has changed meanwhile.
    set_mode(Some("docs"), "require");
    let shown = cli(&["modes"])["version"].clone();
    set_mode(Some("docs"), "inherit");
    set_mode(None, "off");
    set_mode(Some("docs"), "require");
    let inherit = async |version: &Value, status| {
        let body = json!({"server": "docs", "mode": "inherit", "version": version});
        admin
            .api(&token, "PATCH", "/tool-review-modes", Some(body), status)
            .await
    };
    let conflict = inherit(&shown, StatusCode::CONFLICT).await;
    assert_eq!(conflict["error"]["current"]["mode"], "require");
    let shown = cli(&["modes"])["version"].clone();
    assert_eq!(inherit(&shown, StatusCode::OK).await["mode"], "off");
    assert_eq!(set_mode(None, "inherit")["source"], "default");
    assert_eq!(list("docs", &[&changed]).await, [Reviewed::AsListed]);

    // One server can differ from the rest, and `off` records nothing and applies no decision.
    let tools: Vec<Value> = (0..3)
        .map(|n| json!({"name": format!("tool{n}"), "inputSchema": {"type": "object"}}))
        .collect();
    let tools: Vec<&Value> = tools.iter().collect();
    set_mode(Some("tickets"), "off");
    assert_eq!(list("tickets", &tools).await, vec![Reviewed::AsListed; 3]);
    assert_eq!(cli(&["pending", "--server", "tickets"])["pending_count"], 0);
    set_mode(Some("tickets"), "require");
    assert_eq!(list("tickets", &tools).await, vec![waiting.clone(); 3]);
    let modes = cli(&["modes"]);
    let set = cli(&["pending", "--server", "tickets"])["pending_set"].clone();
    assert_eq!(modes["mode"], "record");
    assert_eq!(
        modes["servers"][1],
        json!({"server": "tickets", "mode": "require", "source": "admin", "pending": 3,
               "pending_set": set, "approved": 0, "rejected": 0, "needs_approval": 3})
    );

    // One action approves the whole pending set, but only the set that was shown.
    let shown = cli(&["pending", "--server", "tickets"]);
    let set = shown["pending_set"].as_str().expect("a set").to_owned();
    let page = admin
        .api(
            &token,
            "GET",
            "/tool-reviews?server=tickets&limit=2",
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(page["items"].as_array().map(Vec::len), Some(2));
    assert_eq!(page["pending_set"], set, "each page names the whole set");
    let mut later = tools.clone();
    let another = json!({"name": "tool3", "inputSchema": {"type": "object"}});
    later.push(&another);
    list("tickets", &later).await;
    assert!(!run(&["approve-all", "tickets", &set]).status.success());
    assert_eq!(list("tickets", &later).await, vec![waiting; 4]);
    let shown = cli(&["pending", "--server", "tickets"]);
    let set = shown["pending_set"].as_str().expect("a set");
    assert_eq!(
        cli(&["approve-all", "tickets", set]),
        json!({"server": "tickets", "approved": 4})
    );
    assert_eq!(list("tickets", &later).await, vec![Reviewed::AsListed; 4]);
    assert_eq!(
        cli(&["modes"])["servers"][0]["pending"],
        1,
        "docs is left alone"
    );
    set_mode(Some("docs"), "off");
    let docs_id = cli(&["pending", "--server", "docs"])["items"][0]["id"].to_string();
    assert_eq!(cli(&["reject", &docs_id])["withheld"], json!(null));
    assert_eq!(withheld().await, None);
    set_mode(Some("docs"), "inherit");
    assert_eq!(withheld().await, Some(Withheld::Rejected));
    // Choosing what already applies changes nothing and is not recorded.
    set_mode(Some("docs"), "inherit");

    // Each decision is recorded under its own review, with who made it and no definition.
    let changes = admin
        .api(
            &token,
            "GET",
            "/changes?target_kind=mcp_tool",
            None,
            StatusCode::OK,
        )
        .await;
    let items = changes["items"].as_array().unwrap();
    assert_eq!(items.len(), 12);
    assert!(
        items
            .iter()
            .all(|item| item["admin"] == admin.admin_id("ada")
                && item["recorded_at"].is_string()
                && item["target_id"].as_str() == Some(&item["after"]["id"].to_string()))
    );
    assert_eq!(
        items
            .iter()
            .filter(
                |item| item["action"] == "mcp_tool.approve" && item["after"]["server"] == "tickets"
            )
            .count(),
        4
    );
    assert_eq!(items[0]["action"], "mcp_tool.reject");
    assert_eq!(
        items[11]["after"]["fingerprint"],
        pending["items"][0]["fingerprint"]
    );
    // An approval that ends a rejection carried over to a later definition says so.
    assert_eq!(items[9]["target_id"], again);
    assert_eq!(items[9]["before"]["state"], "pending");
    assert_eq!(items[9]["before"]["rejected_before"], true);
    assert_eq!(items[9]["after"]["rejected_before"], false);
    assert_eq!(items[11]["before"]["rejected_before"], false);
    assert!(!changes.to_string().contains("description"));
    let changes = admin
        .api(
            &token,
            "GET",
            "/changes?target_kind=mcp_review_mode",
            None,
            StatusCode::OK,
        )
        .await;
    let items = changes["items"].as_array().unwrap();
    assert_eq!(items.len(), 11);
    assert_eq!(items[10]["target_id"], "deployment");
    assert_eq!(items[0]["target_id"], "server:docs");
    assert_eq!(items[10]["before"]["mode"], "record");
    assert_eq!(items[10]["after"]["mode"], "require");
    assert_eq!(items[10]["admin"], admin.admin_id("ada"));
    // An operator can be told of every change to a definition.
    let exported = metrics.encode().expect("metrics");
    for (change, count) in [("new", 4), ("behaviour", 4)] {
        let server = if change == "new" { "tickets" } else { "docs" };
        let line = format!(
            "companion_mcp_tool_changes_total{{server=\"{server}\",change=\"{change}\"}} {count}"
        );
        assert!(exported.contains(&line), "{line}: {exported}");
    }
}

/// While a definition cannot be recorded, nobody loses a tool they were not refused: the list is
/// answered, and only a server that requires approval holds the changed tool back, from calls too.
/// The other definitions of the list are recorded.
#[tokio::test(flavor = "multi_thread")]
async fn a_definition_that_cannot_be_recorded_keeps_no_tool_from_callers() {
    use companion::config::{ReviewMode, ToolReviewSettings};
    use companion::mcp::Records;
    use companion::mcp::reviews::{Definition, Reviewed, Reviews, Withheld};

    let database = Database::migrated().await;
    database
        .execute(
            "ALTER TABLE mcp_tool_reviews ADD CHECK (definition NOT LIKE '%unstorable%');
             CREATE FUNCTION cut_off() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 PERFORM pg_terminate_backend(pg_backend_pid());
                 RETURN NEW;
             END $$;
             CREATE TRIGGER cut_off BEFORE UPDATE ON mcp_tool_reviews
                 FOR EACH ROW WHEN (NEW.definition LIKE '%breaking%') EXECUTE FUNCTION cut_off();",
        )
        .await;
    for (mode, expected) in [
        (ReviewMode::Record, Reviewed::AsListed),
        (
            ReviewMode::Require,
            Reviewed::Withheld(Withheld::AwaitingReview),
        ),
    ] {
        let records = Records {
            pool: database.pool.clone(),
            reviews: ToolReviewSettings {
                mode: Some(mode),
                ..Default::default()
            },
            metrics: Default::default(),
        };
        let server = mode.name();
        let mut values: Vec<Value> = (0..20)
            .map(|n| json!({"description": if n == 13 { "unstorable" } else { "Reads" }}))
            .collect();
        let names: Vec<String> = (0..20).map(|n| format!("tool{n}")).collect();
        let definitions: Vec<_> = values
            .iter_mut()
            .zip(&names)
            .map(|(value, name)| Definition::new(server, name, value))
            .collect();
        let reviewed = records
            .review(&definitions)
            .await
            .expect("the list is answered");
        assert_eq!(reviewed, vec![expected.clone(); 20], "{mode:?}");
        let client = database.pool.get().await.expect("connection");
        let recorded: i64 = client
            .query_one(
                "SELECT count(*) FROM mcp_tool_reviews WHERE server = $1",
                &[&server],
            )
            .await
            .expect("count")
            .get(0);
        assert_eq!(recorded, 19, "{mode:?}");
        // Neither does a tool approved before reach callers with a change that nobody could review,
        // and an approval of what was recorded earlier does not change that.
        let approve = "UPDATE mcp_tool_reviews SET state = 'approved', last_approved = definition";
        database.execute(approve).await;
        let list = async |mut value: Value| {
            let definition = [Definition::new(server, "tool0", &mut value)];
            let reviewed = records.review(&definition).await.expect("answered");
            let called = records.withheld(server, "tool0").await.expect("answered");
            (reviewed[0].clone(), called)
        };
        let stopped = (mode == ReviewMode::Require).then_some(Withheld::AwaitingReview);
        let changed = || json!({"inputSchema": {"const": "unstorable"}});
        assert_eq!(list(changed()).await, (expected.clone(), stopped));
        database.execute(approve).await;
        let called = records.withheld(server, "tool0").await.expect("answered");
        assert_eq!(called, stopped);
        // It holds as well where approval is required only from now on.
        let requiring = Records {
            pool: database.pool.clone(),
            reviews: ToolReviewSettings {
                mode: Some(ReviewMode::Require),
                ..Default::default()
            },
            metrics: Default::default(),
        };
        let called = requiring.withheld(server, "tool0").await.expect("answered");
        assert_eq!(called, Some(Withheld::AwaitingReview), "{mode:?}");
        // The next list that is recorded settles it.
        let reads = || json!({"description": "Reads"});
        assert_eq!(list(reads()).await, (Reviewed::AsListed, None));
        // A change of text alone stops nothing, but one of behaviour on top of it does. Where
        // approval is required, callers see the approved text.
        let shown = match mode {
            ReviewMode::Require => Reviewed::AsApproved(reads()),
            _ => Reviewed::AsListed,
        };
        assert_eq!(
            list(json!({"description": "unstorable"})).await,
            (shown, None)
        );
        list(json!({"description": "Reads more"})).await;
        assert_eq!(list(changed()).await, (expected.clone(), stopped));
        assert_eq!(list(reads()).await, (Reviewed::AsListed, None));
        // Approving the first definition of a tool does not release a change shown since.
        let first = json!({"description": "First"}).to_string();
        let insert = "INSERT INTO mcp_tool_reviews (server, tool, fingerprint, definition)
                      VALUES ($1, 'fresh', 'first', $2)";
        client
            .execute(insert, &[&server, &first])
            .await
            .expect("a review");
        let mut fresh = changed();
        let fresh = [Definition::new(server, "fresh", &mut fresh)];
        let reviewed = records.review(&fresh).await.expect("answered");
        assert_eq!(reviewed[0], expected, "{mode:?}");
        database.execute(approve).await;
        let called = records.withheld(server, "fresh").await.expect("answered");
        assert_eq!(called, stopped);
        // The same holds when the connection breaks while the change is recorded.
        assert_eq!(list(reads()).await, (Reviewed::AsListed, None));
        let breaking = json!({"inputSchema": {"const": "breaking"}});
        assert_eq!(list(breaking).await, (expected.clone(), stopped));
        // Of several definitions of one name, callers see at most one.
        let mut values = [
            json!({"description": "unstorable"}),
            json!({"description": "unstorable too"}),
        ];
        let repeats = values
            .each_mut()
            .map(|value| Definition::new(server, "new", value));
        let reviewed = records.review(&repeats).await.expect("answered");
        let first = match mode {
            ReviewMode::Require => expected.clone(),
            _ => Reviewed::Repeated,
        };
        assert_eq!(reviewed, [first, expected], "{mode:?}");
    }
}

/// A change that cannot be recorded is held back as well when, just before that shows, an admin
/// approves the earlier definition or another instance records the change. List and call agree,
/// and the next list that is recorded settles it.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_that_cannot_be_recorded_is_compared_with_what_is_recorded_by_then() {
    use companion::config::{ReviewMode, ToolReviewSettings};
    use companion::mcp::Records;
    use companion::mcp::reviews::{Definition, Reviewed, Reviews, Withheld};

    let database = Database::migrated().await;
    let first = r#"{"inputSchema":{"const":1}}"#;
    database
        .execute(&format!(
            "ALTER TABLE mcp_tool_reviews ADD CHECK (definition NOT LIKE '%unstorable%');
             INSERT INTO mcp_tool_reviews
                 (server, tool, fingerprint, definition, state, last_approved)
             VALUES ('docs', 'pending', 'a', '{first}', 'pending', NULL),
                    ('docs', 'approved', 'a', '{first}', 'approved', '{first}')"
        ))
        .await;
    let records = Records {
        pool: database.pool.clone(),
        reviews: ToolReviewSettings {
            mode: Some(ReviewMode::Require),
            ..Default::default()
        },
        metrics: Default::default(),
    };
    let list = async |tool: &str, mut value: Value| {
        let reviewed = records
            .review(&[Definition::new("docs", tool, &mut value)])
            .await
            .expect("answered");
        let called = records.withheld("docs", tool).await.expect("answered");
        (reviewed[0].clone(), called)
    };
    let waits = Withheld::AwaitingReview;
    for (tool, meanwhile) in [
        ("pending", "state = 'approved', last_approved = definition"),
        (
            "approved",
            r#"id = DEFAULT, state = 'pending', fingerprint = 'b',
               definition = '{"inputSchema":{"const":2}}'"#,
        ),
    ] {
        let mut client = database.pool.get().await.expect("connection");
        let change = client.transaction().await.expect("transaction");
        change
            .batch_execute(&format!(
                "UPDATE mcp_tool_reviews SET {meanwhile} WHERE tool = '{tool}'"
            ))
            .await
            .expect("the change made meanwhile");
        let changed = json!({"inputSchema": {"const": 2}, "description": "unstorable"});
        let commit = async {
            wait_for_a_blocked_statement(&database).await;
            change.commit().await.expect("committed");
        };
        let (answer, ()) = tokio::join!(list(tool, changed), commit);
        assert_eq!(answer, (Reviewed::Withheld(waits), Some(waits)), "{tool}");
        let first = serde_json::from_str(first).expect("a definition");
        assert_eq!(
            list(tool, first).await,
            (Reviewed::AsListed, None),
            "{tool}"
        );
    }
}

/// A list keeps its connection until its changes are recorded. If it gave the connection back in
/// between, another request could take it, and the change would go unrecorded.
#[tokio::test(flavor = "multi_thread")]
async fn a_list_records_its_changes_when_every_other_connection_is_wanted() {
    use companion::mcp::Records;
    use companion::mcp::reviews::{Definition, Reviewed, Reviews};
    use deadpool_postgres::Timeouts;

    let database = Database::migrated().await;
    let url = database.url.parse().expect("url");
    let records = Records {
        pool: companion::db::pool(url, 1).expect("pool"),
        reviews: Default::default(),
        metrics: Default::default(),
    };
    let mut value = json!({"description": "Search"});
    let definitions = [Definition::new("docs", "search", &mut value)];
    let (answered, answer) = tokio::sync::oneshot::channel();
    let list = async {
        let reviewed = records.review(&definitions).await.expect("answered");
        answered.send(()).expect("still waiting");
        reviewed
    };
    // Waits for the only connection as long as it takes, and keeps it until the list is answered.
    let other = async {
        let client = records.pool.timeout_get(&Timeouts::new()).await;
        let _held = client.expect("connection");
        answer.await.expect("answered");
    };
    let (reviewed, ()) = tokio::join!(biased; list, other);
    assert_eq!(reviewed, [Reviewed::AsListed]);
    let recorded = "SELECT count(*) FROM mcp_tool_reviews WHERE tool = 'search'";
    let client = database.pool.get().await.expect("connection");
    let count: i64 = client.query_one(recorded, &[]).await.expect("count").get(0);
    assert_eq!(count, 1);
}

/// The answer to a commit can get lost: recording fails, yet the change is stored. Callers then get
/// what the review shows, as if recording had succeeded. The test stores the change on another
/// connection and refuses only the statement that records, once it has waited for that change.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_that_was_stored_although_recording_failed_is_shown_as_stored() {
    use companion::config::{ReviewMode, ToolReviewSettings};
    use companion::mcp::Records;
    use companion::mcp::reviews::{Definition, Reviewed, Reviews, Withheld};

    let database = Database::migrated().await;
    let list = async |mode: ReviewMode, tool: &str, listed: &[Value]| {
        let records = Records {
            pool: database.pool.clone(),
            reviews: ToolReviewSettings {
                mode: Some(mode),
                ..Default::default()
            },
            metrics: Default::default(),
        };
        let mut listed = listed.to_vec();
        let definitions: Vec<_> = listed
            .iter_mut()
            .map(|value| Definition::new(mode.name(), tool, value))
            .collect();
        let reviewed = records.review(&definitions).await.expect("answered");
        let called = records.withheld(mode.name(), tool).await.expect("answered");
        (reviewed, called)
    };
    let approved = json!({"description": "Reads", "inputSchema": {"const": 1}});
    let reworded = json!({"description": "Reads more", "inputSchema": {"const": 1}});
    let changed = json!({"description": "Reads", "inputSchema": {"const": 2}});
    let waits = Withheld::AwaitingReview;
    let held_back = Reviewed::Withheld(waits);
    let cases = [
        (
            "changed",
            vec![changed.clone()],
            vec![Reviewed::AsListed],
            (vec![held_back.clone()], Some(waits)),
        ),
        (
            "reworded",
            vec![reworded],
            vec![Reviewed::AsListed],
            (vec![Reviewed::AsApproved(approved.clone())], None),
        ),
        // The review shows the changed one of the two, although the other is listed last.
        (
            "twice",
            vec![changed.clone(), approved.clone()],
            vec![Reviewed::AsListed, Reviewed::Repeated],
            (vec![held_back.clone(); 2], Some(waits)),
        ),
        // Nothing was recorded when the list was read, and another list stored the other one.
        (
            "first",
            vec![approved.clone(), changed],
            vec![Reviewed::AsListed, Reviewed::Repeated],
            (vec![held_back; 2], Some(waits)),
        ),
    ];
    let modes = [ReviewMode::Record, ReviewMode::Require];

    // What the companion itself stores for each change, taken back again. It is listed the other way
    // round here, which matters only to a tool that was never approved.
    for mode in modes {
        for (tool, _, _, _) in &cases {
            list(mode, tool, std::slice::from_ref(&approved)).await;
        }
    }
    database
        .execute(
            "UPDATE mcp_tool_reviews SET state = 'approved', last_approved = definition;
             DELETE FROM mcp_tool_reviews WHERE tool = 'first';
             CREATE TABLE earlier AS SELECT * FROM mcp_tool_reviews",
        )
        .await;
    for mode in modes {
        for (tool, listed, _, _) in &cases {
            let reversed: Vec<Value> = listed.iter().rev().cloned().collect();
            list(mode, tool, &reversed).await;
        }
    }
    let copy = |source: &str| {
        format!(
            "UPDATE mcp_tool_reviews AS review
             SET id = DEFAULT, state = source.state, definition = source.definition,
                 fingerprint = source.fingerprint, compared = source.compared,
                 content = source.content, wording_only = source.wording_only,
                 change_not_recorded = source.change_not_recorded
             FROM {source} AS source
             WHERE review.server = source.server AND review.tool = source.tool"
        )
    };
    database
        .execute(&format!(
            "CREATE TABLE stored AS SELECT * FROM mcp_tool_reviews;
             {};
             DELETE FROM mcp_tool_reviews WHERE tool = 'first';
             CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 RAISE EXCEPTION 'the answer is lost' USING ERRCODE = 'connection_failure';
             END $$;
             CREATE TRIGGER refuse BEFORE UPDATE ON mcp_tool_reviews
                 FOR EACH ROW WHEN (current_query() LIKE 'INSERT INTO mcp_tool_reviews%')
                 EXECUTE FUNCTION refuse();",
            copy("earlier")
        ))
        .await;

    for mode in modes {
        for (tool, listed, in_record, in_require) in &cases {
            let mut client = database.pool.get().await.expect("connection");
            let change = client.transaction().await.expect("transaction");
            change
                .batch_execute(&format!(
                    "{} AND review.server = '{server}' AND review.tool = '{tool}';
                     INSERT INTO mcp_tool_reviews OVERRIDING SYSTEM VALUE
                     SELECT * FROM stored WHERE server = '{server}' AND tool = '{tool}'
                     ON CONFLICT DO NOTHING",
                    copy("stored"),
                    server = mode.name()
                ))
                .await
                .expect("the change is stored");
            let commit = async {
                wait_for_a_blocked_statement(&database).await;
                change.commit().await.expect("committed");
            };
            let (answer, ()) = tokio::join!(list(mode, tool, listed), commit);
            let expected = match mode {
                ReviewMode::Require => in_require.clone(),
                _ => (in_record.clone(), None),
            };
            assert_eq!(answer, expected, "{tool} in {mode:?}");
        }
    }
}

/// A database that accepts no changes is asked once for a whole list, not once for each tool, so
/// the caller is answered quickly.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_that_refuses_every_change_is_not_asked_tool_by_tool() {
    use companion::config::{ReviewMode, ToolReviewSettings};
    use companion::mcp::Records;
    use companion::mcp::reviews::{Definition, Reviewed, Reviews, Withheld};

    let database = Database::migrated().await;
    // A sequence keeps counting when a transaction fails.
    database
        .execute(
            "INSERT INTO mcp_tool_reviews
                 (server, tool, fingerprint, definition, state, last_approved)
             VALUES ('strict', 'edited', 'a', '{\"description\":\"Reads\"}', 'approved',
                     '{\"description\":\"Reads\"}');
             CREATE SEQUENCE attempts;
             CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 PERFORM nextval('attempts');
                 RAISE EXCEPTION 'read-only' USING ERRCODE = 'read_only_sql_transaction';
             END $$;
             CREATE TRIGGER refuse BEFORE INSERT OR UPDATE ON mcp_tool_reviews
                 FOR EACH STATEMENT EXECUTE FUNCTION refuse();",
        )
        .await;
    let records = Records {
        pool: database.pool.clone(),
        reviews: Default::default(),
        metrics: Default::default(),
    };
    let names: Vec<String> = (0..3000).map(|n| format!("tool{n}")).collect();
    let mut values = vec![json!({"description": "Reads"}); names.len()];
    let definitions: Vec<_> = values
        .iter_mut()
        .zip(&names)
        .map(|(value, name)| Definition::new("docs", name, value))
        .collect();
    let reviewed = records.review(&definitions).await.expect("answered");
    assert_eq!(reviewed, vec![Reviewed::AsListed; names.len()]);
    let client = database.pool.get().await.expect("connection");
    let attempts: i64 = client
        .query_one("SELECT last_value FROM attempts", &[])
        .await
        .expect("attempts")
        .get(0);
    assert_eq!(attempts, 1);
    // Where approval is required, callers keep a tool of which only the text changed.
    let records = Records {
        reviews: ToolReviewSettings {
            mode: Some(ReviewMode::Require),
            ..Default::default()
        },
        ..records
    };
    for (changed, expected) in [
        (
            json!({"description": "Reads more"}),
            Reviewed::AsApproved(json!({"description": "Reads"})),
        ),
        (
            json!({"description": "Reads", "inputSchema": {"const": 1}}),
            Reviewed::Withheld(Withheld::AwaitingReview),
        ),
    ] {
        let mut changed = changed;
        let definition = [Definition::new("strict", "edited", &mut changed)];
        let reviewed = records.review(&definition).await.expect("answered");
        assert_eq!(reviewed, [expected]);
    }
}

/// One tool may have another name on another route, with or without its server's name in front.
/// Lists from both take the same review, and once it is recorded they write nothing.
#[tokio::test(flavor = "multi_thread")]
async fn lists_that_name_a_tool_differently_write_nothing() {
    use companion::mcp::Records;
    use companion::mcp::reviews::{Definition, Reviewed, Reviews};

    let database = Database::migrated().await;
    let records = Records {
        pool: database.pool.clone(),
        reviews: Default::default(),
        metrics: Default::default(),
    };
    let client = database.pool.get().await.expect("connection");
    let mut versions = Vec::new();
    for name in ["search", "docs_search", "search", "docs_search"] {
        let mut value = json!({"name": name, "description": "Search"});
        let reviewed = records
            .review(&[Definition::new("docs", "search", &mut value)])
            .await
            .expect("answered");
        assert_eq!(reviewed, [Reviewed::AsListed]);
        // The place of the row and the transaction that last wrote or locked it.
        let row = client
            .query_one(
                "SELECT ctid::text || ' ' || xmin::text || ' ' || xmax::text
                 FROM mcp_tool_reviews",
                &[],
            )
            .await
            .expect("one review");
        versions.push(row.get::<_, String>(0));
    }
    versions.dedup();
    assert_eq!(versions.len(), 1, "{versions:?}");
}

/// Where approval is required, approving a tool under the name one route gives it is enough for
/// the other routes, also when a release without review modes recorded the approval.
#[tokio::test(flavor = "multi_thread")]
async fn an_approval_holds_under_every_name_of_the_tool() {
    use companion::config::{ReviewMode, ToolReviewSettings};
    use companion::mcp::Records;
    use companion::mcp::reviews::{Definition, Reviewed, Reviews};

    let database = Database::migrated().await;
    let records = Records {
        pool: database.pool.clone(),
        reviews: ToolReviewSettings {
            mode: Some(ReviewMode::Require),
            ..Default::default()
        },
        metrics: Default::default(),
    };
    let names = ["search", "docs_search"];
    for (server, [approved, other]) in [("docs", names), ("wiki", [names[1], names[0]])] {
        let mut value = json!({"name": approved, "description": "Search"});
        Definition::new(server, "search", &mut value);
        let client = database.pool.get().await.expect("connection");
        client
            .execute(
                "INSERT INTO mcp_tool_reviews
                     (server, tool, fingerprint, definition, last_approved, state)
                 VALUES ($1, 'search', encode(sha256(convert_to($2, 'UTF8')), 'hex'), $2, $2,
                         'approved')",
                &[&server, &value.to_string()],
            )
            .await
            .expect("an approval by an earlier release");
        for name in [other, approved, other] {
            assert_eq!(
                records.withheld(server, "search").await.expect("asked"),
                None
            );
            value["name"] = json!(name);
            let listed = [Definition::new(server, "search", &mut value)];
            let reviewed = records.review(&listed).await.expect("answered");
            assert_eq!(reviewed, [Reviewed::AsListed], "{name}");
        }
    }
    let client = database.pool.get().await.expect("connection");
    let approved: i64 = client
        .query_one(
            "SELECT count(*) FROM mcp_tool_reviews WHERE state = 'approved'",
            &[],
        )
        .await
        .expect("count")
        .get(0);
    assert_eq!(approved, 2);
}

/// A list may give several tools one name. A change of behaviour in any of them is what review
/// shows and, where approval is required, waits for.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_name_does_not_hide_a_change_of_behaviour() {
    use companion::config::{ReviewMode, ToolReviewSettings};
    use companion::mcp::Records;
    use companion::mcp::reviews::{Definition, Reviewed, Reviews, Withheld};

    let database = Database::migrated().await;
    let records = Records {
        pool: database.pool.clone(),
        reviews: ToolReviewSettings {
            mode: Some(ReviewMode::Require),
            ..Default::default()
        },
        metrics: Default::default(),
    };
    let listed =
        |text: &str, kind: &str| json!({"description": text, "inputSchema": {"type": kind}});
    let review = async |values: &mut [Value]| {
        let definitions: Vec<_> = values
            .iter_mut()
            .map(|value| Definition::new("docs", "search", value))
            .collect();
        records.review(&definitions).await.expect("answered")
    };
    review(&mut [listed("Search", "object")]).await;
    database
        .execute("UPDATE mcp_tool_reviews SET state = 'approved', last_approved = definition")
        .await;
    let waits = Reviewed::Withheld(Withheld::AwaitingReview);
    let answer = review(&mut [
        listed("Search", "string"),
        listed("Edited", "object"),
        listed("Search", "object"),
    ])
    .await;
    assert_eq!(answer, vec![waits.clone(); 3]);
    let answer = review(&mut [listed("Edited", "object"), listed("Search", "object")]).await;
    let approved = Reviewed::AsApproved(listed("Search", "object"));
    // Callers see the approved definition once, not a copy for every repeat.
    assert_eq!(answer, vec![approved, Reviewed::Repeated]);
    // The same list on a route that gives the tool another name is no new review.
    let review_id = async || -> i64 {
        let client = database.pool.get().await.expect("connection");
        client
            .query_one("SELECT id FROM mcp_tool_reviews", &[])
            .await
            .expect("one review")
            .get(0)
    };
    let id = review_id().await;
    let mut renamed = [listed("Edited", "object"), listed("Search", "object")];
    for value in &mut renamed {
        value["name"] = json!("docs_search");
    }
    review(&mut renamed).await;
    assert_eq!(review_id().await, id);
}

/// Waits until a statement in `database` waits for the lock of another transaction.
async fn wait_for_a_blocked_statement(database: &Database) {
    let waiting = behaviour_tests::wait::poll_until(
        Duration::from_secs(10),
        Duration::from_millis(50),
        || {
            let pool = database.pool.clone();
            async move {
                let client = pool.get().await.ok()?;
                let row = client
                    .query_one(
                        "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock'",
                        &[],
                    )
                    .await
                    .ok()?;
                (row.get::<_, i64>(0) > 0).then_some(())
            }
        },
    )
    .await;
    assert!(waiting.is_some(), "no statement waits for a lock");
}

/// Approving everything pending is refused when the set is not the one shown, also when a tool list
/// takes one definition out of the set and adds another while the approval waits for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_set_that_changes_while_it_is_approved_is_not_approved() {
    let admin = Admin::start().await;
    let token = admin.token("ada", &["gateway-admin"]);
    let insert = |tool: &str| {
        format!(
            "INSERT INTO mcp_tool_reviews (server, tool, fingerprint, definition)
             VALUES ('docs', '{tool}', '{tool}', '{{}}')"
        )
    };
    admin.database.execute(&insert("shown")).await;
    let path = "/tool-reviews?server=docs";
    let shown = admin.api(&token, "GET", path, None, StatusCode::OK).await;
    // Another definition becomes pending before the admin decides.
    admin.database.execute(&insert("changed")).await;

    let mut client = admin.database.pool.get().await.expect("connection");
    let list = client.transaction().await.expect("transaction");
    list.batch_execute(&format!(
        "UPDATE mcp_tool_reviews SET state = 'approved' WHERE tool = 'changed'; {}",
        insert("later")
    ))
    .await
    .expect("a tool list that is being recorded");
    let approve = admin.api(
        &token,
        "POST",
        "/tool-reviews/approve-pending",
        Some(json!({"server": "docs", "pending_set": shown["pending_set"]})),
        StatusCode::CONFLICT,
    );
    let commit = async {
        wait_for_a_blocked_statement(&admin.database).await;
        list.commit().await.expect("recorded");
    };
    let (conflict, ()) = tokio::join!(approve, commit);
    assert_eq!(conflict["error"]["current"]["pending_count"], 2);
    let pending = admin.api(&token, "GET", path, None, StatusCode::OK).await;
    let tools: Vec<&Value> = pending["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| &item["tool"])
        .collect();
    assert_eq!(tools, ["later", "shown"], "nothing was approved");
}

/// By default too, a list that repeats a name shows callers only the definition that is there to
/// review, so a server cannot hide a change behind an entry that stays the same.
#[tokio::test(flavor = "multi_thread")]
async fn callers_see_no_repeated_entry_that_review_does_not_show() {
    use companion::config::{ReviewMode, ToolReviewSettings};
    use companion::mcp::Records;
    use companion::mcp::reviews::{Definition, Reviewed, Reviews, Withheld};

    let database = Database::migrated().await;
    let records = Records {
        pool: database.pool.clone(),
        reviews: Default::default(),
        metrics: Default::default(),
    };
    for (first, expected) in [
        ("Search", Reviewed::AsListed),
        ("Something else", Reviewed::Repeated),
    ] {
        // Every list is answered in the same way, however often it comes.
        for _ in 0..2 {
            let mut values = [
                json!({"description": first}),
                json!({"description": "Search"}),
            ];
            let definitions: Vec<_> = values
                .iter_mut()
                .map(|value| Definition::new("docs", "search", value))
                .collect();
            let reviewed = records.review(&definitions).await.expect("answered");
            assert_eq!(reviewed, [expected.clone(), Reviewed::AsListed]);
        }
    }
    let client = database.pool.get().await.expect("connection");
    let shown: String = client
        .query_one("SELECT definition FROM mcp_tool_reviews", &[])
        .await
        .expect("one review")
        .get(0);
    assert_eq!(shown, r#"{"description":"Search"}"#);

    // Where approval is required, approving the definition shown releases no call while the server
    // lists another behaviour under the same name.
    let records = Records {
        reviews: ToolReviewSettings {
            mode: Some(ReviewMode::Require),
            ..Default::default()
        },
        ..records
    };
    let waits = Withheld::AwaitingReview;
    let list = async |schemas: &[i32]| {
        let mut values: Vec<Value> = schemas
            .iter()
            .map(|schema| json!({"inputSchema": {"const": schema}}))
            .collect();
        let definitions: Vec<_> = values
            .iter_mut()
            .map(|value| Definition::new("docs", "write", value))
            .collect();
        let reviewed = records.review(&definitions).await.expect("answered");
        let called = records.withheld("docs", "write").await.expect("answered");
        (reviewed, called)
    };
    for _ in 0..2 {
        let held_back = (vec![Reviewed::Withheld(waits); 2], Some(waits));
        assert_eq!(list(&[1, 2]).await, held_back);
        database
            .execute("UPDATE mcp_tool_reviews SET state = 'approved', last_approved = definition")
            .await;
        let called = records.withheld("docs", "write").await.expect("answered");
        assert_eq!(called, Some(waits));
    }
    assert_eq!(list(&[1]).await, (vec![Reviewed::AsListed], None));
}

/// Lists that arrive together, with the same tools in different orders and versions while an admin
/// approves them all, take turns: every list is answered with every tool, and no recording fails.
#[tokio::test(flavor = "multi_thread")]
async fn tool_lists_at_the_same_time_do_not_stop_each_other() {
    use companion::mcp::Records;
    use companion::mcp::reviews::{Definition, Reviewed, Reviews};

    let admin = Admin::start().await;
    let token = admin.token("ada", &["gateway-admin"]);
    let metrics = std::sync::Arc::new(companion::metrics::Metrics::default());
    let names: Vec<String> = (0..200).map(|n| format!("tool{n}")).collect();
    let lists = (0..8).map(|list| {
        let (pool, names) = (admin.database.pool.clone(), names.clone());
        let metrics = metrics.clone();
        tokio::spawn(async move {
            let records = Records {
                pool,
                reviews: Default::default(),
                metrics,
            };
            for round in 0..5 {
                let mut values: Vec<Value> = names
                    .iter()
                    .map(|name| json!({"name": name, "description": format!("{list} {round}")}))
                    .collect();
                let mut definitions: Vec<_> = values
                    .iter_mut()
                    .zip(&names)
                    .map(|(value, name)| Definition::new("docs", name, value))
                    .collect();
                definitions.rotate_left(list * 20);
                let reviewed = records.review(&definitions).await.expect("answered");
                assert_eq!(reviewed, vec![Reviewed::AsListed; names.len()]);
            }
        })
    });
    let lists: Vec<_> = lists.collect();
    // Approves until the lists are over and everything they recorded is approved.
    let mut approved = 0;
    loop {
        let over = lists.iter().all(tokio::task::JoinHandle::is_finished);
        let path = "/tool-reviews?server=docs&limit=1";
        let shown = admin.api(&token, "GET", path, None, StatusCode::OK).await;
        let body = json!({"server": "docs", "pending_set": shown["pending_set"]});
        let (status, answer, _) = admin
            .send(
                "POST",
                &format!("{API}/tool-reviews/approve-pending"),
                Some(&token),
                Some(body),
            )
            .await;
        assert!(
            [StatusCode::OK, StatusCode::CONFLICT].contains(&status),
            "{answer}"
        );
        approved += answer["approved"].as_u64().unwrap_or(0);
        if over {
            assert_eq!(status, StatusCode::OK, "{answer}");
            break;
        }
    }
    assert!(approved > 0);
    for list in lists {
        list.await.expect("a list was answered");
    }
    let deadlocks: i64 = admin
        .database
        .pool
        .get()
        .await
        .expect("connection")
        .query_one(
            "SELECT deadlocks FROM pg_stat_database WHERE datname = current_database()",
            &[],
        )
        .await
        .expect("statistics")
        .get(0);
    assert_eq!(deadlocks, 0, "after {approved} approvals");
    // Every tool was recorded, and only one of the lists that arrived first added it.
    let path = "/tool-reviews?state=approved&server=docs&limit=500";
    let page = admin.api(&token, "GET", path, None, StatusCode::OK).await;
    assert_eq!(page["items"].as_array().map(Vec::len), Some(names.len()));
    let exported = metrics.encode().expect("encodes");
    let counted = |change: &str| {
        exported
            .lines()
            .find(|line| line.contains("server=\"docs\"") && line.contains(change))
            .and_then(|line| line.rsplit(' ').next())
    };
    assert_eq!(counted("change=\"new\""), Some("200"), "{exported}");
    // Each of the 40 lists brought a text of its own for every tool, and all were recorded.
    let reworded = counted("change=\"wording\"");
    assert_eq!(reworded, Some("7800"), "{exported}");
}

/// Export and import hold to one limit, so every export can be imported again: with more
/// budgets than a file may hold, the export is refused with 422 (`too_large`), and so is an
/// import of a file that large (400).
#[tokio::test(flavor = "multi_thread")]
async fn export_and_import_hold_to_one_limit() {
    let admin = Admin::start().await;
    let ada = admin.token("ada", &["gateway-admin"]);
    let limit = companion::admin::store::MAX_FILE_ENTRIES;
    admin
        .database
        .execute(&format!(
            "INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos)
             SELECT 'team', 'team-' || n, 'day', 1000000000 FROM generate_series(1, {limit}) n"
        ))
        .await;
    let file = admin
        .api(&ada, "GET", "/export", None, StatusCode::OK)
        .await;
    assert_eq!(file["budgets"].as_array().expect("budgets").len(), limit);
    // The exported file imports again, changing nothing.
    let imported = admin
        .api(&ada, "POST", "/import", Some(file.clone()), StatusCode::OK)
        .await;
    assert_eq!(imported["budgets_unchanged"], limit);

    admin
        .database
        .execute(
            "INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos)
             VALUES ('team', 'one-more', 'day', 1000000000)",
        )
        .await;
    let (status, answer, _) = admin
        .send("GET", &format!("{API}/export"), Some(&ada), None)
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"]["type"], "too_large");
    let mut larger = file;
    larger["budgets"]
        .as_array_mut()
        .expect("budgets")
        .push(json!({"owner": "team", "id": "one-more", "period": "day", "limit": "1"}));
    let (status, answer, _) = admin
        .send("POST", &format!("{API}/import"), Some(&ada), Some(larger))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
}

/// Waits until the admin interface may fetch an issuer's key set again.
async fn wait_for_refetch() {
    tokio::time::sleep(companion::admin::auth::MIN_REFETCH + Duration::from_secs(1)).await;
}

/// A key set the issuer answers with replaces the cached keys even when it holds no key: once the
/// issuer withdraws every key, a token signed by a withdrawn key is refused at the next fetch,
/// rather than trusted for another hour.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_set_without_usable_keys_replaces_the_cached_keys() {
    let admin = Admin::start().await;
    let first = admin.token("ada", &["gateway-admin"]);
    admin.api(&first, "GET", "/me", None, StatusCode::OK).await;
    let first_key = admin.issuer.current_kid();
    let second_key = admin.issuer.rotate().expect("rotated");
    let second = admin.token("ada", &["gateway-admin"]);
    admin.issuer.retire(&first_key);
    admin.issuer.retire(&second_key);
    wait_for_refetch().await;
    // The second key is not cached yet, so this fetches the key set again: it is empty.
    for (what, token) in [("the second key", &second), ("the first key", &first)] {
        let (status, answer, _) = admin
            .send("GET", &format!("{API}/me"), Some(token), None)
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{what}: {answer}");
    }
}

/// A key set that cannot be fetched keeps the keys of the last successful fetch in use: a token
/// signed by a cached key is still accepted, and one naming a key never fetched is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_key_set_keeps_the_last_keys_in_use() {
    let admin = Admin::start().await;
    let first = admin.token("ada", &["gateway-admin"]);
    admin.api(&first, "GET", "/me", None, StatusCode::OK).await;
    admin.issuer.rotate().expect("rotated");
    let second = admin.token("ada", &["gateway-admin"]);
    admin.issuer.fail_key_set(true);
    wait_for_refetch().await;
    let (status, answer, _) = admin
        .send("GET", &format!("{API}/me"), Some(&second), None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{answer}");
    admin.api(&first, "GET", "/me", None, StatusCode::OK).await;
}

/// An import naming a user whose first request is being recorded at the same time waits for it,
/// and gives the default budget that request copied (with the same periods) the file's limit,
/// instead of failing or adding a second budget with the same periods.
#[tokio::test(flavor = "multi_thread")]
async fn an_import_racing_a_first_request_updates_the_copied_default() {
    let admin = Admin::start().await;
    let ada = admin.token("ada", &["gateway-admin"]);
    admin
        .api(
            &ada,
            "POST",
            "/default-budgets",
            Some(json!({"owner": "user", "period": "day", "limit": "2"})),
            StatusCode::CREATED,
        )
        .await;
    let erin = "https://issuer#erin";
    // erin's first request, recorded but not yet committed: her record and the copy of the
    // default budget exist only inside this transaction.
    let mut first_request = admin.database.pool.get().await.expect("connection");
    let recording = first_request.transaction().await.expect("transaction");
    recording
        .query_one(
            companion::callers::RECORD_CALLER,
            &[&Some(erin), &None::<&str>, &None::<&str>],
        )
        .await
        .expect("recorded");

    let file = json!({"format": "agentgateway-plus budgets 1", "time_zone": "UTC",
                      "budgets": [{"owner": "user", "id": erin, "period": "day", "limit": "9"}]});
    let base = admin.base.clone();
    let import = tokio::spawn(async move {
        let response = reqwest::Client::new()
            .post(format!("{base}{API}/import"))
            .bearer_auth(ada)
            .json(&file)
            .send()
            .await
            .expect("the admin interface answers");
        let status = response.status();
        (
            status,
            response.json::<Value>().await.unwrap_or(Value::Null),
        )
    });
    // The import waits for the first request's record.
    wait_for_a_blocked_statement(&admin.database).await;
    recording.commit().await.expect("the first request commits");

    let (status, answer) = import.await.expect("task");
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["budgets_changed"], 1, "{answer}");
    assert_eq!(answer["budgets_created"], 0, "{answer}");
    assert_eq!(
        checked_budgets(&admin.database, erin).await,
        [("day".to_owned(), 9_000_000_000)],
        "one daily budget, with the file's limit"
    );
}
