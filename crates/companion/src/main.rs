//! Command-line entry point for the companion service.

use std::io::IsTerminal;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use companion::config::{Config, DEFAULT_SETTINGS_FILE, Listen};

/// The service agentgateway calls before each request and each server attempt.
#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// A settings file, in TOML. Without this, the file at /etc/companion/companion.toml is
    /// read if there is one. Environment variables give settings too, and win over the file.
    #[arg(long, env = "COMPANION_CONFIG")]
    config: Option<PathBuf>,

    /// Check the settings and exit.
    #[arg(long, conflicts_with = "ready")]
    check: bool,

    /// Ask the running service whether it is ready (`GET /readyz` on the HTTP address in the
    /// settings) and exit with success only if it is. For container health checks, since the
    /// image has no shell or HTTP client.
    #[arg(long)]
    ready: bool,

    /// Create an API key with the admin role, print its secret once on standard output, and
    /// exit. The key is called NAME, or gets a new name. Works whether or not the service is
    /// running.
    #[arg(long, value_name = "NAME", conflicts_with_all = ["check", "ready"])]
    create_admin_key: Option<Option<String>>,
}

/// The settings file to read: the one named, or the one at the default place if it is there.
fn settings_file(named: Option<PathBuf>) -> Option<PathBuf> {
    named.or_else(|| {
        let default = Path::new(DEFAULT_SETTINGS_FILE);
        // A file that cannot even be looked for is read, so that the reason is reported.
        default
            .try_exists()
            .unwrap_or(true)
            .then(|| default.to_owned())
    })
}

fn main() -> ExitCode {
    let args = Args::parse();
    let file = settings_file(args.config);
    if args.ready {
        let address = Listen::http_address(file.as_deref(), std::env::vars_os())
            .map_err(|error| error.to_string());
        return match address.and_then(probe_readiness) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("companion: not ready: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let config = match Config::load(file.as_deref()) {
        Ok(config) => config,
        Err(error) => {
            // Logging is not set up yet, because its level comes from the settings.
            eprintln!("companion: invalid settings: {error}");
            return ExitCode::FAILURE;
        }
    };
    if args.check {
        for warning in config.source_warnings() {
            eprintln!("companion: {warning}");
        }
        eprintln!("companion: the settings are valid");
        return ExitCode::SUCCESS;
    }
    let level: tracing::Level = config.log.level.parse().unwrap_or(tracing::Level::INFO);
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();
    config.report_sources();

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
    if let Some(name) = args.create_admin_key {
        return match runtime.block_on(create_admin_key(&config, name)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                tracing::error!(
                    "--create-admin-key failed: {}",
                    companion::db::describe_any(&error)
                );
                ExitCode::FAILURE
            }
        };
    }
    match runtime.block_on(companion::server::run(config, shutdown_signal())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("stopped with an error: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Creates an admin key and writes its secret, and nothing else, to standard output.
async fn create_admin_key(config: &Config, name: Option<String>) -> Result<(), companion::Error> {
    use std::io::Write;
    let (id, secret) = companion::admin::keys::create_admin_key(config, name).await?;
    eprintln!("companion: created {id} with the admin role. Its secret is shown only now:");
    let mut output = std::io::stdout();
    writeln!(output, "{secret}")
        .and_then(|()| output.flush())
        .map_err(|error| {
            format!("{id} exists, but its secret could not be written out ({error}); revoke it")
        })?;
    Ok(())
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
