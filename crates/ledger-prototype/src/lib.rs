//! PROTOTYPE FOR MEASUREMENT ONLY. This is not the companion service.
//!
//! A minimal spend ledger and audit log, built to measure whether the budget design holds under
//! load before the companion service is built: check every budget that applies in Postgres, write
//! an audit record before every answer, and charge the cost of each request afterwards from
//! agentgateway's cost reports. See `README.md` in this crate and `docs/ledger-prototype.md`.
//!
//! Meant to carry over to the companion service: [`period`], [`money`], the schema and queries in
//! [`store`], the group commit in [`audit`], and the record parser and retry rule in
//! [`charging`]. The rest ([`authz`], the alerting in [`charging`], [`health`], [`stats`],
//! [`server`], and the `ledger-bench` tool) is throwaway.

pub mod audit;
pub mod authz;
pub mod charging;
pub mod health;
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

/// True for text that can be a request id the route check handed out: 32 lowercase hexadecimal
/// digits. Anything else (including text Postgres cannot store, such as a NUL character) cannot
/// belong to a request this service checked, so it is refused before it reaches the database.
pub fn is_request_id(text: &str) -> bool {
    text.len() == 32
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ids_the_route_check_could_hand_out_are_request_ids() {
        assert!(is_request_id("0123456789abcdef0123456789abcdef"));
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
