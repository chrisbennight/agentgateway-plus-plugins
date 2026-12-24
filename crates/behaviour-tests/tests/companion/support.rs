//! Helpers shared by the companion service tests.

use std::sync::Mutex;
use std::time::Duration;

use behaviour_tests::{gateway::http_client, postgres::Postgres, wait::poll_until};
use companion::check::input::{
    MODEL_ENTRY, SERVER_CONTEXT, SERVER_IDENTITY_ENTRY, TOKEN_ENTRY, TOKEN_TYPE_ENTRY,
};
use deadpool_postgres::Pool;

/// The token type header, read from the raw token, as the example configuration sends it.
const TOKEN_TYPE_EXPRESSION: &str =
    r#"unvalidatedJwtPayload("x." + jwt.rawToken.unredacted().split(".")[0] + ".x").typ"#;

/// What an `extAuthz` check with `context` is sent besides the model `entry`, as the example
/// configuration sends it: the verified token to the gateway check, and the caller that check
/// named to a server check.
pub fn check_metadata(context: &serde_json::Value, entry: &str) -> serde_json::Value {
    let mut metadata = serde_json::json!({MODEL_ENTRY: entry});
    if context.get(SERVER_CONTEXT).is_some() {
        metadata[SERVER_IDENTITY_ENTRY] = "extauthz.identity".into();
    } else {
        metadata[TOKEN_ENTRY] = "{'claims': jwt}".into();
        metadata[TOKEN_TYPE_ENTRY] = format!("{{'typ': {TOKEN_TYPE_EXPRESSION}}}").into();
    }
    metadata
}

/// A new API key secret in the form the service makes them, known to nobody.
pub fn random_secret() -> String {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).expect("random bytes");
    let random: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{}{random}", companion::keys::KEY_PREFIX)
}

pub async fn wait_until_ready(started: &companion::server::Started) {
    let readyz = format!("http://127.0.0.1:{}/readyz", started.http.port());
    let client = http_client();
    // What the service last said, or why it did not answer.
    let last = Mutex::new(String::new());
    let ready = poll_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let request = client.get(&readyz);
        let last = &last;
        async move {
            let (ready, said) = match request.send().await {
                Ok(response) => (
                    response.status().is_success(),
                    response.text().await.unwrap_or_default(),
                ),
                Err(error) => (false, error.to_string()),
            };
            *last.lock().expect("not poisoned") = said;
            ready.then_some(())
        }
    })
    .await;
    assert!(
        ready.is_some(),
        "the companion service never became ready: {last:?}"
    );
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
            .register_approved(&[("group-a", "model-a"), ("group-k", "fraud-detector")])
            .await;
        database
    }

    /// Kills the database server and starts it again (see [`Postgres::restart_abruptly`]).
    pub async fn restart_abruptly(&self) {
        self.postgres
            .restart_abruptly()
            .await
            .expect("Postgres restarts");
    }

    /// Stops the database server, so every query fails.
    pub async fn stop(&self) {
        self.postgres.stop().await.expect("Postgres stops");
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

    /// Starts a fresh Postgres with the companion service's migrations applied, and the models
    /// of [`config`]'s groups registered and approved.
    pub async fn migrated() -> Self {
        Self::migrated_with_models(&[("group-a", "model-a"), ("group-k", "fraud-detector")]).await
    }

    /// Starts a fresh Postgres with the companion service's migrations applied, and each
    /// `(group, model)` of `models` registered and approved.
    pub async fn migrated_with_models(models: &[(&str, &str)]) -> Self {
        let database = Self::empty().await;
        database.migrate().await;
        database.register_approved(models).await;
        database
    }

    /// Registers each `(group, model)` as approved, as an admin would through the admin API,
    /// before any instance starts. The settings file's import at the first start then leaves
    /// them as they are.
    pub async fn register_approved(&self, models: &[(&str, &str)]) {
        let client = self.pool.get().await.expect("connection");
        for (group, model) in models {
            client
                .execute(
                    "INSERT INTO model_groups (name) VALUES ($1) ON CONFLICT DO NOTHING",
                    &[group],
                )
                .await
                .expect("group registered");
            client
                .execute(
                    "INSERT INTO models (name, group_name, status, proposed_by)
                     VALUES ($1, $2, 'approved', 'test')",
                    &[model, group],
                )
                .await
                .expect("model registered");
        }
    }

    /// Saves a price version for `model`'s provider route through `label`, adding the route if
    /// it has none, as an admin would through the admin API: in effect from `effective` (seconds
    /// since 1970) with `rates`, each a rate kind, a condition (`{}` for every request) and a rate
    /// in dollars. The catalog's data revision is raised, so every instance reads it. Returns the
    /// version's id.
    pub async fn price(
        &self,
        model: &str,
        label: &str,
        effective: i64,
        rates: &[(&str, serde_json::Value, &str)],
    ) -> i64 {
        let mut client = self.pool.get().await.expect("connection");
        let transaction = client.transaction().await.expect("transaction");
        transaction
            .execute(
                "INSERT INTO provider_routes (model, server_label, upstream_provider, upstream_model)
                 VALUES ($1, $2, 'custom', $1) ON CONFLICT (model, server_label) DO NOTHING",
                &[&model, &label],
            )
            .await
            .expect("route added");
        let effective = effective as f64;
        let version: i64 = transaction
            .query_one(
                "INSERT INTO price_versions (route_id, effective_at, saved_at, set_by, set_by_kind,
                                             source_kind)
                 SELECT id, to_timestamp($3), to_timestamp($3) - interval '2 seconds', 'test',
                        'person', 'person'
                 FROM provider_routes WHERE model = $1 AND server_label = $2
                 RETURNING id",
                &[&model, &label, &effective],
            )
            .await
            .expect("version saved")
            .get(0);
        for (kind, condition, rate) in rates {
            transaction
                .execute(
                    "INSERT INTO price_rates (version_id, rate_kind, condition, rate)
                     VALUES ($1, $2, $3::text::jsonb, $4::text::numeric)",
                    &[&version, kind, &condition.to_string(), rate],
                )
                .await
                .expect("rate saved");
        }
        companion::revisions::bump(&transaction, companion::revisions::Area::Prices)
            .await
            .expect("revision raised");
        transaction.commit().await.expect("committed");
        version
    }

    async fn migrate(&self) {
        let mut client = self.pool.get().await.expect("connection");
        companion::migrations::apply(&mut client, companion::migrations::MIGRATIONS)
            .await
            .expect("migrations apply");
    }

    /// Waits until the service has built and recorded every index it builds in the background after
    /// it starts. A test that locks a table of a running service has to wait for this first: an
    /// index build waits for the open transactions of others, so one that then waits for a lock the
    /// build holds is a deadlock, which Postgres ends with an error.
    pub async fn wait_until_indexes_are_built(&self) {
        let indexes = companion::migrations::INDEXES;
        let versions: Vec<i32> = indexes.iter().map(|index| index.version).collect();
        let built = poll_until(
            Duration::from_secs(30),
            Duration::from_millis(100),
            || async {
                let client = self.pool.get().await.expect("connection");
                let recorded: i64 = client
                    .query_one(
                        "SELECT count(*) FROM schema_migrations WHERE version = ANY($1)",
                        &[&versions],
                    )
                    .await
                    .expect("recorded indexes")
                    .get(0);
                (usize::try_from(recorded) == Ok(versions.len())).then_some(())
            },
        )
        .await;
        assert!(built.is_some(), "the service never recorded its indexes");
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
