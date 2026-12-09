//! Who is calling: the sign-in rule.
//!
//! agentgateway verifies tokens and API keys before the check, and passes on only verified ones.
//! A request reaches the check with no credential at all, or with one of these:
//!
//! - **A verified token.** It counts only if its type is one its issuer is configured to accept
//!   (by default `at+jwt` and `application/at+jwt`, access tokens per RFC 9068), and it must name
//!   its issuer and subject. The caller is the user `issuer#subject`, with the team and
//!   organization from the `team` and `org` claims when they are text.
//! - **A verified API key.** It counts only if its metadata names a non-empty team, because every
//!   charge needs a team; the key's `org` metadata is used when it is text.
//!
//! Anything else is refused with 401. Identity values must be at most [`MAX_IDENTITY_BYTES`] long
//! and contain no NUL character (which Postgres text cannot hold), so a value the audit log could
//! not store refuses only its own check rather than failing the audit batch it would join.
//!
//! Creating user and team records and blocking callers come later; [`SignInRule`] is where they
//! plug in.

use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::Error;
use crate::check::input::CheckInput;
use crate::check::pipeline::{Identified, IdentityStage, Refusal};
use crate::config::{DEFAULT_TOKEN_TYPES, SignIn};

/// The longest identity value accepted, in bytes. Real issuers, subjects, and team names are far
/// shorter; the limit keeps audit records small.
pub const MAX_IDENTITY_BYTES: usize = 512;

/// How the caller signed in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallerKind {
    Token,
    ApiKey,
}

impl CallerKind {
    /// The name stored in the audit log.
    pub fn name(self) -> &'static str {
        match self {
            Self::Token => "token",
            Self::ApiKey => "api_key",
        }
    }
}

/// A signed-in caller and whom their spending counts toward.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    pub kind: CallerKind,
    /// `issuer#subject` for a token; none for an API key.
    pub user: Option<String>,
    pub team: Option<String>,
    pub org: Option<String>,
}

/// The token types accepted from one issuer.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Accepted {
    token_types: Vec<String>,
    untyped: bool,
}

impl Accepted {
    fn accepts(&self, token_type: Option<&str>) -> bool {
        match token_type {
            Some(token_type) => self.token_types.iter().any(|known| known == token_type),
            None => self.untyped,
        }
    }
}

/// The sign-in rule described in the module documentation.
#[derive(Clone, Debug)]
pub struct SignInRule {
    issuers: HashMap<String, Accepted>,
    default: Accepted,
}

impl SignInRule {
    pub fn new(settings: &SignIn) -> Self {
        Self {
            issuers: settings
                .issuers
                .iter()
                .map(|issuer| {
                    (
                        issuer.issuer.clone(),
                        Accepted {
                            token_types: issuer.token_types.clone(),
                            untyped: issuer.accept_untyped,
                        },
                    )
                })
                .collect(),
            default: Accepted {
                token_types: DEFAULT_TOKEN_TYPES.map(str::to_owned).to_vec(),
                untyped: false,
            },
        }
    }

    /// Applies the rule to one check.
    pub fn identify_now(&self, check: &CheckInput) -> Identified {
        if let Some(token) = &check.token {
            // A verified token decides on its own, even if the request also carries a key.
            let issuer = text(&token.claims, "iss");
            let accepted = issuer
                .and_then(|issuer| self.issuers.get(issuer))
                .unwrap_or(&self.default);
            if !accepted.accepts(token.token_type.as_deref()) {
                return refused("the token's type is not accepted from its issuer");
            }
            let (Some(issuer), Some(subject)) = (issuer, text(&token.claims, "sub")) else {
                return refused("the token names no issuer or no subject");
            };
            let user = format!("{issuer}#{subject}");
            return match (
                storable(Some(&user)),
                storable(text(&token.claims, "team")),
                storable(text(&token.claims, "org")),
            ) {
                (Ok(user), Ok(team), Ok(org)) => Identified::Caller(Caller {
                    kind: CallerKind::Token,
                    user,
                    team,
                    org,
                }),
                _ => refused("an identity value in the token is too long or not storable text"),
            };
        }
        if let Some(key) = &check.api_key {
            let Some(team) = text(key, "team") else {
                return refused("the API key names no team");
            };
            return match (storable(Some(team)), storable(text(key, "org"))) {
                (Ok(team), Ok(org)) => Identified::Caller(Caller {
                    kind: CallerKind::ApiKey,
                    user: None,
                    team,
                    org,
                }),
                _ => refused("an identity value of the API key is too long or not storable text"),
            };
        }
        refused("no verified access token or API key")
    }
}

impl IdentityStage for SignInRule {
    async fn identify(&self, check: &CheckInput) -> Result<Identified, Error> {
        Ok(self.identify_now(check))
    }
}

fn refused(reason: &str) -> Identified {
    Identified::Refused(Refusal::sign_in(reason))
}

/// A non-empty text value of `object`.
fn text<'a>(object: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    object
        .get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

