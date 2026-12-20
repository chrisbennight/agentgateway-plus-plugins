//! Database migrations, applied at startup.
//!
//! Each migration is a numbered SQL file in `src/migrations/`, built into the binary. At startup
//! the service applies every migration the database has not seen yet, and records each in the
//! `schema_migrations` table with a SHA-256 checksum of its text. Running again does nothing, so
//! startup is safe to repeat.
//!
//! Instances of two versions run against one database during a rolling upgrade: the first new
//! instance applies its migrations while old instances keep answering checks. So:
//!
//! - **Several instances may start at once.** The runner holds a Postgres advisory lock (a lock on
//!   a number rather than a table) for the whole run, so one instance migrates and the others,
//!   once they hold the lock, find nothing left to do.
//! - **A migration already applied must not change.** If its checksum differs from the recorded
//!   one, startup stops instead of running against a schema the code does not expect.
//! - **Each migration says which older versions still work with it** ([`Migration::oldest_compatible`]),
//!   and the database records it. An instance that finds migrations it does not know (written by a
//!   newer version) starts only if every one of them allows a version that knows what this
//!   instance knows; otherwise it stops, so it never runs against a schema it cannot use. A
//!   migration recorded without this value (by a version from before the rule) allows only
//!   versions that know it.
//! - **A migration that older versions cannot work with waits for them to be gone.** Every
//!   connection names the highest migration its instance knows in its `application_name`. Before
//!   applying a migration whose `oldest_compatible` is above that of an instance still connected,
//!   the runner stops with an error instead. (Versions from before this rule do not name a
//!   migration, so this check cannot see them.)
//! - **Changes that take locks on busy tables wait briefly and try again.** Migrations in a
//!   transaction run with a lock timeout of [`LOCK_TIMEOUT`]: a schema change that would have to
//!   wait for a lock gives up instead of making every check's write queue behind it, and is tried
//!   again after a pause. The new instance is not ready meanwhile; old instances keep serving.
//! - **Indexes on existing tables are built with `CREATE INDEX CONCURRENTLY`**, which does not
//!   block writes but cannot run in a transaction: such a migration is [`Runs::Alone`].
//!
//! Each migration is applied by itself: one that runs in a transaction either takes full effect
//! or none, and is recorded in the same transaction; one that runs alone is recorded once it has
//! succeeded.
//! [`check_rules`] refuses, in a unit test, new migrations that break the rules above in ways
//! that can be seen in their text.
//!
//! This is done with plain SQL files rather than a migration library: the service needs only a
//! handful of migrations, Postgres makes most schema changes transactional, and this keeps the
//! dependencies to the database client the service already uses.

use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio_postgres::GenericClient;
use tokio_postgres::error::SqlState;

use crate::Error;

/// One migration: its number, a short name, its SQL, and how it runs.
#[derive(Clone, Copy, Debug)]
pub struct Migration {
    pub version: i32,
    pub name: &'static str,
    pub sql: &'static str,
    /// The oldest version of the service that still works with a database that has this
    /// migration, named by the highest migration that version knows. A migration that only adds
    /// (a table, a nullable column, a column with a default, an index) keeps the value of the
    /// migration before it, so the previous release can keep running. A migration that removes or
    /// changes something older versions use raises it to the first migration whose version no
    /// longer uses it. It is never above `version`.
    pub oldest_compatible: i32,
    pub runs: Runs,
}

/// How a migration is applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Runs {
    /// In a transaction of its own, with the lock timeout.
    InTransaction,
    /// By itself, outside any transaction, for `CREATE INDEX CONCURRENTLY`. Its SQL is exactly
    /// one statement, and running it again after it was interrupted must work (`IF NOT
    /// EXISTS`); an index an interrupted build left invalid is dropped first.
    Alone,
}

