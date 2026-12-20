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

    /// Check the settings file and exit.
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
    if args.ready {
        // Only the HTTP address is read: the running service keeps its model groups when an edit
        // to them is not valid, so such an edit must not make the health check fail.
        return match ready_address(&args.config).and_then(probe_readiness) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("companion: not ready: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let config = match Config::load(&args.config) {
        Ok(config) => config,
        Err(error) => {
            // Logging is not set up yet, because its level comes from the settings.
            eprintln!("companion: invalid settings: {error}");
            return ExitCode::FAILURE;
        }
    };
    if args.check {
        eprintln!("companion: the settings are valid");
        return ExitCode::SUCCESS;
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

/// The HTTP address in the settings file at `path`, read without checking the rest of the file.
fn ready_address(path: &std::path::Path) -> Result<SocketAddr, String> {
    #[derive(serde::Deserialize)]
    struct Settings {
        #[serde(default)]
        listen: companion::config::Listen,
    }
    let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    let settings: Settings = toml::from_str(&text)
        .map_err(|_| "the settings file's [listen] section cannot be read".to_owned())?;
    Ok(settings.listen.http)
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
