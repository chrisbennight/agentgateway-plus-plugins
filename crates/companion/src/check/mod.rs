//! The checks agentgateway makes before each request and each server attempt, over Envoy's
//! external authorization protocol (`ext_authz`).
//!
//! - [`input`]: what a check request says.
//! - [`pipeline`]: the steps every check runs, and the interfaces of its stages.
//! - [`identity`], [`routing`], [`policy`]: the identity stage, model routing, and the policy
//!   stage. The budget stage is [`crate::ledger::LedgerBudgets`] and the audit stage is
//!   [`crate::audit::AuditLog`].
//! - [`service`]: the gRPC service.

pub mod identity;
pub mod input;
pub mod pipeline;
pub mod policy;
pub mod routing;
pub mod service;