/// Every migration, in the order they are applied. Append new ones; never edit or remove one
/// that has been released.
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "ledger_and_audit_log",
        sql: include_str!("migrations/0001_ledger_and_audit_log.sql"),
        oldest_compatible: 1,
        runs: Runs::InTransaction,
    },
    Migration {
        version: 2,
        name: "audit_policy_decision",
        sql: include_str!("migrations/0002_audit_policy_decision.sql"),
        oldest_compatible: 2,
        runs: Runs::InTransaction,
    },
    Migration {
        version: 3,
        name: "callers",
        sql: include_str!("migrations/0003_callers.sql"),
        oldest_compatible: 3,
        runs: Runs::InTransaction,
    },
    Migration {
        version: 4,
        name: "audit_completeness",
        sql: include_str!("migrations/0004_audit_completeness.sql"),
        oldest_compatible: 4,
        runs: Runs::InTransaction,
    },
    Migration {
        version: 5,
        name: "charge_recorded_budgets",
        sql: include_str!("migrations/0005_charge_recorded_budgets.sql"),
        oldest_compatible: 5,
        runs: Runs::InTransaction,
    },
    Migration {
        version: 6,
        name: "admin_interface",
        sql: include_str!("migrations/0006_admin_interface.sql"),
        oldest_compatible: 6,
        runs: Runs::InTransaction,
    },
    Migration {
        version: 7,
        name: "prices",
        sql: include_str!("migrations/0007_prices.sql"),
        oldest_compatible: 7,
        runs: Runs::InTransaction,
    },
    Migration {
        version: 8,
        name: "kserve_charges",
        sql: include_str!("migrations/0008_kserve_charges.sql"),
        oldest_compatible: 8,
        runs: Runs::InTransaction,
    },
    Migration {
        version: 9,
        name: "mcp_decisions",
        sql: include_str!("migrations/0009_mcp_decisions.sql"),
        oldest_compatible: 9,
        runs: Runs::InTransaction,
    },
    Migration {
        version: 10,
        name: "speech_input",
        sql: include_str!("migrations/0010_speech_input.sql"),
        oldest_compatible: 10,
        runs: Runs::InTransaction,
    },
    Migration {
        version: 11,
        name: "images",
        sql: include_str!("migrations/0011_images.sql"),
        oldest_compatible: 11,
        runs: Runs::InTransaction,
    },
    Migration {
        version: 12,
        name: "realtime",
        sql: include_str!("migrations/0012_realtime.sql"),
        oldest_compatible: 12,
        runs: Runs::InTransaction,
    },
    Migration {
        version: 14,
        name: "mcp_history",
        sql: include_str!("migrations/0014_mcp_history.sql"),
        oldest_compatible: 14,
        runs: Runs::InTransaction,
    },
    Migration {
        version: 15,
        name: "image_options",
        sql: include_str!("migrations/0015_image_options.sql"),
        oldest_compatible: 15,
        runs: Runs::InTransaction,
    },
    Migration {
        version: 16,
        name: "mcp_tool_reviews",
        sql: include_str!("migrations/0016_mcp_tool_reviews.sql"),
        oldest_compatible: 16,
        runs: Runs::InTransaction,
    },
];

/// The first migration [`check_rules`] applies to. Earlier ones were released before the rules.
pub const FIRST_CHECKED_MIGRATION: i32 = 18;

/// The key of the advisory lock held while migrating: any fixed number, unique to this purpose
/// within the database. It spells "agwplus1" in ASCII.
pub const MIGRATION_LOCK: i64 = 0x6167_7770_6c75_7331;

/// How long a migration in a transaction waits for a lock before it gives up and tries again.
/// Short, because while it waits every write to that table waits behind it, and the gateway's
/// checks allow 300 milliseconds.
pub const LOCK_TIMEOUT: Duration = Duration::from_millis(100);

/// The pause after a migration gave up waiting for a lock: it doubles, up to the second value.
const LOCK_RETRY_PAUSE: (Duration, Duration) = (Duration::from_millis(250), Duration::from_secs(5));

