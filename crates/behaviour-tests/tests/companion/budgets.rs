//! Budget settings against Postgres: the settings' defaults replace the stored ones and go to
//! callers first seen afterwards; initial budgets are added once, even by instances starting at
//! the same time, and their owners do not also receive the defaults.

use companion::budgets::{Budgets, apply};
use companion::callers::record_caller;
use companion::check::identity::{Caller, CallerKind};
use companion::config::Config;

use crate::support::Database;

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
            tokio::spawn(async move { apply(&pool, &settings).await.map_err(|e| e.to_string()) })
        })
        .collect();
    let mut added = 0;
    for task in tasks {
        let applied = task.await.expect("task").expect("applied");
        assert_eq!(applied.defaults, Some(2));
        added += applied.initial_added;
    }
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

    // A changed budget is never overwritten by a later start.
    database
        .execute("UPDATE budgets SET limit_nanos = 7 WHERE owner_id = 'acme'")
        .await;
    let again = apply(&database.pool, &settings).await.expect("applied");
    assert_eq!(again.initial_added, 0);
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

    // Settings without defaults keep the stored ones; an empty list removes them.
    let without = budgets_text_without_defaults();
    apply(&database.pool, &budgets_of(&without))
        .await
        .expect("applied");
    assert_eq!(stored_defaults(&database).await.len(), 2);
    let emptied = without.replacen(
        "time_zone = \"Asia/Kolkata\"\n",
        "time_zone = \"Asia/Kolkata\"\ndefaults = []\n",
        1,
    );
    assert_ne!(emptied, without);
    apply(&database.pool, &budgets_of(&emptied))
        .await
        .expect("applied");
    assert!(stored_defaults(&database).await.is_empty());
}

/// The settings with their default budgets left out.
fn budgets_text_without_defaults() -> String {
    let start = SETTINGS.find("[[budgets.defaults]]").expect("defaults");
    let end = SETTINGS.find("[[budgets.initial]]").expect("initial");
    format!("{}{}", &SETTINGS[..start], &SETTINGS[end..])
}
