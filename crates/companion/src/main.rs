//! Command-line entry point for the companion service.

use std::io::IsTerminal;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use companion::config::Config;

/// The service agentgateway calls before each request and each server attempt.
#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// The settings file, in TOML. Secrets come from environment variables, never this file.
    #[arg(long, env = "COMPANION_CONFIG")]
    config: PathBuf,

    /// Check the settings file, and the price list it names, and exit.
    #[arg(long, conflicts_with = "ready")]
    check: bool,

    /// Ask the running service whether it is ready (`GET /readyz` on the HTTP address in the
    /// settings) and exit with success only if it is. For container health checks, since the
    /// image has no shell or HTTP client.
    #[arg(long)]
    ready: bool,
}

fn main() -> ExitCode {
    let args = Args::parse();
    let config = match Config::load(&args.config) {
        Ok(config) => config,
        Err(error) => {
            // Logging is not set up yet, because its level comes from the settings.
            eprintln!("companion: invalid settings: {error}");
            return ExitCode::FAILURE;
        }
    };
    if args.check {
        if let Err(error) =
            companion::prices::Prices::load(config.prices.as_ref()).and_then(|prices| {
                if let Some(settings) = &config.realtime {
                    settings.checked(&config, &prices)?;
                }
                Ok(())
            })
        {
            eprintln!("companion: invalid price list or realtime settings: {error}");
            return ExitCode::FAILURE;
        }
        eprintln!("companion: the settings are valid");
        return ExitCode::SUCCESS;
    }
    if args.ready {
        return match probe_readiness(config.listen.http) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("companion: not ready: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let level: tracing::Level = config.log.level.parse().unwrap_or(tracing::Level::INFO);
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();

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
    match runtime.block_on(companion::server::run(config, shutdown_signal())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("stopped with an error: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Sends `GET /readyz` to the HTTP server at `address` and succeeds on a 200 answer. An address
/// on all interfaces (`0.0.0.0` or `::`) is reached through the loopback interface.
fn probe_readiness(address: SocketAddr) -> Result<(), String> {
    use std::io::{Read, Write};
    let mut address = address;
    if address.ip().is_unspecified() {
        address.set_ip(match address {
            SocketAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
            SocketAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
        });
    }
    let timeout = Duration::from_secs(2);
    let mut stream =
        TcpStream::connect_timeout(&address, timeout).map_err(|error| error.to_string())?;
    stream
        .set_read_timeout(Some(timeout))
        .and_then(|()| stream.set_write_timeout(Some(timeout)))
        .map_err(|error| error.to_string())?;
    stream
        .write_all(b"GET /readyz HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .map_err(|error| error.to_string())?;
    let mut answer = Vec::new();
    stream
        .take(4096)
        .read_to_end(&mut answer)
        .map_err(|error| error.to_string())?;
    let answer = String::from_utf8_lossy(&answer);
    let status_line = answer.lines().next().unwrap_or_default();
    if status_line.split_whitespace().nth(1) == Some("200") {
        Ok(())
    } else {
        Err(format!("the service answered {status_line:?}"))
    }
}

/// Resolves on Ctrl-C or SIGTERM, so a container stop lets answers in progress finish.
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
    tracing::info!("stopping");
}
