//! Database migrations, applied at startup.
//!
//! Each migration is a numbered SQL file in `src/migrations/`, built into the binary. At startup
//! the service applies, in one transaction, every migration the database has not seen yet, and
//! records each in the `schema_migrations` table with a SHA-256 checksum of its text. Running
//! again does nothing, so startup is safe to repeat.
//!
//! The rules:
//!
//! - Several instances may start at once. The transaction runs at read committed, whatever the
//!   database's default, and first takes a Postgres advisory lock, so one instance migrates and
//!   the others, once they hold the lock, see its work and find nothing left to do.
//! - A migration already applied must not change: if its checksum differs from the recorded one,
//!   startup stops instead of running against a schema the code does not expect.
//! - A database that has migrations this binary does not know (written by a newer version) also
//!   stops startup, so an older instance never runs against a newer schema.
//! - Either every pending migration is applied, or none is: Postgres runs schema changes inside
//!   transactions.
//!
//! This is done with plain SQL files rather than a migration library: the service needs only a
//! handful of migrations, Postgres makes them transactional, and this keeps the dependencies to
//! the database client the service already uses.
//!
//! # Indexes built without blocking
//!
//! A plain `CREATE INDEX` on a large table such as `audit_log` locks out writes until it ends,
//! which inside the startup transaction would hold up every audit record and so refuse requests.
//! Such an index is an [`IndexStep`] instead, listed in [`INDEXES`]. Its version comes from the
//! same numbering as the migrations and it is recorded in `schema_migrations` the same way, so the
//! checks above (changed text, newer database) cover it too. Index steps run after startup, while
//! the service already answers checks, with `CREATE INDEX CONCURRENTLY`, which lets writes go on
//! while it builds (see [`build_indexes`]):
//!
//! - Only one instance builds at a time: it holds a session advisory lock while it builds. An
//!   instance that finds the lock taken leaves the work to its holder. The lock is only tried,
//!   never waited for, because a statement waiting for it would itself hold up the build.
//! - A build that failed or was interrupted (for example by a stop) leaves an invalid index of
//!   the same name, which Postgres keeps but never uses. The next build drops it and starts again;
//!   an index step is retried at every start until it is recorded.
//! - Readiness does not wait for index steps; until an index is built, the reads that would use
//!   it are slower.

use sha2::{Digest, Sha256};
use tokio_postgres::GenericClient;

use crate::Error;

/// One migration: its number, a short name, and its SQL.
#[derive(Clone, Copy, Debug)]
pub struct Migration {
    pub version: i32,
    pub name: &'static str,
    pub sql: &'static str,
}

