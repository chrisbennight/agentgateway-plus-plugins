//! Serves the mock model server, or checks that a running one is healthy.

use std::io::IsTerminal;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A mock OpenAI-compatible model server with fixed replies and fixed token usage. For tests and
/// examples only.
#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// Address and port to listen on. The default is loopback only; the container image sets
    /// 0.0.0.0:8000.
    #[arg(
        long,
        env = "MOCK_MODEL_SERVER_LISTEN",
        default_value = "127.0.0.1:8000"
    )]
    listen: SocketAddr,

    /// Model names returned by `GET /v1/models`, separated by commas. Requests for any model name
    /// are answered whether or not it is listed.
    #[arg(
        long = "models",
        env = "MOCK_MODEL_SERVER_MODELS",
        value_delimiter = ',',
        default_value = "mock-model"
    )]
    models: Vec<String>,

    /// Instead of serving, ask the server at the listen address for `GET /healthz` and exit 0 if
    /// it answers 200, or 1 otherwise. Used as the container's health check, because the image
    /// has no shell or HTTP client.
    #[arg(long)]
    health_check: bool,

    /// While this file exists, answer every request except the health check with 503, so a
    /// test can make the server fail and recover without restarting it.
    #[arg(long, env = "MOCK_MODEL_SERVER_FAIL_FILE")]
    fail_file: Option<std::path::PathBuf>,
}

/// How long the health check waits for an answer.
const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(2);

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    if args.health_check {
        return match tokio::time::timeout(HEALTH_CHECK_TIMEOUT, health_check(args.listen)).await {
            Ok(Ok(true)) => ExitCode::SUCCESS,
            _ => ExitCode::FAILURE,
        };
    }

    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();

    let listener = match tokio::net::TcpListener::bind(args.listen).await {
        Ok(listener) => listener,
        Err(error) => {
            tracing::error!("cannot listen on {}: {error}", args.listen);
            return ExitCode::FAILURE;
        }
    };
    tracing::info!(
        "mock model server listening on {}, listing {} model(s)",
        args.listen,
        args.models.len()
    );
    let app = mock_model_server::router_failing_while(args.models, args.fail_file);
    match axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        Ok(()) => {
            tracing::info!("mock model server stopped");
            ExitCode::SUCCESS
        }
        Err(error) => {
            tracing::error!("server error: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Sends `GET /healthz` to the server listening on `listen` and reports whether it answered 200.
///
/// A server listening on every interface is reached through the loopback address.
async fn health_check(listen: SocketAddr) -> std::io::Result<bool> {
    let target = match listen.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), listen.port())
        }
        IpAddr::V6(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), listen.port())
        }
        _ => listen,
    };
    let mut stream = tokio::net::TcpStream::connect(target).await?;
    stream
        .write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .await?;
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await?;
    Ok(answer.starts_with(b"HTTP/1.0 200") || answer.starts_with(b"HTTP/1.1 200"))
}

/// Resolves when the process is asked to stop (Ctrl-C, or SIGTERM from `docker stop`).
async fn shutdown_signal() {
    let interrupt = async {
        // If the handler cannot be installed, the process can still be killed.
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
}
