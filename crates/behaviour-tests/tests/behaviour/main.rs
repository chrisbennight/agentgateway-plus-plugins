//! Behaviour tests: each test starts the pinned agentgateway image with its own configuration and
//! its own fake servers, and checks one behaviour the design relies on.
//!
//! These tests need Docker. See the crate README for how to run them.

mod api_key_metadata;
mod backend_checks;
mod budget_refusals;
mod check_relay;
mod config_reload;
mod cost_reports;
mod defaults;
mod egress;
mod embeddings;
mod examples;
mod ext_authz_failure;
mod kserve;
mod mcp_client;
mod mcp_conformance;
mod mcp_guardrails;
mod mcp_servers;
mod mcp_sign_in;
mod model_groups;
mod report_support;
mod request_types;
mod routing;
mod support;
mod token_checks;
mod token_exchange;
mod usage_kinds;