/// Every migration, in the order they are applied. Append new ones; never edit or remove one
/// that has been released.
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "ledger_and_audit_log",
        sql: include_str!("migrations/0001_ledger_and_audit_log.sql"),
    },
    Migration {
        version: 2,
        name: "audit_policy_decision",
        sql: include_str!("migrations/0002_audit_policy_decision.sql"),
    },
    Migration {
        version: 3,
        name: "callers",
        sql: include_str!("migrations/0003_callers.sql"),
    },
    Migration {
        version: 4,
        name: "audit_completeness",
        sql: include_str!("migrations/0004_audit_completeness.sql"),
    },
    Migration {
        version: 5,
        name: "charge_recorded_budgets",
        sql: include_str!("migrations/0005_charge_recorded_budgets.sql"),
    },
    Migration {
        version: 6,
        name: "admin_interface",
        sql: include_str!("migrations/0006_admin_interface.sql"),
    },
    Migration {
        version: 7,
        name: "prices",
        sql: include_str!("migrations/0007_prices.sql"),
    },
    Migration {
        version: 8,
        name: "kserve_charges",
        sql: include_str!("migrations/0008_kserve_charges.sql"),
    },
    Migration {
        version: 9,
        name: "mcp_decisions",
        sql: include_str!("migrations/0009_mcp_decisions.sql"),
    },
    Migration {
        version: 10,
        name: "speech_input",
        sql: include_str!("migrations/0010_speech_input.sql"),
    },
    Migration {
        version: 11,
        name: "images",
        sql: include_str!("migrations/0011_images.sql"),
    },
    Migration {
        version: 12,
        name: "realtime",
        sql: include_str!("migrations/0012_realtime.sql"),
    },
    Migration {
        version: 14,
        name: "mcp_history",
        sql: include_str!("migrations/0014_mcp_history.sql"),
    },
    Migration {
        version: 15,
        name: "image_options",
        sql: include_str!("migrations/0015_image_options.sql"),
    },
    Migration {
        version: 16,
        name: "mcp_tool_reviews",
        sql: include_str!("migrations/0016_mcp_tool_reviews.sql"),
    },
    Migration {
        version: 17,
        name: "unpriced_model_lifts",
        sql: include_str!("migrations/0017_unpriced_model_lifts.sql"),
    },
    Migration {
        version: 18,
        name: "foundations",
        sql: include_str!("migrations/0018_foundations.sql"),
    },
    Migration {
        version: 19,
        name: "browser_sign_in",
        sql: include_str!("migrations/0019_browser_sign_in.sql"),
    },
    Migration {
        version: 20,
        name: "model_registry",
        sql: include_str!("migrations/0020_model_registry.sql"),
    },
    Migration {
        version: 23,
        name: "price_catalog",
        sql: include_str!("migrations/0023_price_catalog.sql"),
    },
    Migration {
        version: 24,
        name: "agents",
        sql: include_str!("migrations/0024_agents.sql"),
    },
    Migration {
        version: 25,
        name: "price_proposals",
        sql: include_str!("migrations/0025_price_proposals.sql"),
    },
    Migration {
        version: 26,
        name: "charges_from_counts",
        sql: include_str!("migrations/0026_charges_from_counts.sql"),
    },
    Migration {
        version: 27,
        name: "price_sources",
        sql: include_str!("migrations/0027_price_sources.sql"),
    },
    Migration {
        version: 28,
        name: "report_counts_and_health",
        sql: include_str!("migrations/0028_report_counts_and_health.sql"),
    },
    Migration {
        version: 29,
        name: "spend_rollups",
        sql: include_str!("migrations/0029_spend_rollups.sql"),
    },
    Migration {
        version: 33,
        name: "operation_versions",
        sql: include_str!("migrations/0033_operation_versions.sql"),
    },
    Migration {
        version: 35,
        name: "mcp_review_modes",
        sql: include_str!("migrations/0035_mcp_review_modes.sql"),
    },
    Migration {
        version: 36,
        name: "mcp_tool_list_counts",
        sql: include_str!("migrations/0036_mcp_tool_list_counts.sql"),
    },
    Migration {
        version: 37,
        name: "own_price_decisions",
        sql: include_str!("migrations/0037_own_price_decisions.sql"),
    },
    Migration {
        version: 38,
        name: "identities_and_keys",
        sql: include_str!("migrations/0038_identities_and_keys.sql"),
    },
    Migration {
        version: 39,
        name: "key_sessions",
        sql: include_str!("migrations/0039_key_sessions.sql"),
    },
];

/// An index built after startup without blocking writes (see the module documentation).
#[derive(Clone, Copy, Debug)]
pub struct IndexStep {
    /// From the same numbering as [`MIGRATIONS`], and different from every migration's.
    pub version: i32,
    /// The index's name: lowercase letters, digits and underscores.
    pub name: &'static str,
    /// What follows `ON` in `CREATE INDEX`: the table and the indexed columns, such as
    /// `"audit_log (recorded_at)"`, with an optional `WHERE` clause.
    pub on: &'static str,
}

impl IndexStep {
    /// The one statement that builds the index. `IF NOT EXISTS` makes it safe to repeat when an
    /// instance stopped after building the index but before recording it.
    pub fn sql(&self) -> String {
        format!(
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS {} ON {}",
            self.name, self.on
        )
    }
}

/// Every index built after startup, in the order they are built. Append new ones; never edit or
/// remove one that has been released.
pub const INDEXES: &[IndexStep] = &[
    // The gateway refusals of models the registry lacks, for the list of models callers asked
    // for that are not registered. Its condition must match the refusal's recorded reason,
    // [`crate::check::routing::NOT_REGISTERED_REASON`], which a test checks.
    IndexStep {
        version: 21,
        name: "audit_log_unregistered_models",
        on: "audit_log (recorded_at) WHERE point = 'gateway' AND NOT allowed \
             AND reason = 'the model is not registered'",
    },
    // Each server label and model seen at a server check, for the list of labels with no
    // provider route.
    IndexStep {
        version: 22,
        name: "audit_log_server_labels",
        on: "audit_log (server_label, model, recorded_at) WHERE point = 'server'",
    },
    // Charges may already be arriving when spending reports are first enabled.
    IndexStep {
        version: 30,
        name: "charges_by_start",
        on: "charges (started_at)",
    },
    IndexStep {
        version: 31,
        name: "charges_by_team",
        on: "charges (team_id, started_at)",
    },
    IndexStep {
        version: 32,
        name: "charges_by_user",
        on: "charges (user_id, started_at)",
    },
    // Date searches span all check types. Summarize the time range of each
    // group of pages in the append-only log, without indexing every decision.
    IndexStep {
        version: 34,
        name: "audit_log_time_range",
        on: "audit_log USING brin (recorded_at)",
    },
];

/// The key of the advisory lock held while migrating: any fixed number, unique to this purpose
/// within the database. It spells "agwplus1" in ASCII.
pub const MIGRATION_LOCK: i64 = 0x6167_7770_6c75_7331;

