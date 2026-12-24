//! API keys and teams through the admin API and the MCP interface, with two companion instances
//! sharing one Postgres: a key's secret is answered once and only its digest is stored, a name is
//! never used again, a secret is replaced and the old one stops when asked, a key moves between
//! teams without losing its id or budget, and only a full admin creates or changes a key with
//! admin access.

use std::time::{Duration, Instant};

use companion::keys::{Found, KEY_PREFIX};
use reqwest::StatusCode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::foundations::Pair;
use crate::mcp_client::McpClient;
use crate::upgrade::Captured;

/// The claim value the test's role mapping marks as an agent's.
pub(crate) const AGENT_ROLE: &str = "gateway-agent";

/// Sends a request that must answer `expected`.
async fn api(
    pair: &Pair,
    at: usize,
    token: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
    expected: StatusCode,
) -> Value {
    let (status, answer) = pair.send(at, token, method, path, None, body).await;
    assert_eq!(status, expected, "{method} {path}: {answer}");
    answer
}

/// Creates a key as `token` and returns the answer.
async fn create(pair: &Pair, token: &str, body: Value) -> Value {
    api(
        pair,
        0,
        token,
        "POST",
        "/keys",
        Some(body),
        StatusCode::CREATED,
    )
    .await
}

fn secret_of(answer: &Value) -> String {
    let secret = answer["secret"].as_str().expect("a secret").to_owned();
    let random = secret.strip_prefix(KEY_PREFIX).expect("the prefix");
    assert_eq!(random.len(), 64, "256 bits as hexadecimal digits");
    assert!(
        random
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    secret
}

async fn find(pair: &Pair, secret: &str) -> Option<Found> {
    companion::keys::find(&pair.database.pool, secret)
        .await
        .expect("looked up")
}

async fn count(pair: &Pair, sql: &str) -> i64 {
    let client = pair.database.pool.get().await.expect("connection");
    client.query_one(sql, &[]).await.expect("count").get(0)
}

/// The time `seconds` from now by the database's clock, which secrets and keys end by.
async fn in_seconds(pair: &Pair, seconds: i32) -> String {
    let client = pair.database.pool.get().await.expect("connection");
    client
        .query_one(
            "SELECT to_char((now() + make_interval(secs => $1::int)) AT TIME ZONE 'UTC',
                            'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')",
            &[&seconds],
        )
        .await
        .expect("a time")
        .get(0)
}

