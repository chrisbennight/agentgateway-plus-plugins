//! Migrations run at startup, are safe to run more than once, and refuse a database they do not
//! match.

use std::time::Duration;

use behaviour_tests::gateway::http_client;
use behaviour_tests::wait::poll_until;
use companion::migrations::{self, MIGRATIONS, Migration, Runs};

use crate::support::{Database, config};

/// The tables the migrations create.
const TABLES: [&str; 9] = [
    "budgets",
    "budget_usage",
    "audit_log",
    "charges",
    "users",
    "teams",
    "organizations",
    "default_budgets",
    "mcp_tool_reviews",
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

/// A migration in a transaction that only older versions of itself work with.
fn migration(version: i32, name: &'static str, sql: &'static str) -> Migration {
    Migration {
        version,
        name,
        sql,
        oldest_compatible: version,
        runs: Runs::InTransaction,
    }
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
    let original = [migration(
        1,
        "first",
        "CREATE TABLE first_table (id integer)",
    )];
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
        migration(
            2,
            "second",
            "CREATE TABLE second_table (id integer); SELECT * FROM no_such_table",
        ),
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
    let recorded: i64 = client
        .query_one("SELECT count(*) FROM schema_migrations", &[])
        .await
        .expect("count")
        .get(0);
    assert_eq!(recorded, MIGRATIONS.len() as i64);
}

/// A stop requested while startup is still waiting ends it at once, whether it is waiting for
/// Postgres to accept connections or for another instance's migration lock; a migration waiting
/// for the lock closes its connection and leaves nothing behind.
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
    // The service's migration connection, found by the statement it repeats while it waits for
    // the lock (the test's own connections never run it).
    let service_sessions = || {
        let pool = database.pool.clone();
        async move {
            let client = pool.get().await.ok()?;
            let row = client
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE starts_with(application_name, 'agentgateway-plus-companion/')
                       AND pid <> pg_backend_pid()
                       AND query LIKE '%pg_try_advisory_lock%'",
                    &[],
                )
                .await
                .ok()?;
            Some(row.get::<_, i64>(0))
        }
    };
    let waiting = poll_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let check = service_sessions();
        async move { check.await.filter(|count| *count > 0) }
    })
    .await;
    assert!(waiting.is_some(), "the migration never asked for the lock");
    stop.send(()).expect("running");
    tokio::time::timeout(Duration::from_secs(3), started.finished)
        .await
        .expect("stops within 3 seconds while waiting for the migration lock")
        .expect("task")
        .expect("a requested stop is not an error");
    let gone = poll_until(Duration::from_secs(5), Duration::from_millis(100), || {
        let check = service_sessions();
        async move { check.await.filter(|count| *count == 0) }
    })
    .await;
    assert!(
        gone.is_some(),
        "the waiting migration's connection is still open"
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

/// An older version starts against a database a newer version migrated when every migration it
/// does not know says it still works with that older version, and refuses otherwise; rows
/// recorded before the rule existed count as working only with versions that know them.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_version_starts_only_against_newer_migrations_compatible_with_it() {
    let database = Database::empty().await;
    let mut client = database.pool.get().await.expect("connection");
    let first = migration(1, "first", "CREATE TABLE first_table (id integer)");
    let compatible = Migration {
        oldest_compatible: 1,
        ..migration(2, "add", "ALTER TABLE first_table ADD COLUMN note text")
    };
    migrations::apply(&mut client, &[first, compatible])
        .await
        .expect("the newer version applies both");

    let old = migrations::apply(&mut client, &[first])
        .await
        .expect("the older version still starts");
    assert_eq!(old.newer, vec![2]);
    assert_eq!(old.already_applied, vec![1]);
    assert!(old.applied.is_empty());

    let incompatible = migration(3, "drop", "ALTER TABLE first_table DROP COLUMN id");
    migrations::apply(&mut client, &[first, compatible, incompatible])
        .await
        .expect("a newer version applies a migration older ones cannot use");
    for known in [&[first][..], &[first, compatible][..]] {
        let error = migrations::apply(&mut client, known)
            .await
            .expect_err("an older version that does not work with migration 3 stops")
            .to_string();
        assert!(error.contains("migration 3"), "{error}");
        assert!(error.contains("know migration 3 or later"), "{error}");
    }

    // A row written by a version from before the rule has no value: only versions that know the
    // migration may run.
    client
        .batch_execute(
            "INSERT INTO schema_migrations (version, name, checksum) VALUES (4, 'unmarked', 'x')",
        )
        .await
        .expect("insert");
    let all = [first, compatible, incompatible];
    let error = migrations::apply(&mut client, &all)
        .await
        .expect_err("an unmarked newer migration stops startup")
        .to_string();
    assert!(error.contains("migration 4"), "{error}");

    // The same for an unmarked migration numbered below the highest this version knows: a
    // number this version skips is still a migration it does not know.
    let gap = database.new_database_with("gap", "SELECT 1").await;
    let mut client = gap.get().await.expect("connection");
    let third = Migration {
        oldest_compatible: 1,
        ..migration(3, "third", "CREATE TABLE third_table (id integer)")
    };
    migrations::apply(&mut client, &[first, third])
        .await
        .expect("applies 1 and 3");
    client
        .batch_execute(
            "INSERT INTO schema_migrations (version, name, checksum) VALUES (2, 'unmarked', 'x')",
        )
        .await
        .expect("insert");
    let error = migrations::apply(&mut client, &[first, third])
        .await
        .expect_err("an unmarked migration this version skips stops startup")
        .to_string();
    assert!(error.contains("migration 2"), "{error}");
}

