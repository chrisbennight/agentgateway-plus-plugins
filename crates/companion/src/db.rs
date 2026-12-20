//! The Postgres connection pool, and how database errors are described and classified.

use std::time::Duration;

use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod, Timeouts};
use tokio_postgres::NoTls;
use tokio_postgres::error::SqlState;

use crate::Error;

/// How long a check may wait for a free connection before it fails (and is refused). The
/// gateway refuses a check after 600 ms anyway; failing sooner frees the task.
const WAIT_FOR_CONNECTION: Duration = Duration::from_millis(250);

/// How long opening a new connection may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// A connection pool. Connections that Postgres closed (for example across a restart) are noticed
/// when taken from the pool and replaced.
pub fn pool(config: tokio_postgres::Config, size: usize) -> Result<Pool, Error> {
    pool_with_settings(config, size, &[])
}

/// Like [`pool`], with extra server settings (`name=value`) on every connection.
pub fn pool_with_settings(
    config: tokio_postgres::Config,
    size: usize,
    settings: &[&str],
) -> Result<Pool, Error> {
    let mut config = config;
    config.connect_timeout(CONNECT_TIMEOUT);
    config.application_name("agentgateway-plus-companion");
    // Every commit waits until it is on disk, whatever the database's or the role's default:
    // the audit record must be durable before a check is answered, and a charge before its
    // export is acknowledged. Every transaction runs at read committed, whatever the default:
    // the service's statements are written for it (for example, a second claim of a model list
    // id waits for the first and then finds it, where repeatable read would fail instead).
    // Settings sent when connecting override those defaults. They are
    // added after any options the URL sets, so the URL's other settings are kept and, where both
    // name the same setting, these win.
    let options = connection_options(config.get_options(), settings);
    config.options(&options);
    let manager = Manager::from_config(
        config,
        NoTls,
        ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        },
    );
    Ok(Pool::builder(manager)
        .max_size(size)
        .timeouts(Timeouts {
            wait: Some(WAIT_FOR_CONNECTION),
            create: Some(CONNECT_TIMEOUT),
            recycle: Some(CONNECT_TIMEOUT),
        })
        .runtime(deadpool_postgres::Runtime::Tokio1)
        .build()?)
}

/// What every connection of the service sets. A space in a value is written with a backslash.
const SERVICE_OPTIONS: &str =
    "-c synchronous_commit=on -c default_transaction_isolation=read\\ committed";

/// The connection options: `existing` (from the URL), then durable commits and read committed
/// transactions, then `settings`.
fn connection_options(existing: Option<&str>, settings: &[&str]) -> String {
    let mut options: Vec<String> = existing
        .map(str::trim)
        .filter(|existing| !existing.is_empty())
        .map(str::to_owned)
        .into_iter()
        .collect();
    options.push(SERVICE_OPTIONS.to_owned());
    options.extend(settings.iter().map(|setting| format!("-c {setting}")));
    options.join(" ")
}

