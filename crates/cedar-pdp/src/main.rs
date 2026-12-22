//! Command-line entry point for the Cedar policy service.

use std::io::{IsTerminal, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use cedar_pdp::authzen::Metadata;
use cedar_pdp::http::{AppState, DEFAULT_MAX_BODY_BYTES, router};
use cedar_pdp::policy::{PolicyStore, STACK_BYTES};
use clap::Parser;
use tracing::Level;

/// Answers AuthZEN access requests by evaluating Cedar policies.
#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// Address and port to listen on. The default is loopback only, because the service has no
    /// authentication of its own; the container image sets 0.0.0.0:8180.
    #[arg(long, env = "CEDAR_PDP_LISTEN", default_value = "127.0.0.1:8180")]
    listen: SocketAddr,

    /// Cedar schema file, in Cedar schema syntax.
    #[arg(
        long,
        env = "CEDAR_PDP_SCHEMA",
        required_unless_present = "health_check"
    )]
    schema: Option<PathBuf>,

    /// A Cedar policy file, or a directory whose *.cedar files are all loaded.
    #[arg(
        long,
        env = "CEDAR_PDP_POLICIES",
        required_unless_present = "health_check"
    )]
    policies: Option<PathBuf>,

    /// The URL callers use to reach this service. It is the PDP identifier in the metadata
    /// document, and the endpoint URLs are built from it. Not needed with `--check` or
    /// `--health-check`.
    #[arg(
        long,
        env = "CEDAR_PDP_URL",
        required_unless_present_any = ["check", "health_check"]
    )]
    pdp_url: Option<String>,

    /// Largest request body accepted, in bytes. A tool call's arguments are part of the question,
    /// so keep this at or above the gateway's own request limit.
    #[arg(long, env = "CEDAR_PDP_MAX_REQUEST_BYTES", default_value_t = DEFAULT_MAX_BODY_BYTES)]
    max_request_bytes: usize,

    /// Log level: error, warn, info, debug, or trace.
    #[arg(long, env = "CEDAR_PDP_LOG_LEVEL", default_value = "info")]
    log_level: Level,

    /// Validate the schema and policies, print the policy version, and exit.
    #[arg(long)]
    check: bool,

    /// Instead of serving, ask the service at the listen address for `GET /healthz` and exit 0
    /// if it answers 200, or 1 otherwise. Used as the container's health check, because the
    /// image has no shell or HTTP client.
    #[arg(long, conflicts_with = "check")]
    health_check: bool,
}

/// How long the health check waits to connect, and then for each read and write.
const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(2);

