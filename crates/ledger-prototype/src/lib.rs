//! PROTOTYPE FOR MEASUREMENT ONLY. This is not the companion service.
//!
//! A minimal spend ledger and audit log, built to measure whether the budget design holds under
//! load before the companion service is built: check every budget that applies in Postgres, write
//! an audit record before every answer, and charge the cost of each request afterwards from
//! agentgateway's cost reports. See `README.md` in this crate and `docs/ledger-prototype.md`.
//!
//! Meant to carry over to the companion service: [`period`], [`money`], the schema and queries in
//! [`store`], and the group commit in [`audit`]. The rest ([`authz`], [`charging`], [`stats`],
//! [`server`], and the `ledger-bench` tool) is throwaway.

pub mod audit;
pub mod authz;
pub mod charging;
pub mod money;
pub mod period;
pub mod server;
pub mod stats;
pub mod store;

/// Errors are reported in logs and turned into refusals, so a boxed error with a clear message is
/// enough.
pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// The header the route check sets to a new request id, replacing any value the caller sent.
pub const REQUEST_ID_HEADER: &str = "x-agw-plus-request-id";