/// Every row of every table, as text.
async fn whole_database(pair: &Pair) -> String {
    let client = pair.database.pool.get().await.expect("connection");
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

/// The history of the user `id`, newest first.
async fn history(pair: &Pair, token: &str, id: &str) -> Vec<Value> {
    let answer = api(
        pair,
        1,
        token,
        "GET",
        &format!(
            "/changes?target_kind=user&target_id={}",
            id.replace(':', "%3A")
        ),
        None,
        StatusCode::OK,
    )
    .await;
    answer["items"].as_array().expect("items").clone()
}

/// A key is created with its settings and budget, its secret is answered once, and neither the
/// database nor the logs hold it. A repeat, with or without the same `Idempotency-Key`, makes no
/// second key, shows no secret, and says how to get a new one.
#[tokio::test(flavor = "current_thread")]
async fn a_key_is_created_once_and_its_secret_is_shown_once() {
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
    let pair = Pair::start().await;
    let admin = pair.token("ada", &["gateway-admin"]);
    let body = json!({
        "name": "ci-pipeline",
        "team": "blue",
        "organization": "acme",
        "roles": ["analyst"],
        "expires_at": "2100-01-01T00:00:00Z",
        "budgets": [{"period": "day", "limit": "5.00"}, {"period": "month", "limit": "50.00"}],
    });
    let (status, created) = pair
        .send(
            0,
            &admin,
            "POST",
            "/keys",
            Some("make-1"),
            Some(body.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let secret = secret_of(&created);
    assert_eq!(created["id"], "key:ci-pipeline");
    assert_eq!(created["hint"], secret[secret.len() - 4..]);
    for (field, value) in [
        ("team", json!("blue")),
        ("organization", json!("acme")),
        ("roles", json!(["analyst"])),
        ("expires_at", json!("2100-01-01T00:00:00Z")),
        ("model_access", json!(true)),
        ("tool_access", json!(false)),
        ("dashboard_role", Value::Null),
        ("permission_sets", json!([])),
        ("version", json!(1)),
    ] {
        assert_eq!(created[field], value, "{field}: {created}");
    }
    let limits: Vec<(&str, &str)> = created["budgets"]
        .as_array()
        .expect("budgets")
        .iter()
        .map(|budget| {
            (
                budget["period"].as_str().expect("period"),
                budget["limit"].as_str().expect("limit"),
            )
        })
        .collect();
    assert_eq!(limits, [("day", "5.00"), ("month", "50.00")]);

    let found = find(&pair, &secret).await.expect("the key");
    assert!(found.usable(), "{found:?}");
    assert_eq!(found.id, "key:ci-pipeline");
    assert_eq!(found.team.as_deref(), Some("blue"));
    assert_eq!(found.org.as_deref(), Some("acme"));
    assert_eq!(found.roles, ["analyst"]);
    assert!(found.model_access && !found.tool_access);
    assert_eq!(
        find(&pair, &format!("{KEY_PREFIX}{}", "0".repeat(64))).await,
        None
    );

    // The stored digest is the SHA-256 of the whole secret.
    let client = pair.database.pool.get().await.expect("connection");
    let stored: Vec<u8> = client
        .query_one(
            "SELECT hash FROM key_secrets WHERE key_id = 'key:ci-pipeline'",
            &[],
        )
        .await
        .expect("one secret")
        .get(0);
    assert_eq!(stored, Sha256::digest(secret.as_bytes()).to_vec());
    drop(client);

    // The same request again, at the other instance.
    let (status, repeated) = pair
        .send(
            1,
            &admin,
            "POST",
            "/keys",
            Some("make-1"),
            Some(body.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{repeated}");
    assert_eq!(repeated["id"], "key:ci-pipeline");
    assert!(repeated.get("secret").is_none(), "{repeated}");
    let note = repeated["secret_note"].as_str().expect("a note");
    assert!(note.contains("/api/v1/keys/ci-pipeline/secret"), "{note}");

    // The same name under another Idempotency-Key, and with none.
    for key in [Some("make-2"), None] {
        let (status, refused) = pair
            .send(1, &admin, "POST", "/keys", key, Some(body.clone()))
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        let message = refused["error"]["message"].as_str().expect("a message");
        assert!(message.contains("replace_key_secret"), "{message}");
        assert_absent(&refused.to_string(), &secret, "the refusal");
    }
    assert_eq!(count(&pair, "SELECT count(*) FROM key_secrets").await, 1);
    assert_eq!(
        count(
            &pair,
            "SELECT count(*) FROM budgets WHERE owner_id = 'key:ci-pipeline'"
        )
        .await,
        2
    );

    // Shown and listed without the secret, with the budgets' spending.
    let shown = api(
        &pair,
        1,
        &admin,
        "GET",
        "/keys/ci-pipeline",
        None,
        StatusCode::OK,
    )
    .await;
    assert_eq!(shown["budgets"][0]["spent"], "0.00", "{shown}");
    let listed = api(&pair, 1, &admin, "GET", "/keys", None, StatusCode::OK).await;
    assert_eq!(listed["items"].as_array().expect("items").len(), 1);
    for answer in [&shown, &listed] {
        assert_absent(&answer.to_string(), &secret, "a read");
    }
    // The key is a user like any other.
    let user = api(
        &pair,
        0,
        &admin,
        "GET",
        "/users/key%3Aci-pipeline",
        None,
        StatusCode::OK,
    )
    .await;
    assert_eq!(user["budgets"].as_array().expect("budgets").len(), 2);

    let recorded = history(&pair, &admin, "key:ci-pipeline").await;
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0]["action"], "key.create");
    assert_eq!(
        recorded[0]["admin"],
        format!("{}#ada", pair.issuer.issuer())
    );
    assert_eq!(recorded[0]["after"]["team"], "blue");
    assert_eq!(recorded[0]["after"]["budgets"][0]["limit"], "5.00");

    // A key without admin access is refused by the admin API, and the refusal is logged
    // without it.
    let (status, refused) = pair.send(0, &secret, "GET", "/me", None, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_absent(&refused.to_string(), &secret, "the refusal");

    assert_absent(&whole_database(&pair).await, &secret, "the database");
    let logged = captured.text();
    assert!(
        logged.contains("admin interface listening")
            && logged.contains("refused a key without admin access"),
        "the logs were captured:\n{logged}"
    );
    assert_absent(&logged, &secret, "the logs");
}

/// A key without budgets of its own receives the default budgets of a new user; one with budgets
/// has exactly those. A team is created before anyone uses it, with the defaults of a team.
#[tokio::test(flavor = "multi_thread")]
async fn keys_and_teams_get_the_budgets_new_owners_get() {
    let pair = Pair::start().await;
    let admin = pair.token("ada", &["gateway-admin"]);
    for (owner, limit) in [("user", "1.00"), ("team", "20.00")] {
        api(
            &pair,
            0,
            &admin,
            "POST",
            "/default-budgets",
            Some(json!({"owner": owner, "period": "day", "limit": limit})),
            StatusCode::CREATED,
        )
        .await;
    }
    let plain = create(&pair, &admin, json!({"name": "plain"})).await;
    assert_eq!(plain["team"], Value::Null);
    assert_eq!(plain["budgets"].as_array().expect("budgets").len(), 1);
    assert_eq!(plain["budgets"][0]["limit"], "1.00");
    let own = create(
        &pair,
        &admin,
        json!({"name": "own", "budgets": [{"period": "week", "limit": "3.00"}]}),
    )
    .await;
    assert_eq!(own["budgets"].as_array().expect("budgets").len(), 1);
    assert_eq!(own["budgets"][0]["period"], "week");

    // No team is stored for a key without one.
    assert_eq!(count(&pair, "SELECT count(*) FROM teams").await, 0);

    let (status, team) = pair
        .send(
            0,
            &admin,
            "POST",
            "/teams",
            Some("team-1"),
            Some(json!({"id": "red"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    assert_eq!(team["budgets"][0]["limit"], "20.00");
    let (status, repeated) = pair
        .send(
            1,
            &admin,
            "POST",
            "/teams",
            Some("team-1"),
            Some(json!({"id": "red"})),
        )
        .await;
    assert_eq!((status, &repeated), (StatusCode::CREATED, &team));
    api(
        &pair,
        1,
        &admin,
        "POST",
        "/teams",
        Some(json!({"id": "red"})),
        StatusCode::CONFLICT,
    )
    .await;
    let shown = api(&pair, 1, &admin, "GET", "/teams/red", None, StatusCode::OK).await;
    assert_eq!(shown["budgets"].as_array().expect("budgets").len(), 1);
    create(&pair, &admin, json!({"name": "in-red", "team": "red"})).await;
    assert_eq!(
        count(&pair, "SELECT count(*) FROM budgets WHERE owner_id = 'red'").await,
        1
    );

    // Only creating a key makes its record: a budget cannot take a name first.
    let refused = api(
        &pair,
        0,
        &admin,
        "POST",
        "/budgets",
        Some(json!({"owner": "user", "id": "key:later", "period": "day", "limit": "2.00"})),
        StatusCode::NOT_FOUND,
    )
    .await;
    assert!(
        refused["error"]["message"]
            .as_str()
            .expect("a message")
            .contains("create the key first"),
        "{refused}"
    );
    let mut file = api(&pair, 0, &admin, "GET", "/export", None, StatusCode::OK).await;
    file["budgets"]
        .as_array_mut()
        .expect("budgets")
        .push(json!({"owner": "user", "id": "key:later", "period": "day", "limit": "2.00"}));
    api(
        &pair,
        0,
        &admin,
        "POST",
        "/import",
        Some(file),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        count(&pair, "SELECT count(*) FROM users WHERE id = 'key:later'").await,
        0
    );
    create(&pair, &admin, json!({"name": "later"})).await;
    // An existing key takes further budgets like any user.
    api(
        &pair,
        0,
        &admin,
        "POST",
        "/budgets",
        Some(json!({"owner": "user", "id": "key:later", "period": "month", "limit": "9.00"})),
        StatusCode::CREATED,
    )
    .await;
}

/// A revoked key stays, is refused by its secret, cannot be changed or given a secret, and its
/// name is never used again. Creating one name at both instances at once makes one key.
#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_keys_name_is_never_used_again() {
    let pair = Pair::start().await;
    let admin = pair.token("ada", &["gateway-admin"]);
    let (first, second) = tokio::join!(
        pair.send(
            0,
            &admin,
            "POST",
            "/keys",
            Some("a"),
            Some(json!({"name": "bot"}))
        ),
        pair.send(
            1,
            &admin,
            "POST",
            "/keys",
            Some("b"),
            Some(json!({"name": "bot"}))
        ),
    );
    let mut statuses = [first.0, second.0];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::CREATED, StatusCode::CONFLICT]);
    let created = if first.0 == StatusCode::CREATED {
        first.1
    } else {
        second.1
    };
    let secret = secret_of(&created);
    assert_eq!(count(&pair, "SELECT count(*) FROM key_secrets").await, 1);

    let revoked = api(
        &pair,
        0,
        &admin,
        "POST",
        "/keys/bot/revoke",
        Some(json!({"version": 1})),
        StatusCode::OK,
    )
    .await;
    assert_eq!(revoked["changed"], true);
    assert_eq!(revoked["version"], 2);
    assert!(revoked["revoked_at"].is_string(), "{revoked}");
    let found = find(&pair, &secret).await.expect("still known");
    assert!(found.revoked && !found.usable(), "{found:?}");

    // A stale version, then the current one, which changes nothing more.
    api(
        &pair,
        1,
        &admin,
        "POST",
        "/keys/bot/revoke",
        Some(json!({"version": 1})),
        StatusCode::CONFLICT,
    )
    .await;
    let again = api(
        &pair,
        1,
        &admin,
        "POST",
        "/keys/bot/revoke",
        Some(json!({"version": 2})),
        StatusCode::OK,
    )
    .await;
    assert_eq!(again["changed"], false);
    for (method, path, body) in [
        ("PATCH", "/keys/bot", json!({"version": 2, "team": "blue"})),
        ("POST", "/keys/bot/secret", json!({"version": 2})),
    ] {
        api(
            &pair,
            0,
            &admin,
            method,
            path,
            Some(body),
            StatusCode::CONFLICT,
        )
        .await;
    }
    let refused = api(
        &pair,
        1,
        &admin,
        "POST",
        "/keys",
        Some(json!({"name": "bot"})),
        StatusCode::CONFLICT,
    )
    .await;
    assert!(
        refused["error"]["message"]
            .as_str()
            .expect("a message")
            .contains("never used again"),
        "{refused}"
    );
    assert_eq!(count(&pair, "SELECT count(*) FROM key_secrets").await, 1);
    let listed = api(&pair, 1, &admin, "GET", "/keys", None, StatusCode::OK).await;
    assert_eq!(listed["items"][0]["id"], "key:bot");
    let actions: Vec<String> = history(&pair, &admin, "key:bot")
        .await
        .iter()
        .map(|change| change["action"].as_str().expect("action").to_owned())
        .collect();
    assert_eq!(actions, ["key.revoke", "key.create"]);
}

/// A replaced secret stops at once unless a later time is given; the key keeps its identity. No
/// replacement lets an earlier secret work longer, and a repeat of the request makes no further
/// secret and shows none.
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_secret_stops_at_once_or_at_the_time_given() {
    let pair = Pair::start().await;
    let admin = pair.token("ada", &["gateway-admin"]);
    let first = secret_of(&create(&pair, &admin, json!({"name": "bot"})).await);

    let answer = api(
        &pair,
        0,
        &admin,
        "POST",
        "/keys/bot/secret",
        Some(json!({"version": 1})),
        StatusCode::OK,
    )
    .await;
    let second = secret_of(&answer);
    assert_eq!(answer["id"], "key:bot");
    assert_eq!(answer["version"], 2);
    assert_eq!(answer["replaced_secrets"], json!([]));
    assert!(find(&pair, &first).await.expect("known").expired);
    assert!(find(&pair, &second).await.expect("known").usable());

    // A time a few seconds away: both work until then.
    let soon = in_seconds(&pair, 4).await;
    let body = json!({"version": 2, "old_secret_ends_at": soon});
    let (status, answer) = pair
        .send(
            0,
            &admin,
            "POST",
            "/keys/bot/secret",
            Some("swap"),
            Some(body.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let third = secret_of(&answer);
    assert_eq!(
        answer["replaced_secrets"],
        json!([{"hint": second[second.len() - 4..], "ends_at": soon}])
    );
    assert!(find(&pair, &second).await.expect("known").usable());
    assert!(find(&pair, &third).await.expect("known").usable());
    assert!(find(&pair, &first).await.expect("known").expired);

    let (status, repeated) = pair
        .send(
            1,
            &admin,
            "POST",
            "/keys/bot/secret",
            Some("swap"),
            Some(body),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{repeated}");
    assert!(repeated.get("secret").is_none(), "{repeated}");
    assert!(repeated["secret_note"].is_string(), "{repeated}");
    assert_eq!(count(&pair, "SELECT count(*) FROM key_secrets").await, 3);

    let since = Instant::now();
    while !find(&pair, &second).await.expect("known").expired {
        assert!(since.elapsed() < Duration::from_secs(10), "it stops");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // A later time given now does not bring back or extend what has an earlier end.
    let later = "2100-01-01T00:00:00Z";
    let answer = api(
        &pair,
        0,
        &admin,
        "POST",
        "/keys/bot/secret",
        Some(json!({"version": 3, "old_secret_ends_at": later})),
        StatusCode::OK,
    )
    .await;
    let fourth = secret_of(&answer);
    assert!(find(&pair, &first).await.expect("known").expired);
    assert!(find(&pair, &second).await.expect("known").expired);
    assert!(find(&pair, &third).await.expect("known").usable());
    // Replacing it at once stops every earlier secret, also one still in its time.
    let answer_five = api(
        &pair,
        1,
        &admin,
        "POST",
        "/keys/bot/secret",
        Some(json!({"version": answer["version"]})),
        StatusCode::OK,
    )
    .await;
    for earlier in [&third, &fourth] {
        assert!(find(&pair, earlier).await.expect("known").expired);
    }
    let fifth = secret_of(&answer_five);
    assert!(find(&pair, &fifth).await.expect("known").usable());

    let database = whole_database(&pair).await;
    for secret in [&first, &second, &third, &fourth, &fifth] {
        assert_absent(&database, secret, "the database");
    }
    let changes = history(&pair, &admin, "key:bot").await;
    assert_eq!(changes[0]["action"], "key.secret_replace");
    assert_eq!(changes.len(), 5, "{changes:?}");

    // Once a key is revoked, a replaced secret still in its time no longer works, and is not
    // listed as if it did.
    let body = json!({"version": answer_five["version"], "old_secret_ends_at": later});
    let answer = api(
        &pair,
        0,
        &admin,
        "POST",
        "/keys/bot/secret",
        Some(body),
        StatusCode::OK,
    )
    .await;
    assert_eq!(answer["replaced_secrets"].as_array().map(Vec::len), Some(1));
    let revoked = api(
        &pair,
        0,
        &admin,
        "POST",
        "/keys/bot/revoke",
        Some(json!({"version": answer["version"]})),
        StatusCode::OK,
    )
    .await;
    assert_eq!(revoked["replaced_secrets"], json!([]));
    assert!(!find(&pair, &fifth).await.expect("known").usable());
}

/// A key moves between teams and to none, is blocked and expires, and keeps its id and budgets.
/// Of two changes made at the same version, one is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_keeps_its_id_and_budget_as_it_changes() {
    let pair = Pair::start().await;
    let admin = pair.token("ada", &["gateway-admin"]);
    let created = create(
        &pair,
        &admin,
        json!({"name": "bot", "team": "blue", "budgets": [{"period": "day", "limit": "5.00"}]}),
    )
    .await;
    let secret = secret_of(&created);
    let budget = created["budgets"][0]["id"].clone();
    let change = async |at: usize, body: Value| {
        api(
            &pair,
            at,
            &admin,
            "PATCH",
            "/keys/bot",
            Some(body),
            StatusCode::OK,
        )
        .await
    };

    let moved = change(0, json!({"version": 1, "team": "red"})).await;
    assert_eq!(
        (&moved["id"], &moved["team"]),
        (&json!("key:bot"), &json!("red"))
    );
    assert_eq!(moved["changed"], true);
    assert_eq!(
        find(&pair, &secret).await.expect("known").team.as_deref(),
        Some("red")
    );
    let same = change(1, json!({"version": 2, "team": "red"})).await;
    assert_eq!(
        (&same["changed"], &same["version"]),
        (&json!(false), &json!(2))
    );
    let alone = change(1, json!({"version": 2, "team": null, "tool_access": true})).await;
    assert_eq!(alone["team"], Value::Null);
    assert_eq!(alone["tool_access"], true);
    assert_eq!(alone["model_access"], true);
    let found = find(&pair, &secret).await.expect("known");
    assert_eq!(found.team, None);
    assert!(found.tool_access);
    let shown = api(&pair, 0, &admin, "GET", "/keys/bot", None, StatusCode::OK).await;
    assert_eq!(shown["budgets"][0]["id"], budget);

    let changes = history(&pair, &admin, "key:bot").await;
    assert_eq!(changes[0]["action"], "key.change");
    assert_eq!(changes[0]["before"]["team"], "red");
    assert_eq!(changes[0]["after"]["team"], Value::Null);
    assert_eq!(changes.len(), 3, "{changes:?}");

    let (one, other) = tokio::join!(
        pair.send(
            0,
            &admin,
            "PATCH",
            "/keys/bot",
            None,
            Some(json!({"version": 3, "team": "green"}))
        ),
        pair.send(
            1,
            &admin,
            "PATCH",
            "/keys/bot",
            None,
            Some(json!({"version": 3, "team": "gold"}))
        ),
    );
    let mut statuses = [one.0, other.0];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
    let winner = if one.0 == StatusCode::OK {
        "green"
    } else {
        "gold"
    };
    assert_eq!(
        find(&pair, &secret).await.expect("known").team.as_deref(),
        Some(winner)
    );
    // The refused change left no team behind.
    assert_eq!(
        count(
            &pair,
            "SELECT count(*) FROM teams WHERE id IN ('green', 'gold')"
        )
        .await,
        1
    );

    // Blocking is the users' own operation, with its own version.
    api(
        &pair,
        0,
        &admin,
        "POST",
        "/users/key%3Abot/block",
        Some(json!({"version": 1})),
        StatusCode::OK,
    )
    .await;
    let found = find(&pair, &secret).await.expect("known");
    assert!(found.blocked && !found.usable(), "{found:?}");
    api(
        &pair,
        1,
        &admin,
        "POST",
        "/users/key%3Abot/unblock",
        Some(json!({"version": 2})),
        StatusCode::OK,
    )
    .await;

    let soon = in_seconds(&pair, 4).await;
    let expiring = change(0, json!({"version": 4, "expires_at": soon})).await;
    assert_eq!(expiring["expires_at"], soon);
    let since = Instant::now();
    while !find(&pair, &secret).await.expect("known").expired {
        assert!(since.elapsed() < Duration::from_secs(10), "it expires");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    change(1, json!({"version": 5, "expires_at": null})).await;
    assert!(find(&pair, &secret).await.expect("known").usable());

    // Every change raised the revision other holders of keys would read.
    assert!(
        count(
            &pair,
            "SELECT revision FROM data_revisions WHERE area = 'keys'"
        )
        .await
            >= 7
    );
}

/// Requests that do not fit are refused before anything is made.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_that_does_not_fit_the_rules_is_not_created() {
    let pair = Pair::start().await;
    let admin = pair.token("ada", &["gateway-admin"]);
    for body in [
        json!({}),
        json!({"name": "a b"}),
        json!({"name": "blue#ci"}),
        json!({"name": "."}),
        json!({"name": ".."}),
        json!({"name": "k", "secret": "chosen-by-the-caller"}),
        json!({"name": "k", "id": "key:other"}),
        json!({"name": "k", "team": ""}),
        json!({"name": "k", "roles": [""]}),
        json!({"name": "k", "expires_at": "2001-01-01T00:00:00Z"}),
        json!({"name": "k", "expires_at": "tomorrow"}),
        json!({"name": "k", "dashboard_role": "agent"}),
        json!({"name": "k", "dashboard_role": "owner"}),
        json!({"name": "k", "permission_sets": ["manage_agents"]}),
        json!({"name": "k", "permission_sets": ["manage_role_mappings"]}),
        json!({"name": "k", "dashboard_role": "viewer", "permission_sets": ["read"]}),
        json!({"name": "k", "budgets": [{"period": "day", "limit": "five"}]}),
        json!({"name": "k", "budgets": [{"period": "day", "limit": "1"}, {"period": "day", "limit": "2"}]}),
    ] {
        api(
            &pair,
            0,
            &admin,
            "POST",
            "/keys",
            Some(body),
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    let many = vec![json!({"period": "day", "limit": "1"}); 501];
    let refused = api(
        &pair,
        0,
        &admin,
        "POST",
        "/keys",
        Some(json!({"name": "k", "budgets": many})),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        refused["error"]["message"], "budgets must be at most 500",
        "{refused}"
    );
    // A secret pasted where the change history would keep it is refused, and not repeated.
    let secret = format!("agwp_{}", "0123456789abcdef".repeat(4));
    for (idempotency_key, name) in [(Some(secret.as_str()), "k"), (None, secret.as_str())] {
        let (status, refused) = pair
            .send(
                0,
                &admin,
                "POST",
                "/keys",
                idempotency_key,
                Some(json!({"name": name})),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        assert_absent(&refused.to_string(), &secret, "the refusal");
    }
    for sql in [
        "SELECT count(*) FROM users",
        "SELECT count(*) FROM key_secrets",
        "SELECT count(*) FROM admin_changes",
    ] {
        assert_eq!(count(&pair, sql).await, 0, "{sql}");
    }
    for path in ["/keys/nobody", "/keys/blue%23ci"] {
        api(&pair, 0, &admin, "GET", path, None, StatusCode::NOT_FOUND).await;
    }
}

/// What a change names is kept for good, in its record and in the change history, so no request
/// body may hold a key's secret.
#[tokio::test(flavor = "multi_thread")]
async fn a_secret_is_not_accepted_in_a_request_body() {
    let pair = Pair::start().await;
    let admin = pair.token("ada", &["gateway-admin"]);
    let secret = secret_of(&create(&pair, &admin, json!({"name": "bot"})).await);
    api(
        &pair,
        0,
        &admin,
        "POST",
        "/model-groups",
        Some(json!({"name": "chat"})),
        StatusCode::CREATED,
    )
    .await;
    let mut file = api(&pair, 0, &admin, "GET", "/export", None, StatusCode::OK).await;
    file["budgets"] = json!([{"owner": "team", "id": secret, "period": "day", "limit": "1"}]);
    let changes = count(&pair, "SELECT count(*) FROM admin_changes").await;
    let mut requests = vec![
        ("POST", "/teams", json!({"id": secret})),
        (
            "POST",
            "/budgets",
            json!({"owner": "user", "id": secret, "period": "day", "limit": "1"}),
        ),
        ("POST", "/import", file),
        ("POST", "/models", json!({"name": secret, "group": "chat"})),
    ];
    for setting in [
        json!({"team": secret}),
        json!({"organization": secret}),
        json!({"roles": ["reader", secret]}),
    ] {
        let mut new = setting.clone();
        new["name"] = "other".into();
        requests.push(("POST", "/keys", new));
        let mut change = setting;
        change["version"] = 1.into();
        requests.push(("PATCH", "/keys/bot", change));
    }
    for (method, path, body) in requests {
        let refused = api(
            &pair,
            0,
            &admin,
            method,
            path,
            Some(body),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_absent(&refused.to_string(), &secret, "the refusal");
    }
    // A JSON escape spells the same text, and is stored as that text.
    let escaped = format!(r#"{{"id":"{}"}}"#, secret.replacen('_', r"\u005f", 1));
    assert!(!escaped.contains(&secret));
    let refused = reqwest::Client::new()
        .post(format!(
            "{}{}/teams",
            pair.instances[0].admin(),
            companion::admin::API
        ))
        .bearer_auth(&admin)
        .header("Content-Type", "application/json")
        .body(escaped)
        .send()
        .await
        .expect("the admin API answers");
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let refused = refused.text().await.expect("body");
    assert_absent(&refused, &secret, "the refusal");
    assert_eq!(
        count(&pair, "SELECT count(*) FROM admin_changes").await,
        changes
    );
    assert_absent(&whole_database(&pair).await, &secret, "the database");
}

/// `null` empties a key's roles and permission sets, as it clears its team, and the key then has
/// no admin access left. What cannot be empty refuses it.
#[tokio::test(flavor = "multi_thread")]
async fn null_empties_a_keys_roles_and_permission_sets() {
    let pair = Pair::start().await;
    let admin = pair.token("ada", &["gateway-admin"]);
    api(
        &pair,
        0,
        &admin,
        "POST",
        "/role-mappings",
        Some(
            json!({"issuer": pair.issuer.issuer(), "claim": "roles", "value": AGENT_ROLE,
                    "role": "agent"}),
        ),
        StatusCode::CREATED,
    )
    .await;
    let manager = agent_with(&pair, &admin, "manager", json!(["read", "manage_keys"])).await;
    let key = create(
        &pair,
        &admin,
        json!({"name": "bot", "roles": ["reader"], "permission_sets": ["read"]}),
    )
    .await;
    let secret = secret_of(&key);
    let version = key["version"].clone();
    let change = |token, version: &Value, fields: Value, expected| {
        let mut body = fields;
        body["version"] = version.clone();
        api(&pair, 0, token, "PATCH", "/keys/bot", Some(body), expected)
    };

    for fields in [json!({"model_access": null}), json!({"tool_access": null})] {
        change(&admin, &version, fields, StatusCode::BAD_REQUEST).await;
    }
    change(
        &manager,
        &version,
        json!({"team": "blue"}),
        StatusCode::FORBIDDEN,
    )
    .await;

    let emptied = change(
        &admin,
        &version,
        json!({"roles": null, "permission_sets": null}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(emptied["roles"], json!([]));
    assert_eq!(emptied["permission_sets"], json!([]));
    let found = find(&pair, &secret).await.expect("known");
    assert!(found.roles.is_empty() && found.permission_sets.is_empty());
    assert_eq!(
        count(
            &pair,
            "SELECT count(*) FROM agents WHERE key_id = 'key:bot'"
        )
        .await,
        0
    );
    change(
        &manager,
        &emptied["version"],
        json!({"team": "blue"}),
        StatusCode::OK,
    )
    .await;
}

/// An agent's token, its permission sets set to `sets` by `admin`.
pub(crate) async fn agent_with(pair: &Pair, admin: &str, subject: &str, sets: Value) -> String {
    let mut claims = pair.issuer.standard_claims(subject);
    claims["roles"] = json!([AGENT_ROLE]);
    let agent = pair
        .issuer
        .mint(Some(behaviour_tests::issuer::ACCESS_TOKEN_TYPE), &claims)
        .expect("token");
    // Each instance applies the role mapping within about a second.
    for at in [0, 1] {
        let since = Instant::now();
        while pair.send(at, &agent, "GET", "/me", None, None).await.0 != StatusCode::OK {
            assert!(
                since.elapsed() < Duration::from_secs(5),
                "the agent signs in"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    let agents = api(pair, 0, admin, "GET", "/agents", None, StatusCode::OK).await;
    let recorded = agents["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["subject"] == subject)
        .expect("recorded")
        .clone();
    api(
        pair,
        0,
        admin,
        "PATCH",
        &format!("/agents/{}", recorded["id"]),
        Some(json!({"version": recorded["version"], "permission_sets": sets})),
        StatusCode::OK,
    )
    .await;
    agent
}

/// Managing keys can be granted to an agent, which then creates and changes ordinary keys, and
/// sets a new key's budgets only if it may also manage budgets. It can neither create a key with
/// a dashboard role or permission sets nor change or read one through a change, even holding every
/// permission an agent may hold. A full admin can. No tool call's record keeps a secret.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_full_admin_creates_or_changes_a_key_with_admin_access() {
    let pair = Pair::start().await;
    let admin = pair.token("ada", &["gateway-admin"]);
    let viewer = pair.token("vic", &["gateway-viewer"]);
    api(
        &pair,
        0,
        &admin,
        "POST",
        "/role-mappings",
        Some(
            json!({"issuer": pair.issuer.issuer(), "claim": "roles", "value": AGENT_ROLE,
                    "role": "agent"}),
        ),
        StatusCode::CREATED,
    )
    .await;
    let reader = agent_with(&pair, &admin, "reader", json!(["read", "block_callers"])).await;
    let manager = agent_with(&pair, &admin, "manager", json!(["read", "manage_keys"])).await;
    let every: Vec<&str> = companion::admin::operations::Permission::AGENT_SETS
        .iter()
        .map(|permission| permission.name())
        .collect();
    let trusted = agent_with(&pair, &admin, "trusted", json!(every)).await;

    // Without the permission, nothing is managed; with it, an ordinary key is.
    for token in [&reader, &viewer] {
        api(
            &pair,
            0,
            token,
            "POST",
            "/keys",
            Some(json!({"name": "plain"})),
            StatusCode::FORBIDDEN,
        )
        .await;
    }
    create(&pair, &manager, json!({"name": "plain"})).await;
    let with_budgets = json!({"name": "rich", "budgets": [{"period": "month", "limit": "900"}]});
    let refused = api(
        &pair,
        0,
        &manager,
        "POST",
        "/keys",
        Some(with_budgets.clone()),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert!(
        refused["error"]["message"]
            .as_str()
            .expect("a message")
            .contains("manage_budgets"),
        "{refused}"
    );
    assert_eq!(
        count(&pair, "SELECT count(*) FROM users WHERE id = 'key:rich'").await,
        0
    );
    let rich = create(&pair, &trusted, with_budgets).await;
    assert_eq!(rich["budgets"][0]["limit"], "900.00");

    let admin_key = create(
        &pair,
        &admin,
        json!({"name": "boss", "dashboard_role": "admin"}),
    )
    .await;
    assert_eq!(admin_key["dashboard_role"], "admin");
    let boss_secret = secret_of(&admin_key);
    let limited = create(
        &pair,
        &admin,
        json!({"name": "clerk", "permission_sets": ["manage_budgets", "read"]}),
    )
    .await;
    assert_eq!(
        limited["permission_sets"],
        json!(["read", "manage_budgets"])
    );
    let found = find(&pair, &secret_of(&limited)).await.expect("known");
    assert_eq!(found.permission_sets, ["read", "manage_budgets"]);
    assert_eq!(
        find(&pair, &boss_secret)
            .await
            .expect("known")
            .dashboard_role,
        Some(companion::config::AdminRole::Admin)
    );
    // A key's permission sets are not listed or changed as an agent's.
    let agents = api(&pair, 0, &admin, "GET", "/agents", None, StatusCode::OK).await;
    assert_eq!(agents["items"].as_array().expect("items").len(), 3);
    let client = pair.database.pool.get().await.expect("connection");
    let row: i64 = client
        .query_one("SELECT id FROM agents WHERE key_id = 'key:clerk'", &[])
        .await
        .expect("kept with the agents")
        .get(0);
    drop(client);
    api(
        &pair,
        0,
        &admin,
        "PATCH",
        &format!("/agents/{row}"),
        Some(json!({"version": 1, "permission_sets": []})),
        StatusCode::NOT_FOUND,
    )
    .await;

    let state =
        async || api(&pair, 1, &admin, "GET", "/keys", None, StatusCode::OK).await["items"].clone();
    let before = state().await;
    let secrets = count(&pair, "SELECT count(*) FROM key_secrets").await;
    let changes = count(&pair, "SELECT count(*) FROM admin_changes").await;
    for agent in [&manager, &trusted] {
        let attempts: Vec<(&str, String, Value)> = vec![
            (
                "POST",
                "/keys".to_owned(),
                json!({"name": "mine", "dashboard_role": "viewer"}),
            ),
            (
                "POST",
                "/keys".to_owned(),
                json!({"name": "mine", "permission_sets": ["read"]}),
            ),
            (
                "PATCH",
                "/keys/plain".to_owned(),
                json!({"version": 1, "dashboard_role": "admin"}),
            ),
            (
                "PATCH",
                "/keys/plain".to_owned(),
                json!({"version": 1, "permission_sets": ["manage_keys"]}),
            ),
        ];
        let on_admin_keys = ["boss", "clerk"].into_iter().flat_map(|name| {
            [
                (
                    "PATCH",
                    format!("/keys/{name}"),
                    json!({"version": 1, "team": "mine"}),
                ),
                (
                    "PATCH",
                    format!("/keys/{name}"),
                    json!({"version": 1, "dashboard_role": null, "permission_sets": []}),
                ),
                (
                    "POST",
                    format!("/keys/{name}/secret"),
                    json!({"version": 1}),
                ),
                (
                    "POST",
                    format!("/keys/{name}/revoke"),
                    json!({"version": 1}),
                ),
                // A version it does not have answers nothing of the key either.
                (
                    "PATCH",
                    format!("/keys/{name}"),
                    json!({"version": 9, "team": "mine"}),
                ),
                (
                    "POST",
                    format!("/keys/{name}/revoke"),
                    json!({"version": 9}),
                ),
            ]
        });
        for (method, path, body) in attempts.into_iter().chain(on_admin_keys) {
            let refused = api(
                &pair,
                0,
                agent,
                method,
                &path,
                Some(body),
                StatusCode::FORBIDDEN,
            )
            .await;
            assert!(
                refused["error"]["message"]
                    .as_str()
                    .expect("a message")
                    .contains("full admin"),
                "{method} {path}: {refused}"
            );
            assert!(refused["error"].get("current").is_none(), "{refused}");
        }
        // Taking an existing name answers nothing of the key that has it.
        let refused = api(
            &pair,
            0,
            agent,
            "POST",
            "/keys",
            Some(json!({"name": "boss"})),
            StatusCode::CONFLICT,
        )
        .await;
        assert!(refused["error"].get("current").is_none(), "{refused}");
        assert!(!refused.to_string().contains("dashboard_role"), "{refused}");
    }
    // Blocking such a key is a change too, whoever may block users. A version that is not the
    // current one is refused the same way, and answers nothing of the key.
    for agent in [&reader, &trusted] {
        for version in [1, 0] {
            let refused = api(
                &pair,
                0,
                agent,
                "POST",
                "/users/key%3Aboss/block",
                Some(json!({"version": version})),
                StatusCode::FORBIDDEN,
            )
            .await;
            assert!(refused["error"].get("current").is_none(), "{refused}");
        }
    }
    assert_eq!(state().await, before);
    assert_eq!(
        count(&pair, "SELECT count(*) FROM key_secrets").await,
        secrets
    );
    assert_eq!(
        count(&pair, "SELECT count(*) FROM admin_changes").await,
        changes
    );
    assert_eq!(
        count(&pair, "SELECT count(*) FROM teams WHERE id = 'mine'").await,
        0
    );
    // An ordinary user is still blocked by an agent with that permission.
    api(
        &pair,
        0,
        &reader,
        "POST",
        "/users/key%3Aplain/block",
        Some(json!({"version": 1})),
        StatusCode::OK,
    )
    .await;

    // The same refusal through the MCP interface, where an ordinary key is managed and its secret
    // is not kept with the call.
    let mut mcp = McpClient::at(
        reqwest::Client::new(),
        format!("{}/mcp", pair.instances[1].admin()),
        Some(&manager),
    );
    let listed = mcp.list_tools().await.tool_names();
    for tool in [
        "create_key",
        "change_key",
        "replace_key_secret",
        "revoke_key",
        "create_team",
        "list_keys",
        "show_key",
    ] {
        assert!(listed.iter().any(|name| name == tool), "{tool}");
    }
    let refused = mcp
        .call_tool(
            "create_key",
            json!({"body": {"name": "tool-made", "dashboard_role": "admin"}}),
        )
        .await;
    assert_eq!(refused.result()["isError"], true);
    assert!(
        refused.content_text().contains("full admin"),
        "{}",
        refused.body
    );
    let arguments = json!({"body": {"name": "tool-made"}, "idempotency_key": "tool-1"});
    let made = mcp.call_tool("create_key", arguments.clone()).await;
    assert_eq!(made.result()["isError"], false, "{}", made.body);
    let secret = secret_of(&made.result()["structuredContent"]);
    let repeated = mcp.call_tool("create_key", arguments).await;
    assert!(
        repeated.result()["structuredContent"]["secret_note"].is_string(),
        "{}",
        repeated.body
    );
    assert_absent(&repeated.body.to_string(), &secret, "a repeated call");
    // A secret sent where none belongs is refused or finds nothing, and the call's record does
    // not keep it.
    let sent = mcp
        .call_tool(
            "replace_key_secret",
            json!({"name": "tool-made", "body": {"version": 1, "secret": secret}}),
        )
        .await;
    assert_eq!(sent.result()["isError"], true, "{}", sent.body);
    let searched = mcp.call_tool("list_keys", json!({"search": secret})).await;
    assert_eq!(searched.result()["isError"], false, "{}", searched.body);
    let named = mcp.call_tool(&secret, json!({})).await;
    assert_absent(&named.body.to_string(), &secret, "the answer");
    assert_eq!(
        count(
            &pair,
            "SELECT count(*) FROM agent_calls WHERE tool = 'agwp_[removed]'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pair,
            "SELECT count(*) FROM agent_calls WHERE arguments::text LIKE '%agwp\\_[removed]%'"
        )
        .await,
        2
    );
    assert_absent(&whole_database(&pair).await, &secret, "the database");

    // A full admin changes a key with admin access.
    let changed = api(
        &pair,
        1,
        &admin,
        "PATCH",
        "/keys/clerk",
        Some(json!({"version": 1, "permission_sets": [], "dashboard_role": "viewer"})),
        StatusCode::OK,
    )
    .await;
    assert_eq!(changed["dashboard_role"], "viewer");
    assert_eq!(changed["permission_sets"], json!([]));
    assert_eq!(
        count(
            &pair,
            "SELECT count(*) FROM agents WHERE key_id IS NOT NULL"
        )
        .await,
        0
    );
    api(
        &pair,
        0,
        &admin,
        "POST",
        "/keys/boss/revoke",
        Some(json!({"version": 1})),
        StatusCode::OK,
    )
    .await;
}