/// Two instances starting at the same time, while the first builds an index concurrently, both
/// finish: the second does not wait inside Postgres for the migration lock, where its open
/// snapshot would make the concurrent build wait for it while it waits for the build.
#[tokio::test(flavor = "multi_thread")]
async fn instances_starting_together_finish_a_concurrent_index_build() {
    let database = Database::empty().await;
    let mut client = database.pool.get().await.expect("connection");
    let first = migration(
        1,
        "first",
        "CREATE TABLE items (id integer);
         CREATE FUNCTION slow(id integer) RETURNS integer IMMUTABLE LANGUAGE plpgsql
         AS $$ BEGIN PERFORM pg_sleep(0.005); RETURN id; END $$;
         INSERT INTO items SELECT generate_series(1, 300)",
    );
    migrations::apply(&mut client, &[first])
        .await
        .expect("applies");
    drop(client);
    let index = Migration {
        oldest_compatible: 1,
        runs: Runs::Alone,
        ..migration(
            2,
            "slow_index",
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS items_slow ON items (slow(id))",
        )
    };
    let start = |delay: Duration| {
        let pool = database.pool.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let mut client = deadpool_postgres::Object::take(pool.get().await.expect("connection"));
            migrations::apply(&mut client, &[first, index])
                .await
                .map_err(|error| error.to_string())
        })
    };
    let runs = [start(Duration::ZERO), start(Duration::from_millis(300))];
    let mut applied = Vec::new();
    for run in runs {
        let outcome = tokio::time::timeout(Duration::from_secs(60), run)
            .await
            .expect("both instances finish")
            .expect("task")
            .expect("migrations apply");
        applied.extend(outcome.applied);
    }
    assert_eq!(applied, vec![2], "applied by exactly one instance");
}

/// A migration that older versions cannot use is not applied while an instance of such a
/// version is connected, and is once that instance is gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_migration_older_instances_cannot_use_waits_until_they_are_gone() {
    let database = Database::empty().await;
    let mut client = database.pool.get().await.expect("connection");
    let first = migration(1, "first", "CREATE TABLE first_table (id integer)");
    migrations::apply(&mut client, &[first])
        .await
        .expect("applies");

    // An instance that knows only migration 1, as it names itself.
    let url = format!(
        "{}?application_name=agentgateway-plus-companion%2F1",
        database.url
    );
    let (old, connection) =
        deadpool_postgres::tokio_postgres::connect(&url, deadpool_postgres::tokio_postgres::NoTls)
            .await
            .expect("connect");
    let connection = tokio::spawn(connection);
    old.query_one("SELECT 1", &[]).await.expect("connected");

    // Adding a column is fine for it.
    let compatible = Migration {
        oldest_compatible: 1,
        ..migration(2, "add", "ALTER TABLE first_table ADD COLUMN note text")
    };
    migrations::apply(&mut client, &[first, compatible])
        .await
        .expect("an added column is applied while the older instance runs");

    // Removing the column it reads is not.
    let breaking = migration(3, "drop", "ALTER TABLE first_table DROP COLUMN id");
    let error = migrations::apply(&mut client, &[first, compatible, breaking])
        .await
        .expect_err("refused while the older instance is connected")
        .to_string();
    assert!(error.contains("still connected"), "{error}");
    assert!(error.contains("up to migration 1"), "{error}");

    drop(old);
    let _ = connection.await;
    let applied = poll_until(Duration::from_secs(10), Duration::from_millis(100), || {
        let pool = database.pool.clone();
        async move {
            let mut client = pool.get().await.ok()?;
            migrations::apply(&mut client, &[first, compatible, breaking])
                .await
                .ok()
        }
    })
    .await
    .expect("applied once the older instance is gone");
    assert_eq!(applied.applied, vec![3]);
}

