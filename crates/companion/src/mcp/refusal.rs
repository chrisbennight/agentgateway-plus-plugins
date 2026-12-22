//! What a caller is told when the hook refuses a request.
//!
//! The caller is usually a model, which cannot read the audit log. Every refusal therefore starts
//! with a code a program can compare, says in a sentence or two what to do next, and ends with the
//! id of the request's audit records, for an administrator to look up:
//!
//! ```text
//! invalid_argument: Argument "path" must be a string. Correct it and call the tool again.
//! Request ID: 0123456789abcdef0123456789abcdef
//! ```
//!
//! (On one line.) It never holds an argument's value, the text of a policy, or anything about
//! another caller.

use serde_json::json;

use super::reviews::Withheld;
use super::wire::{AuthorizationError, ERROR_PERMISSION_DENIED, ERROR_UNKNOWN, Outcome};
use crate::check::pipeline::WrongArgument;

/// Why a request is refused, as far as the caller may know.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cause {
    /// An argument that a policy about the tool reads is missing or of another type.
    InvalidArgument(WrongArgument),
    /// The policy refuses this call of a tool the caller can see.
    NotPermitted,
    /// The tool waits for review, which callers learn whom the policy would let use it.
    AwaitingReview,
    /// Review rejected the tool; again only for callers whom the policy would let use it.
    RejectedInReview,
    /// The caller can use no such tool: it does not exist, or the policy hides it. Which of the
    /// two is not said, so this cause holds nothing that could differ between them.
    UnknownTool,
    /// The user or the team is blocked.
    CallerBlocked,
    /// There is no token or key that counts for MCP.
    CredentialNotValid,
    /// A check could not be made, so nothing was decided.
    TemporarilyUnavailable,
    /// The tool list has more tools than the settings allow, which only an administrator can change.
    ListTooLarge,
    /// The request itself is malformed; the text says how.
    InvalidRequest(&'static str),
    /// A method that no policy can permit.
    NotSupported,
}

impl From<Withheld> for Cause {
    fn from(withheld: Withheld) -> Self {
        match withheld {
            Withheld::NotRecorded => Self::UnknownTool,
            Withheld::AwaitingReview => Self::AwaitingReview,
            Withheld::Rejected => Self::RejectedInReview,
        }
    }
}

