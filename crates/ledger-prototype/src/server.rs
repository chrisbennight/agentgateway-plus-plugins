//! Starts the prototype: the check service, the cost report receiver, and the counters.
//!
//! PROTOTYPE: settings come from environment variables with defaults suited to the measurement
//! setup in `bench/`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod};
use envoy_types::ext_authz::v3::pb::AuthorizationServer;
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_server::LogsServiceServer;
use tokio_postgres::NoTls;
use tonic::codec::CompressionEncoding;
use tonic::transport::Server;

use crate::Error;
use crate::audit::AuditLog;
use crate::authz::Checks;
use crate::charging::Receiver;
use crate::health::Health;
use crate::stats::{self, Stats};
use crate::store;

/// Settings, read from the environment.
#[derive(Clone, Debug)]
pub struct Settings {
    /// `DATABASE_URL`: a `postgres://` URL. The measurement setup uses a password-less user on an
    /// internal network.
    pub database_url: String,
    /// `CHECK_ADDR`: where the ext_authz gRPC service listens.
    pub check_addr: SocketAddr,
    /// `OTLP_ADDR`: where the OTLP log receiver listens.
    pub otlp_addr: SocketAddr,
    /// `STATS_ADDR`: where the counters are served over HTTP.
    pub stats_addr: SocketAddr,
    /// `POOL_SIZE`: Postgres connections.
    pub pool_size: usize,
    /// `AUDIT_WRITERS`: tasks writing audit batches at the same time.
    pub audit_writers: usize,
    /// `MEASURE_OVERSPEND`: `true` to record what the overspend measurement needs: each charge
    /// batch's transaction id and commit order, and the snapshot each check's budget read saw.
    /// Off by default; it costs two small statements per export and a snapshot per check.
    pub measure_overspend: bool,
}

impl Settings {
    pub fn from_env() -> Result<Self, Error> {
        fn read<T: std::str::FromStr>(name: &str, default: &str) -> Result<T, Error> {
            let text = std::env::var(name).unwrap_or_else(|_| default.to_owned());
            text.parse()
                .map_err(|_| format!("{name} is not valid: {text:?}").into())
        }
        Ok(Self {
            database_url: std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is not set")?,
            check_addr: read("CHECK_ADDR", "0.0.0.0:9000")?,
            otlp_addr: read("OTLP_ADDR", "0.0.0.0:4317")?,
            stats_addr: read("STATS_ADDR", "0.0.0.0:9100")?,
            pool_size: read("POOL_SIZE", "48")?,
            audit_writers: read("AUDIT_WRITERS", "4")?,
            measure_overspend: read("MEASURE_OVERSPEND", "false")?,
        })
    }
}

/// Connects to Postgres, applies the schema, and serves until a serve loop fails.
pub async fn run(settings: Settings) -> Result<(), Error> {
    // The counters and the readiness endpoint come up first, so a caller can wait for `/ready`,
    // which answers 200 only once the schema is applied.
    let stats = Arc::new(Stats::default());
    let health = Arc::new(Health::default());
    let stats_listener = tokio::net::TcpListener::bind(settings.stats_addr).await?;
    let stats_server = axum::serve(stats_listener, stats::router(stats.clone(), health.clone()));
    let stats_task = tokio::spawn(async move { stats_server.await });

    let pool = connect(&settings.database_url, settings.pool_size)?;
    wait_for_database(&pool).await?;
    store::apply_schema(&pool).await?;
    health.mark_schema_applied();

    let checks = Checks {
        pool: pool.clone(),
        audit: AuditLog::start(pool.clone(), settings.audit_writers),
        stats: stats.clone(),
        record_snapshots: settings.measure_overspend,
    };
    let receiver = Receiver {
        pool,
        stats,
        record_batches: settings.measure_overspend,
    };
    tracing::info!(?settings.check_addr, ?settings.otlp_addr, ?settings.stats_addr, "serving");
    let check_server = Server::builder()
        .add_service(AuthorizationServer::new(checks))
        .serve(settings.check_addr);
    let otlp_server = Server::builder()
        // The OpenTelemetry Collector compresses exports with gzip by default.
        .add_service(LogsServiceServer::new(receiver).accept_compressed(CompressionEncoding::Gzip))
        .serve(settings.otlp_addr);
    tokio::select! {
        result = check_server => result?,
        result = otlp_server => result?,
        result = stats_task => result??,
    }
    Err("a server stopped".into())
}

/// A connection pool. Connections that Postgres closed (for example across a restart) are
/// noticed when taken from the pool and replaced.
pub fn connect(url: &str, size: usize) -> Result<Pool, Error> {
    let config: tokio_postgres::Config = url.parse()?;
    let manager = Manager::from_config(
        config,
        NoTls,
        ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        },
    );
    Ok(Pool::builder(manager).max_size(size).build()?)
}

/// Waits up to a minute for Postgres to accept connections.
async fn wait_for_database(pool: &Pool) -> Result<(), Error> {
    let mut last_error = String::new();
    for _ in 0..120 {
        match pool.get().await {
            Ok(_) => return Ok(()),
            Err(error) => last_error = error.to_string(),
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Err(format!("Postgres did not accept connections: {last_error}").into())
}