fn main() -> ExitCode {
    let args = Args::parse();
    if args.health_check {
        return match health_check(args.listen) {
            Ok(true) => ExitCode::SUCCESS,
            _ => ExitCode::FAILURE,
        };
    }
    // The argument parser requires both unless `--health-check` is given.
    let (Some(schema), Some(policies)) = (args.schema.as_deref(), args.policies.as_deref()) else {
        eprintln!("--schema and --policies are required");
        return ExitCode::FAILURE;
    };
    tracing_subscriber::fmt()
        .with_max_level(args.log_level)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();

    let metadata = match args.pdp_url.as_deref().map(Metadata::new) {
        Some(Ok(metadata)) => Some(metadata),
        Some(Err(message)) => {
            tracing::error!("invalid configuration: {message}");
            return ExitCode::FAILURE;
        }
        None => None,
    };
    if let Some(metadata) = &metadata
        && !metadata.policy_decision_point.starts_with("https://")
    {
        tracing::warn!(
            pdp_url = %metadata.policy_decision_point,
            "the PDP URL is not https; AuthZEN expects an https identifier"
        );
    }

    let store = match PolicyStore::load(schema, policies) {
        Ok(store) => store,
        Err(error) => {
            tracing::error!("cannot load the Cedar schema and policies:\n{error}");
            return ExitCode::FAILURE;
        }
    };
    for warning in store.warnings() {
        tracing::warn!("{warning}");
    }
    tracing::info!(
        policy_version = store.version(),
        policies = store.policy_ids().count(),
        "loaded and validated the Cedar schema and policies"
    );
    if args.check {
        println!("{}", store.version());
        return ExitCode::SUCCESS;
    }
    // The argument parser already requires the URL when serving; refuse rather than guess.
    let Some(metadata) = metadata else {
        tracing::error!("invalid configuration: --pdp-url is required to serve requests");
        return ExitCode::FAILURE;
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(STACK_BYTES)
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!("cannot start the async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let mut state = AppState::new(store, metadata);
    state.max_body_bytes = args.max_request_bytes;
    let state = Arc::new(state);
    // SIGHUP is taken over before the service listens, so from the moment it can report healthy
    // a hang-up reloads the policies; with the default handling it would stop the process.
    #[cfg(unix)]
    {
        let hangups = {
            let _runtime = runtime.enter();
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        };
        match hangups {
            Ok(hangups) => {
                runtime.spawn(reload_on_hangup(
                    hangups,
                    schema.to_path_buf(),
                    policies.to_path_buf(),
                    Arc::clone(&state),
                ));
            }
            Err(error) => {
                tracing::error!(
                    "cannot listen for SIGHUP, so policies could not be reloaded: {error}"
                );
                return ExitCode::FAILURE;
            }
        }
    }
    match runtime.block_on(serve(args.listen, state)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("server error: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Sends `GET /healthz` to the service listening on `listen` and reports whether it answered
/// 200. A service listening on every interface is reached through the loopback address.
fn health_check(listen: SocketAddr) -> std::io::Result<bool> {
    let target = match listen.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), listen.port())
        }
        IpAddr::V6(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), listen.port())
        }
        _ => listen,
    };
    let mut stream = TcpStream::connect_timeout(&target, HEALTH_CHECK_TIMEOUT)?;
    stream.set_read_timeout(Some(HEALTH_CHECK_TIMEOUT))?;
    stream.set_write_timeout(Some(HEALTH_CHECK_TIMEOUT))?;
    stream.write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer)?;
    Ok(answer.starts_with(b"HTTP/1.0 200") || answer.starts_with(b"HTTP/1.1 200"))
}

/// Reloads the schema and policies each time the process receives SIGHUP. The new set is loaded
/// and checked exactly as at startup, and replaces the one in use only if it passes; otherwise
/// the service keeps answering with the set it had and logs why the new one was refused.
#[cfg(unix)]
async fn reload_on_hangup(
    mut hangups: tokio::signal::unix::Signal,
    schema: PathBuf,
    policies: PathBuf,
    state: Arc<AppState>,
) {
    while hangups.recv().await.is_some() {
        let (schema, policies) = (schema.clone(), policies.clone());
        let loaded =
            tokio::task::spawn_blocking(move || PolicyStore::load(&schema, &policies)).await;
        let current = state.store();
        match loaded {
            Ok(Ok(store)) if store.version() == current.version() => {
                tracing::info!(
                    policy_version = current.version(),
                    "reload requested; the schema and policies are unchanged"
                );
            }
            Ok(Ok(store)) => {
                for warning in store.warnings() {
                    tracing::warn!("{warning}");
                }
                let (version, policies) = (store.version().to_owned(), store.policy_ids().count());
                // Swapped before the log line, so a decision made after the line is read always
                // uses the new policies.
                state.replace_store(store);
                tracing::info!(
                    policy_version = version,
                    previous_policy_version = current.version(),
                    policies,
                    "reloaded the Cedar schema and policies"
                );
            }
            Ok(Err(error)) => {
                tracing::error!(
                    policy_version = current.version(),
                    "cannot reload the Cedar schema and policies; still using the ones loaded \
                     before:\n{error}"
                );
            }
            Err(error) => {
                tracing::error!(
                    policy_version = current.version(),
                    "the reload stopped unexpectedly; still using the policies loaded before: \
                     {error}"
                );
            }
        }
    }
}

async fn serve(listen: SocketAddr, state: Arc<AppState>) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(listen).await?;
    tracing::info!(address = %listener.local_addr()?, "listening");
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    tracing::info!("stopped");
    Ok(())
}

/// Resolves on Ctrl-C or, on Unix, SIGTERM, so container stops finish in-flight requests.
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!("cannot listen for Ctrl-C: {error}");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                tracing::error!("cannot listen for SIGTERM: {error}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
    tracing::info!("shutting down");
}