/// The start of every connection's `application_name`.
pub const APPLICATION_NAME: &str = "agentgateway-plus-companion";

/// The `application_name` this version's connections use: [`APPLICATION_NAME`], a slash, and the
/// highest migration this version knows.
pub fn application_name() -> String {
    format!("{APPLICATION_NAME}/{}", latest(MIGRATIONS))
}

/// The highest migration in `migrations`, or 0 for none.
fn latest(migrations: &[Migration]) -> i32 {
    migrations.last().map_or(0, |migration| migration.version)
}

/// What [`apply`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    /// Versions applied now.
    pub applied: Vec<i32>,
    /// Versions that were already applied.
    pub already_applied: Vec<i32>,
    /// Versions in the database that this version does not know, all compatible with it.
    pub newer: Vec<i32>,
}

/// One row of `schema_migrations`.
struct Recorded {
    version: i32,
    checksum: String,
    oldest_compatible: i32,
}

/// Applies every pending migration in `migrations` (see the module documentation for the rules).
///
/// It holds a session advisory lock on `client` while it runs and releases it before returning.
/// If the returned future is dropped instead, the lock stays with the connection until the
/// connection closes, so a caller that may drop it must not return the connection to a pool.
pub async fn apply(
    client: &mut tokio_postgres::Client,
    migrations: &[Migration],
) -> Result<Applied, Error> {
    check_order(migrations)?;
    client
        .execute("SELECT pg_advisory_lock($1)", &[&MIGRATION_LOCK])
        .await?;
    let outcome = apply_locked(client, migrations).await;
    let unlocked = client
        .execute("SELECT pg_advisory_unlock($1)", &[&MIGRATION_LOCK])
        .await;
    let outcome = outcome?;
    unlocked?;
    Ok(outcome)
}

async fn apply_locked(
    client: &mut tokio_postgres::Client,
    migrations: &[Migration],
) -> Result<Applied, Error> {
    // `oldest_compatible` is empty in rows recorded before the column existed.
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                 version integer PRIMARY KEY,
                 name text NOT NULL,
                 checksum text NOT NULL,
                 applied_at timestamptz NOT NULL DEFAULT now()
             );
             ALTER TABLE schema_migrations ADD COLUMN IF NOT EXISTS oldest_compatible integer",
        )
        .await?;
    let recorded = recorded_migrations(&*client).await?;
    let known = latest(migrations);
    let mut outcome = Applied::default();

    for row in &recorded {
        if migrations.iter().any(|known| known.version == row.version) {
            continue;
        }
        if row.oldest_compatible > known {
            return Err(format!(
                "the database has migration {}, written by a newer version of the service, which \
                 works only with versions that know migration {} or later; this version knows up \
                 to {known}",
                row.version, row.oldest_compatible
            )
            .into());
        }
        outcome.newer.push(row.version);
    }
    outcome.newer.sort_unstable();

    let mut pending = Vec::new();
    for migration in migrations {
        match recorded.iter().find(|row| row.version == migration.version) {
            Some(row) if row.checksum == checksum(migration.sql) => {
                outcome.already_applied.push(migration.version);
            }
            Some(_) => {
                return Err(format!(
                    "migration {} ({}) differs from the one applied to the database; released \
                     migrations must not change",
                    migration.version, migration.name
                )
                .into());
            }
            None => pending.push(*migration),
        }
    }
    if pending.is_empty() {
        return Ok(outcome);
    }
    if let Some(newer) = outcome.newer.first() {
        return Err(format!(
            "the database has migration {newer}, written by a newer version, but not migration \
             {} ({}), which that version should have applied",
            pending[0].version, pending[0].name
        )
        .into());
    }
    for migration in &pending {
        // Checked again before each migration, because an older instance can connect while
        // earlier ones are applied.
        refuse_if_older_instances_are_connected(&*client, migration).await?;
        match migration.runs {
            Runs::Alone => apply_alone(client, migration).await?,
            Runs::InTransaction => apply_in_transaction(client, migration).await?,
        }
        outcome.applied.push(migration.version);
    }
    Ok(outcome)
}

