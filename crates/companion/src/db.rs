//! The Postgres connection pool, and how database errors are described and classified.

use std::time::Duration;

use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod, Timeouts};
use tokio_postgres::NoTls;
use tokio_postgres::error::SqlState;

use crate::Error;

/// How long a check may wait for a free connection before it fails (and is refused). The
/// gateway refuses a check after 300 ms anyway; failing sooner frees the task.
const WAIT_FOR_CONNECTION: Duration = Duration::from_millis(250);

/// How long opening a new connection may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// A connection pool. Connections that Postgres closed (for example across a restart) are noticed
/// when taken from the pool and replaced.
pub fn pool(config: tokio_postgres::Config, size: usize) -> Result<Pool, Error> {
    let mut config = config;
    config.connect_timeout(CONNECT_TIMEOUT);
    config.application_name("agentgateway-plus-companion");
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

/// A description of a database error that is safe to log: the SQLSTATE code and Postgres's
/// message, but never the error's detail or hint, which can quote the values of a row.
pub fn describe(error: &tokio_postgres::Error) -> String {
    match error.as_db_error() {
        Some(db_error) => format!(
            "Postgres error {} ({})",
            db_error.code().code(),
            db_error.message()
        ),
        None => error.to_string(),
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
    fn errors_that_are_not_from_postgres_are_not_data_errors() {
        let lost: Error = "connection closed".into();
        assert!(!is_data_error(&lost));
    }
}
