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
];

/// The key of the advisory lock held while migrating: any fixed number, unique to this purpose
/// within the database. It spells "agwplus1" in ASCII.
pub const MIGRATION_LOCK: i64 = 0x6167_7770_6c75_7331;

/// What [`apply`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    /// Versions applied now.
    pub applied: Vec<i32>,
    /// Versions that were already applied.
    pub already_applied: Vec<i32>,
}

/// Applies every pending migration in `migrations` in one transaction (see the module
/// documentation for the rules).
pub async fn apply(
    client: &mut tokio_postgres::Client,
    migrations: &[Migration],
) -> Result<Applied, Error> {
    check_order(migrations)?;
    let transaction = client.transaction().await?;
    // Read committed, whatever the database's default: each statement then sees what other
    // instances committed before it began, so after waiting for the lock this instance sees
    // the migrations the lock's previous holder recorded. (At repeatable read the snapshot
    // would be taken by the lock statement itself, before the wait.)
    transaction
        // A migration that waits more than a few seconds for a table in use fails startup rather
        // than making every check's write queue behind it; the instance then starts again.
        .batch_execute(
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED; SET LOCAL lock_timeout = '5s'",
        )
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
    if let Some((version, _)) = recorded
        .iter()
        .find(|(version, _)| !migrations.iter().any(|known| known.version == *version))
    {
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
    fn checksums_change_with_the_text() {
        assert_eq!(checksum("SELECT 1").len(), 64);
        assert_ne!(checksum("SELECT 1"), checksum("SELECT 2"));
        assert_eq!(checksum("SELECT 1"), checksum("SELECT 1"));
    }
}
