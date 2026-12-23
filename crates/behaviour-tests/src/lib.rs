//! Test harness for checking how the pinned agentgateway release behaves.
//!
//! The tests in `tests/` start agentgateway from its release image with Docker and point it at
//! fake servers that run inside the test process. Every upstream the gateway is configured to call
//! is one of these fakes, so the tests need no internet access or accounts. A firewall keeps each
//! gateway container from reaching anything else (see [`network`]).
//!
//! - [`gateway::Gateway`] runs one agentgateway container per test and removes it afterwards.
//! - [`model_server::ModelServer`] is an OpenAI-compatible model server that reports token usage.
//! - [`kserve::KServeServer`] is a minimal KServe v2 inference server.
//! - [`media_server::MediaServer`] answers the Responses API, images, speech, and transcription,
//!   and [`media_server::RealtimeServer`] the realtime API over WebSocket.
//! - [`issuer::TokenIssuer`] publishes signing keys and mints signed access tokens.
//! - [`ext_authz::ExtAuthzServer`] answers Envoy external authorization checks over gRPC.
//! - [`mcp_server::McpServer`] is an MCP server that offers a few tools over Streamable HTTP.
//! - [`ext_mcp::ExtMcpServer`] answers agentgateway's MCP policy checks (`mcpGuardrails`) over gRPC.
//! - [`otlp::OtlpLogsReceiver`] stores OpenTelemetry log records sent to it.
//! - [`postgres::Postgres`] runs the official Postgres image for tests that need a database.
//! - [`metrics`] reads the gateway's Prometheus metrics.
//! - [`usage_server`] answers every model API with the full usage its real counterpart reports.
//!
//! Each fake listens on all interfaces on a port chosen by the operating system, records every
//! request it receives, and stops when it is dropped.

pub mod ext_authz;
pub mod ext_mcp;
pub mod gateway;
pub mod issuer;
pub mod kserve;
pub mod mcp_server;
pub mod media_server;
pub mod metrics;
pub mod model_server;
pub mod network;
pub mod otlp;
pub mod postgres;
pub mod recording;
pub mod usage_server;
pub mod wait;

/// The error type used throughout the harness. Failures are reported to a person reading test
/// output, so a boxed error with a clear message is enough.
pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// Result type used throughout the harness.
pub type Result<T> = std::result::Result<T, Error>;

/// The host name the gateway container uses to reach the test process. The harness maps it to
/// the Docker host when it starts the container.
pub const HOST_FROM_GATEWAY: &str = "host.docker.internal";

/// Returns the `host:port` address at which the gateway container reaches a local port.
pub fn address_from_gateway(port: u16) -> String {
    format!("{HOST_FROM_GATEWAY}:{port}")
}

/// `config`, an MCP gateway file of the examples, with both companion instances of its check relay
/// at `check`, a `host:port` the gateway container reaches. The checks still go through the relay.
pub fn with_check_instances_at(config: &str, check: &str) -> String {
    let (host, port) = check.rsplit_once(':').expect("host:port");
    let ports = "default/companion.local: {9000: 9000}";
    assert!(config.contains(ports), "the file names the check ports");
    let mut config = config.replace(ports, &format!("default/companion.local: {{9000: {port}}}"));
    for instance in ["companion-1", "companion-2"] {
        let name = format!("hostname: {instance}\n");
        assert!(config.contains(&name), "the file lists {instance}");
        config = config.replace(&name, &format!("hostname: {host}\n"));
    }
    config
}

/// An address the gateway cannot reach, for testing how it handles a server that is down.
///
/// It is port 1 on the loopback interface of the gateway's own container. Each container has its
/// own network namespace in which only agentgateway listens, on the ports this harness configures,
/// so connections there are refused at once, and no other process on the machine can start
/// listening there during a test. A port on the test machine would not do: a released port can be
/// taken by another process, and macOS silently drops connections to a port that is bound but not
/// listening instead of refusing them.
pub const UNREACHABLE_FROM_GATEWAY: &str = "127.0.0.1:1";

/// Binds a listener on all interfaces on a port chosen by the operating system.
///
/// Fakes listen on all interfaces because the gateway container reaches them through the Docker
/// host's network address, not through the loopback interface.
pub(crate) async fn bind_any_port() -> Result<(tokio::net::TcpListener, u16)> {
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", 0)).await?;
    let port = listener.local_addr()?.port();
    Ok((listener, port))
}

/// Stops a background task when dropped, so a fake stops serving when the test that owns it ends.
#[derive(Debug)]
pub(crate) struct AbortOnDrop(pub(crate) tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
