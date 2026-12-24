//! The companion service: what agentgateway calls before each request and each server attempt.
//!
//! See `README.md` in this crate and `docs/design.md` in the repository.
//!
//! - [`admin`]: the admin interface, an HTTP JSON API and web page on a port of its own.
//! - [`check`]: the checks agentgateway calls, and the pipeline they run.
//! - [`audit`]: the audit log, written with group commit.
//! - [`budgets`]: the budget settings: time zone, default budgets, and initial budgets.
//! - [`callers`]: user, team, and organization records, created when first seen, and blocking.
//! - [`charging`]: the usage report receiver, which charges finished requests.
//! - [`groups`]: the model groups, held in Postgres and changed while the service runs.
//! - [`health`]: what each instance knows about its own health, written for the system health
//!   view.
//! - [`ledger`]: budgets and charges in Postgres.
//! - [`mcp`]: the MCP hook, through which Cedar decides every MCP request.
//! - [`config`]: settings from environment variables and an optional TOML file.
//! - [`db`] and [`migrations`]: the Postgres pool and the schema, migrated at startup.
//! - [`keys`]: API keys as identities: their format, and finding the key a secret belongs to.
//! - [`http`]: health, readiness, metrics, the model list, KServe's server-level paths, and the
//!   routes later work fills in.
//! - [`models`]: the model list, filtered by policy.
//! - [`prices`] and [`pricing`]: the price catalog, and pricing a request from its usage counts.
//! - [`reconcile`]: comparing the recorded usage counts with agentgateway's request and token
//!   counters.
//! - [`sources`]: trusted upstream price lists, read on a schedule and applied to their own
//!   provider's routes.
//! - [`rollups`]: spending totals per hour, day, week and month, and how long spending data is
//!   kept.
//! - [`revisions`]: how a change at one instance reaches what every instance holds in memory.
//! - [`metrics`]: Prometheus metrics.
//! - [`money`] and [`period`]: nano-dollar amounts and budget periods.
//! - [`server`]: starts everything.

pub mod admin;
pub mod audit;
pub mod budgets;
pub mod callers;
pub mod charging;
pub mod check;
pub mod config;
pub mod db;
mod environment;
pub mod groups;
pub mod health;
pub mod http;
pub mod keys;
pub mod ledger;
pub mod mcp;
pub mod metrics;
pub mod migrations;
pub mod models;
pub mod money;
pub mod period;
pub mod prices;
pub mod pricing;
pub mod realtime;
pub mod reconcile;
pub mod revisions;
pub mod rollups;
pub mod server;
pub mod sources;

/// Errors are reported in logs and turned into refusals, so a boxed error with a clear message is
/// enough.
pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// The header the gateway check sets to a new request id, replacing any value the caller sent. It
/// links the server checks of every attempt and the request's cost report to the gateway check.
pub const REQUEST_ID_HEADER: &str = "x-agw-plus-request-id";

/// The header the gateway check sets to the requested model's server group, replacing any value
/// the caller sent. Each group's route matches it.
pub const MODEL_GROUP_HEADER: &str = "x-agw-plus-model-group";

/// The header the gateway check sets to the model it routed on, replacing any value the caller
/// sent. Each server check compares it with the model agentgateway parsed from the request, so a
/// request cannot reach a server under a model other than the one the gateway check decided on.
pub const ROUTED_MODEL_HEADER: &str = "x-agw-plus-model";

/// True for text that can be a request id the gateway check handed out: 32 lowercase hexadecimal
/// digits. Anything else (including text Postgres cannot store, such as a NUL character) cannot
/// belong to a request this service checked.
pub fn is_request_id(text: &str) -> bool {
    text.len() == 32
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Ordinary request IDs and live voice response IDs are both valid in charge cursors.
/// The gateway check accepts only ordinary IDs.
pub(crate) fn is_charge_id(text: &str) -> bool {
    match text.split_once(':') {
        None => is_request_id(text),
        Some((session, digest)) => {
            is_request_id(session)
                && digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ids_the_gateway_check_could_hand_out_are_request_ids() {
        assert!(is_request_id("0123456789abcdef0123456789abcdef"));
        assert!(is_request_id(
            &check::pipeline::new_request_id().expect("id")
        ));
        for text in [
            "",
            "0123456789abcdef",
            "0123456789ABCDEF0123456789abcdef",
            "0123456789abcdef0123456789abcde\0",
            "0123456789abcdef0123456789abcdef0",
        ] {
            assert!(!is_request_id(text), "{text:?}");
        }
    }
}
