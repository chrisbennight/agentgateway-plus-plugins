//! Tests of the companion service against a real Postgres, and against the pinned agentgateway
//! image. They run the companion service inside the test process and need Docker, like the
//! behaviour tests. See the crate README for how to run them.

mod admin;
mod agents;
mod audit;
mod budgets;
mod callers;
mod charging;
mod environment;
mod first_slice;
mod foundations;
mod gateway;
mod key_admin;
mod keys;
mod ledger;
mod mcp;
// The MCP client of the behaviour tests, shared rather than copied.
#[allow(dead_code)]
#[path = "../behaviour/mcp_client.rs"]
mod mcp_client;
mod migrations;
mod model_keys;
mod model_list;
mod policy;
mod price_sources;
mod prices;
mod proposals;
mod reconciliation;
mod registry;
mod role_mappings;
mod spending;
mod support;
mod tool_reviews;
mod upgrade;
mod usage_charges;
