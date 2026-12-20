//! Budget settings against Postgres: the first start writes the settings' budgets, once, even
//! when instances start at the same time: the defaults replace the stored ones and go to callers
//! first seen afterwards, and initial budgets are added without their owners also receiving the
//! defaults. After that the database holds the budgets: later starts change nothing, whatever the
//! settings list, and say when the settings differ.

use std::time::Duration;

use behaviour_tests::wait::poll_until;
use companion::budgets::{Applied, Budgets, SETTINGS_LOCK, apply};
use companion::callers::record_caller;
use companion::check::identity::{Caller, CallerKind};
use companion::config::Config;

use deadpool_postgres::Pool;

use crate::support::{Database, config};

const SETTINGS: &str = r#"
[budgets]
time_zone = "Asia/Kolkata"

[[budgets.defaults]]
owner = "user"
period = "hour"
limit = "0.50"

[[budgets.defaults]]
owner = "user"
period = "week"
limit = "10"

[[budgets.initial]]
owner = "team"
id = "blue"
period = "custom"
length = "20s"
start = "2026-01-01T00:00:00"
limit = "0.000005"

[[budgets.initial]]
owner = "organization"
id = "acme"
period = "day"
limit = "100"
"#;

/// The budgets of a settings file whose budget section is `text`.
fn budgets_of(text: &str) -> Budgets {
    let parsed = Config::parse(&format!(
        "[database]\nurl = \"postgres://companion@localhost/companion\"\n\
         [model_groups]\ngroup-a = [\"model-a\"]\n[policy]\nkind = \"allow-signed-in\"\n{text}"
    ))
    .expect("valid settings");
    Budgets::from_settings(&parsed.budgets).expect("valid budgets")
}

/// Applies the settings' budgets on a connection from `pool`.
async fn apply_on(pool: &Pool, budgets: &Budgets) -> Result<Applied, companion::Error> {
    let mut client = pool.get().await?;
    apply(&mut client, budgets).await
}

/// Every budget as (owner kind, owner id, period, length, anchor, limit), sorted.
async fn stored_budgets(database: &Database) -> Vec<String> {
    let client = database.pool.get().await.expect("connection");
    let mut rows: Vec<String> = client
        .query(
            "SELECT owner_kind || ' ' || owner_id || ' ' || period_kind || ' ' ||
                    coalesce(period_seconds::text, '-') || ' ' ||
                    coalesce(floor(extract(epoch FROM period_anchor))::text, '-') || ' ' ||
                    limit_nanos
             FROM budgets",
            &[],
        )
        .await
        .expect("budgets")
        .iter()
        .map(|row| row.get(0))
        .collect();
    rows.sort_unstable();
    rows
}

async fn stored_defaults(database: &Database) -> Vec<String> {
    let client = database.pool.get().await.expect("connection");
    client
        .query(
            "SELECT owner_kind || ' ' || period_kind || ' ' || limit_nanos
             FROM default_budgets ORDER BY id",
            &[],
        )
        .await
        .expect("defaults")
        .iter()
        .map(|row| row.get(0))
        .collect()
}