/// The key of the session advisory lock held while building indexes: "agwplus2" in ASCII.
pub const INDEX_LOCK: i64 = 0x6167_7770_6c75_7332;

/// What [`apply`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    /// Versions applied now.
    pub applied: Vec<i32>,
    /// Versions that were already applied.
    pub already_applied: Vec<i32>,
}

/// Applies every pending migration in `migrations` in one transaction (see the module
/// documentation for the rules). The service's own [`INDEXES`] count as known versions.
pub async fn apply(
    client: &mut tokio_postgres::Client,
    migrations: &[Migration],
) -> Result<Applied, Error> {
    apply_with_indexes(client, migrations, INDEXES).await
}

/// Like [`apply`], with `indexes` as the index steps whose versions the database may hold. Index
/// steps already recorded are checked for changed text like migrations; none is built here.
pub async fn apply_with_indexes(
    client: &mut tokio_postgres::Client,
    migrations: &[Migration],
    indexes: &[IndexStep],
) -> Result<Applied, Error> {
    check_order(migrations)?;
    check_indexes(migrations, indexes)?;
    let transaction = client.transaction().await?;
    // Read committed, whatever the database's default: each statement then sees what other
    // instances committed before it began, so after waiting for the lock this instance sees
    // the migrations the lock's previous holder recorded. (At repeatable read the snapshot
    // would be taken by the lock statement itself, before the wait.)
    transaction
        .batch_execute("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .await?;
    transaction
        .execute("SELECT pg_advisory_xact_lock($1)", &[&MIGRATION_LOCK])
        .await?;
    transaction
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                 version integer PRIMARY KEY,
                 name text NOT NULL,
                 checksum text NOT NULL,
                 applied_at timestamptz NOT NULL DEFAULT now()
             )",
        )
        .await?;
    let recorded = recorded_migrations(&transaction).await?;
    for step in indexes {
        check_recorded_index(&recorded, step)?;
    }
    if let Some((version, _)) = recorded.iter().find(|(version, _)| {
        !migrations.iter().any(|known| known.version == *version)
            && !indexes.iter().any(|known| known.version == *version)
    }) {
        return Err(format!(
            "the database has migration {version}, which this version of the service does not \
             know; it was written by a newer version"
        )
        .into());
    }
    let mut outcome = Applied::default();
    for migration in migrations {
        let checksum = checksum(migration.sql);
        match recorded
            .iter()
            .find(|(version, _)| *version == migration.version)
        {
            Some((_, recorded_checksum)) if *recorded_checksum == checksum => {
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
            None => {
                transaction
                    .batch_execute(migration.sql)
                    .await
                    .map_err(|error| {
                        format!(
                            "migration {} ({}) failed: {}",
                            migration.version,
                            migration.name,
                            crate::db::describe(&error)
                        )
                    })?;
                transaction
                    .execute(
                        "INSERT INTO schema_migrations (version, name, checksum)
                         VALUES ($1, $2, $3)",
                        &[&migration.version, &migration.name, &checksum],
                    )
                    .await?;
                outcome.applied.push(migration.version);
            }
        }
    }
    transaction.commit().await?;
    Ok(outcome)
}

/// What [`build_indexes`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Built {
    /// Versions of the index steps built now.
    pub built: Vec<i32>,
    /// Whether another instance held the index lock, so this one built nothing.
    pub left_to_another_instance: bool,
}

/// Builds every index step in `indexes` that is not recorded yet, one at a time, holding
/// [`INDEX_LOCK`] (see the module documentation). `client` must be a connection of its own,
/// outside any transaction, without a statement time limit; it holds the lock until it is
/// released here or the connection closes. Call it after [`apply`] has succeeded.
pub async fn build_indexes(
    client: &tokio_postgres::Client,
    indexes: &[IndexStep],
) -> Result<Built, Error> {
    check_indexes(&[], indexes)?;
    if indexes.is_empty() {
        return Ok(Built::default());
    }
    let locked: bool = client
        .query_one("SELECT pg_try_advisory_lock($1)", &[&INDEX_LOCK])
        .await?
        .try_get(0)?;
    if !locked {
        return Ok(Built {
            built: Vec::new(),
            left_to_another_instance: true,
        });
    }
    let outcome = build_pending(client, indexes).await;
    // A failed unlock leaves the lock to end with the connection, which the caller closes.
    let _ = client
        .execute("SELECT pg_advisory_unlock($1)", &[&INDEX_LOCK])
        .await;
    outcome
}