/// Stops with an error if another instance using this database is connected whose version does
/// not work with `migration`. This is a safeguard, not a lock: an older instance that connects
/// while the migration runs is not seen.
async fn refuse_if_older_instances_are_connected(
    client: &impl GenericClient,
    migration: &Migration,
) -> Result<(), Error> {
    let needed = migration.oldest_compatible;
    let rows = client
        .query(
            "SELECT DISTINCT application_name FROM pg_stat_activity
             WHERE pid <> pg_backend_pid() AND datname = current_database()
               AND starts_with(application_name, $1)",
            &[&format!("{APPLICATION_NAME}/")],
        )
        .await?;
    for row in rows {
        let name: String = row.try_get(0)?;
        let Some(version) = name
            .strip_prefix(APPLICATION_NAME)
            .and_then(|rest| rest.strip_prefix('/'))
            .and_then(|version| version.parse::<i32>().ok())
        else {
            continue;
        };
        if version < needed {
            return Err(format!(
                "an instance that knows only up to migration {version} is still connected, and \
                 migration {} ({}) needs every instance to know migration {needed} or later; \
                 replace the older instances with a version in between first",
                migration.version, migration.name
            )
            .into());
        }
    }
    Ok(())
}

/// Applies `migration` in a transaction of its own, trying again for as long as it gives up
/// waiting for a lock. A transaction of its own, because a lock a statement takes is held until
/// the transaction ends: a later statement that scans a table (such as validating a constraint)
/// would otherwise hold up writes to it for the whole scan.
async fn apply_in_transaction(
    client: &mut tokio_postgres::Client,
    migration: &Migration,
) -> Result<(), Error> {
    let mut pause = LOCK_RETRY_PAUSE.0;
    loop {
        match try_in_transaction(client, migration).await {
            Err(Attempt::LockTimeout) => {
                tracing::warn!(
                    migration = migration.version,
                    name = migration.name,
                    retry_in_ms = pause.as_millis() as u64,
                    "a migration gave up waiting for a lock on a table in use, so that writes \
                     are not held up behind it; trying again"
                );
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(LOCK_RETRY_PAUSE.1);
            }
            Err(Attempt::Failed(error)) => return Err(error),
            Ok(()) => return Ok(()),
        }
    }
}

/// Why one attempt at applying a migration failed.
enum Attempt {
    /// A statement waited for a lock longer than [`LOCK_TIMEOUT`].
    LockTimeout,
    Failed(Error),
}

impl From<tokio_postgres::Error> for Attempt {
    fn from(error: tokio_postgres::Error) -> Self {
        Attempt::Failed(error.into())
    }
}

async fn try_in_transaction(
    client: &mut tokio_postgres::Client,
    migration: &Migration,
) -> Result<(), Attempt> {
    let transaction = client.transaction().await?;
    // Read committed, whatever the database's default.
    transaction
        .batch_execute(&format!(
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED; SET LOCAL lock_timeout = '{}ms'",
            LOCK_TIMEOUT.as_millis()
        ))
        .await?;
    if let Err(error) = transaction.batch_execute(migration.sql).await {
        if error.code() == Some(&SqlState::LOCK_NOT_AVAILABLE) {
            return Err(Attempt::LockTimeout);
        }
        return Err(Attempt::Failed(failed(migration, &error)));
    }
    record(&transaction, migration).await?;
    transaction.commit().await?;
    Ok(())
}

