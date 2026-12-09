//! Starts the service: connects to Postgres, applies migrations, and serves until shut down.

use std::future::{Future, IntoFuture};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use deadpool_postgres::Pool;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;

use crate::Error;
use crate::audit::AuditLog;
use crate::charging::Receiver;
use crate::check::identity::SignInRule;
use crate::check::pipeline::Pipeline;
use crate::check::policy::AllowSignedIn;
use crate::check::routing::ModelRouting;
use crate::check::service::CheckService;
use crate::config::{Config, Policy};
use crate::http::{HttpState, Readiness};
use crate::ledger::LedgerBudgets;
use crate::metrics::Metrics;

/// The pipeline the service runs, with the stages built so far.
pub type ServicePipeline = Pipeline<SignInRule, AllowSignedIn, LedgerBudgets, AuditLog>;

/// A started service: where it listens, and the task that finishes when it stops.
pub struct Started {
    pub http: SocketAddr,
    pub checks: SocketAddr,
    pub cost_reports: SocketAddr,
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

/// The service's pipeline: the sign-in rule, the configured model routing and policy, budgets
/// from the ledger, and the audit log. Starts the audit log's writers.
pub fn pipeline(
    config: &Config,
    pool: &Pool,
    metrics: &Arc<Metrics>,
) -> Result<ServicePipeline, Error> {
    let policy = match config.policy {
        Policy::AllowSignedIn => AllowSignedIn,
    };
    Ok(Pipeline {
        identity: SignInRule::new(&config.sign_in),
        routing: ModelRouting::new(config.model_routes()?),
        policy,
        budget: LedgerBudgets { pool: pool.clone() },
        audit: AuditLog::start(pool.clone(), config.database.audit_writers, metrics.clone()),
    })
}

/// Binds every listener, then starts the service in the background.
///
/// The HTTP server starts first, so health checks answer (and readiness says why it is not ready)
/// while the service waits for Postgres and applies migrations. The check listener is bound at
/// once but answers only after migrations: until then the gateway's check timeout refuses
/// requests.
pub async fn start(
    config: Config,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<Started, Error> {
    let metrics = Arc::new(Metrics::default());
    let pool = crate::db::pool(config.database_connection()?, config.database.pool_size)?;
    let readiness = Arc::new(Readiness::new(pool.clone()));
    let http_listener = TcpListener::bind(config.listen.http).await?;
    let checks_listener = TcpListener::bind(config.listen.checks).await?;
    let cost_reports_listener = TcpListener::bind(config.listen.cost_reports).await?;
    let http = http_listener.local_addr()?;
    let checks = checks_listener.local_addr()?;
    let cost_reports = cost_reports_listener.local_addr()?;
    tracing::info!(address = %http, "HTTP server listening");
    tracing::info!(address = %checks, "check service listening");
    tracing::info!(address = %cost_reports, "cost report receiver listening");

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

        let pipeline = Arc::new(pipeline(&config, &pool, &metrics)?);
        let checks_task = tokio::spawn(
            Server::builder()
                .add_service(CheckService::new(pipeline, metrics.clone()).into_server())
                .serve_with_incoming_shutdown(
                    TcpIncoming::from(checks_listener).with_nodelay(Some(true)),
                    stopped(stop.clone()),
                ),
        );
        let receiver = Receiver {
            pool: pool.clone(),
            metrics: metrics.clone(),
        };
        let cost_reports_task = tokio::spawn(
            Server::builder()
                .add_service(receiver.into_server())
                .serve_with_incoming_shutdown(
                    TcpIncoming::from(cost_reports_listener),
                    stopped(stop.clone()),
                ),
        );
        readiness.mark_migrated();
        metrics.ready.set(1);
        tracing::info!("ready");

        // Every server runs until a stop is requested; one that ends early is a failure, and
        // stops the service so a supervisor can restart it.
        let outcome: Result<(), Error> = tokio::select! {
            result = http_task => result.map_err(Error::from).and_then(|served| served.map_err(Error::from)),
            result = checks_task => result.map_err(Error::from).and_then(|served| served.map_err(Error::from)),
            result = cost_reports_task => result.map_err(Error::from).and_then(|served| served.map_err(Error::from)),
        };
        if !*stop.borrow() {
            return Err(format!("a server stopped unexpectedly: {outcome:?}").into());
        }
        outcome?;
        tracing::info!("stopped");
        Ok(())
    });
    Ok(Started {
        http,
        checks,
        cost_reports,
        finished,
    })
}

/// Resolves once a stop has been requested.
async fn stopped(mut stop: tokio::sync::watch::Receiver<bool>) {
    // An error means the sender is gone, which also means stop.
    let _ = stop.wait_for(|stop| *stop).await;
}
