//! Migrations run at startup, are safe to run more than once, and refuse a database they do not
//! match.

use std::collections::BTreeMap;
use std::time::Duration;

use behaviour_tests::gateway::http_client;
use behaviour_tests::wait::poll_until;
use companion::migrations::{self, MIGRATIONS, Migration};

use crate::support::{Database, config};

/// The tables the migrations create.
const TABLES: [&str; 11] = [
    "budgets",
    "budget_usage",
    "audit_log",
    "charges",
    "users",
    "teams",
    "organizations",
    "default_budgets",
    "mcp_tool_reviews",
    "mcp_review_modes",
    "key_secrets",
];

#[tokio::test(flavor = "multi_thread")]
async fn adding_tool_reviews_preserves_existing_admin_changes() {
    let database = Database::empty().await;
    let mut client = database.pool.get().await.unwrap();
    let before = MIGRATIONS.partition_point(|m| m.version < 16);
    migrations::apply(&mut client, &MIGRATIONS[..before])
        .await
        .unwrap();
    database
        .execute(
            "INSERT INTO admin_changes (admin, action, target_kind, target_id, after)
         VALUES ('ada', 'user.block', 'user', 'alice', '{\"blocked\":true}')",
        )
        .await;
    let applied = migrations::apply(&mut client, MIGRATIONS).await.unwrap();
    assert!(applied.applied.contains(&16));
    let row = client
        .query_one(
            "SELECT target_id, after->>'blocked' FROM admin_changes WHERE admin = 'ada'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, &str>(0), "alice");
    assert_eq!(row.get::<_, &str>(1), "true");
}

/// A tool that worked before the upgrade to review modes works after it, in the default mode and
/// where approval is required, without being listed again, and a rejection still holds, also one
/// whose tool had changed since.
#[tokio::test(flavor = "multi_thread")]
async fn adding_review_modes_hides_no_tool_and_keeps_every_rejection() {
    use companion::config::{ReviewMode, ToolReviewSettings};
    use companion::mcp::Records;
    use companion::mcp::reviews::{Definition, Reviewed, Reviews, Withheld};

    let database = Database::empty().await;
    let mut client = database.pool.get().await.unwrap();
    let before = MIGRATIONS.partition_point(|m| m.version < 35);
    migrations::apply(&mut client, &MIGRATIONS[..before])
        .await
        .unwrap();
    // As the release before recorded an approved tool whose text has changed since.
    let mut edited = serde_json::json!({"name": "docs_edited", "description": "New"});
    let definition = edited.to_string();
    let fingerprint: String = {
        use sha2::{Digest, Sha256};
        edited.sort_all_objects();
        Sha256::digest(edited.to_string().as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    };
    database
        .execute(&format!(
            "INSERT INTO mcp_tool_reviews
                 (server, tool, fingerprint, definition, last_approved, state)
             VALUES ('docs', 'approved', 'a', '{{}}', '{{}}', 'approved'),
                    ('docs', 'new', 'b', '{{}}', NULL, 'pending'),
                    ('docs', 'edited', '{fingerprint}', '{definition}',
                     '{{\"name\":\"edited\",\"description\":\"Old\"}}', 'pending'),
                    ('docs', 'rejected', 'c', '{{}}', NULL, 'rejected'),
                    ('docs', 'changed', 'd', '{{}}', NULL, 'pending'),
                    ('docs', 'forgiven', 'e', '{{}}', NULL, 'pending');
             INSERT INTO admin_changes (admin, action, target_kind, target_id, after)
             SELECT 'ada', action, 'mcp_tool', '1', jsonb_build_object('server', 'docs', 'tool', tool)
             FROM (VALUES ('mcp_tool.approve', 'changed'), ('mcp_tool.reject', 'changed'),
                          ('mcp_tool.reject', 'forgiven'), ('mcp_tool.approve', 'forgiven'))
                 AS decision(action, tool)"
        ))
        .await;
    migrations::apply(&mut client, MIGRATIONS).await.unwrap();
    let records = |mode| Records {
        pool: database.pool.clone(),
        reviews: ToolReviewSettings {
            mode,
            ..Default::default()
        },
        metrics: Default::default(),
    };
    let (default, require) = (records(None), records(Some(ReviewMode::Require)));
    let (waiting, rejected) = (Some(Withheld::AwaitingReview), Some(Withheld::Rejected));
    for (tool, by_default, required) in [
        ("approved", None, None),
        ("new", None, waiting),
        // Edited text does not block, even before the definition is listed again.
        ("edited", None, None),
        ("rejected", rejected, rejected),
        ("changed", rejected, rejected),
        ("forgiven", None, waiting),
    ] {
        assert_eq!(default.withheld("docs", tool).await.unwrap(), by_default);
        assert_eq!(
            require.withheld("docs", tool).await.unwrap(),
            required,
            "{tool}"
        );
    }
    // The edited text is not counted as waiting for approval either.
    let modes = companion::admin::store::review_modes(&database.pool, &require.reviews)
        .await
        .unwrap();
    assert_eq!(modes["servers"][0]["pending"], 4);
    assert_eq!(modes["servers"][0]["needs_approval"], 2);
    // An instance of the release before may go on running for a while. It sets a changed
    // definition to pending without knowing of the rejection, which holds all the same, until
    // an approval, by that instance too, ends it.
    for (change, by_default) in [
        ("state = 'pending', fingerprint = 'c2'", rejected),
        ("state = 'pending', fingerprint = 'c3'", rejected),
        ("state = 'approved', last_approved = definition", None),
        ("state = 'pending', fingerprint = 'c4'", None),
        ("state = 'rejected'", rejected),
        ("state = 'pending', fingerprint = 'c5'", rejected),
    ] {
        let update = format!("UPDATE mcp_tool_reviews SET {change} WHERE tool = 'rejected'");
        database.execute(&update).await;
        assert_eq!(
            default.withheld("docs", "rejected").await.unwrap(),
            by_default,
            "{change}"
        );
    }
    // Nor does a comparison made for one definition count again when that definition comes back
    // after the earlier release recorded another, which was then approved.
    let schema = |kind: &str, text: &str| serde_json::json!({"description": text, "inputSchema": {"type": kind}});
    let approve = "UPDATE mcp_tool_reviews SET state = 'approved', last_approved = definition
                   WHERE tool = 'returning'";
    let mut first = schema("object", "Old");
    let mut second = schema("object", "New");
    let list = async |value: &mut serde_json::Value| {
        let definition = Definition::new("docs", "returning", value);
        require.review(&[definition]).await.unwrap()
    };
    list(&mut first).await;
    database.execute(approve).await;
    assert!(matches!(
        &list(&mut second).await[..],
        [Reviewed::AsApproved(_)]
    ));
    let client = database.pool.get().await.unwrap();
    let recorded = client
        .query_one(
            "SELECT fingerprint, definition FROM mcp_tool_reviews WHERE tool = 'returning'",
            &[],
        )
        .await
        .unwrap();
    let as_earlier_release = async |fingerprint: &str, definition: &str| {
        client
            .execute(
                "UPDATE mcp_tool_reviews SET state = 'pending', fingerprint = $1, definition = $2
                 WHERE tool = 'returning'",
                &[&fingerprint, &definition],
            )
            .await
            .unwrap();
    };
    as_earlier_release("another", &schema("string", "New").to_string()).await;
    database.execute(approve).await;
    as_earlier_release(recorded.get(0), recorded.get(1)).await;
    assert_eq!(
        require.withheld("docs", "returning").await.unwrap(),
        waiting
    );
    assert_eq!(
        list(&mut second).await,
        [Reviewed::Withheld(Withheld::AwaitingReview)]
    );
    // Callers see the approved text of the edited tool.
    let listed = require
        .review(&[Definition::new("docs", "edited", &mut edited)])
        .await
        .unwrap();
    assert!(matches!(&listed[..], [Reviewed::AsApproved(shown)] if shown["description"] == "Old"));
    assert_eq!(require.withheld("docs", "edited").await.unwrap(), None);
}

/// While the upgrade to review modes waits for a long administrative change to end, such as an
/// import of budgets, a price update or a review, the running instances go on reading the reviews.
#[tokio::test(flavor = "multi_thread")]
async fn adding_review_modes_waits_for_a_change_without_holding_up_requests() {
    let database = Database::empty().await;
    let mut client = database.pool.get().await.unwrap();
    let before = MIGRATIONS.partition_point(|m| m.version < 35);
    migrations::apply(&mut client, &MIGRATIONS[..before])
        .await
        .unwrap();
    database
        .execute(
            "INSERT INTO mcp_tool_reviews (server, tool, fingerprint, definition, state)
             VALUES ('docs', 'search', 'a', '{}', 'pending')",
        )
        .await;
    let record = "INSERT INTO admin_changes (admin, action, target_kind, target_id, after)
                  VALUES ('ada', 'user.block', 'user', 'alice', '{}')";
    let decide = "UPDATE mcp_tool_reviews SET state = 'approved'";
    let mut running = database.pool.get().await.unwrap();
    let change = running.transaction().await.unwrap();
    change.batch_execute(record).await.unwrap();
    let upgrade =
        tokio::spawn(async move { migrations::apply(&mut client, MIGRATIONS).await.unwrap() });
    // A request that waits for longer than this is refused.
    let reader = database.pool.get().await.unwrap();
    reader
        .batch_execute("SET lock_timeout = '300ms'")
        .await
        .unwrap();
    let read = async || {
        for _ in 0..30 {
            reader
                .query("SELECT state FROM mcp_tool_reviews", &[])
                .await
                .expect("the reviews can be read");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    read().await;
    // The change also holds a review, and then records more: neither waits for the other for good.
    change.batch_execute(decide).await.unwrap();
    read().await;
    change.batch_execute(record).await.unwrap();
    assert!(!upgrade.is_finished());
    change.commit().await.unwrap();
    assert!(upgrade.await.unwrap().applied.contains(&35));
}

/// While the upgrade to one audit record for each tool list waits for a long report to end, the
/// running instances go on writing audit records.
#[tokio::test(flavor = "multi_thread")]
async fn adding_tool_counts_waits_for_a_report_without_holding_up_requests() {
    let database = Database::empty().await;
    let mut client = database.pool.get().await.unwrap();
    let before = MIGRATIONS.partition_point(|m| m.version < 36);
    migrations::apply(&mut client, &MIGRATIONS[..before])
        .await
        .unwrap();
    let mut reporting = database.pool.get().await.unwrap();
    let report = reporting.transaction().await.unwrap();
    report
        .batch_execute("SELECT count(*) FROM audit_log")
        .await
        .unwrap();
    let upgrade =
        tokio::spawn(async move { migrations::apply(&mut client, MIGRATIONS).await.unwrap() });
    // A request that waits for longer than this is refused.
    let writer = database.pool.get().await.unwrap();
    writer
        .batch_execute("SET lock_timeout = '300ms'")
        .await
        .unwrap();
    for _ in 0..50 {
        writer
            .batch_execute(
                "INSERT INTO audit_log (recorded_at, point, allowed, status, reason)
                 VALUES (now(), 'mcp', true, 200, 'allowed')",
            )
            .await
            .expect("requests are recorded");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!upgrade.is_finished());
    report.commit().await.unwrap();
    assert!(upgrade.await.unwrap().applied.contains(&36));
}

/// The upgrade that lets a proposer decide their own proposal drops the two checks that required
/// someone else, and leaves every other check of the two tables as it was.
#[tokio::test(flavor = "multi_thread")]
async fn letting_a_proposer_decide_drops_only_the_checks_against_it() {
    let database = Database::empty().await;
    let mut client = database.pool.get().await.unwrap();
    let before = MIGRATIONS.partition_point(|m| m.version < 37);
    migrations::apply(&mut client, &MIGRATIONS[..before])
        .await
        .unwrap();
    let mut expected = price_checks(&database).await;
    for (check, column) in [
        ("price_proposals_check", "proposed_by"),
        ("price_versions_approved_by_another", "set_by"),
    ] {
        let dropped = expected
            .remove(check)
            .expect("the check before the upgrade");
        assert!(dropped.contains(column), "{check}: {dropped}");
    }
    let applied = migrations::apply(&mut client, &MIGRATIONS[..=before])
        .await
        .unwrap();
    assert_eq!(applied.applied, [37]);
    assert_eq!(price_checks(&database).await, expected);
}

/// The check constraints of the proposal and price version tables, by name.
async fn price_checks(database: &Database) -> BTreeMap<String, String> {
    let client = database.pool.get().await.expect("connection");
    client
        .query(
            "SELECT conname::text, pg_get_constraintdef(oid) FROM pg_constraint
             WHERE contype = 'c'
               AND conrelid IN ('price_proposals'::regclass, 'price_versions'::regclass)",
            &[],
        )
        .await
        .expect("checks")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect()
}

/// While the upgrade that gives keys records of their own waits for a change to users to end,
/// the running instances go on checking requests, which writes to the same table.
#[tokio::test(flavor = "multi_thread")]
async fn adding_keys_waits_for_a_change_without_holding_up_requests() {
    let database = Database::empty().await;
    let mut client = database.pool.get().await.unwrap();
    let before = MIGRATIONS.partition_point(|m| m.version < 38);
    migrations::apply(&mut client, &MIGRATIONS[..before])
        .await
        .unwrap();
    let mut running = database.pool.get().await.unwrap();
    let change = running.transaction().await.unwrap();
    change
        .batch_execute("INSERT INTO users (id) VALUES ('https://issuer#alice')")
        .await
        .unwrap();
    let upgrade =
        tokio::spawn(async move { migrations::apply(&mut client, MIGRATIONS).await.unwrap() });
    // A request that waits for longer than this is refused.
    let request = database.pool.get().await.unwrap();
    request
        .batch_execute("SET lock_timeout = '300ms'")
        .await
        .unwrap();
    let check = async || {
        for _ in 0..30 {
            request
                .execute(
                    companion::callers::RECORD_CALLER,
                    &[&Some("https://issuer#bob"), &Some("blue"), &None::<&str>],
                )
                .await
                .expect("requests are checked");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    check().await;
    // The change goes on to a team, which the upgrade needs too: neither waits for good.
    change
        .batch_execute("INSERT INTO teams (id) VALUES ('green')")
        .await
        .unwrap();
    check().await;
    assert!(!upgrade.is_finished());
    change.commit().await.unwrap();
    assert!(upgrade.await.unwrap().applied.contains(&38));
}

/// While the upgrade to keys waits for a long read of the change history to end, the running
/// instances go on checking requests.
#[tokio::test(flavor = "multi_thread")]
async fn adding_keys_waits_for_a_history_read_without_holding_up_requests() {
    let database = Database::empty().await;
    let mut client = database.pool.get().await.unwrap();
    let before = MIGRATIONS.partition_point(|m| m.version < 38);
    migrations::apply(&mut client, &MIGRATIONS[..before])
        .await
        .unwrap();
    let mut reading = database.pool.get().await.unwrap();
    let read = reading.transaction().await.unwrap();
    read.batch_execute("SELECT count(*) FROM admin_changes")
        .await
        .unwrap();
    let upgrade =
        tokio::spawn(async move { migrations::apply(&mut client, MIGRATIONS).await.unwrap() });
    // A request that waits for longer than this is refused.
    let request = database.pool.get().await.unwrap();
    request
        .batch_execute("SET lock_timeout = '300ms'")
        .await
        .unwrap();
    for _ in 0..50 {
        request
            .execute(
                companion::callers::RECORD_CALLER,
                &[&Some("https://issuer#bob"), &Some("blue"), &None::<&str>],
            )
            .await
            .expect("requests are checked");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!upgrade.is_finished());
    read.commit().await.unwrap();
    let applied = upgrade.await.unwrap().applied;
    assert!(
        applied.contains(&38) && applied.contains(&39),
        "{applied:?}"
    );
}

/// Users and agents recorded before keys had records of their own keep what they had: they are
/// people and agents, and an instance of the previous release still records callers.
#[tokio::test(flavor = "multi_thread")]
async fn adding_keys_leaves_existing_users_and_agents() {
    let database = Database::empty().await;
    let mut client = database.pool.get().await.unwrap();
    let before = MIGRATIONS.partition_point(|m| m.version < 38);
    migrations::apply(&mut client, &MIGRATIONS[..before])
        .await
        .unwrap();
    database
        .execute("INSERT INTO users (id, blocked) VALUES ('https://issuer#alice', true)")
        .await;
    database
        .execute(
            "INSERT INTO agents (issuer, subject, display_name, permission_sets)
             VALUES ('https://issuer', 'bot', 'bot', '{read}')",
        )
        .await;
    let applied = migrations::apply(&mut client, MIGRATIONS).await.unwrap();
    assert!(applied.applied.contains(&38));
    client
        .execute(
            companion::callers::RECORD_CALLER,
            &[&Some("key:blue#ci"), &Some("blue"), &None::<&str>],
        )
        .await
        .unwrap();
    let rows = client
        .query("SELECT kind, blocked, version FROM users ORDER BY id", &[])
        .await
        .unwrap();
    let users: Vec<(String, bool, i64)> = rows
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    assert_eq!(
        users,
        [("person".into(), true, 1), ("person".into(), false, 1)]
    );
    let agent = client
        .query_one("SELECT subject, key_id FROM agents", &[])
        .await
        .unwrap();
    assert_eq!(agent.get::<_, &str>(0), "bot");
    assert_eq!(agent.get::<_, Option<&str>>(1), None);
}

async fn table_count(database: &Database) -> i64 {
    let client = database.pool.get().await.expect("connection");
    client
        .query_one(
            "SELECT count(*) FROM information_schema.tables
             WHERE table_schema = 'public' AND table_name = ANY($1)",
            &[&TABLES.to_vec()],
        )
        .await
        .expect("count tables")
        .get(0)
}

/// Applying the migrations twice applies them once; four instances starting together on a fresh
/// database also apply them exactly once between them, without an error, even when the
/// database's default isolation level is repeatable read.
#[tokio::test(flavor = "multi_thread")]
async fn migrations_apply_once_even_when_repeated_or_run_at_the_same_time() {
    let database = Database::empty().await;
    let mut client = database.pool.get().await.expect("connection");
    let versions: Vec<i32> = MIGRATIONS
        .iter()
        .map(|migration| migration.version)
        .collect();
    let first = migrations::apply(&mut client, MIGRATIONS)
        .await
        .expect("first run");
    assert_eq!(first.applied, versions);
    let second = migrations::apply(&mut client, MIGRATIONS)
        .await
        .expect("second run");
    assert!(second.applied.is_empty());
    assert_eq!(second.already_applied, versions);
    drop(client);
    assert_eq!(table_count(&database).await, TABLES.len() as i64);

    // This database defaults to repeatable read; the migration must still see what the instance
    // that held the lock before it committed. (The service's connections also set read committed
    // themselves, so the default is read from the database's settings.)
    let fresh = database
        .new_database_with(
            "concurrent",
            "ALTER DATABASE concurrent SET default_transaction_isolation = 'repeatable read'",
        )
        .await;
    let isolation: String = fresh
        .get()
        .await
        .expect("connection")
        .query_one(
            "SELECT array_to_string(setconfig, ',') FROM pg_db_role_setting
             WHERE setdatabase = (SELECT oid FROM pg_database WHERE datname = current_database())",
            &[],
        )
        .await
        .expect("database settings")
        .get(0);
    assert_eq!(isolation, "default_transaction_isolation=repeatable read");
    let runs = (0..4).map(|_| {
        let pool = fresh.clone();
        tokio::spawn(async move {
            let mut client = pool.get().await.expect("connection");
            migrations::apply(&mut client, MIGRATIONS)
                .await
                .map_err(|error| error.to_string())
        })
    });
    let mut applied = 0;
    for run in runs.collect::<Vec<_>>() {
        let outcome = run.await.expect("task").expect("migrations apply");
        applied += outcome.applied.len();
    }
    assert_eq!(applied, MIGRATIONS.len(), "applied by exactly one instance");
    let client = fresh.get().await.expect("connection");
    let recorded: i64 = client
        .query_one("SELECT count(*) FROM schema_migrations", &[])
        .await
        .expect("count")
        .get(0);
    assert_eq!(recorded, MIGRATIONS.len() as i64);
}

/// A migration changed after it was applied, or a database migrated by a newer version, stops
/// startup; a failing migration leaves nothing behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_migration_a_newer_database_or_a_failing_migration_is_refused() {
    let database = Database::empty().await;
    let mut client = database.pool.get().await.expect("connection");
    let original = [Migration {
        version: 1,
        name: "first",
        sql: "CREATE TABLE first_table (id integer)",
    }];
    migrations::apply(&mut client, &original)
        .await
        .expect("applies");

    let edited = [Migration {
        sql: "CREATE TABLE first_table (id bigint)",
        ..original[0]
    }];
    let error = migrations::apply(&mut client, &edited)
        .await
        .expect_err("an edited migration is refused")
        .to_string();
    assert!(error.contains("differs"), "{error}");

    let error = migrations::apply(&mut client, &[])
        .await
        .expect_err("an older binary is refused")
        .to_string();
    assert!(error.contains("newer version"), "{error}");

    let failing = [
        original[0],
        Migration {
            version: 2,
            name: "second",
            sql: "CREATE TABLE second_table (id integer); SELECT * FROM no_such_table",
        },
    ];
    let error = migrations::apply(&mut client, &failing)
        .await
        .expect_err("a failing migration is reported")
        .to_string();
    assert!(error.contains("migration 2 (second) failed"), "{error}");
    let leftover: i64 = client
        .query_one(
            "SELECT count(*) FROM information_schema.tables WHERE table_name = 'second_table'",
            &[],
        )
        .await
        .expect("count")
        .get(0);
    assert_eq!(leftover, 0, "a failed migration must leave nothing behind");
}

/// The service applies its migrations at startup and then reports ready; starting it again on
/// the same database applies nothing and is ready again.
#[tokio::test(flavor = "multi_thread")]
async fn the_service_migrates_at_startup_and_reports_ready_each_time() {
    let database = Database::empty().await;
    for run in 0..2 {
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let started = companion::server::start(config(&database.url), async {
            let _ = stopped.await;
        })
        .await
        .expect("starts");
        let base = format!("http://127.0.0.1:{}", started.http.port());
        let client = http_client();
        let ready = poll_until(Duration::from_secs(30), Duration::from_millis(100), || {
            let request = client.get(format!("{base}/readyz"));
            async move {
                let response = request.send().await.ok()?;
                response.status().is_success().then_some(())
            }
        })
        .await;
        assert!(ready.is_some(), "run {run}: the service never became ready");
        let health = client
            .get(format!("{base}/healthz"))
            .send()
            .await
            .expect("health");
        assert!(health.status().is_success());
        let metrics = client
            .get(format!("{base}/metrics"))
            .send()
            .await
            .expect("metrics")
            .text()
            .await
            .expect("metrics text");
        assert!(metrics.contains("companion_ready 1"), "{metrics}");
        stop.send(()).expect("still running");
        started
            .finished
            .await
            .expect("task")
            .expect("stopped cleanly");
    }
    assert_eq!(table_count(&database).await, TABLES.len() as i64);
    let client = database.pool.get().await.expect("connection");
    // Index steps are built in the background and may not be recorded yet; only the migrations
    // are counted.
    let versions: Vec<i32> = MIGRATIONS
        .iter()
        .map(|migration| migration.version)
        .collect();
    let recorded: i64 = client
        .query_one(
            "SELECT count(*) FROM schema_migrations WHERE version = ANY($1)",
            &[&versions],
        )
        .await
        .expect("count")
        .get(0);
    assert_eq!(recorded, MIGRATIONS.len() as i64);
}

/// A stop requested while startup is still waiting ends it at once, whether it is waiting for
/// Postgres to accept connections or for another instance's migration lock; a migration waiting
/// for the lock is cancelled inside Postgres and leaves nothing behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_during_startup_ends_it_promptly() {
    // Postgres never answers: nothing listens on this port.
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let started = companion::server::start(config("postgres://nobody@127.0.0.1:1/none"), async {
        let _ = stopped.await;
    })
    .await
    .expect("starts");
    tokio::time::sleep(Duration::from_millis(500)).await;
    stop.send(()).expect("running");
    tokio::time::timeout(Duration::from_secs(3), started.finished)
        .await
        .expect("stops within 3 seconds while waiting for Postgres")
        .expect("task")
        .expect("a requested stop is not an error");

    // Another instance holds the migration lock.
    let database = Database::empty().await;
    let holder = database.pool.get().await.expect("connection");
    holder
        .execute(
            "SELECT pg_advisory_lock($1)",
            &[&companion::migrations::MIGRATION_LOCK],
        )
        .await
        .expect("lock");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let started = companion::server::start(config(&database.url), async {
        let _ = stopped.await;
    })
    .await
    .expect("starts");
    let waiting_migrations = || {
        let pool = database.pool.clone();
        async move {
            let client = pool.get().await.ok()?;
            let row = client
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE application_name = 'agentgateway-plus-companion'
                       AND wait_event_type = 'Lock' AND wait_event = 'advisory'",
                    &[],
                )
                .await
                .ok()?;
            Some(row.get::<_, i64>(0))
        }
    };
    let waiting = poll_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let check = waiting_migrations();
        async move { check.await.filter(|count| *count > 0) }
    })
    .await;
    assert!(waiting.is_some(), "the migration never waited for the lock");
    stop.send(()).expect("running");
    tokio::time::timeout(Duration::from_secs(3), started.finished)
        .await
        .expect("stops within 3 seconds while waiting for the migration lock")
        .expect("task")
        .expect("a requested stop is not an error");
    let cancelled = poll_until(Duration::from_secs(5), Duration::from_millis(100), || {
        let check = waiting_migrations();
        async move { check.await.filter(|count| *count == 0) }
    })
    .await;
    assert!(
        cancelled.is_some(),
        "the migration still waits inside Postgres"
    );
    holder
        .execute(
            "SELECT pg_advisory_unlock($1)",
            &[&companion::migrations::MIGRATION_LOCK],
        )
        .await
        .expect("unlock");
    let tables: i64 = holder
        .query_one(
            "SELECT count(*) FROM information_schema.tables WHERE table_schema = 'public'",
            &[],
        )
        .await
        .expect("count")
        .get(0);
    assert_eq!(tables, 0, "a cancelled migration leaves nothing behind");
}

/// The service's connections commit durably even when the role's default says otherwise: a
/// role set to `synchronous_commit = off` still gets `on` in every session the service opens,
/// and other options the database URL sets are kept.
#[tokio::test(flavor = "multi_thread")]
async fn the_services_connections_always_commit_durably() {
    let database = Database::empty().await;
    database
        .execute("CREATE ROLE hasty LOGIN; ALTER ROLE hasty SET synchronous_commit = off;")
        .await;
    // Without the service's setting, the role's default applies.
    let url = database
        .url
        .replacen("postgres://agentgateway@", "postgres://hasty@", 1);
    let (plain, connection) =
        deadpool_postgres::tokio_postgres::connect(&url, deadpool_postgres::tokio_postgres::NoTls)
            .await
            .expect("connect");
    let connection = tokio::spawn(connection);
    let default: String = plain
        .query_one("SHOW synchronous_commit", &[])
        .await
        .expect("show")
        .get(0);
    assert_eq!(default, "off");
    drop(plain);
    let _ = connection.await;

    let pool = database.pool_as("hasty");
    // Other options in the URL are kept.
    let with_options = companion::db::pool(
        format!("{url}?options=-c%20search_path%3Dcustom")
            .parse()
            .expect("url"),
        1,
    )
    .expect("pool");
    let client = with_options.get().await.expect("connection");
    let path: String = client
        .query_one("SHOW search_path", &[])
        .await
        .expect("show")
        .get(0);
    assert_eq!(path, "custom");
    let setting: String = client
        .query_one("SHOW synchronous_commit", &[])
        .await
        .expect("show")
        .get(0);
    assert_eq!(setting, "on");
    for _ in 0..3 {
        let client = pool.get().await.expect("connection");
        let setting: String = client
            .query_one("SHOW synchronous_commit", &[])
            .await
            .expect("show")
            .get(0);
        assert_eq!(setting, "on");
    }
}
