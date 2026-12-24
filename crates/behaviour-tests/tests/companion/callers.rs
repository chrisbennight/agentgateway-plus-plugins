//! User, team, and organization records against Postgres: created once when first seen, even by
//! many first requests at the same time, with the default budgets, and blocking.

use std::collections::{BTreeMap, HashMap};

use companion::callers::{CallerRecords, RECORD_CALLER, Standing, record_caller};
use companion::check::identity::{Caller, CallerKind, ModelSignIn, SignInRule};
use companion::check::input::{CheckInput, Credentials, Point, Token};
use companion::check::pipeline::{Identified, IdentityStage};
use companion::config::SignIn;
use serde_json::{Value, json};

use crate::mcp::add_key;
use crate::support::Database;

const ISSUER: &str = "https://issuer.example";

fn caller(user: Option<&str>, team: Option<&str>, org: Option<&str>) -> Caller {
    Caller {
        kind: if user.is_some() {
            CallerKind::Token
        } else {
            CallerKind::ApiKey
        },
        user: user.map(str::to_owned),
        team: team.map(str::to_owned),
        org: org.map(str::to_owned),
        roles: Vec::new(),
    }
}

/// Default budgets: one per user, two per team (hour and day), and one custom one per
/// organization.
const DEFAULTS: &str = "INSERT INTO default_budgets (owner_kind, period_kind, limit_nanos) VALUES
         ('user', 'hour', 100), ('team', 'hour', 1000), ('team', 'day', 5000);
     INSERT INTO default_budgets (owner_kind, period_kind, period_seconds, period_anchor,
                                  limit_nanos)
         VALUES ('org', 'custom', 21600, to_timestamp(0), 9000);";

/// The rows of each records table, and every budget as (owner kind, owner id, period, limit),
/// sorted.
async fn contents(database: &Database) -> (BTreeMap<&'static str, Vec<String>>, Vec<String>) {
    let client = database.pool.get().await.expect("connection");
    let mut tables = BTreeMap::new();
    for table in ["users", "teams", "organizations"] {
        let ids: Vec<String> = client
            .query(&format!("SELECT id FROM {table} ORDER BY id"), &[])
            .await
            .expect("records")
            .iter()
            .map(|row| row.get(0))
            .collect();
        tables.insert(table, ids);
    }
    let budgets = client
        .query(
            "SELECT owner_kind || ' ' || owner_id || ' ' || period_kind || ' '
                    || coalesce(period_seconds::text, '-') || ' ' || limit_nanos
             FROM budgets ORDER BY 1",
            &[],
        )
        .await
        .expect("budgets")
        .iter()
        .map(|row| row.get(0))
        .collect();
    (tables, budgets)
}

/// Many first requests of a new user at the same time create the user, team, and organization
/// once each, with each default budget once; first requests of other users of the same team add
/// only their own user.
#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_first_requests_create_each_record_and_its_default_budgets_once() {
    let database = Database::migrated().await;
    database.execute(DEFAULTS).await;
    let alice = caller(
        Some("https://issuer.example#alice"),
        Some("blue"),
        Some("acme"),
    );
    let bob = caller(
        Some("https://issuer.example#bob"),
        Some("blue"),
        Some("acme"),
    );
    let key = caller(None, Some("blue"), Some("acme"));

    let attempts: Vec<_> = (0..48)
        .map(|i| {
            let pool = database.pool.clone();
            let caller = match i % 3 {
                0 => alice.clone(),
                1 => bob.clone(),
                _ => key.clone(),
            };
            tokio::spawn(async move { record_caller(&pool, &caller).await })
        })
        .collect();
    let mut created = 0;
    for attempt in attempts {
        let standing = attempt.await.expect("task").expect("recorded");
        assert!(standing.refusal().is_none());
        created += standing.created;
    }
    assert_eq!(created, 4, "two users, one team, one organization");

    let (tables, budgets) = contents(&database).await;
    assert_eq!(
        tables["users"],
        ["https://issuer.example#alice", "https://issuer.example#bob"]
    );
    assert_eq!(tables["teams"], ["blue"]);
    assert_eq!(tables["organizations"], ["acme"]);
    assert_eq!(
        budgets,
        [
            "org acme custom 21600 9000",
            "team blue day - 5000",
            "team blue hour - 1000",
            "user https://issuer.example#alice hour - 100",
            "user https://issuer.example#bob hour - 100",
        ]
    );

    // Seen again, nothing changes, even after the defaults change: they apply only to new
    // records.
    database
        .execute("UPDATE default_budgets SET limit_nanos = 1; DELETE FROM default_budgets WHERE owner_kind = 'org'")
        .await;
    let standing = record_caller(&database.pool, &alice)
        .await
        .expect("recorded");
    assert_eq!(standing, Standing::default());
    assert_eq!(contents(&database).await, (tables, budgets));
}