/// Applies a migration that runs alone. If an earlier, interrupted build of its index left the
/// index invalid, `IF NOT EXISTS` would keep it as it is, so that index is dropped first; only
/// the index this migration builds is touched, and no other instance builds it meanwhile, because
/// this one holds the migration lock. Afterwards the index must be valid.
async fn apply_alone(
    client: &mut tokio_postgres::Client,
    migration: &Migration,
) -> Result<(), Error> {
    let index = built_index(migration.sql).ok_or_else(|| {
        format!(
            "migration {} ({}) runs alone but builds no index this runner can name",
            migration.version, migration.name
        )
    })?;
    if let Some((name, false)) = index_state(&*client, &index).await? {
        tracing::warn!(
            index = name,
            "dropping an index an interrupted build left invalid"
        );
        // `format('%I')` quoted the name, so it is safe to put into the statement.
        client
            .batch_execute(&format!("DROP INDEX CONCURRENTLY IF EXISTS {name}"))
            .await?;
    }
    client
        .batch_execute(migration.sql)
        .await
        .map_err(|error| failed(migration, &error))?;
    if !matches!(index_state(&*client, &index).await?, Some((_, true))) {
        return Err(format!(
            "migration {} ({}) left its index {index} missing or invalid",
            migration.version, migration.name
        )
        .into());
    }
    record(&*client, migration).await?;
    Ok(())
}

/// The name of the index a migration that runs alone builds: the word after `IF NOT EXISTS` in
/// `CREATE [UNIQUE] INDEX CONCURRENTLY IF NOT EXISTS <name> ON ...`, without quotes, as Postgres
/// stores an unquoted name.
fn built_index(sql: &str) -> Option<String> {
    let text = without_comments(sql).to_lowercase();
    let words: Vec<&str> = text.split_whitespace().collect();
    let at = words
        .windows(3)
        .position(|w| w == ["if", "not", "exists"])?;
    let name = words.get(at + 3)?;
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    valid.then(|| (*name).to_owned())
}

/// The quoted, schema-qualified name of the index `name` in the current schema and whether it is
/// valid, or `None` if there is no such index.
async fn index_state(
    client: &impl GenericClient,
    name: &str,
) -> Result<Option<(String, bool)>, Error> {
    let row = client
        .query_opt(
            "SELECT format('%I.%I', n.nspname, c.relname), i.indisvalid
             FROM pg_index i
             JOIN pg_class c ON c.oid = i.indexrelid
             JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE c.relname = $1 AND n.nspname = current_schema()",
            &[&name],
        )
        .await?;
    Ok(match row {
        Some(row) => Some((row.try_get(0)?, row.try_get(1)?)),
        None => None,
    })
}

fn failed(migration: &Migration, error: &tokio_postgres::Error) -> Error {
    format!(
        "migration {} ({}) failed: {}",
        migration.version,
        migration.name,
        crate::db::describe(error)
    )
    .into()
}

async fn record(
    client: &impl GenericClient,
    migration: &Migration,
) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "INSERT INTO schema_migrations (version, name, checksum, oldest_compatible)
             VALUES ($1, $2, $3, $4)",
            &[
                &migration.version,
                &migration.name,
                &checksum(migration.sql),
                &migration.oldest_compatible,
            ],
        )
        .await
        .map(drop)
}

async fn recorded_migrations(client: &impl GenericClient) -> Result<Vec<Recorded>, Error> {
    let rows = client
        .query(
            "SELECT version, checksum, coalesce(oldest_compatible, version)
             FROM schema_migrations",
            &[],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(Recorded {
                version: row.try_get(0)?,
                checksum: row.try_get(1)?,
                oldest_compatible: row.try_get(2)?,
            })
        })
        .collect()
}

