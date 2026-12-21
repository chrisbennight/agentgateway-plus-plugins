//! The admin interface through the running stack, as an admin uses it: on its own port, published
//! on 127.0.0.1 only, signed in with access tokens from the identity provider. erin holds the admin role and frank
//! the viewer role (`gateway-admin` and `gateway-viewer` in examples/keycloak); alice and dave
//! hold neither.

pub(crate) mod browser;

use std::time::Duration;

use companion::admin::{API, OPERATIONS};
use companion::config::AdminRole;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::provider::IdentityProvider;
use crate::{Stack, client, post};

/// Sends a request to the admin interface at `admin`, with `token` if given, and returns the
/// status and the JSON body (or the body as a string when it is not JSON, null when empty).
pub(crate) async fn send(
    admin: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let method = reqwest::Method::from_bytes(method.as_bytes()).expect("a method");
    let mut request = client().request(method, format!("http://{admin}{path}"));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.expect("the admin interface answers");
    let status = response.status();
    let text = response.text().await.expect("body");
    let body = if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    };
    (status, body)
}

/// The changes listed in `changes` that people made, leaving out the settings file's import of
/// the model groups at the first start.
fn by_people(changes: &Value) -> Vec<Value> {
    changes["items"]
        .as_array()
        .expect("changes")
        .iter()
        .filter(|change| change["actor_kind"] != "settings")
        .cloned()
        .collect()
}

/// An API request that must answer `expected`; returns the body.
pub(crate) async fn api(
    admin: &str,
    token: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
    expected: StatusCode,
) -> Value {
    let (status, answer) = send(admin, method, &format!("{API}{path}"), Some(token), body).await;
    assert_eq!(status, expected, "{method} {path}: {answer}");
    answer
}