/// The value, owned, if it can be stored: at most [`MAX_IDENTITY_BYTES`] and without NUL.
fn storable(value: Option<&str>) -> Result<Option<String>, ()> {
    match value {
        None => Ok(None),
        Some(value) if value.len() <= MAX_IDENTITY_BYTES && !value.contains('\0') => {
            Ok(Some(value.to_owned()))
        }
        Some(_) => Err(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::input::{Point, Token};
    use crate::config::Issuer;
    use serde_json::json;

    fn input(token: Option<(Value, Option<&str>)>, api_key: Option<Value>) -> CheckInput {
        let object = |value: Value| match value {
            Value::Object(map) => map,
            _ => panic!("an object"),
        };
        CheckInput {
            point: Point::Gateway,
            path: "/v1/chat/completions".to_owned(),
            request_id: None,
            model: None,
            token: token.map(|(claims, token_type)| Token {
                claims: object(claims),
                token_type: token_type.map(str::to_owned),
            }),
            api_key: api_key.map(object),
        }
    }

    fn rule() -> SignInRule {
        SignInRule::new(&SignIn {
            issuers: vec![Issuer {
                issuer: "https://legacy".to_owned(),
                token_types: vec!["JWT".to_owned()],
                accept_untyped: true,
            }],
        })
    }

    fn caller(identified: Identified) -> Caller {
        match identified {
            Identified::Caller(caller) => caller,
            Identified::Refused(refusal) => panic!("refused: {}", refusal.reason),
        }
    }

    fn assert_refused(identified: Identified) {
        match identified {
            Identified::Refused(refusal) => {
                assert_eq!(refusal.status, 401);
                assert!(
                    refusal
                        .headers
                        .contains(&("www-authenticate".to_owned(), "Bearer".to_owned()))
                );
            }
            Identified::Caller(caller) => panic!("allowed {caller:?}"),
        }
    }

    fn alice() -> Value {
        json!({"iss": "https://issuer", "sub": "alice", "team": "blue", "org": "acme"})
    }

    #[test]
    fn an_access_token_of_either_default_type_signs_in() {
        for token_type in ["at+jwt", "application/at+jwt"] {
            let found =
                caller(rule().identify_now(&input(Some((alice(), Some(token_type))), None)));
            assert_eq!(
                found,
                Caller {
                    kind: CallerKind::Token,
                    user: Some("https://issuer#alice".to_owned()),
                    team: Some("blue".to_owned()),
                    org: Some("acme".to_owned()),
                }
            );
        }
    }

    #[test]
    fn other_token_types_are_refused_unless_the_issuer_accepts_them() {
        for token_type in [Some("JWT"), None] {
            assert_refused(rule().identify_now(&input(Some((alice(), token_type)), None)));
            let legacy = json!({"iss": "https://legacy", "sub": "bob"});
            let found = caller(rule().identify_now(&input(Some((legacy, token_type)), None)));
            assert_eq!(found.user.as_deref(), Some("https://legacy#bob"));
            assert_eq!(found.team, None);
        }
        // The legacy issuer does not accept the default types.
        let legacy = json!({"iss": "https://legacy", "sub": "bob"});
        assert_refused(rule().identify_now(&input(Some((legacy, Some("at+jwt"))), None)));
    }

    #[test]
    fn a_token_decides_even_when_a_key_is_present() {
        let key = json!({"team": "blue"});
        assert_refused(rule().identify_now(&input(Some((alice(), Some("JWT"))), Some(key))));
    }

    #[test]
    fn a_token_without_issuer_or_subject_or_with_unstorable_values_is_refused() {
        assert_refused(rule().identify_now(&input(
            Some((json!({"iss": "https://issuer"}), Some("at+jwt"))),
            None,
        )));
        assert_refused(rule().identify_now(&input(
            Some((
                json!({"iss": "https://issuer", "sub": "ali\u{0}ce"}),
                Some("at+jwt"),
            )),
            None,
        )));
        let long = "x".repeat(MAX_IDENTITY_BYTES + 1);
        assert_refused(rule().identify_now(&input(
            Some((
                json!({"iss": "https://issuer", "sub": "alice", "team": long}),
                Some("at+jwt"),
            )),
            None,
        )));
        // A team claim that is not text is left out rather than refused.
        let found = caller(rule().identify_now(&input(
            Some((
                json!({"iss": "https://issuer", "sub": "alice", "team": ["a"]}),
                Some("at+jwt"),
            )),
            None,
        )));
        assert_eq!(found.team, None);
    }

    #[test]
    fn an_api_key_needs_a_non_empty_team() {
        let found = caller(rule().identify_now(&input(
            None,
            Some(json!({"team": "blue", "key": "<redacted>"})),
        )));
        assert_eq!(
            found,
            Caller {
                kind: CallerKind::ApiKey,
                user: None,
                team: Some("blue".to_owned()),
                org: None,
            }
        );
        assert_refused(rule().identify_now(&input(None, Some(json!({"name": "no team"})))));
        assert_refused(rule().identify_now(&input(None, Some(json!({"team": ""})))));
        assert_refused(rule().identify_now(&input(None, Some(json!({"team": "a\u{0}b"})))));
    }

    #[test]
    fn no_credential_is_refused() {
        assert_refused(rule().identify_now(&input(None, None)));
    }
}
