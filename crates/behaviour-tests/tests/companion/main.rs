//! Tests of the companion service against a real Postgres, and against the pinned agentgateway
//! image. They run the companion service inside the test process and need Docker, like the
//! behaviour tests. See the crate README for how to run them.

mod admin;
mod audit;
mod budgets;
mod callers;
mod charging;
mod first_slice;
mod gateway;
mod ledger;
mod migrations;
mod model_list;
mod prices;
mod support;