/// A chat by `token` through the gateway: the status and the JSON body.
async fn chat(gateway: &str, token: &str) -> (StatusCode, Value) {
    let body = json!({"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]});
    let (status, text) = post(gateway, "/v1/chat/completions", token, body).await;
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

/// A chat that must be refused because a budget of `period` is used up.
async fn refused_for(gateway: &str, token: &str, period: &str, what: &str) {
    let (status, body) = chat(gateway, token).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{what}: {body}");
    assert_eq!(body["error"]["budget"]["owner"], "user", "{what}: {body}");
    assert_eq!(body["error"]["budget"]["period"], period, "{what}: {body}");
}

/// `text` percent-encoded for one path segment or query value.
pub(crate) fn encoded(text: &str) -> String {
    form_urlencoded::byte_serialize(text.as_bytes()).collect()
}

/// The whole stack from a clean state, with the example settings: the admin interface listens on
/// its own port, published on 127.0.0.1 only and not reachable through the gateway. Every API
/// endpoint refuses a caller without a token (401), a signed-in caller without an admin or viewer
/// claim (403), and a viewer on every changing endpoint (403). An admin sets an hourly and a
/// weekly budget for a user, and the user's next request is checked against both: each refuses
/// the request once its limit is used up. Blocking a user or a team refuses their next request,
/// and unblocking allows it again. The spending, a caller's requests with cost and decision, and
/// the audit log by request id are shown; every change appears in the record of changes with who
/// made it and the values before and after; and the budgets export and import again. The web
/// page and its script are served, and the page calls only the API tested here.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds and starts the whole Compose stack; run with the compose CI job"]
async fn admins_manage_budgets_and_blocks_through_the_admin_interface() {
    crate::assert_compose_runs_the_pinned_agentgateway_image();
    let stack = Stack::new("admin");
    stack.build_and_pull();
    stack.up();
    let gateway = stack.published("agentgateway", "3000");
    let provider = IdentityProvider::discover(&stack).await;
    let admin = stack.published("companion-1", "9200");
    assert!(
        admin.starts_with("127.0.0.1:"),
        "the admin interface is published on the loopback address only: {admin}"
    );

    let erin = provider.admin_token("erin").await;
    let frank = provider.admin_token("frank").await;
    let alice = provider.user_token("alice").await;
    let dave = provider.user_token("dave").await;
    let alice_admin = provider.admin_token("alice").await;
    let dave_admin = provider.admin_token("dave").await;
    let model = provider.user_token("erin").await;
    let both = provider.dual_token("erin").await;
    let decoded: Value =
        jsonwebtoken::dangerous::insecure_decode_claims(&both).expect("test token");
    assert_eq!(
        jsonwebtoken::decode_header(&both)
            .expect("test header")
            .typ
            .as_deref(),
        Some("at+jwt")
    );
    let ids = crate::audiences(&decoded);
    assert!(ids.iter().any(|a| a == crate::GATEWAY_AUDIENCE));
    assert!(ids.iter().any(|a| a == "http://127.0.0.1:9200"));
    for token in [&model, &both] {
        let (status, _) = send(&admin, "GET", &format!("{API}/me"), Some(token), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    for token in [&erin, &both] {
        assert_eq!(chat(&gateway, token).await.0, StatusCode::UNAUTHORIZED);
    }
    let erin_id = provider.user_id(&erin);
    let alice_id = provider.user_id(&alice);
    let dave_id = provider.user_id(&dave);

    // Every endpoint, with a user or team id and a budget id that do not exist, and an empty
    // body for changes: no request below changes anything.
    for operation in OPERATIONS {
        let (method, path) = (&operation.method, operation.path);
        let id = if path.contains("budgets") {
            "987654"
        } else {
            "nobody"
        };
        let path = format!(
            "{API}{}",
            path.replace("{id}", id)
                .replace("{name}", id)
                .replace("{model}", id)
        );
        let body = matches!(*method, "POST" | "PATCH").then(|| json!({}));
        let (status, answer) = send(&admin, method, &path, None, body.clone()).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{method} {path}: {answer}"
        );
        for (who, token) in [("alice", &alice_admin), ("dave", &dave_admin)] {
            let (status, answer) = send(&admin, method, &path, Some(token), body.clone()).await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{who}, with no admin claim, {method} {path}: {answer}"
            );
        }
        let (status, answer) = send(&admin, method, &path, Some(&frank), body.clone()).await;
        if !AdminRole::Viewer.permits(operation.permission) {
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "the viewer {method} {path}: {answer}"
            );
        } else {
            assert!(
                ![StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN].contains(&status),
                "the viewer may {method} {path}: {status} {answer}"
            );
        }
        let (status, answer) = send(&admin, method, &path, Some(&erin), body).await;
        assert!(
            ![StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN].contains(&status),
            "the admin may {method} {path}: {status} {answer}"
        );
    }
    let me = api(&admin, &erin, "GET", "/me", None, StatusCode::OK).await;
    assert_eq!(
        me,
        json!({"admin": erin_id, "role": "admin", "roles": ["admin"]})
    );
    assert_eq!(
        by_people(&api(&admin, &frank, "GET", "/changes", None, StatusCode::OK).await),
        Vec::<Value>::new(),
        "nothing was changed"
    );

    // Containers beside the companion service can reach the admin port, but without a token
    // they are refused like anyone else (an accepted exception in docs/design.md).
    let from_postgres = stack.compose_ok(&[
        "exec",
        "-T",
        "postgres",
        "sh",
        "-c",
        "wget -S -O /dev/null http://companion-1:9200/api/v1/me 2>&1; true",
    ]);
    assert!(
        from_postgres.contains("401 Unauthorized"),
        "a request from another container without a token is refused: {from_postgres}"
    );

    // The admin interface is unreachable through the model listener.
    let response = client()
        .get(format!("http://{gateway}{API}/me"))
        .bearer_auth(&model)
        .send()
        .await
        .expect("the gateway answers");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let text = response.text().await.unwrap_or_default();
    assert!(!text.contains(&erin_id), "{text}");

    // alice chats once, so she has a record; then erin gives her an hourly and a weekly budget.
    let (status, body) = chat(&gateway, &alice).await;
    assert_eq!(status, StatusCode::OK, "alice's first chat: {body}");
    let hourly = api(
        &admin,
        &erin,
        "POST",
        "/budgets",
        Some(json!({"owner": "user", "id": alice_id, "period": "hour", "limit": "5"})),
        StatusCode::CREATED,
    )
    .await;
    let weekly = api(
        &admin,
        &erin,
        "POST",
        "/budgets",
        Some(json!({"owner": "user", "id": alice_id, "period": "week", "limit": "100"})),
        StatusCode::CREATED,
    )
    .await;
    let (hourly_id, weekly_id) = (
        hourly["id"].as_i64().expect("an id"),
        weekly["id"].as_i64().expect("an id"),
    );

    // Her next request is checked against both: the server check records the budgets it read.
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
        read.contains(&hourly_id) && read.contains(&weekly_id),
        "the check read both budgets: {read:?}"
    );

    // Each of the two refuses her next request once it has nothing left.
    api(
        &admin,
        &erin,
        "PATCH",
        &format!("/budgets/{weekly_id}"),
        Some(json!({"version": 1, "limit": "0"})),
        StatusCode::OK,
    )
    .await;
    refused_for(&gateway, &alice, "week", "the weekly budget is used up").await;
    api(
        &admin,
        &erin,
        "PATCH",
        &format!("/budgets/{weekly_id}"),
        Some(json!({"version": 2, "limit": "100"})),
        StatusCode::OK,
    )
    .await;
    api(
        &admin,
        &erin,
        "PATCH",
        &format!("/budgets/{hourly_id}"),
        Some(json!({"version": 1, "limit": "0"})),
        StatusCode::OK,
    )
    .await;
    refused_for(&gateway, &alice, "hour", "the hourly budget is used up").await;
    // A change made from a stale read is refused.
    let (status, answer) = send(
        &admin,
        "PATCH",
        &format!("{API}/budgets/{hourly_id}"),
        Some(&erin),
        Some(json!({"version": 1, "limit": "5"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    api(
        &admin,
        &erin,
        "PATCH",
        &format!("/budgets/{hourly_id}"),
        Some(json!({"version": 2, "limit": "5"})),
        StatusCode::OK,
    )
    .await;
    let (status, body) = chat(&gateway, &alice).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "alice's budgets have money again: {body}"
    );

    // Her spending: once her chats are charged, both budgets show what she spent this period,
    // what is left, and when each resets.
    let owner_query = format!("/budgets?owner=user&owner_id={}", encoded(&alice_id));
    let mut budgets = Value::Null;
    for _ in 0..60 {
        budgets = api(&admin, &frank, "GET", &owner_query, None, StatusCode::OK).await;
        if budgets["items"]
            .as_array()
            .is_some_and(|items| items.iter().all(|item| item["spent"] != "0.00"))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let items = budgets["items"].as_array().expect("budgets");
    assert_eq!(items.len(), 2, "{budgets}");
    for item in items {
        assert_ne!(item["spent"], "0.00", "the chats are charged: {budgets}");
        assert!(
            item["remaining"].is_string() && item["resets_at"].is_string(),
            "{item}"
        );
    }

    // Her recent requests, newest first, with their cost and decision; and the audit log of the
    // request the hourly budget refused.
    let requests = api(
        &admin,
        &frank,
        "GET",
        &format!("/requests?user={}", encoded(&alice_id)),
        None,
        StatusCode::OK,
    )
    .await;
    let items = requests["items"].as_array().expect("requests");
    let outcomes: Vec<&str> = items
        .iter()
        .map(|item| item["outcome"].as_str().expect("an outcome"))
        .collect();
    assert_eq!(
        outcomes,
        ["allowed", "refused", "refused", "allowed", "allowed"],
        "{requests}"
    );
    assert!(
        items.iter().any(|item| item["cost"].is_string()),
        "the charged chats show their cost: {requests}"
    );
    let refused_request = items[1]["request_id"].as_str().expect("a request id");
    let decisions = api(
        &admin,
        &frank,
        "GET",
        &format!("/decisions?request_id={refused_request}"),
        None,
        StatusCode::OK,
    )
    .await;
    let decided: Vec<(String, i64)> = decisions["items"]
        .as_array()
        .expect("decisions")
        .iter()
        .map(|item| {
            (
                item["point"].as_str().expect("a point").to_owned(),
                item["status"].as_i64().expect("a status"),
            )
        })
        .collect();
    assert_eq!(
        decided,
        [("gateway".to_owned(), 200), ("server".to_owned(), 429)],
        "{decisions}"
    );

    // Blocking dave, then his team, refuses his next request; unblocking allows it again.
    let (status, body) = chat(&gateway, &dave).await;
    assert_eq!(status, StatusCode::OK, "dave's first chat: {body}");
    let dave_path = format!("/users/{}", encoded(&dave_id));
    for (path, what) in [(dave_path.as_str(), "user"), ("/teams/support", "team")] {
        api(
            &admin,
            &erin,
            "POST",
            &format!("{path}/block"),
            Some(json!({"version":1})),
            StatusCode::OK,
        )
        .await;
        let (status, body) = chat(&gateway, &dave).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "dave's {what} is blocked: {body}"
        );
        assert_eq!(body["error"]["type"], "blocked", "{body}");
        api(
            &admin,
            &erin,
            "POST",
            &format!("{path}/unblock"),
            Some(json!({"version":2})),
            StatusCode::OK,
        )
        .await;
        let (status, body) = chat(&gateway, &dave).await;
        assert_eq!(status, StatusCode::OK, "dave's {what} is unblocked: {body}");
    }

    // Every change, newest first: by erin, with the values before and after.
    let changes = api(&admin, &frank, "GET", "/changes", None, StatusCode::OK).await;
    let items = by_people(&changes);
    let summary: Vec<String> = items
        .iter()
        .map(|change| {
            assert_eq!(change["admin"], erin_id, "{change}");
            format!(
                "{} {}",
                change["action"].as_str().expect("an action"),
                change["target_id"].as_str().expect("a target")
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            "team.unblock support".to_owned(),
            "team.block support".to_owned(),
            format!("user.unblock {dave_id}"),
            format!("user.block {dave_id}"),
            format!("budget.change {hourly_id}"),
            format!("budget.change {hourly_id}"),
            format!("budget.change {weekly_id}"),
            format!("budget.change {weekly_id}"),
            format!("budget.create {weekly_id}"),
            format!("budget.create {hourly_id}"),
        ]
    );
    assert_eq!(items[4]["before"]["limit"], "0.00");
    assert_eq!(items[4]["after"]["limit"], "5.00");
    assert_eq!(items[3]["before"]["blocked"], false);
    assert_eq!(items[3]["after"]["blocked"], true);
    assert_eq!(items[9]["before"], Value::Null);
    assert_eq!(items[9]["after"]["period"], "hour");
    // The same records are in the database, which refuses to change them.
    let stored = stack.sql(
        "SELECT count(*), count(DISTINCT admin) FROM admin_changes \
         WHERE actor_kind <> 'settings'",
    );
    assert_eq!(stored.trim(), "10|1");

    // The budgets export, and importing the file again changes nothing.
    let file = api(&admin, &frank, "GET", "/export", None, StatusCode::OK).await;
    let exported = file["budgets"].as_array().expect("budgets").len();
    assert!(exported >= 3, "the team's and alice's budgets: {file}");
    let imported = api(&admin, &erin, "POST", "/import", Some(file), StatusCode::OK).await;
    assert_eq!(imported["budgets_unchanged"], exported, "{imported}");
    assert_eq!(imported["budgets_created"], 0, "{imported}");

    // The web page and its script are served; the page calls only the API above.
    let page = client()
        .get(format!("http://{admin}/"))
        .send()
        .await
        .expect("the page");
    assert_eq!(page.status(), StatusCode::OK);
    assert!(page.text().await.expect("text").contains("/ui/app.js"));
    let script = client()
        .get(format!("http://{admin}/ui/app.js"))
        .send()
        .await
        .expect("the script")
        .text()
        .await
        .expect("text");
    assert!(
        script.contains("const API = \"/api/v1\";"),
        "the script calls the API"
    );

    stack.compose_ok(&["down", "--volumes", "--remove-orphans"]);
    for kind in ["ps", "network", "volume"] {
        assert_eq!(stack.leftovers(kind), "", "no {kind} left");
    }
}
