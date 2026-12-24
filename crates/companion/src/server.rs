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
use crate::callers::CallerRecords;
use crate::charging::Receiver;
use crate::check::identity::{ModelSignIn, SignInRule};
use crate::check::pipeline::Pipeline;
use crate::check::policy::ConfiguredPolicy;
use crate::check::routing::ModelRouting;
use crate::check::service::CheckService;
use crate::config::Config;
use crate::groups::ModelGroups;
use crate::http::{HttpState, Readiness};
use crate::ledger::LedgerBudgets;
use crate::metrics::Metrics;
use crate::models::ModelList;

/// The pipeline the service runs.
pub type ServicePipeline =
    Pipeline<CallerRecords<ModelSignIn>, ConfiguredPolicy, LedgerBudgets, AuditLog>;

/// A started service: where it listens, and the task that finishes when it stops.
pub struct Started {
    pub http: SocketAddr,
    /// The admin interface, if the settings have one.
    pub admin: Option<SocketAddr>,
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

/// The service's pipeline: the sign-in rule with caller records, routing by `groups`, the
/// configured policy, budgets from the ledger, and the audit log. Starts the audit log's writers.
pub fn pipeline(
    config: &Config,
    pool: &Pool,
    metrics: &Arc<Metrics>,
    groups: &Arc<ModelGroups>,
) -> Result<ServicePipeline, Error> {
    let policy = ConfiguredPolicy::new(&config.policy)?;
    let budgets = crate::budgets::Budgets::from_settings(&config.budgets)?;
    let mut routing = ModelRouting::live(groups.clone());
    routing.live_voice = config.live_voice.as_ref().map(|voice| voice.model.clone());
    Ok(Pipeline {
        identity: CallerRecords {
            sign_in: ModelSignIn {
                rule: SignInRule::from_config(config),
                pool: pool.clone(),
            },
            pool: pool.clone(),
        },
        routing,
        policy,
        budget: LedgerBudgets {
            pool: pool.clone(),
            zone: budgets.zone,
        },
        audit: AuditLog::start(
            crate::audit::writer_pool(
                config.database_connection()?,
                config.database.audit_writers,
            )?,
            config.database.audit_writers,
            metrics.clone(),
        ),
    })
}

/// Binds every listener, then starts the service in the background.
///
/// The HTTP server starts first, so health checks answer (and readiness says why it is not ready)
/// while the service waits for Postgres and applies migrations. The check and cost report ports
/// are taken at once but accept connections only once the service is ready: until then a
/// connection is refused at once, so the gateway's check relay and the collector use another
/// instance.
pub async fn start(
    config: Config,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<Started, Error> {
    start_with_indexes(config, shutdown, crate::migrations::INDEXES).await
}

/// Like [`start`], building `indexes` after startup instead of the service's own
/// [`crate::migrations::INDEXES`].
pub async fn start_with_indexes(
    config: Config,
    shutdown: impl Future<Output = ()> + Send + 'static,
    indexes: &'static [crate::migrations::IndexStep],
) -> Result<Started, Error> {
    let metrics = Arc::new(Metrics::default());
    let health = Arc::new(crate::health::Health::new()?);
    let budgets = crate::budgets::Budgets::from_settings(&config.budgets)?;
    let role_mappings = Arc::new(crate::admin::roles::RoleMappings::default());
    // Empty until read from the database, before the first check.
    let groups = Arc::new(ModelGroups::default());
    let prices = Arc::new(crate::prices::PriceCatalog::default());
    let reconciliation = config
        .reconciliation
        .as_ref()
        .map(crate::reconcile::ReconciliationSettings::checked)
        .transpose()?;
    let pool = crate::db::pool(config.database_connection()?, config.database.pool_size)?;
    // Cost reports are charged on connections of their own, so a burst of checks cannot keep
    // them waiting, nor a burst of reports keep checks waiting.
    let charge_pool = crate::db::pool(
        config.database_connection()?,
        config.database.charge_pool_size,
    )?;
    let readiness = Arc::new(Readiness::new(pool.clone()));
    let models = Arc::new(std::sync::OnceLock::new());
    let http_listener = TcpListener::bind(config.listen.http)
        .await
        .map_err(|error| cannot_listen("listen.http", config.listen.http, error))?;
    let admin_listener = match &config.admin {
        Some(admin) => Some(
            TcpListener::bind(admin.listen)
                .await
                .map_err(|error| cannot_listen("admin.listen", admin.listen, error))?,
        ),
        None => {
            tracing::info!(
                "no admin interface: set admin.resource (COMPANION_ADMIN_RESOURCE) to the \
                 address people open it at to have one"
            );
            None
        }
    };
    let admin = admin_listener
        .as_ref()
        .map(TcpListener::local_addr)
        .transpose()?;
    // The check and cost report ports are taken now but accept connections only once the
    // service is ready: until then a connection is refused at once, so agentgateway's check
    // relay and the collector send to another instance instead of waiting on this one.
    let checks_socket = reserve(config.listen.checks)
        .map_err(|error| cannot_listen("listen.checks", config.listen.checks, error))?;
    let cost_reports_socket = reserve(config.listen.cost_reports)
        .map_err(|error| cannot_listen("listen.cost_reports", config.listen.cost_reports, error))?;
    let http = http_listener.local_addr()?;
    let checks = checks_socket.local_addr()?;
    let cost_reports = cost_reports_socket.local_addr()?;
    tracing::info!(address = %http, "HTTP server listening");
    tracing::info!(address = %checks, "check service will listen once ready");
    tracing::info!(address = %cost_reports, "cost report receiver will listen once ready");
    if let Some(admin) = admin {
        tracing::info!(address = %admin, "admin interface listening");
    }

    let (stop_sender, stop) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown.await;
        let _ = stop_sender.send(true);
    });
    // Upgraded sockets and in-flight charges keep the sender alive until shutdown.
    let (active, mut drained) = tokio::sync::mpsc::channel::<()>(1);
    let voice_audit = Arc::new(std::sync::OnceLock::new());
    let voice_router = crate::realtime::router(
        &config,
        prices.clone(),
        (voice_audit.clone(), charge_pool.clone()),
        budgets.zone.clone(),
        metrics.clone(),
        stop.clone(),
        active,
    )?;
    let http_task = tokio::spawn(
        axum::serve(
            http_listener,
            crate::http::router(HttpState {
                metrics: metrics.clone(),
                readiness: readiness.clone(),
                models: models.clone(),
            })
            .merge(voice_router),
        )
        .with_graceful_shutdown(stopped(stop.clone()))
        .into_future(),
    );
    // The admin interface answers from the start too, refusing with 503 until migrations are
    // applied, so it never reads a schema older than the code.
    let admin_task = match admin_listener {
        Some(listener) => {
            let state = crate::admin::AdminState {
                mcp_agents_only: config
                    .admin
                    .as_ref()
                    .is_some_and(|admin| admin.mcp_agents_only),
                pool: crate::admin::pool(config.database_connection()?)?,
                verifier: Arc::new(crate::admin::auth::Verifier::new(
                    &config,
                    role_mappings.clone(),
                )?),
                zone: budgets.zone.clone(),
                retention: config.retention,
                readiness: readiness.clone(),
                sign_in: Arc::new(crate::admin::session::SignIn::from_config(&config)?),
                resource: config
                    .admin
                    .as_ref()
                    .map(|admin| admin.resource.clone())
                    .unwrap_or_default(),
                prices: prices.clone(),
                models: models.clone(),
                tool_reviews: config.mcp.tool_reviews.clone(),
                policy: ConfiguredPolicy::new(&config.policy)?,
            };
            Some(tokio::spawn(
                axum::serve(listener, crate::admin::router(state))
                    .with_graceful_shutdown(stopped(stop.clone()))
                    .into_future(),
            ))
        }
        None => None,
    };

