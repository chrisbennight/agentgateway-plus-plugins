//! Helpers shared by the companion service tests.

use std::time::Duration;

use behaviour_tests::{gateway::http_client, postgres::Postgres, wait::poll_until};
use deadpool_postgres::Pool;

pub async fn wait_until_ready(started: &companion::server::Started) {
    let readyz = format!("http://127.0.0.1:{}/readyz", started.http.port());
    let client = http_client();
    let ready = poll_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let request = client.get(&readyz);
        async move {
            let response = request.send().await.ok()?;
            response.status().is_success().then_some(())
        }
    })
    .await;
    assert!(ready.is_some(), "the companion service never became ready");
}

/// A fresh Postgres reachable from the test process, and a pool connected to it.
pub struct Database {
    /// Kept so the container lives as long as the pool; dropping it removes the container.
    postgres: Postgres,
    pub pool: Pool,
    pub url: String,
}

impl Database {
    /// Starts a fresh Postgres without applying any migration.
    pub async fn empty() -> Self {
        Self::on(Postgres::start_for_host().await.expect("start Postgres")).await
    }

    /// Like [`Database::migrated`], on a server [`Database::restart_abruptly`] can restart.
    pub async fn migrated_restartable() -> Self {
        let database = Self::on(
            Postgres::start_for_host_restartable()
                .await
                .expect("start Postgres"),
        )
        .await;
        database.migrate().await;
        database
    }

    /// Kills the database server and starts it again (see [`Postgres::restart_abruptly`]).
    pub async fn restart_abruptly(&self) {
        self.postgres
            .restart_abruptly()
            .await
            .expect("Postgres restarts");
    }

    async fn on(postgres: Postgres) -> Self {
        let url = postgres.url_from_host().expect("published");
        let pool = companion::db::pool(url.parse().expect("url"), 16).expect("pool");
        companion::db::wait_until_reachable(&pool, std::time::Duration::from_secs(30))
            .await
            .expect("Postgres is reachable from the test process");
        Self {
            postgres,
            pool,
            url,
        }
    }

    /// Starts a fresh Postgres with the companion service's migrations applied.
    pub async fn migrated() -> Self {
        let database = Self::empty().await;
        database.migrate().await;
        database
    }

    async fn migrate(&self) {
        let mut client = self.pool.get().await.expect("connection");
        companion::migrations::apply(&mut client, companion::migrations::MIGRATIONS)
            .await
            .expect("migrations apply");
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
    config_with(database_url, "")
}

/// Like [`config`], with `extra` settings appended.
pub fn config_with(database_url: &str, extra: &str) -> companion::config::Config {
    config_with_policy(
        database_url,
        &format!("[policy]\nkind = \"allow-signed-in\"\n{extra}"),
    )
}

pub fn config_with_policy(database_url: &str, extra: &str) -> companion::config::Config {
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

        {extra}
        "#
    ))
    .expect("valid settings")
}