async fn build_pending(
    client: &tokio_postgres::Client,
    indexes: &[IndexStep],
) -> Result<Built, Error> {
    let mut outcome = Built::default();
    for step in indexes {
        // Read again for each step: another instance may have built some before this one took
        // the lock.
        let recorded = recorded_migrations(client).await?;
        if check_recorded_index(&recorded, step)? {
            continue;
        }
        let invalid: bool = client
            .query_one(
                "SELECT EXISTS (
                     SELECT 1 FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
                     WHERE c.relname = $1 AND pg_table_is_visible(c.oid) AND NOT i.indisvalid
                 )",
                &[&step.name],
            )
            .await?
            .try_get(0)?;
        if invalid {
            tracing::info!(
                index = step.name,
                "dropping an index an earlier build left unfinished, to build it again"
            );
            // The name is fixed text from the code, checked to be a plain identifier.
            client
                .batch_execute(&format!("DROP INDEX CONCURRENTLY IF EXISTS {}", step.name))
                .await?;
        }
        tracing::info!(
            index = step.name,
            "building an index without blocking writes"
        );
        client.batch_execute(&step.sql()).await.map_err(|error| {
            format!(
                "index step {} ({}) failed: {}",
                step.version,
                step.name,
                crate::db::describe(&error)
            )
        })?;
        client
            .execute(
                "INSERT INTO schema_migrations (version, name, checksum) VALUES ($1, $2, $3)",
                &[&step.version, &step.name, &checksum(&step.sql())],
            )
            .await?;
        outcome.built.push(step.version);
    }
    Ok(outcome)
}

/// Whether `step` is recorded; an error if it is recorded with other text.
fn check_recorded_index(recorded: &[(i32, String)], step: &IndexStep) -> Result<bool, Error> {
    match recorded
        .iter()
        .find(|(version, _)| *version == step.version)
    {
        None => Ok(false),
        Some((_, recorded_checksum)) if *recorded_checksum == checksum(&step.sql()) => Ok(true),
        Some(_) => Err(format!(
            "index step {} ({}) differs from the one applied to the database; released index \
             steps must not change",
            step.version, step.name
        )
        .into()),
    }
}

/// Index steps have increasing versions that no migration uses, and plain names.
fn check_indexes(migrations: &[Migration], indexes: &[IndexStep]) -> Result<(), Error> {
    let mut previous = 0;
    for step in indexes {
        if step.version <= previous
            || migrations
                .iter()
                .any(|migration| migration.version == step.version)
        {
            return Err(format!(
                "index step versions must be positive, increasing, and unused by migrations; \
                 {} is not",
                step.version
            )
            .into());
        }
        previous = step.version;
        if step.name.is_empty()
            || !step
                .name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        {
            return Err(format!(
                "index step {} must name its index with lowercase letters, digits and \
                 underscores",
                step.version
            )
            .into());
        }
    }
    Ok(())
}

async fn recorded_migrations(client: &impl GenericClient) -> Result<Vec<(i32, String)>, Error> {
    let rows = client
        .query("SELECT version, checksum FROM schema_migrations", &[])
        .await?;
    rows.iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect()
}

/// Versions must be positive and strictly increasing, so the order of application is the order
/// of the list.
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
        previous = migration.version;
    }
    Ok(())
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

    #[test]
    fn the_built_in_migrations_are_in_order() {
        check_order(MIGRATIONS).expect("ordered");
        assert_eq!(MIGRATIONS[0].version, 1);
    }

    #[test]
    fn out_of_order_or_repeated_versions_are_refused() {
        let migration = |version| Migration {
            version,
            name: "test",
            sql: "",
        };
        assert!(check_order(&[migration(1), migration(1)]).is_err());
        assert!(check_order(&[migration(2), migration(1)]).is_err());
        assert!(check_order(&[migration(0)]).is_err());
        assert!(check_order(&[migration(1), migration(3)]).is_ok());
    }

    #[test]
    fn index_steps_need_unused_increasing_versions_and_plain_names() {
        check_indexes(MIGRATIONS, INDEXES).expect("the built-in index steps are valid");
        let step = |version, name| IndexStep {
            version,
            name,
            on: "t (c)",
        };
        let migration = Migration {
            version: 1,
            name: "test",
            sql: "",
        };
        assert!(check_indexes(&[migration], &[step(2, "t_by_c")]).is_ok());
        assert!(check_indexes(&[migration], &[step(1, "t_by_c")]).is_err());
        assert!(check_indexes(&[], &[step(3, "a"), step(2, "b")]).is_err());
        assert!(check_indexes(&[], &[step(2, "T; DROP")]).is_err());
        assert!(check_indexes(&[], &[step(2, "")]).is_err());
        assert_eq!(
            step(2, "t_by_c").sql(),
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS t_by_c ON t (c)"
        );
    }

    #[test]
    fn checksums_change_with_the_text() {
        assert_eq!(checksum("SELECT 1").len(), 64);
        assert_ne!(checksum("SELECT 1"), checksum("SELECT 2"));
        assert_eq!(checksum("SELECT 1"), checksum("SELECT 1"));
    }
}