    let admin_listening = admin.is_some();
    let finished = tokio::spawn(async move {
        // Startup can wait a long time, for Postgres or for another instance's migration, so a
        // stop requested meanwhile ends it at once.
        let reachable = until_stopped(
            &stop,
            crate::db::wait_until_reachable(
                &pool,
                Duration::from_secs(config.database.startup_wait_seconds),
            ),
        )
        .await;
        match reachable {
            None => {
                stopped_during_startup(&pool, "waiting for Postgres");
                return Ok(());
            }
            Some(result) => result?,
        }
        let applied = {
            let mut client = pool.get().await?;
            let cancel = client.cancel_token();
            match until_stopped(
                &stop,
                crate::migrations::apply_with_indexes(
                    &mut client,
                    crate::migrations::MIGRATIONS,
                    indexes,
                ),
            )
            .await
            {
                Some(result) => result?,
                None => {
                    cancel_in_postgres(cancel, "the migration").await;
                    drop(client);
                    stopped_during_startup(&pool, "applying migrations");
                    return Ok(());
                }
            }
        };
        tracing::info!(
            applied = ?applied.applied,
            already_applied = ?applied.already_applied,
            "database migrations are up to date"
        );
        // Indexes on large tables are built in the background, while the service answers.
        if !indexes.is_empty() {
            tokio::spawn(build_indexes(
                config.database_connection()?,
                indexes,
                stop.clone(),
            ));
        }
        let written = {
            let mut client = pool.get().await?;
            let cancel = client.cancel_token();
            match until_stopped(&stop, crate::budgets::apply(&mut client, &budgets)).await {
                Some(result) => result?,
                None => {
                    cancel_in_postgres(cancel, "the budget settings").await;
                    drop(client);
                    stopped_during_startup(&pool, "applying the budget settings");
                    return Ok(());
                }
            }
        };
        if written.written {
            tracing::info!(
                time_zone = budgets.zone.name(),
                default_budgets = ?written.defaults,
                initial_budgets_added = written.initial_added,
                "the settings' budgets are written; from now on the database holds them"
            );
        } else if written.ignored_differences {
            tracing::warn!(
                "the settings' budgets differ from the stored ones and are ignored: they apply \
                 only at the first start; change budgets in the admin interface, or import a \
                 budget file"
            );
        }

        // The settings' role mappings are written at the first start with an admin interface;
        // after that the database holds them.
        if config.admin.is_some() {
            let first = crate::admin::roles::seed(&pool, &config.sign_in.admin_claims).await?;
            if first && !config.sign_in.admin_claims.is_empty() {
                tracing::info!(
                    mappings = config.sign_in.admin_claims.len(),
                    "the settings' role mappings (sign_in.admin_claims) are written; from now on \
                     the database holds them"
                );
            } else if !config.sign_in.admin_claims.is_empty() {
                tracing::info!(
                    "sign_in.admin_claims is ignored: the role mappings were written at the first \
                     start, and the admin interface changes them"
                );
            }
        }

        // A new deployment imports the settings file's model groups once, as models pending
        // approval. Without any, it starts with none and an admin creates them.
        let seeded = {
            let mut client = pool.get().await?;
            let cancel = client.cancel_token();
            match until_stopped(
                &stop,
                crate::groups::seed(&mut client, &config.model_groups),
            )
            .await
            {
                Some(result) => result?,
                None => {
                    cancel_in_postgres(cancel, "the model groups' import").await;
                    drop(client);
                    stopped_during_startup(&pool, "importing the settings' model groups");
                    return Ok(());
                }
            }
        };
        if seeded && !config.model_groups.is_empty() {
            tracing::info!(
                "the settings' model groups are imported, with their models pending approval; \
                 from now on the database holds them"
            );
        }

        // The data held in memory is read before the first check, and again whenever its data
        // revision moves, so changes made at any instance apply here without a restart.
        let (registry, reload_registry) = groups.reload(&pool);
        let (price_area, reload_prices) = prices.reload(&pool);
        let mut watcher = crate::revisions::Watcher::new(pool.clone())
            .with_health(health.clone())
            .with(registry, reload_registry)
            .with(price_area, reload_prices);
        if config.admin.is_some() {
            let (area, reload) = role_mappings.reload(&pool);
            watcher = watcher.with(area, reload);
        }
        watcher.poll().await?;
        tokio::spawn(watcher.keep_polling(stopped(stop.clone())));
        // The roll-up and retention jobs have connections of their own, so neither can take
        // those the checks or the charges need.
        let jobs_pool = crate::db::pool(config.database_connection()?, 2)?;
        tokio::spawn(crate::rollups::keep_rolling_up(
            jobs_pool.clone(),
            budgets.zone.clone(),
            stopped(stop.clone()),
        ));
        tokio::spawn(crate::rollups::keep_applying_retention(
            jobs_pool,
            config.retention,
            budgets.zone.clone(),
            stopped(stop.clone()),
        ));
        // Trusted price sources run on every instance; each due run is claimed by one. Sources
        // the settings no longer name stop.
        let named: Vec<String> = config.price_sources.keys().cloned().collect();
        crate::admin::sources::retire_others(&pool, &named)
            .await
            .map_err(|error| format!("the price sources could not be recorded: {error:?}"))?;
        if !config.price_sources.is_empty() {
            let runner =
                crate::sources::Runner::new(pool.clone(), &config.price_sources, metrics.clone())?;
            runner.register().await?;
            tokio::spawn(runner.run(stopped(stop.clone())));
        }
        if let Some(settings) = reconciliation {
            let reconciler = crate::reconcile::Reconciler::new(
                charge_pool.clone(),
                settings,
                metrics.clone(),
                health.clone(),
                groups.clone(),
            )?;
            tokio::spawn(reconciler.run(stopped(stop.clone())));
        }
        // Every instance writes what it knows about its own health for the system health view.
        let heartbeat = tokio::spawn(
            health
                .clone()
                .keep_beating(pool.clone(), stopped(stop.clone())),
        );

        let pipeline = Arc::new(pipeline(&config, &pool, &metrics, &groups)?);
        voice_audit
            .set(pipeline.audit.clone())
            .map_err(|_| "audit writer already set")?;
        readiness.watch_audit(pipeline.audit.health());
        let _ = models.set(ModelList::new(
            pool.clone(),
            groups.clone(),
            prices.clone(),
            pipeline.policy.clone(),
            pipeline.audit.clone(),
        ));
        // MCP requests are checked at the same address: first who is calling, by the route check,
        // and then what they may do, by the hook.
        let mcp_route = crate::mcp::route_check::RouteCheck::new(
            &config,
            pool.clone(),
            pipeline.audit.clone(),
            metrics.clone(),
        );
        let mcp_hook = crate::mcp::McpHook {
            standing: crate::mcp::Records {
                pool: pool.clone(),
                reviews: config.mcp.tool_reviews.clone(),
                metrics: metrics.clone(),
            },
            policy: pipeline.policy.clone(),
            audit: pipeline.audit.clone(),
            metrics: metrics.clone(),
            max_tools_per_list: config.mcp.max_tools_per_list,
        };
        let checks_listener = checks_socket.listen(LISTEN_BACKLOG)?;
        let cost_reports_listener = cost_reports_socket.listen(LISTEN_BACKLOG)?;
        tracing::info!(address = %checks, "check service listening");
        tracing::info!(address = %cost_reports, "cost report receiver listening");
        let checks_task = tokio::spawn(
            Server::builder()
                .add_service(
                    crate::mcp::wire::ExtMcpService::new(Arc::new(mcp_hook))
                        .max_message_bytes(config.mcp.max_message_bytes),
                )
                .add_service(
                    CheckService::new(pipeline, metrics.clone())
                        .with_mcp(mcp_route)
                        .into_server(),
                )
                .serve_with_incoming_shutdown(
                    TcpIncoming::from(checks_listener).with_nodelay(Some(true)),
                    stopped(stop.clone()),
                ),
        );
        let receiver = Receiver {
            pool: charge_pool.clone(),
            metrics: metrics.clone(),
            zone: budgets.zone.clone(),
            prices: prices.clone(),
            health: Some(health.clone()),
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
        let mut http = Box::pin(served(http_task));
        let mut checks = Box::pin(served(checks_task));
        let mut cost_reports = Box::pin(served(cost_reports_task));
        // Without an admin interface, a server that never ends stands in for it.
        let mut admin = Box::pin(async move {
            match admin_task {
                Some(task) => served(task).await,
                None => std::future::pending().await,
            }
        });
        // A server that ends while no stop has been requested ended early. One that ends after
        // the stop has simply stopped first, even if the select sees it before the stop: its
        // result is kept and used in the wait below.
        let (mut http_done, mut checks_done, mut cost_reports_done, mut admin_done) =
            (None, None, None, None);
        tokio::select! {
            biased;
            () = stopped(stop.clone()) => {}
            result = &mut http => http_done = Some(result),
            result = &mut checks => checks_done = Some(result),
            result = &mut cost_reports => cost_reports_done = Some(result),
            result = &mut admin => admin_done = Some(result),
        }
        if !stop_requested(&stop) {
            for (server, done) in [
                ("HTTP", http_done),
                ("check", checks_done),
                ("cost report", cost_reports_done),
                ("admin", admin_done),
            ] {
                if let Some(result) = done {
                    return Err(ended_early(server, result));
                }
            }
            unreachable!("the select ends only on a stop or a server ending");
        }
        // Each server has stopped accepting connections and finishes the calls in progress:
        // checks waiting for their audit record, and cost report exports waiting for their
        // charge to commit. Wait for all of them, within a limit.
        tracing::info!("stopping: finishing the calls in progress");
        let http = async move {
            match http_done {
                Some(result) => result,
                None => http.await,
            }
        };
        let checks = async move {
            match checks_done {
                Some(result) => result,
                None => checks.await,
            }
        };
        let cost_reports = async move {
            match cost_reports_done {
                Some(result) => result,
                None => cost_reports.await,
            }
        };
        let admin = async move {
            match (admin_done, admin_listening) {
                (Some(result), _) => result,
                (None, true) => admin.await,
                // No admin interface: nothing to wait for.
                (None, false) => Ok(()),
            }
        };
        match tokio::time::timeout(DRAIN_LIMIT, async {
            tokio::join!(http, checks, cost_reports, admin, heartbeat, drained.recv())
        })
        .await
        {
            Ok((http, checks, cost_reports, admin, heartbeat, _)) => {
                heartbeat?;
                http?;
                checks?;
                cost_reports?;
                admin?;
            }
            Err(_) => {
                return Err(format!(
                    "calls in progress did not finish within {DRAIN_LIMIT:?} of the stop"
                )
                .into());
            }
        }
        tracing::info!("stopped");
        Ok(())
    });
    Ok(Started {
        http,
        admin,
        checks,
        cost_reports,
        finished,
    })
}

/// Why the address of the setting `path` could not be taken.
fn cannot_listen(path: &str, address: SocketAddr, error: std::io::Error) -> Error {
    crate::environment::name_variables(&format!("cannot listen on {path}, {address}: {error}"))
        .into()
}

/// How long a stop waits for the calls in progress to finish. Checks take at most the gateway's
/// 2 second timeout and exports a few seconds, so this is ample, and below the 30 seconds container
/// platforms commonly allow before killing a process.
const DRAIN_LIMIT: Duration = Duration::from_secs(20);

/// How many connections a port holds before the service accepts them.
const LISTEN_BACKLOG: u32 = 1024;

/// Takes `address` for the service without accepting connections on it yet. Address reuse is
/// allowed as for a listener, so a restarted instance can take its port again at once.
fn reserve(address: std::net::SocketAddr) -> std::io::Result<tokio::net::TcpSocket> {
    let socket = if address.is_ipv4() {
        tokio::net::TcpSocket::new_v4()?
    } else {
        tokio::net::TcpSocket::new_v6()?
    };
    #[cfg(unix)]
    socket.set_reuseaddr(true)?;
    socket.bind(address)?;
    Ok(socket)
}

/// A server task's outcome as one result.
async fn served<E>(task: JoinHandle<Result<(), E>>) -> Result<(), Error>
where
    E: Into<Error>,
{
    task.await?.map_err(Into::into)
}

/// The error for a server that ended before a stop was requested.
fn ended_early(server: &str, result: Result<(), Error>) -> Error {
    match result {
        Ok(()) => format!("the {server} server stopped unexpectedly").into(),
        Err(error) => format!("the {server} server failed: {error}").into(),
    }
}

/// Runs `work` until it finishes, or until a stop is requested, whichever comes first; `None`
/// means the stop came first and `work` was abandoned.
async fn until_stopped<T>(
    stop: &tokio::sync::watch::Receiver<bool>,
    work: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        () = stopped(stop.clone()) => None,
        result = work => Some(result),
    }
}