/// Versions must be positive and strictly increasing, so the order of application is the order
/// of the list, and each migration's `oldest_compatible` is between 1 and its own version.
fn check_order(migrations: &[Migration]) -> Result<(), Error> {
    let mut previous = 0;
    for migration in migrations {
        if migration.version <= previous {
            return Err(format!(
                "migration versions must be positive and increasing; {} follows {previous}",
                migration.version
            )
            .into());
        }
        if !(1..=migration.version).contains(&migration.oldest_compatible) {
            return Err(format!(
                "migration {}'s oldest compatible version must be between 1 and {}",
                migration.version, migration.version
            )
            .into());
        }
        previous = migration.version;
    }
    Ok(())
}

/// Checks a migration's text against the rules that keep old instances working while it is
/// applied (see the module documentation). It reads the SQL loosely, so it catches the common
/// mistakes rather than proving a migration safe:
///
/// - an index on a table the migration does not create must be built concurrently, and such a
///   migration runs alone, as exactly one statement that can be run again (`IF NOT EXISTS`);
/// - a constraint added to a table the migration does not create must be added `NOT VALID`, and
///   validated in a later migration: validating scans the table, and in the same transaction as
///   adding the constraint it would hold the lock that blocks writes for the whole scan;
/// - a column's type must not be changed, nor `NOT NULL` set, on a table the migration does not
///   create: both rewrite or scan the table while holding a lock that blocks writes.
pub fn check_rules(migration: &Migration) -> Result<(), String> {
    let sql = without_comments(migration.sql).to_lowercase();
    let words: Vec<&str> = sql
        .split(|c: char| c.is_whitespace() || c == '(' || c == ',')
        .filter(|word| !word.is_empty())
        .collect();
    let created = created_tables(&words);
    let statements: Vec<&str> = sql
        .split(';')
        .map(str::trim)
        .filter(|statement| !statement.is_empty())
        .collect();
    let concurrently = words.contains(&"concurrently");
    match migration.runs {
        Runs::Alone => {
            if statements.len() != 1 {
                return Err("a migration that runs alone must be exactly one statement".into());
            }
            if !concurrently || built_index(migration.sql).is_none() {
                return Err(
                    "a migration that runs alone is for `CREATE INDEX CONCURRENTLY IF \
                     NOT EXISTS <name> ON ...`, with an unquoted name"
                        .into(),
                );
            }
        }
        Runs::InTransaction if concurrently => {
            return Err(
                "`CONCURRENTLY` cannot run in a transaction; make the migration run alone".into(),
            );
        }
        Runs::InTransaction => {}
    }
    let mut validated = Vec::new();
    let mut constrained = Vec::new();
    for statement in statements {
        let words: Vec<&str> = statement
            .split(|c: char| c.is_whitespace() || c == '(' || c == ',')
            .filter(|word| !word.is_empty())
            .collect();
        let table = target_table(&words);
        let existing = table.is_some_and(|table| !created.contains(&table));
        if !existing {
            continue;
        }
        let table = table.unwrap_or_default();
        let has = |phrase: &str| statement.contains(phrase);
        if (words.starts_with(&["create", "index"])
            || words.starts_with(&["create", "unique", "index"]))
            && !words.contains(&"concurrently")
        {
            return Err(format!(
                "an index on the existing table {table} must be built with CREATE INDEX \
                 CONCURRENTLY, in a migration that runs alone"
            ));
        }
        if words.starts_with(&["alter", "table"]) {
            if has("validate constraint") {
                validated.push(table);
            }
            if has("add constraint") || has("foreign key") || has(" check ") {
                constrained.push(table);
            }
            if (has("add constraint") || has("foreign key") || has(" check ")) && !has("not valid")
            {
                return Err(format!(
                    "a constraint added to the existing table {table} must be added NOT VALID \
                     and validated in a later migration"
                ));
            }
            if has(" type ") || has("set not null") {
                return Err(format!(
                    "changing a column's type or setting NOT NULL on the existing table {table} \
                     blocks writes while the table is rewritten or scanned"
                ));
            }
        }
    }
    if let Some(table) = validated.iter().find(|table| constrained.contains(table)) {
        return Err(format!(
            "a constraint added to the existing table {table} must be validated in a later \
             migration, not in the one that adds it"
        ));
    }
    Ok(())
}

