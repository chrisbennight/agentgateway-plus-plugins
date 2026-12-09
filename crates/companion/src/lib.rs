//! The companion service: what agentgateway calls before each request and each server attempt.
//!
//! See `README.md` in this crate and `docs/design.md` in the repository.
//!
//! - [`config`]: settings from a TOML file, secrets from the environment.
//! - [`db`] and [`migrations`]: the Postgres pool and the schema, migrated at startup.
//! - [`http`]: health, readiness, metrics, and the routes later work fills in.
//! - [`metrics`]: Prometheus metrics.
//! - [`money`] and [`period`]: nano-dollar amounts and budget periods.
//! - [`server`]: starts everything.

pub mod config;
pub mod db;
pub mod http;
pub mod metrics;
pub mod migrations;
pub mod money;
pub mod period;
pub mod server;

/// Errors are reported in logs and turned into refusals, so a boxed error with a clear message is
/// enough.
pub type Error = Box<dyn std::error::Error + Send + Sync>;
