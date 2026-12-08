//! Behaviour tests: each test starts the pinned agentgateway image with its own configuration and
//! its own fake servers, and checks one behaviour the design relies on.
//!
//! These tests need Docker. See the crate README for how to run them.

mod config_reload;
mod examples;
mod ext_authz_failure;
mod routing;
mod support;
mod token_checks;