impl Cause {
    /// The code at the start of the text. Programs depend on it, so an existing one never changes.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidArgument(_) => "invalid_argument",
            Self::NotPermitted => "not_permitted",
            Self::AwaitingReview => "awaiting_review",
            Self::RejectedInReview => "rejected_in_review",
            Self::UnknownTool => "unknown_tool",
            Self::CallerBlocked => "caller_blocked",
            Self::CredentialNotValid => "credential_not_valid",
            Self::TemporarilyUnavailable => "temporarily_unavailable",
            Self::ListTooLarge => "list_too_large",
            Self::InvalidRequest(_) => "invalid_request",
            Self::NotSupported => "not_supported",
        }
    }

    /// The HTTP-like status that the audit log records.
    pub fn status(&self) -> i16 {
        match self {
            Self::CredentialNotValid => 401,
            Self::TemporarilyUnavailable | Self::ListTooLarge => 503,
            _ => 403,
        }
    }

    fn sentences(&self) -> String {
        let text = match self {
            Self::InvalidArgument(WrongArgument { name, expected }) => {
                return match expected {
                    Some(expected) => format!(
                        "Argument {name:?} must be {expected}. Correct it and call the tool again."
                    ),
                    None => {
                        format!("Argument {name:?} is missing. Add it and call the tool again.")
                    }
                };
            }
            Self::NotPermitted => {
                "Policy does not permit this call. Do not repeat it unchanged. If you need it, ask \
                 an administrator."
            }
            Self::AwaitingReview => {
                "This tool is not approved yet. An administrator has to approve it before you can \
                 use it. Do not retry until then."
            }
            Self::RejectedInReview => {
                "An administrator rejected this tool. Do not retry; use another tool or ask an \
                 administrator."
            }
            Self::UnknownTool => {
                "You have no tool with this name. List the tools again and use a name from that \
                 list."
            }
            Self::CallerBlocked => {
                "An administrator has blocked your user or team. Do not retry; ask an \
                 administrator."
            }
            Self::CredentialNotValid => {
                "Your access token or API key is not valid for MCP. Sign in again; if that does \
                 not help, ask an administrator."
            }
            Self::TemporarilyUnavailable => {
                "The gateway could not check this request. Wait a few seconds and try again; if it \
                 keeps failing, ask an administrator."
            }
            Self::ListTooLarge => {
                "The tool list is over a limit of the gateway. Do not retry; ask an administrator."
            }
            Self::InvalidRequest(how) => how,
            Self::NotSupported => "This gateway serves tools only. Do not retry.",
        };
        text.to_owned()
    }

    /// The whole text the caller gets.
    pub fn text(&self, request_id: Option<&str>) -> String {
        let id = request_id.map(|id| format!(" Request ID: {id}"));
        format!(
            "{}: {}{}",
            self.code(),
            self.sentences(),
            id.unwrap_or_default()
        )
    }

    /// The refusal of a request for `method`, in the form that reaches the model.
    ///
    /// agentgateway makes a tool result marked `isError` of a refused `tools/call`, which client
    /// libraries hand to the model, except when the code is [`ERROR_UNKNOWN`]: that becomes a
    /// protocol error, which many raise in the program instead. So a call never uses it. Every
    /// other method can only get a protocol error; there the code and the request id are in the
    /// error's `data` too.
    pub fn refusal(&self, method: &str, request_id: Option<&str>) -> Outcome {
        let is_call = method == "tools/call";
        let temporary = *self == Self::TemporarilyUnavailable;
        let data = (!is_call).then(|| {
            json!({"code": self.code(), "requestId": request_id})
                .to_string()
                .into_bytes()
        });
        Outcome::Error(AuthorizationError {
            code: if temporary && !is_call {
                ERROR_UNKNOWN
            } else {
                ERROR_PERMISSION_DENIED
            },
            reason: self.text(request_id),
            mcp_error: data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrong(expected: Option<&str>) -> Cause {
        Cause::InvalidArgument(WrongArgument {
            name: "filter.kind".to_owned(),
            expected: expected.map(str::to_owned),
        })
    }

    #[test]
    fn every_cause_has_its_own_code_a_next_step_and_the_request_id() {
        let causes = [
            (
                wrong(Some("a string")),
                "invalid_argument",
                "call the tool again",
            ),
            (Cause::NotPermitted, "not_permitted", "Do not repeat it"),
            (
                Cause::AwaitingReview,
                "awaiting_review",
                "administrator has to approve",
            ),
            (
                Cause::RejectedInReview,
                "rejected_in_review",
                "use another tool",
            ),
            (Cause::UnknownTool, "unknown_tool", "List the tools again"),
            (Cause::CallerBlocked, "caller_blocked", "Do not retry"),
            (
                Cause::CredentialNotValid,
                "credential_not_valid",
                "Sign in again",
            ),
            (
                Cause::TemporarilyUnavailable,
                "temporarily_unavailable",
                "try again",
            ),
            (Cause::ListTooLarge, "list_too_large", "ask an admin"),
            (
                Cause::InvalidRequest("Name one tool."),
                "invalid_request",
                "Name one tool.",
            ),
            (Cause::NotSupported, "not_supported", "Do not retry"),
        ];
        for (cause, code, next_step) in causes {
            let text = cause.text(Some("4f"));
            assert!(text.starts_with(&format!("{code}: ")), "{text}");
            assert!(text.contains(next_step), "{text}");
            assert!(text.ends_with(". Request ID: 4f"), "{text}");
            assert!(cause.text(None).ends_with('.'));
        }
    }

    #[test]
    fn a_wrong_argument_is_named_with_the_type_it_must_have() {
        assert_eq!(
            wrong(Some("a string")).text(None),
            "invalid_argument: Argument \"filter.kind\" must be a string. Correct it and call the \
             tool again."
        );
        assert_eq!(
            wrong(None).text(None),
            "invalid_argument: Argument \"filter.kind\" is missing. Add it and call the tool again."
        );
    }

    /// Clients and other tests go by the table in the README, so it and the code must agree.
    #[test]
    fn the_readme_has_every_code_with_its_text() {
        let readme = include_str!("../../README.md");
        let argument = |expected: Option<&str>| {
            Cause::InvalidArgument(WrongArgument {
                name: "id".to_owned(),
                expected: expected.map(str::to_owned),
            })
        };
        for cause in [
            argument(Some("a string")),
            argument(None),
            Cause::NotPermitted,
            Cause::AwaitingReview,
            Cause::RejectedInReview,
            Cause::UnknownTool,
            Cause::CallerBlocked,
            Cause::CredentialNotValid,
            Cause::TemporarilyUnavailable,
            Cause::ListTooLarge,
            Cause::InvalidRequest("Says what is wrong with the request."),
            Cause::NotSupported,
        ] {
            let row = format!("| `{}` | {} |", cause.code(), cause.sentences());
            assert!(readme.contains(&row), "{row}");
        }
    }

    #[test]
    fn a_refused_call_is_always_a_tool_result_and_other_methods_get_the_code_as_data() {
        let error = |cause: &Cause, method| match cause.refusal(method, Some("4f")) {
            Outcome::Error(error) => error,
            other => panic!("not a refusal: {other:?}"),
        };
        for cause in [Cause::NotPermitted, Cause::TemporarilyUnavailable] {
            let refused = error(&cause, "tools/call");
            assert_eq!(
                (refused.code, refused.mcp_error),
                (ERROR_PERMISSION_DENIED, None)
            );
            assert_eq!(refused.reason, cause.text(Some("4f")));
        }
        let listing = error(&Cause::TemporarilyUnavailable, "tools/list");
        assert_eq!(listing.code, ERROR_UNKNOWN);
        assert_eq!(
            listing.mcp_error,
            Some(br#"{"code":"temporarily_unavailable","requestId":"4f"}"#.to_vec())
        );
        assert_eq!(
            error(&Cause::NotSupported, "prompts/get").code,
            ERROR_PERMISSION_DENIED
        );
    }
}