/// `sql` without `--` comments.
fn without_comments(sql: &str) -> String {
    sql.lines()
        .map(|line| line.split("--").next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The tables a migration creates, by name.
fn created_tables<'a>(words: &[&'a str]) -> Vec<&'a str> {
    words
        .windows(2)
        .enumerate()
        .filter(|(_, pair)| pair == &["create", "table"])
        .filter_map(|(index, _)| {
            words[index + 2..]
                .iter()
                .find(|word| !matches!(**word, "if" | "not" | "exists"))
                .copied()
        })
        .collect()
}

/// The table an `ALTER TABLE` or `CREATE INDEX` statement works on.
fn target_table<'a>(words: &[&'a str]) -> Option<&'a str> {
    let after = |keyword: &str| {
        let position = words.iter().position(|word| *word == keyword)?;
        words[position + 1..]
            .iter()
            .find(|word| !matches!(**word, "if" | "exists" | "only"))
            .copied()
    };
    match words {
        ["alter", "table", ..] => after("table"),
        ["create", ..] if words.contains(&"index") => after("on"),
        _ => None,
    }
}

/// The SHA-256 digest of a migration's text, in lowercase hexadecimal.
pub fn checksum(sql: &str) -> String {
    Sha256::digest(sql.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn migration(version: i32) -> Migration {
        Migration {
            version,
            name: "test",
            sql: "",
            oldest_compatible: 1,
            runs: Runs::InTransaction,
        }
    }

    #[test]
    fn the_built_in_migrations_are_in_order() {
        check_order(MIGRATIONS).expect("ordered");
        assert_eq!(MIGRATIONS[0].version, 1);
    }

    #[test]
    fn out_of_order_or_repeated_versions_are_refused() {
        assert!(check_order(&[migration(1), migration(1)]).is_err());
        assert!(check_order(&[migration(2), migration(1)]).is_err());
        assert!(check_order(&[migration(0)]).is_err());
        assert!(check_order(&[migration(1), migration(3)]).is_ok());
    }

    #[test]
    fn oldest_compatible_must_be_between_one_and_the_version() {
        let too_high = Migration {
            oldest_compatible: 4,
            ..migration(3)
        };
        assert!(check_order(&[too_high]).is_err());
        let zero = Migration {
            oldest_compatible: 0,
            ..migration(3)
        };
        assert!(check_order(&[zero]).is_err());
    }

    #[test]
    fn checksums_change_with_the_text() {
        assert_eq!(checksum("SELECT 1").len(), 64);
        assert_ne!(checksum("SELECT 1"), checksum("SELECT 2"));
        assert_eq!(checksum("SELECT 1"), checksum("SELECT 1"));
    }

    #[test]
    fn connections_name_the_highest_known_migration() {
        assert_eq!(
            application_name(),
            format!("agentgateway-plus-companion/{}", latest(MIGRATIONS))
        );
    }

    /// Every migration from [`FIRST_CHECKED_MIGRATION`] on follows the rules.
    #[test]
    fn new_migrations_follow_the_rules() {
        for migration in MIGRATIONS
            .iter()
            .filter(|migration| migration.version >= FIRST_CHECKED_MIGRATION)
        {
            if let Err(rule) = check_rules(migration) {
                panic!(
                    "migration {} ({}): {rule}",
                    migration.version, migration.name
                );
            }
            // An index built alone has a name no earlier migration used: `IF NOT EXISTS` would
            // otherwise keep the earlier index, whatever its columns.
            if let Some(index) = built_index(migration.sql) {
                let earlier = MIGRATIONS
                    .iter()
                    .filter(|other| other.version < migration.version)
                    .find(|other| other.sql.to_lowercase().contains(&index));
                if let Some(earlier) = earlier {
                    panic!(
                        "migration {} builds the index {index}, a name migration {} already uses",
                        migration.version, earlier.version
                    );
                }
            }
        }
    }

    fn rules(sql: &'static str, runs: Runs) -> Result<(), String> {
        check_rules(&Migration {
            sql,
            runs,
            ..migration(18)
        })
    }

    #[test]
    fn the_rules_allow_safe_changes() {
        for sql in [
            "ALTER TABLE audit_log ADD COLUMN reason text",
            "ALTER TABLE audit_log ADD COLUMN tries integer NOT NULL DEFAULT 0",
            "CREATE TABLE things (id bigint PRIMARY KEY, owner text NOT NULL CHECK (owner <> ''));
             CREATE INDEX things_by_owner ON things (owner);
             ALTER TABLE things ADD CONSTRAINT owner_short CHECK (length(owner) < 100)",
            "ALTER TABLE charges ADD CONSTRAINT positive CHECK (cost >= 0) NOT VALID",
            "ALTER TABLE charges VALIDATE CONSTRAINT positive",
            "-- CREATE INDEX in a comment is ignored\nALTER TABLE budgets ADD COLUMN note text",
        ] {
            assert_eq!(rules(sql, Runs::InTransaction), Ok(()), "{sql}");
        }
        assert_eq!(
            rules(
                "CREATE INDEX CONCURRENTLY IF NOT EXISTS audit_by_time ON audit_log (decided_at)",
                Runs::Alone
            ),
            Ok(())
        );
    }

    #[test]
    fn the_index_a_migration_builds_alone_is_named() {
        assert_eq!(
            built_index(
                "-- note\nCREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS Items_By_Code ON items (code)"
            )
            .as_deref(),
            Some("items_by_code")
        );
        assert_eq!(
            built_index("CREATE INDEX CONCURRENTLY IF NOT EXISTS \"Odd Name\" ON t (x)"),
            None
        );
        assert_eq!(built_index("CREATE INDEX CONCURRENTLY a ON t (x)"), None);
    }

    #[test]
    fn the_rules_refuse_changes_that_block_writes() {
        for (sql, runs) in [
            (
                "CREATE INDEX audit_by_time ON audit_log (decided_at)",
                Runs::InTransaction,
            ),
            (
                "CREATE UNIQUE INDEX audit_once ON audit_log (decision_id)",
                Runs::InTransaction,
            ),
            (
                "CREATE INDEX CONCURRENTLY IF NOT EXISTS a ON audit_log (id)",
                Runs::InTransaction,
            ),
            ("CREATE INDEX CONCURRENTLY a ON audit_log (id)", Runs::Alone),
            (
                "CREATE INDEX CONCURRENTLY IF NOT EXISTS a ON audit_log (id);
                 CREATE INDEX CONCURRENTLY IF NOT EXISTS b ON audit_log (id)",
                Runs::Alone,
            ),
            ("ALTER TABLE audit_log ADD COLUMN x text", Runs::Alone),
            (
                "ALTER TABLE charges ADD CONSTRAINT positive CHECK (cost >= 0)",
                Runs::InTransaction,
            ),
            (
                "ALTER TABLE charges ADD FOREIGN KEY (budget_id) REFERENCES budgets (id)",
                Runs::InTransaction,
            ),
            (
                "ALTER TABLE charges ADD CONSTRAINT positive CHECK (cost >= 0) NOT VALID;
                 ALTER TABLE charges VALIDATE CONSTRAINT positive",
                Runs::InTransaction,
            ),
            (
                "ALTER TABLE charges ALTER COLUMN cost TYPE numeric",
                Runs::InTransaction,
            ),
            (
                "ALTER TABLE charges ALTER COLUMN model SET NOT NULL",
                Runs::InTransaction,
            ),
        ] {
            assert!(rules(sql, runs).is_err(), "{sql} should be refused");
        }
    }
}
