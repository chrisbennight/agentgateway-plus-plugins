//! The Cedar policy service: answers AuthZEN access requests by evaluating Cedar policies.
//!
//! The companion service asks this service whether a user may use a model, before every model
//! call and before each server attempt. See the crate README for the entity model and the
//! AuthZEN mapping.

pub mod arguments;
pub mod authzen;
mod clash;
pub mod http;
pub mod mapping;
pub mod policy;