/// A migration that changes a table checks write to gives up waiting for its lock, instead of
/// holding every write up behind it, and is applied once the lock is free. Writes keep going
/// meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn a_migration_waiting_for_a_lock_does_not_hold_up_writes() {
    let database = Database::empty().await;
    let mut client = database.pool.get().await.expect("connection");
    let first = migration(
        1,
        "first",
        "CREATE TABLE busy (id bigint GENERATED ALWAYS AS IDENTITY, at timestamptz DEFAULT now())",
    );
    migrations::apply(&mut client, &[first])
        .await
        .expect("applies");

    // A long transaction that has read the table: an ALTER TABLE must wait for it.
    let reader = database.pool.get().await.expect("connection");
    reader
        .batch_execute("BEGIN; SELECT count(*) FROM busy")
        .await
        .expect("reader");

    let add = Migration {
        oldest_compatible: 1,
        ..migration(2, "add", "ALTER TABLE busy ADD COLUMN note text")
    };
    let migrating = {
        let pool = database.pool.clone();
        tokio::spawn(async move {
            let mut client = pool.get().await.expect("connection");
            migrations::apply(&mut client, &[first, add])
                .await
                .map_err(|error| error.to_string())
        })
    };

    // Writes, as checks make them, while the migration keeps trying.
    let writer = database.pool.get().await.expect("connection");
    let mut slowest = Duration::ZERO;
    let started = std::time::Instant::now();
    while started.elapsed() < Duration::from_secs(3) {
        let write = std::time::Instant::now();
        tokio::time::timeout(
            Duration::from_secs(5),
            writer.execute("INSERT INTO busy DEFAULT VALUES", &[]),
        )
        .await
        .expect("a write is never held up for long")
        .expect("insert");
        slowest = slowest.max(write.elapsed());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        slowest < Duration::from_millis(500),
        "a write waited {slowest:?} behind the migration"
    );
    assert!(
        !migrating.is_finished(),
        "applied while the table was in use"
    );

    reader.batch_execute("COMMIT").await.expect("commit");
    let applied = tokio::time::timeout(Duration::from_secs(30), migrating)
        .await
        .expect("applied once the lock is free")
        .expect("task")
        .expect("applies");
    assert_eq!(applied.applied, vec![2]);
}

/// A migration that runs alone builds an index concurrently, outside any transaction; when a
/// build fails and leaves an invalid index, the next start drops it and builds it again.
#[tokio::test(flavor = "multi_thread")]
async fn an_index_built_alone_survives_an_interrupted_build() {
    let database = Database::empty().await;
    let mut client = database.pool.get().await.expect("connection");
    let first = migration(1, "first", "CREATE TABLE items (code text)");
    migrations::apply(&mut client, &[first])
        .await
        .expect("applies");
    database
        .execute("INSERT INTO items VALUES ('a'), ('a'), ('b')")
        .await;

    let index = Migration {
        oldest_compatible: 1,
        runs: Runs::Alone,
        ..migration(
            2,
            "unique_codes",
            "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS items_by_code ON items (code)",
        )
    };
    let error = migrations::apply(&mut client, &[first, index])
        .await
        .expect_err("the duplicate stops the build")
        .to_string();
    assert!(
        error.contains("migration 2 (unique_codes) failed"),
        "{error}"
    );
    let invalid: i64 = client
        .query_one(
            "SELECT count(*) FROM pg_index WHERE NOT indisvalid
             AND indexrelid = 'items_by_code'::regclass",
            &[],
        )
        .await
        .expect("count")
        .get(0);
    assert_eq!(invalid, 1, "the failed build left an invalid index");

    database
        .execute(
            "DELETE FROM items WHERE ctid IN (SELECT ctid FROM items WHERE code = 'a' LIMIT 1)",
        )
        .await;
    let applied = migrations::apply(&mut client, &[first, index])
        .await
        .expect("built again");
    assert_eq!(applied.applied, vec![2]);
    let valid: bool = client
        .query_one(
            "SELECT indisvalid FROM pg_index WHERE indexrelid = 'items_by_code'::regclass",
            &[],
        )
        .await
        .expect("index")
        .get(0);
    assert!(valid);
}
