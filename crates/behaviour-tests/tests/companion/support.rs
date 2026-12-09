//! Helpers shared by the companion service tests.

use behaviour_tests::postgres::Postgres;
use deadpool_postgres::Pool;

/// A fresh Postgres reachable from the test process, and a pool connected to it.
pub struct Database {
    /// Kept so the container lives as long as the pool; dropping it removes the container.
    _postgres: Postgres,
    pub pool: Pool,
    pub url: String,
}

impl Database {
    /// Starts a fresh Postgres without applying any migration.
    pub async fn empty() -> Self {
        let postgres = Postgres::start_for_host().await.expect("start Postgres");
        let url = postgres.url_from_host().expect("published");
        let pool = companion::db::pool(url.parse().expect("url"), 16).expect("pool");
        companion::db::wait_until_reachable(&pool, std::time::Duration::from_secs(30))
            .await
            .expect("Postgres is reachable from the test process");
        Self {
            _postgres: postgres,
            pool,
            url,
        }
    }

    /// Starts a fresh Postgres with the companion service's migrations applied.
    pub async fn migrated() -> Self {
        let database = Self::empty().await;
        let mut client = database.pool.get().await.expect("connection");
        companion::migrations::apply(&mut client, companion::migrations::MIGRATIONS)
            .await
            .expect("migrations apply");
        drop(client);
        database
    }

    /// Runs SQL statements, failing the test if any fails.
    pub async fn execute(&self, sql: &str) {
        let client = self.pool.get().await.expect("connection");
        client.batch_execute(sql).await.expect("statements run");
    }

    /// A pool connected to the same database as `user`, who must exist and may log in.
    pub fn pool_as(&self, user: &str) -> Pool {
        let (_, rest) = self.url.split_once('@').expect("url has a user");
        companion::db::pool(format!("postgres://{user}@{rest}").parse().expect("url"), 4)
            .expect("pool")
    }

    /// A pool connected to another, new database in the same server, after running `setup`
    /// (for example `ALTER DATABASE` statements) on it.
    pub async fn new_database_with(&self, name: &str, setup: &str) -> Pool {
        let client = self.pool.get().await.expect("connection");
        client
            .simple_query(&format!("CREATE DATABASE {name}"))
            .await
            .expect("create database");
        if !setup.is_empty() {
            client.batch_execute(setup).await.expect("set up database");
        }
        let url = self
            .url
            .rsplit_once('/')
            .expect("url has a database")
            .0
            .to_owned();
        let pool =
            companion::db::pool(format!("{url}/{name}").parse().expect("url"), 8).expect("pool");
        companion::db::wait_until_reachable(&pool, std::time::Duration::from_secs(10))
            .await
            .expect("new database is reachable");
        pool
    }
}

/// A settings file for the companion service using `database_url`, listening on free ports of
/// all interfaces, so an agentgateway container can reach it.
pub fn config(database_url: &str) -> companion::config::Config {
    companion::config::Config::parse(&format!(
        r#"
        [listen]
        checks = "0.0.0.0:0"
        cost_reports = "0.0.0.0:0"
        http = "0.0.0.0:0"

        [database]
        url = "{database_url}"
        pool_size = 16
        audit_writers = 2
        startup_wait_seconds = 30

        [model_groups]
        group-a = ["model-a"]
        group-k = ["fraud-detector"]

        [policy]
        kind = "allow-signed-in"
        "#
    ))
    .expect("valid settings")
}
