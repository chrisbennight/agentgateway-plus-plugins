//! Starts the service: connects to Postgres, applies migrations, and serves until shut down.

use std::future::{Future, IntoFuture};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use crate::Error;
use crate::config::Config;
use crate::http::{HttpState, Readiness};
use crate::metrics::Metrics;

/// A started service: where it listens, and the task that finishes when it stops.
pub struct Started {
    pub http: SocketAddr,
    /// Resolves when the service stops: `Ok` after a requested shutdown, an error if startup or
    /// a server failed.
    pub finished: JoinHandle<Result<(), Error>>,
}

/// Runs the service with `config` until `shutdown` resolves or a server fails.
pub async fn run(
    config: Config,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), Error> {
    start(config, shutdown).await?.finished.await?
}

/// Binds every listener, then starts the service in the background.
///
/// The HTTP server starts first, so health checks answer (and readiness says why it is not ready)
/// while the service waits for Postgres and applies migrations.
pub async fn start(
    config: Config,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<Started, Error> {
    let metrics = Arc::new(Metrics::default());
    let pool = crate::db::pool(config.database_connection()?, config.database.pool_size)?;
    let readiness = Arc::new(Readiness::new(pool.clone()));
    let http_listener = TcpListener::bind(config.listen.http).await?;
    let http = http_listener.local_addr()?;
    tracing::info!(address = %http, "HTTP server listening");

    let (stop_sender, stop) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown.await;
        let _ = stop_sender.send(true);
    });
    let http_task = tokio::spawn(
        axum::serve(
            http_listener,
            crate::http::router(HttpState {
                metrics: metrics.clone(),
                readiness: readiness.clone(),
            }),
        )
        .with_graceful_shutdown(stopped(stop.clone()))
        .into_future(),
    );

    let finished = tokio::spawn(async move {
        crate::db::wait_until_reachable(
            &pool,
            Duration::from_secs(config.database.startup_wait_seconds),
        )
        .await?;
        let applied = {
            let mut client = pool.get().await?;
            crate::migrations::apply(&mut client, crate::migrations::MIGRATIONS).await?
        };
        tracing::info!(
            applied = ?applied.applied,
            already_applied = ?applied.already_applied,
            "database migrations are up to date"
        );
        readiness.mark_migrated();
        metrics.ready.set(1);
        http_task.await??;
        tracing::info!("stopped");
        Ok(())
    });
    Ok(Started { http, finished })
}

/// Resolves once a stop has been requested.
async fn stopped(mut stop: tokio::sync::watch::Receiver<bool>) {
    // An error means the sender is gone, which also means stop.
    let _ = stop.wait_for(|stop| *stop).await;
}