fn user(id: &str, team: &str, org: &str) -> Caller {
    Caller {
        kind: CallerKind::Token,
        user: Some(id.to_owned()),
        team: Some(team.to_owned()),
        org: Some(org.to_owned()),
        roles: Vec::new(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_budgets_are_written_once_and_defaults_go_to_new_callers() {
    let database = Database::migrated().await;
    // A default stored earlier, which the settings replace.
    database
        .execute(
            "INSERT INTO default_budgets (owner_kind, period_kind, limit_nanos)
             VALUES ('team', 'month', 1)",
        )
        .await;
    let settings = budgets_of(SETTINGS);

    // Four instances starting at once: the defaults are replaced whole, and each initial budget
    // is added exactly once.
    let tasks: Vec<_> = (0..4)
        .map(|_| {
            let pool = database.pool.clone();
            let settings = settings.clone();
            tokio::spawn(async move { apply_on(&pool, &settings).await.map_err(|e| e.to_string()) })
        })
        .collect();
    let mut added = 0;
    let mut replaced = Vec::new();
    for task in tasks {
        let applied = task.await.expect("task").expect("applied");
        replaced.extend(applied.defaults);
        added += applied.initial_added;
    }
    assert_eq!(
        replaced,
        [2],
        "the defaults are replaced once, by one instance"
    );
    assert_eq!(added, 2, "each initial budget added once");
    assert_eq!(
        stored_defaults(&database).await,
        ["user hour 500000000", "user week 10000000000"]
    );
    // 2026-01-01T00:00 in India is 2025-12-31T18:30Z.
    let initial = [
        "org acme day - - 100000000000",
        "team blue custom 20 1767205800 5000",
    ];
    assert_eq!(stored_budgets(&database).await, initial);

    // A later start with the same settings writes nothing and finds nothing different.
    let again = apply_on(&database.pool, &settings).await.expect("applied");
    assert!(!again.written && !again.ignored_differences, "{again:?}");
    // A changed budget is never overwritten by a later start, which says the settings differ.
    database
        .execute("UPDATE budgets SET limit_nanos = 7 WHERE owner_id = 'acme'")
        .await;
    let again = apply_on(&database.pool, &settings).await.expect("applied");
    assert_eq!(again.initial_added, 0);
    assert!(again.ignored_differences);
    assert_eq!(
        stored_budgets(&database).await,
        ["org acme day - - 7", "team blue custom 20 1767205800 5000"]
    );

    // A user first seen now receives the user defaults; the team and organization named in the
    // settings already exist, so they receive no defaults of their own (there are none for
    // their kinds anyway), and keep exactly their listed budgets.
    let standing = record_caller(
        &database.pool,
        &user("https://issuer#alice", "blue", "acme"),
    )
    .await
    .expect("recorded");
    assert_eq!(standing.created, 1, "only the user is new");
    let budgets = stored_budgets(&database).await;
    assert!(
        budgets.contains(&"user https://issuer#alice hour - - 500000000".to_owned()),
        "{budgets:?}"
    );
    assert!(
        budgets.contains(&"user https://issuer#alice week - - 10000000000".to_owned()),
        "{budgets:?}"
    );
    assert_eq!(budgets.len(), 4, "{budgets:?}");

    // Later starts keep the stored defaults, whether the settings leave them out or list others
    // (here, none at all).
    let without = budgets_text_without_defaults();
    apply_on(&database.pool, &budgets_of(&without))
        .await
        .expect("applied");
    assert_eq!(stored_defaults(&database).await.len(), 2);
    let emptied = without.replacen(
        "time_zone = \"Asia/Kolkata\"\n",
        "time_zone = \"Asia/Kolkata\"\ndefaults = []\n",
        1,
    );
    assert_ne!(emptied, without);
    let again = apply_on(&database.pool, &budgets_of(&emptied))
        .await
        .expect("applied");
    assert_eq!(again.defaults, None);
    assert!(again.ignored_differences);
    assert_eq!(stored_defaults(&database).await.len(), 2);

    // An initial budget removed (as in the admin interface) is not added again by a later start.
    database
        .execute("DELETE FROM budgets WHERE owner_id = 'acme'")
        .await;
    let again = apply_on(&database.pool, &settings).await.expect("applied");
    assert_eq!(again.initial_added, 0);
    assert!(
        !stored_budgets(&database)
            .await
            .iter()
            .any(|budget| budget.contains("acme")),
        "the removed budget stays removed"
    );
}

/// The settings with their default budgets left out.
fn budgets_text_without_defaults() -> String {
    let start = SETTINGS.find("[[budgets.defaults]]").expect("defaults");
    let end = SETTINGS.find("[[budgets.initial]]").expect("initial");
    format!("{}{}", &SETTINGS[..start], &SETTINGS[end..])
}

/// Only the first start writes the settings' budgets, even one that lists none: a later start
/// neither adds an initial budget nor replaces defaults (here, ones added in the admin interface
/// after a first start that listed no defaults) with an empty list. It says the settings differ,
/// except for a custom start moved by a whole number of periods, which names the same periods.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_first_start_writes_the_settings_budgets() {
    let database = Database::migrated().await;
    let first = apply_on(&database.pool, &budgets_of("[budgets]\n"))
        .await
        .expect("applied");
    assert!(first.written);
    assert_eq!(first.defaults, None);
    // A default added later, as in the admin interface.
    database
        .execute(
            "INSERT INTO default_budgets (owner_kind, period_kind, limit_nanos)
             VALUES ('user', 'day', 5)",
        )
        .await;
    let custom = |start: &str| {
        format!(
            "[[budgets.initial]]\nowner = \"team\"\nid = \"blue\"\n\
             period = \"custom\"\nlength = \"6h\"\nstart = \"{start}\"\nlimit = \"1\"\n"
        )
    };
    let later = apply_on(
        &database.pool,
        &budgets_of(&format!(
            "[budgets]\ndefaults = []\n{}",
            custom("2026-01-01T00:00:00")
        )),
    )
    .await
    .expect("applied");
    assert!(!later.written);
    assert_eq!((later.defaults, later.initial_added), (None, 0));
    assert!(later.ignored_differences);
    assert_eq!(stored_defaults(&database).await, ["user day 5"]);
    assert!(stored_budgets(&database).await.is_empty());

    // With the budget in place, a start moved by whole periods names the same periods; one that
    // moves the boundaries differs.
    database
        .execute(
            "INSERT INTO budgets (owner_kind, owner_id, period_kind, period_seconds,
                                  period_anchor, limit_nanos)
             VALUES ('team', 'blue', 'custom', 21600, '2026-01-01T00:00:00Z', 1000000000)",
        )
        .await;
    for (start, differs) in [
        ("2026-01-01T06:00:00", false),
        ("2025-12-30T18:00:00", false),
        ("2026-01-01T01:00:00", true),
    ] {
        let applied = apply_on(
            &database.pool,
            &budgets_of(&format!("[budgets]\n{}", custom(start))),
        )
        .await
        .expect("applied");
        assert_eq!(applied.ignored_differences, differs, "{start}");
        assert_eq!(applied.initial_added, 0, "{start}");
    }
}

/// A stop requested while startup waits for another instance holding the budget settings' lock
/// ends startup at once, and the wait is cancelled inside Postgres.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_while_waiting_for_the_budget_settings_lock_ends_startup() {
    let database = Database::migrated().await;
    let holder = database.pool.get().await.expect("connection");
    holder
        .execute("SELECT pg_advisory_lock($1)", &[&SETTINGS_LOCK])
        .await
        .expect("lock");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let started = companion::server::start(config(&database.url), async {
        let _ = stopped.await;
    })
    .await
    .expect("starts");
    let waiting = || {
        let pool = database.pool.clone();
        async move {
            let client = pool.get().await.ok()?;
            let row = client
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE starts_with(application_name, 'agentgateway-plus-companion/')
                       AND wait_event_type = 'Lock' AND wait_event = 'advisory'",
                    &[],
                )
                .await
                .ok()?;
            Some(row.get::<_, i64>(0))
        }
    };
    let found = poll_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let check = waiting();
        async move { check.await.filter(|count| *count > 0) }
    })
    .await;
    assert!(
        found.is_some(),
        "startup never waited for the budget settings' lock"
    );
    stop.send(()).expect("running");
    tokio::time::timeout(Duration::from_secs(3), started.finished)
        .await
        .expect("stops within 3 seconds while waiting for the lock")
        .expect("task")
        .expect("a requested stop is not an error");
    let cancelled = poll_until(Duration::from_secs(5), Duration::from_millis(100), || {
        let check = waiting();
        async move { check.await.filter(|count| *count == 0) }
    })
    .await;
    assert!(
        cancelled.is_some(),
        "the wait for the lock still runs inside Postgres"
    );
}
