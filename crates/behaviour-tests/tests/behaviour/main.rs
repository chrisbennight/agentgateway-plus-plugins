//! Behaviour tests: each test starts the pinned agentgateway image with its own configuration and
//! its own fake servers, and checks one behaviour the design relies on.
//!
//! These tests need Docker. See the crate README for how to run them.

mod api_key_metadata;
mod budget_refusals;
mod config_reload;
mod cost_reports;
mod ext_authz_failure;
mod report_support;
mod routing;
mod support;
mod token_checks;