/// Builds the index steps not built yet on a connection of its own (see
/// [`crate::migrations::build_indexes`]). The service answers meanwhile; a failure is logged and
/// the step is tried again at the next start. A stop cancels a build in progress.
async fn build_indexes(
    config: tokio_postgres::Config,
    indexes: &'static [crate::migrations::IndexStep],
    stop: tokio::sync::watch::Receiver<bool>,
) {
    let built = async {
        // A pool of one connection, used once and closed, so the build has the service's
        // connection settings, and the lock ends with the session.
        let pool = crate::db::pool(config, 1)?;
        let client = pool.get().await?;
        // A large index can take hours: no time limit from the database URL or role applies.
        client.batch_execute("SET statement_timeout = 0").await?;
        let cancel = client.cancel_token();
        let outcome =
            until_stopped(&stop, crate::migrations::build_indexes(&client, indexes)).await;
        if outcome.is_none() {
            cancel_in_postgres(cancel, "an index build").await;
        }
        drop(deadpool_postgres::Object::take(client));
        pool.close();
        Ok::<_, Error>(outcome)
    };
    match built.await {
        Ok(Some(Ok(built))) if built.left_to_another_instance => {
            tracing::info!("another instance is building the indexes");
        }
        Ok(Some(Ok(built))) => {
            tracing::info!(built = ?built.built, "indexes are up to date");
        }
        Ok(None) => {
            tracing::info!("stopped while building indexes; they are built at the next start")
        }
        Ok(Some(Err(error))) | Err(error) => {
            tracing::error!(
                error = %crate::db::describe_any(&error),
                "could not build an index; it is tried again at the next start"
            );
        }
    }
}

/// Cancels the statement a startup step left running inside Postgres when a stop abandoned it,
/// such as a wait for another instance's advisory lock, so its transaction ends and holds
/// nothing. A failure to cancel is logged; the connection is dropped either way.
async fn cancel_in_postgres(cancel: tokio_postgres::CancelToken, step: &str) {
    if let Err(error) = cancel.cancel_query(tokio_postgres::NoTls).await {
        tracing::warn!(
            error = %crate::db::describe(&error),
            step,
            "could not cancel a startup step in progress"
        );
    }
}

/// Logs a stop that came during startup and closes the database connections.
fn stopped_during_startup(pool: &Pool, step: &str) {
    pool.close();
    tracing::info!(step, "stopped during startup, before taking any checks");
}

/// Whether a stop has been requested: the stop was sent, or its sender is gone, which
/// [`stopped`] also treats as a stop.
fn stop_requested(stop: &tokio::sync::watch::Receiver<bool>) -> bool {
    *stop.borrow() || stop.has_changed().is_err()
}

/// Resolves once a stop has been requested.
async fn stopped(mut stop: tokio::sync::watch::Receiver<bool>) {
    // An error means the sender is gone, which also means stop.
    let _ = stop.wait_for(|stop| *stop).await;
}
