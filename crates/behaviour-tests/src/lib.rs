//! Test harness for checking how the pinned agentgateway release behaves.
//!
//! The tests in `tests/` start agentgateway from its release image with Docker and point it at
//! fake servers that run inside the test process. Every upstream the gateway is configured to call
//! is one of these fakes, so the tests need no internet access or accounts.
//!
//! - [`gateway::Gateway`] runs one agentgateway container per test and removes it afterwards.
//! - [`model_server::ModelServer`] is an OpenAI-compatible model server that reports token usage.
//! - [`kserve::KServeServer`] is a minimal KServe v2 inference server.
//! - [`issuer::TokenIssuer`] publishes signing keys and mints signed access tokens.
//! - [`ext_authz::ExtAuthzServer`] answers Envoy external authorization checks over gRPC.
//! - [`otlp::OtlpLogsReceiver`] stores OpenTelemetry log records sent to it.
//!
//! Each fake listens on all interfaces on a port chosen by the operating system, records every
//! request it receives, and stops when it is dropped.

pub mod ext_authz;
pub mod gateway;
pub mod issuer;
pub mod kserve;
pub mod model_server;
pub mod otlp;
pub mod recording;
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

/// Returns an address on which nothing listens, for testing how the gateway handles a server it
/// cannot reach.
///
/// The port is taken from the operating system and released at once, so it is unlikely to be
/// reused during a test.
pub async fn unreachable_address() -> Result<String> {
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", 0)).await?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(address_from_gateway(port))
}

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