/// Waits up to `limit` for Postgres to accept connections, trying twice a second.
pub async fn wait_until_reachable(pool: &Pool, limit: Duration) -> Result<(), Error> {
    let started = std::time::Instant::now();
    loop {
        match pool.get().await {
            Ok(_) => return Ok(()),
            Err(error) if started.elapsed() >= limit => {
                return Err(format!(
                    "Postgres did not accept connections within {limit:?}: {}",
                    describe_pool(&error)
                )
                .into());
            }
            Err(error) => {
                tracing::info!(error = %describe_pool(&error), "waiting for Postgres");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

/// Calls `read` every `every` until `stop` resolves, to keep what the service holds in memory
/// in step with the database (such as model groups and the models refused for having no price).
/// A failed read keeps what is held, and is logged once until a read succeeds again; `what`
/// names what is read, for the log.
pub async fn keep_reading<F, Fut>(
    what: &str,
    every: Duration,
    stop: impl std::future::Future<Output = ()>,
    mut read: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), Error>>,
{
    let mut ticks = tokio::time::interval(every);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut failing = false;
    tokio::pin!(stop);
    loop {
        tokio::select! {
            biased;
            () = &mut stop => return,
            _ = ticks.tick() => {}
        }
        match read().await {
            Ok(()) if failing => {
                failing = false;
                tracing::info!(what, "reading works again");
            }
            Ok(()) => {}
            Err(error) if !failing => {
                failing = true;
                tracing::warn!(
                    what,
                    error = %describe_any(&error),
                    "could not read; keeping what was read before"
                );
            }
            Err(_) => {}
        }
    }
}

/// A description of a database error that is safe to log: the SQLSTATE code and a fixed category
/// for its class. Postgres's own message, detail, and hint are never included, because they can
/// quote the values of a row or the bytes Postgres refused.
pub fn describe(error: &tokio_postgres::Error) -> String {
    match error.as_db_error() {
        Some(db_error) => {
            let code = db_error.code().code();
            format!("Postgres error {code} ({})", category(code))
        }
        None => error.to_string(),
    }
}

/// A fixed description of a SQLSTATE code's class.
fn category(code: &str) -> &'static str {
    if code == "42501" {
        return "permission denied";
    }
    match code.get(..2).unwrap_or_default() {
        "08" => "connection problem",
        "22" => "data the database cannot store",
        "23" => "constraint violation",
        "25" | "40" => "transaction conflict or state",
        "28" => "authentication failed",
        "42" => "statement or schema problem",
        "53" => "insufficient resources",
        "54" => "limit exceeded",
        "55" => "object not in the needed state",
        "57" => "server shutting down or query cancelled",
        "58" | "XX" => "server error",
        _ => "other database error",
    }
}

/// Like [`describe`], for an error from taking a connection from the pool.
pub fn describe_pool(error: &deadpool_postgres::PoolError) -> String {
    match error {
        deadpool_postgres::PoolError::Backend(error) => describe(error),
        other => other.to_string(),
    }
}

/// Like [`describe`], for any error that may wrap a database error.
pub fn describe_any(error: &Error) -> String {
    if let Some(error) = error.downcast_ref::<tokio_postgres::Error>() {
        return describe(error);
    }
    if let Some(error) = error.downcast_ref::<deadpool_postgres::PoolError>() {
        return describe_pool(error);
    }
    error.to_string()
}

/// True when Postgres refused a statement because of the data in it: a value it cannot store or
/// that breaks a constraint (SQLSTATE classes 22 and 23). Retrying the same rows fails the same
/// way, but the other rows of a batch may be fine.
///
/// Every other failure (a lost connection, missing permission, a full disk, a server shutting
/// down, a pool timeout) has nothing to do with any one row, so it is a failure of the whole
/// batch.
pub fn is_data_error(error: &Error) -> bool {
    let database_error = error
        .downcast_ref::<tokio_postgres::Error>()
        .and_then(tokio_postgres::Error::as_db_error);
    match database_error {
        Some(database_error) => is_data_state(database_error.code()),
        None => false,
    }
}

fn is_data_state(state: &SqlState) -> bool {
    let code = state.code();
    code.starts_with("22") || code.starts_with("23")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_data_and_constraint_errors_are_data_errors() {
        for state in [
            SqlState::CHARACTER_NOT_IN_REPERTOIRE,
            SqlState::STRING_DATA_RIGHT_TRUNCATION,
            SqlState::UNIQUE_VIOLATION,
            SqlState::CHECK_VIOLATION,
            SqlState::NOT_NULL_VIOLATION,
        ] {
            assert!(is_data_state(&state), "{state:?}");
        }
        for state in [
            SqlState::CONNECTION_FAILURE,
            SqlState::INSUFFICIENT_PRIVILEGE,
            SqlState::DISK_FULL,
            SqlState::ADMIN_SHUTDOWN,
            SqlState::T_R_SERIALIZATION_FAILURE,
            SqlState::UNDEFINED_TABLE,
            SqlState::INTERNAL_ERROR,
            SqlState::READ_ONLY_SQL_TRANSACTION,
        ] {
            assert!(!is_data_state(&state), "{state:?}");
        }
    }

    #[test]
    fn connection_options_keep_the_urls_and_add_durable_commits_last() {
        assert_eq!(connection_options(None, &[]), SERVICE_OPTIONS);
        assert_eq!(
            connection_options(Some("-c search_path=custom"), &["statement_timeout=3000"]),
            format!("-c search_path=custom {SERVICE_OPTIONS} -c statement_timeout=3000")
        );
        assert_eq!(connection_options(Some("  "), &[]), SERVICE_OPTIONS);
    }

    #[test]
    fn categories_are_fixed_words_by_class() {
        assert_eq!(category("22021"), "data the database cannot store");
        assert_eq!(category("42501"), "permission denied");
        assert_eq!(category("42P01"), "statement or schema problem");
        assert_eq!(category("53100"), "insufficient resources");
        assert_eq!(category("ZZ999"), "other database error");
    }

    #[test]
    fn errors_that_are_not_from_postgres_are_not_data_errors() {
        let lost: Error = "connection closed".into();
        assert!(!is_data_error(&lost));
    }
}
