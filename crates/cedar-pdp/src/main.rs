//! Command-line entry point for the Cedar policy service.

use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use cedar_pdp::authzen::Metadata;
use cedar_pdp::http::{AppState, router};
use cedar_pdp::policy::PolicyStore;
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
    #[arg(long, env = "CEDAR_PDP_SCHEMA")]
    schema: PathBuf,

    /// A Cedar policy file, or a directory whose *.cedar files are all loaded.
    #[arg(long, env = "CEDAR_PDP_POLICIES")]
    policies: PathBuf,

    /// The URL callers use to reach this service. It is the PDP identifier in the metadata
    /// document, and the endpoint URLs are built from it. Not needed with `--check`.
    #[arg(long, env = "CEDAR_PDP_URL", required_unless_present = "check")]
    pdp_url: Option<String>,

    /// Log level: error, warn, info, debug, or trace.
    #[arg(long, env = "CEDAR_PDP_LOG_LEVEL", default_value = "info")]
    log_level: Level,

    /// Validate the schema and policies, print the policy version, and exit.
    #[arg(long)]
    check: bool,
}

fn main() -> ExitCode {
    let args = Args::parse();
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

    let store = match PolicyStore::load(&args.schema, &args.policies) {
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
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!("cannot start the async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let state = Arc::new(AppState { store, metadata });
    match runtime.block_on(serve(args.listen, state)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("server error: {error}");
            ExitCode::FAILURE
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