/// The record creation's guarantee does not depend on timing: while one transaction has created
/// a team but not committed, other first requests naming it wait for it and then create nothing
/// more; their new users are still created.
#[tokio::test(flavor = "multi_thread")]
async fn first_requests_wait_for_a_record_being_created_and_then_create_nothing_more() {
    let database = Database::migrated().await;
    database.execute(DEFAULTS).await;
    let mut first = database.pool.get().await.expect("connection");
    let transaction = first.transaction().await.expect("transaction");
    let alice = Some("https://issuer.example#alice".to_owned());
    let team = Some("blue".to_owned());
    let org = Some("acme".to_owned());
    let row = transaction
        .query_one(RECORD_CALLER, &[&alice, &team, &org])
        .await
        .expect("record alice");
    assert_eq!(row.get::<_, i64>(2), 3);

    let others: Vec<_> = (0..8)
        .map(|i| {
            let pool = database.pool.clone();
            let user = format!("https://issuer.example#user-{i}");
            tokio::spawn(async move {
                record_caller(&pool, &caller(Some(&user), Some("blue"), Some("acme"))).await
            })
        })
        .collect();
    // The others are waiting for the uncommitted organization and team: Postgres shows all eight
    // waiting on a lock before the first transaction commits.
    let watcher = database.pool.get().await.expect("connection");
    let mut waiting = 0;
    for _ in 0..200 {
        waiting = watcher
            .query_one(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
                &[],
            )
            .await
            .expect("count waiting")
            .get::<_, i64>(0);
        if waiting == 8 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(
        waiting, 8,
        "every other first request waits for the uncommitted records"
    );
    drop(watcher);
    assert!(others.iter().all(|task| !task.is_finished()));
    transaction.commit().await.expect("commit");
    for task in others {
        let standing = task.await.expect("task").expect("recorded");
        assert_eq!(standing.created, 1, "only the user is new");
    }
    let (tables, budgets) = contents(&database).await;
    assert_eq!(tables["users"].len(), 9);
    assert_eq!(tables["teams"], ["blue"]);
    assert_eq!(tables["organizations"], ["acme"]);
    assert_eq!(budgets.len(), 9 + 2 + 1);
}

fn token_check(point: Point, claims: Value) -> CheckInput {
    let Value::Object(claims) = claims else {
        panic!("an object")
    };
    CheckInput {
        point,
        path: "/v1/chat/completions".to_owned(),
        request_id: None,
        model: Some("model-a".to_owned()),
        body_too_large: false,
        image: None,
        input_characters: None,
        service_tier: None,
        routed_model: Some("model-a".to_owned()),
        routed_group: None,
        token: Some(Token {
            claims,
            token_type: Some("at+jwt".to_owned()),
        }),
        credentials: Credentials::default(),
        identity: None,
        upgrade: false,
    }
}

/// A gateway check of a request that sends `secret` in `x-api-key`.
fn key_check(secret: &str) -> CheckInput {
    let headers = HashMap::from([("x-api-key".to_owned(), secret.to_owned())]);
    CheckInput {
        token: None,
        credentials: Credentials::read(&headers),
        ..token_check(Point::Gateway, json!({}))
    }
}

fn status(identified: &Identified) -> (u16, Option<String>) {
    match identified {
        Identified::Caller(caller) => (200, caller.user.clone()),
        Identified::Refused(refusal) => (refusal.status, None),
        Identified::Blocked { caller, refusal } => (refusal.status, caller.user.clone()),
    }
}

/// The identity stage creates the records at the gateway check, and refuses a blocked user, key
/// or team with 403 at the next gateway check, still naming the caller.
/// Unblocking lets the next request through. A caller refused at sign-in creates nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_blocked_user_or_team_is_refused_at_the_next_gateway_check() {
    let database = Database::migrated().await;
    let stage = CallerRecords {
        sign_in: ModelSignIn {
            rule: SignInRule::new(&SignIn::default()),
            pool: database.pool.clone(),
        },
        pool: database.pool.clone(),
    };
    let alice = json!({"iss": ISSUER, "sub": "alice", "team": ["blue", "red"],
                       "organization": "acme"});
    let user = format!("{ISSUER}#alice");
    let gateway = || token_check(Point::Gateway, alice.clone());
    let server = || CheckInput {
        identity: Some(caller(Some(&user), Some("blue"), Some("acme"))),
        ..token_check(
            Point::Server {
                label: "a-primary".to_owned(),
            },
            alice.clone(),
        )
    };
    let identify = |check: CheckInput| {
        let stage = &stage;
        async move { status(&stage.identify(&check).await.expect("identified")) }
    };

    assert_eq!(identify(gateway()).await, (200, Some(user.clone())));
    let (tables, _) = contents(&database).await;
    assert_eq!(tables["users"], std::slice::from_ref(&user));
    assert_eq!(tables["teams"], ["blue"], "the first of several teams");
    assert_eq!(tables["organizations"], ["acme"]);

    database
        .execute(&format!(
            "UPDATE users SET blocked = true WHERE id = '{user}'"
        ))
        .await;
    assert_eq!(identify(gateway()).await, (403, Some(user.clone())));
    // A server check belongs to a request already allowed at the gateway; it does not read the
    // records.
    assert_eq!(identify(server()).await, (200, Some(user.clone())));
    database
        .execute(&format!(
            "UPDATE users SET blocked = false WHERE id = '{user}'"
        ))
        .await;
    assert_eq!(identify(gateway()).await, (200, Some(user.clone())));

    // A blocked team refuses its members and its API keys.
    let [blue, green] = ["1", "2"].map(|digit| format!("agwp_{}", digit.repeat(64)));
    add_key(&database, &blue, "blue-ci", "blue").await;
    add_key(&database, &green, "green-ci", "green").await;
    let key = |name: &str| Some(format!("key:{name}"));
    database
        .execute("UPDATE teams SET blocked = true WHERE id = 'blue'")
        .await;
    assert_eq!(identify(gateway()).await, (403, Some(user.clone())));
    assert_eq!(identify(key_check(&blue)).await, (403, key("blue-ci")));
    assert_eq!(identify(key_check(&green)).await, (200, key("green-ci")));
    database
        .execute("UPDATE teams SET blocked = false WHERE id = 'blue'")
        .await;
    assert_eq!(identify(key_check(&blue)).await, (200, key("blue-ci")));
    database
        .execute("UPDATE users SET blocked = true WHERE id = 'key:blue-ci'")
        .await;
    assert_eq!(identify(key_check(&blue)).await, (403, key("blue-ci")));

    // No sign-in: refused with 401 and nothing is created.
    let no_issuer = token_check(Point::Gateway, json!({"sub": "mallory", "team": "evil"}));
    assert_eq!(identify(no_issuer).await, (401, None));
    let (tables, _) = contents(&database).await;
    let mut users = vec![user, "key:blue-ci".to_owned(), "key:green-ci".to_owned()];
    users.sort();
    assert_eq!(tables["users"], users);
    assert_eq!(tables["teams"], ["blue", "green"]);
}
