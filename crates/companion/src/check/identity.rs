//! Who is calling: the sign-in rule.
//!
//! agentgateway verifies tokens and API keys before the check, and passes on only verified ones.
//! A request reaches the check with no credential at all, with both a token and a key, or with
//! exactly one of these:
//!
//! - **A verified token.** It counts only if its type is one its issuer is configured to accept
//!   (by default `at+jwt` and `application/at+jwt`, access tokens per RFC 9068), and it must name
//!   its issuer, an http or https URL, and its user. The caller is the user `issuer#<user claim>`, with the team,
//!   organization, and roles from their claims when present. A team or organization claim that
//!   holds several values counts as its first. The claim names are settings
//!   (`sign_in.claims`); by default `sub`, `team`, `organization`, and `roles`.
//! - **A verified API key.** It counts only if its metadata names a non-empty team (under the
//!   team claim's name), because every charge needs a team; its organization and roles are read
//!   under the same names as for tokens.
//!
//! MCP requests follow the same rule with three differences (see [`SignInRule::identify_mcp`]): an
//! issuer's tokens may have to hold more claims (`mcp_required_claims`); a key counts only when the
//! settings turn keys on for MCP (`sign_in.mcp_api_keys`), and is then used even beside a token;
//! and a key whose metadata has a `name` is a caller of its own ([`named_key_id`]), so policies,
//! blocking, and the audit log can name that one key.
//!
//! Anything else is refused with 401, including a model request with both a token and a key: a caller
//! signs in one way per request, so whose identity and budget count is never ambiguous. Identity values must be at most [`MAX_IDENTITY_BYTES`] long
//! and contain no NUL character (which Postgres text cannot hold), so a value the audit log could
//! not store refuses only its own check rather than failing the audit batch it would join.
//!
//! [`crate::callers::CallerRecords`] wraps this rule to create the caller's user, team, and
//! organization records when first seen and to refuse blocked callers.
//!
//! [`AdminAccess`] decides which role in the admin interface a verified token grants: only a
//! claim value listed in the role mappings (see [`crate::admin::roles`]) for the token's issuer
//! grants one, so by default no token does, and an API key never does.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{Map, Value};

use crate::Error;
use crate::check::input::{CheckInput, Token};
use crate::check::pipeline::{Identified, IdentityStage, Refusal};
use crate::config::{AdminClaim, AdminRole, Claims, DEFAULT_TOKEN_TYPES, SignIn};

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
    /// `issuer#subject` for a token. For an API key, its own id on an MCP request made with a
    /// named key (see [`named_key_id`]), and none otherwise.
    pub user: Option<String>,
    pub team: Option<String>,
    pub org: Option<String>,
    /// The role names the token or key carries, for policies.
    pub roles: Vec<String>,
}

/// The prefix of the policy subject shared by the API keys of a team; the team follows. No token
/// user's id starts with it, because an issuer is a URL.
pub const API_KEY_SUBJECT_PREFIX: &str = "apikey:";

/// The prefix of the id of one named API key (see [`named_key_id`]).
pub const NAMED_KEY_PREFIX: &str = "key:";

/// The API key metadata field that names the key itself.
const KEY_NAME: &str = "name";

/// The id of the API key called `name` of `team`: `key:<team>#<name>`. A `#` or `%` in the team is
/// written `%23` or `%25`, so the first `#` always ends the team and no two keys share an id. The
/// prefix differs from [`API_KEY_SUBJECT_PREFIX`], so no key shares an id with a whole team.
pub fn named_key_id(team: &str, name: &str) -> String {
    let team = team.replace('%', "%25").replace('#', "%23");
    format!("{NAMED_KEY_PREFIX}{team}#{name}")
}

/// The most roles read from one caller; more refuses the check.
pub const MAX_ROLES: usize = 64;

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

/// What one issuer's tokens need for MCP, besides an accepted type.
#[derive(Clone, Debug, PartialEq, Eq)]
struct McpIssuer {
    audiences: Vec<String>,
    required_claims: BTreeMap<String, String>,
}

/// The API receiving a token, independent of which tools or models the caller can use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Api {
    Model,
    Admin,
    Mcp,
}

/// The sign-in rule described in the module documentation.
#[derive(Clone, Debug)]
pub struct SignInRule {
    model_resource: Option<String>,
    admin_resource: Option<String>,
    mcp_resource: Option<String>,
    model_aliases: HashMap<String, Vec<String>>,
    admin_audiences: HashMap<String, Vec<String>>,
    mcp_issuers: HashMap<String, McpIssuer>,
    mcp_api_keys: bool,
    issuers: HashMap<String, Accepted>,
    default: Accepted,
    claims: Claims,
}

impl SignInRule {
    pub fn from_config(config: &crate::config::Config) -> Self {
        let mut rule = Self::new(&config.sign_in);
        if let Some(admin) = &config.admin {
            rule.admin_resource = Some(admin.resource.clone());
            for entry in &admin.issuers {
                rule.admin_audiences
                    .insert(entry.issuer.clone(), entry.audiences.clone());
            }
        }
        rule
    }

    pub fn new(settings: &SignIn) -> Self {
        Self {
            model_resource: settings.model_resource.clone(),
            admin_resource: None,
            mcp_resource: settings.mcp_resource.clone(),
            model_aliases: settings
                .issuers
                .iter()
                .map(|i| (i.issuer.clone(), i.audiences.clone()))
                .collect(),
            admin_audiences: HashMap::new(),
            mcp_issuers: settings
                .issuers
                .iter()
                .map(|issuer| {
                    (
                        issuer.issuer.clone(),
                        McpIssuer {
                            audiences: issuer.mcp_audiences.clone(),
                            required_claims: issuer.mcp_required_claims.clone(),
                        },
                    )
                })
                .collect(),
            mcp_api_keys: settings.mcp_api_keys,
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
            claims: settings.claims.clone(),
        }
    }

    /// Whether a verified token of `token_type` from `issuer` counts as an access token: the
    /// same rule the checks apply, with separate audience checks for each API.
    pub fn accepts_token_type(&self, issuer: &str, token_type: Option<&str>) -> bool {
        self.issuers
            .get(issuer)
            .unwrap_or(&self.default)
            .accepts(token_type)
    }

    /// The name of the claim that names the user within the issuer.
    pub fn user_claim(&self) -> &str {
        &self.claims.user
    }

    /// Whether a token with this audience is for `api`. It must name an audience configured for
    /// that API, and can also name other services.
    ///
    /// - The model and admin APIs refuse a token that names both of them, and the admin API also
    ///   refuses one that names the MCP URL.
    /// - MCP accepts any token that names an MCP audience, whatever else it names. Tokens with
    ///   several audiences are normal, and the caller's token is never forwarded to a server.
    pub(crate) fn valid_audience(&self, issuer: &str, aud: Option<&Value>, api: Api) -> bool {
        let Some(resource) = &self.model_resource else {
            return api == Api::Model;
        };
        let mut model_match = false;
        let mut admin_match = false;
        let mut mcp_url_match = false;
        let mut mcp_alias_match = false;
        let values = match aud {
            Some(value @ Value::String(_)) => std::slice::from_ref(value),
            Some(Value::Array(values)) => values.as_slice(),
            _ => return false,
        };
        for value in values {
            let Value::String(name) = value else {
                return false;
            };
            model_match |= name == resource
                || self
                    .model_aliases
                    .get(issuer)
                    .is_some_and(|ids| ids.contains(name));
            admin_match |= self.admin_resource.as_ref() == Some(name)
                || self
                    .admin_audiences
                    .get(issuer)
                    .is_some_and(|ids| ids.contains(name));
            mcp_url_match |= self.mcp_resource.as_ref() == Some(name);
            mcp_alias_match |= self
                .mcp_issuers
                .get(issuer)
                .is_some_and(|mcp| mcp.audiences.contains(name));
        }
        match api {
            Api::Model => model_match && !admin_match,
            Api::Admin => admin_match && !model_match && !mcp_url_match,
            Api::Mcp => mcp_url_match || mcp_alias_match,
        }
    }

    /// Applies the rule to one check.
    pub fn identify_now(&self, check: &CheckInput) -> Identified {
        if check.token.is_some() && check.api_key.is_some() {
            return refused("the request carries both an access token and an API key");
        }
        if let Some(token) = &check.token {
            return self.identify_token(token, Api::Model);
        }
        if let Some(key) = &check.api_key {
            return self.identify_key(key);
        }
        refused("no verified access token or API key")
    }
}

impl SignInRule {
    /// The caller of an MCP request, from what the gateway verified: a token for MCP, or an API
    /// key when the settings turn keys on for MCP. The gateway checks that the token names an MCP
    /// audience and that the key is one of those listed for MCP; this rule checks the audience
    /// again and whether keys may be used at all. A key beside a token is the one used: the
    /// example gateway configuration removes the token of a request that has a key.
    pub fn identify_mcp(
        &self,
        token: Option<&Token>,
        api_key: Option<&Map<String, Value>>,
    ) -> Identified {
        match (token, api_key) {
            (_, Some(_)) if !self.mcp_api_keys => {
                refused("API keys are not turned on for MCP (sign_in.mcp_api_keys)")
            }
            (_, Some(key)) => match self.identify_key(key) {
                Identified::Caller(caller) => name_key(caller, text(key, KEY_NAME)),
                other => other,
            },
            (Some(token), None) => self.identify_token(token, Api::Mcp),
            (None, None) => refused("no verified access token or API key"),
        }
    }

    fn identify_key(&self, key: &Map<String, Value>) -> Identified {
        let claims = &self.claims;
        let Some(team) = first_text(key, &claims.team) else {
            return refused("the API key names no team");
        };
        match (
            storable(Some(team)),
            storable(first_text(key, &claims.organization)),
            roles(key, &claims.roles),
        ) {
            (Ok(team), Ok(org), Ok(roles)) => Identified::Caller(Caller {
                kind: CallerKind::ApiKey,
                user: None,
                team,
                org,
                roles,
            }),
            _ => refused("an identity value of the API key is too long or not storable text"),
        }
    }

    fn identify_token(&self, token: &Token, api: Api) -> Identified {
        let issuer = text(&token.claims, "iss");
        let accepted = issuer
            .and_then(|issuer| self.issuers.get(issuer))
            .unwrap_or(&self.default);
        if !accepted.accepts(token.token_type.as_deref()) {
            return refused("the token's type is not accepted from its issuer");
        }
        let claims = &self.claims;
        let (Some(issuer), Some(subject)) = (issuer, text(&token.claims, &claims.user)) else {
            return refused("the token names no issuer or no user");
        };
        // Issuers are URLs, also those not named in the settings. Refusing any other issuer
        // keeps a token user's policy subject (`issuer#subject`) from ever taking the form
        // reserved for API-key teams (`apikey:<team>`).
        if !is_http_url(issuer) {
            return refused(
                "the token's issuer is not an http or https URL with a host and no query or fragment",
            );
        }
        if !self.valid_audience(issuer, token.claims.get("aud"), api) {
            return refused(if api == Api::Mcp {
                "the token audience is not valid for the MCP gateway"
            } else {
                "the token audience is not valid for the model API"
            });
        }
        if api == Api::Mcp
            && let Some(mcp) = self.mcp_issuers.get(issuer)
            && let Some((name, _)) = mcp
                .required_claims
                .iter()
                .find(|(name, value)| !holds(&token.claims, name, value))
        {
            return refused(&format!(
                "the token's {name} claim does not hold the value its issuer's tokens need for MCP"
            ));
        }
        match self.verified_caller(&format!("{issuer}#{subject}"), &token.claims) {
            Some(caller) => Identified::Caller(caller),
            None => refused("an identity value in the token is too long or not storable text"),
        }
    }

    /// Project an already verified identity onto the same owners and roles the model API uses.
    pub(crate) fn verified_caller(&self, id: &str, values: &Map<String, Value>) -> Option<Caller> {
        let claims = &self.claims;
        match (
            storable(Some(id)),
            storable(first_text(values, &claims.team)),
            storable(first_text(values, &claims.organization)),
            roles(values, &claims.roles),
        ) {
            (Ok(user), Ok(team), Ok(org), Ok(roles)) => Some(Caller {
                kind: CallerKind::Token,
                user,
                team,
                org,
                roles,
            }),
            _ => None,
        }
    }
}

impl IdentityStage for SignInRule {
    async fn identify(&self, check: &CheckInput) -> Result<Identified, Error> {
        Ok(self.identify_now(check))
    }
}

/// Which roles in the admin interface a verified token grants, from the role mappings.
#[derive(Clone, Debug, Default)]
pub struct AdminAccess {
    allowed: Vec<AdminClaim>,
}

/// The roles a verified token holds, and the teams its team lead mappings name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Access {
    /// Every role granted, in the order of [`AdminRole::ALL`], without repeats.
    pub roles: Vec<AdminRole>,
    /// The teams whose data the team lead role reads: those its mappings name, and the values of
    /// the claims they name. Empty without the team lead role.
    pub teams: BTreeSet<String>,
}

impl AdminAccess {
    pub fn new(settings: &SignIn) -> Self {
        Self::from_entries(settings.admin_claims.clone())
    }

    /// Access granted by these role mappings.
    pub fn from_entries(allowed: Vec<AdminClaim>) -> Self {
        Self { allowed }
    }

    /// Every role listed claim values grant to a token with these verified `claims`: an entry's
    /// issuer must equal the token's `iss`, and its claim must hold the entry's value as its text
    /// or as one entry of its list. A token any matching entry marks as an agent's is an agent
    /// and nothing else, so a mapping meant for people never widens an agent's reach. `None` when
    /// no entry matches.
    pub fn access_of(&self, claims: &Map<String, Value>) -> Option<Access> {
        let issuer = text(claims, "iss")?;
        let matched: Vec<&AdminClaim> = self
            .allowed
            .iter()
            .filter(|entry| entry.issuer == issuer)
            .filter(|entry| values(claims, &entry.claim).any(|value| value == entry.value))
            .collect();
        if matched.is_empty() {
            return None;
        }
        if matched.iter().any(|entry| entry.role == AdminRole::Agent) {
            return Some(Access {
                roles: vec![AdminRole::Agent],
                teams: BTreeSet::new(),
            });
        }
        let mut teams = BTreeSet::new();
        for entry in matched
            .iter()
            .filter(|entry| entry.role == AdminRole::TeamLead)
        {
            let named = entry.teams.iter().flatten().map(String::as_str);
            let claimed = entry
                .team_claim
                .iter()
                .flat_map(|claim| values(claims, claim))
                .filter(|team| team.len() <= MAX_IDENTITY_BYTES && !team.contains('\0'));
            for team in named.chain(claimed) {
                teams.insert(team.to_owned());
            }
        }
        let roles = AdminRole::ALL
            .into_iter()
            .filter(|role| matched.iter().any(|entry| entry.role == *role))
            .collect();
        Some(Access { roles, teams })
    }
}

/// The text values of claim `name`: its text, or each text entry of its list; nothing for any
/// other kind of value, and no empty text.
fn values<'a>(claims: &'a Map<String, Value>, name: &str) -> impl Iterator<Item = &'a str> {
    let listed: &[Value] = match claims.get(name) {
        Some(Value::Array(items)) => items,
        Some(value @ Value::String(_)) => std::slice::from_ref(value),
        _ => &[],
    };
    listed
        .iter()
        .filter_map(Value::as_str)
        .filter(|value| !value.is_empty())
}

/// Gives the key called `name`, if it has a name, its own id. A key without one stays its team's.
fn name_key(caller: Caller, name: Option<&str>) -> Identified {
    let id = match (name, &caller.team) {
        (Some(name), Some(team)) => named_key_id(team, name),
        _ => return Identified::Caller(caller),
    };
    match storable(Some(&id)) {
        Ok(user) => Identified::Caller(Caller { user, ..caller }),
        Err(()) => refused("an identity value of the API key is too long or not storable text"),
    }
}

/// Whether claim `name` holds `value`: as its text, as one entry of its list, or as one word of
/// `scope` or `scp`, which hold several scopes separated by spaces.
fn holds(claims: &Map<String, Value>, name: &str, value: &str) -> bool {
    let words = matches!(name, "scope" | "scp");
    values(claims, name)
        .any(|held| held == value || (words && held.split(' ').any(|word| word == value)))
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

/// A team or organization claim: its text, or, when it holds several values, the first of
/// them. An empty value, an empty list, or a first entry that is not text counts as none.
fn first_text<'a>(object: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    let value = match object.get(name)? {
        Value::Array(items) => items.first()?,
        value => value,
    };
    value.as_str().filter(|value| !value.is_empty())
}

/// The text entries of the list `name` of `object` (anything else in it is ignored), if each can
/// be stored and there are at most [`MAX_ROLES`].
fn roles(object: &Map<String, Value>, name: &str) -> Result<Vec<String>, ()> {
    let Some(Value::Array(items)) = object.get(name) else {
        return Ok(Vec::new());
    };
    let names: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
    if names.len() > MAX_ROLES {
        return Err(());
    }
    names
        .into_iter()
        .map(|role| storable(Some(role)).map(Option::unwrap_or_default))
        .collect()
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

/// Whether `text` is an http or https URL with a host: the scheme, then a non-empty host (after
/// any user information and before any port or path), and no query or fragment. OpenID issuers
/// never have a query or fragment, and refusing `#` keeps a policy subject (`issuer#subject`)
/// readable one way only: everything before its first `#` is the issuer.
pub fn is_http_url(text: &str) -> bool {
    let rest = text
        .strip_prefix("https://")
        .or_else(|| text.strip_prefix("http://"));
    rest.is_some_and(|rest| {
        if rest.contains(['?', '#']) {
            return false;
        }
        let authority = rest.split('/').next().unwrap_or_default();
        let host = authority.rsplit('@').next().unwrap_or_default();
        let host = match host.strip_prefix('[') {
            // An IPv6 address in brackets, such as `[::1]:8080`.
            Some(bracketed) => bracketed.split(']').next().unwrap_or_default(),
            None => host.split(':').next().unwrap_or_default(),
        };
        !host.is_empty()
    })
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
            body_too_large: false,
            image: None,
            input_characters: None,
            service_tier: None,
            routed_model: None,
            routed_group: None,
            token: token.map(|(claims, token_type)| Token {
                claims: object(claims),
                token_type: token_type.map(str::to_owned),
            }),
            api_key: api_key.map(object),
            upgrade: false,
        }
    }

    fn rule() -> SignInRule {
        SignInRule::new(&SignIn {
            claims: Claims::default(),
            issuers: vec![Issuer {
                issuer: "https://legacy".to_owned(),
                token_types: vec!["JWT".to_owned()],
                accept_untyped: true,
                audiences: Vec::new(),
                mcp_audiences: Vec::new(),
                mcp_required_claims: BTreeMap::new(),
            }],
            admin_claims: Vec::new(),
            model_resource: None,
            mcp_resource: None,
            mcp_api_keys: false,
        })
    }

    fn caller(identified: Identified) -> Caller {
        match identified {
            Identified::Caller(caller) => caller,
            Identified::Refused(refusal) | Identified::Blocked { refusal, .. } => {
                panic!("refused: {}", refusal.reason)
            }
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
            other => panic!("not refused for sign-in: {other:?}"),
        }
    }

    fn alice() -> Value {
        json!({"iss": "https://issuer", "sub": "alice", "team": "blue", "organization": "acme",
               "roles": ["analyst", 7]})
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
                    roles: vec!["analyst".to_owned()],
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
    fn a_token_whose_issuer_is_not_an_http_url_is_refused() {
        for issuer in ["apikey:blue", "legacy", "ftp://issuer", "HTTPS-ish"] {
            let claims = json!({"iss": issuer, "sub": "alice", "team": "blue"});
            match rule().identify_now(&input(Some((claims, Some("at+jwt"))), None)) {
                Identified::Refused(refusal) => {
                    assert_eq!(refusal.status, 401, "{issuer}");
                    assert!(refusal.reason.contains("issuer"), "{issuer}");
                }
                other => panic!("{issuer} was not refused for sign-in: {other:?}"),
            }
        }
        let plain_http = json!({"iss": "http://keycloak:8080/realms/agw-plus", "sub": "alice"});
        caller(rule().identify_now(&input(Some((plain_http, Some("at+jwt"))), None)));
    }

    #[test]
    fn a_token_and_a_key_together_are_refused() {
        // Each signs in on its own, but not both in one request.
        let key = json!({"team": "blue"});
        caller(rule().identify_now(&input(Some((alice(), Some("at+jwt"))), None)));
        caller(rule().identify_now(&input(None, Some(key.clone()))));
        assert_refused(rule().identify_now(&input(Some((alice(), Some("at+jwt"))), Some(key))));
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
                json!({"iss": "https://issuer", "sub": "alice", "team": 7}),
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
                roles: Vec::new(),
            }
        );
        assert_refused(rule().identify_now(&input(None, Some(json!({"name": "no team"})))));
        assert_refused(rule().identify_now(&input(None, Some(json!({"team": ""})))));
        assert_refused(rule().identify_now(&input(None, Some(json!({"team": "a\u{0}b"})))));
    }

    #[test]
    fn claim_names_come_from_the_settings() {
        let rule = SignInRule::new(&SignIn {
            issuers: Vec::new(),
            claims: Claims {
                user: "preferred_username".to_owned(),
                organization: "org".to_owned(),
                ..Claims::default()
            },
            admin_claims: Vec::new(),
            model_resource: None,
            mcp_resource: None,
            mcp_api_keys: false,
        });
        let claims = json!({"iss": "https://issuer", "sub": "x", "preferred_username": "alice",
                            "org": "acme", "organization": "ignored"});
        let found = caller(rule.identify_now(&input(Some((claims, Some("at+jwt"))), None)));
        assert_eq!(found.user.as_deref(), Some("https://issuer#alice"));
        assert_eq!(found.org.as_deref(), Some("acme"));
        let key =
            caller(rule.identify_now(&input(None, Some(json!({"team": "blue", "org": "acme"})))));
        assert_eq!(key.org.as_deref(), Some("acme"));
    }

    #[test]
    fn too_many_or_unstorable_roles_are_refused() {
        let many: Vec<String> = (0..=MAX_ROLES).map(|i| format!("r{i}")).collect();
        let claims = json!({"iss": "https://issuer", "sub": "alice", "roles": many});
        assert_refused(rule().identify_now(&input(Some((claims, Some("at+jwt"))), None)));
        let claims = json!({"iss": "https://issuer", "sub": "alice", "roles": ["a\u{0}b"]});
        assert_refused(rule().identify_now(&input(Some((claims, Some("at+jwt"))), None)));
    }

    #[test]
    fn a_team_or_organization_with_several_values_counts_as_its_first() {
        let team_of = |team: Value| {
            let claims = json!({"iss": "https://issuer", "sub": "alice", "team": team.clone(),
                                "organization": team});
            let found = caller(rule().identify_now(&input(Some((claims, Some("at+jwt"))), None)));
            assert_eq!(found.team, found.org);
            found.team
        };
        assert_eq!(
            team_of(json!("ml-platform")).as_deref(),
            Some("ml-platform")
        );
        assert_eq!(
            team_of(json!(["ml-platform", "other"])).as_deref(),
            Some("ml-platform")
        );
        for none in [
            json!([]),
            json!([7, "late"]),
            json!([""]),
            json!(7),
            json!({"a": "b"}),
            json!(true),
            json!(null),
        ] {
            assert_eq!(team_of(none.clone()), None, "{none}");
        }
        // The same rule for an API key's metadata.
        let key = caller(rule().identify_now(&input(None, Some(json!({"team": ["blue", "red"]})))));
        assert_eq!(key.team.as_deref(), Some("blue"));
        assert_refused(rule().identify_now(&input(None, Some(json!({"team": []})))));
    }

    fn admin_access() -> AdminAccess {
        let entry = |issuer: &str, claim: &str, value: &str, role| {
            AdminClaim::new(issuer, claim, value, role)
        };
        AdminAccess::new(&SignIn {
            admin_claims: vec![
                entry("https://issuer", "roles", "gateway-admin", AdminRole::Admin),
                entry("https://issuer", "groups", "auditors", AdminRole::Viewer),
                entry("https://other", "roles", "everything", AdminRole::Admin),
                entry("https://issuer", "roles", "gateway-agent", AdminRole::Agent),
                AdminClaim {
                    teams: Some(vec!["blue".to_owned(), "green".to_owned()]),
                    ..entry("https://issuer", "roles", "leads", AdminRole::TeamLead)
                },
                AdminClaim {
                    team_claim: Some("team".to_owned()),
                    ..entry(
                        "https://issuer",
                        "roles",
                        "own-team-lead",
                        AdminRole::TeamLead,
                    )
                },
                entry(
                    "https://issuer",
                    "roles",
                    "finance",
                    AdminRole::FinanceViewer,
                ),
                entry("https://issuer", "roles", "dev", AdminRole::Developer),
            ],
            ..SignIn::default()
        })
    }

    fn access(claims: Value) -> Option<Access> {
        match claims {
            Value::Object(claims) => admin_access().access_of(&claims),
            _ => panic!("an object"),
        }
    }

    fn roles(claims: Value) -> Option<Vec<AdminRole>> {
        access(claims).map(|access| access.roles)
    }

    #[test]
    fn only_a_listed_claim_value_from_its_issuer_grants_an_admin_role() {
        assert_eq!(
            roles(json!({"iss": "https://issuer", "roles": ["analyst", "gateway-admin"]})),
            Some(vec![AdminRole::Admin])
        );
        assert_eq!(
            roles(json!({"iss": "https://issuer", "roles": "gateway-admin"})),
            Some(vec![AdminRole::Admin])
        );
        assert_eq!(
            roles(json!({"iss": "https://issuer", "groups": ["auditors"]})),
            Some(vec![AdminRole::Viewer])
        );
        // Both: every role granted.
        assert_eq!(
            roles(json!({"iss": "https://issuer", "groups": "auditors",
                         "roles": ["gateway-admin"]})),
            Some(vec![AdminRole::Admin, AdminRole::Viewer])
        );
        // A token marked as an agent's is an agent, even when a mapping for people matches too.
        assert_eq!(
            roles(json!({"iss": "https://issuer", "roles": ["gateway-agent"]})),
            Some(vec![AdminRole::Agent])
        );
        assert_eq!(
            roles(
                json!({"iss": "https://issuer", "roles": ["gateway-admin", "gateway-agent",
                                                            "leads"]})
            ),
            Some(vec![AdminRole::Agent])
        );
        for none in [
            // Another issuer's value, or the value under another claim.
            json!({"iss": "https://other", "roles": ["gateway-admin"]}),
            json!({"iss": "https://issuer", "groups": ["gateway-admin"]}),
            json!({"iss": "https://issuer", "roles": ["everything"]}),
            // No issuer, a near miss, or a value that is not text.
            json!({"roles": ["gateway-admin"]}),
            json!({"iss": "https://issuer", "roles": ["Gateway-Admin", "gateway-admin "]}),
            json!({"iss": "https://issuer", "roles": [{"gateway-admin": true}]}),
            json!({"iss": "https://issuer", "roles": {"gateway-admin": "gateway-admin"}}),
        ] {
            assert_eq!(roles(none.clone()), None, "{none}");
        }
        // With nothing listed, which is the default, no token has any role.
        let claims = json!({"iss": "https://issuer", "roles": ["gateway-admin"]});
        let Value::Object(claims) = claims else {
            panic!("an object")
        };
        assert_eq!(AdminAccess::default().access_of(&claims), None);
    }

    #[test]
    fn every_role_is_granted_and_team_leads_get_the_named_and_claimed_teams() {
        let teams = |names: &[&str]| -> BTreeSet<String> {
            names.iter().map(|name| (*name).to_owned()).collect()
        };
        assert_eq!(
            access(json!({"iss": "https://issuer", "roles": ["leads", "finance", "dev"]})),
            Some(Access {
                roles: vec![
                    AdminRole::FinanceViewer,
                    AdminRole::TeamLead,
                    AdminRole::Developer
                ],
                teams: teams(&["blue", "green"]),
            })
        );
        // Teams from the person's own claim, added to the named ones; values that are not text
        // are left out.
        assert_eq!(
            access(
                json!({"iss": "https://issuer", "roles": ["leads", "own-team-lead"],
                          "team": ["red", 7, "", "blue"]})
            ),
            Some(Access {
                roles: vec![AdminRole::TeamLead],
                teams: teams(&["blue", "green", "red"]),
            })
        );
        // A team lead whose claim holds no team reads no team.
        assert_eq!(
            access(json!({"iss": "https://issuer", "roles": "own-team-lead"})),
            Some(Access {
                roles: vec![AdminRole::TeamLead],
                teams: BTreeSet::new(),
            })
        );
        // Teams belong only to the team lead role.
        assert_eq!(
            access(json!({"iss": "https://issuer", "roles": ["dev"], "team": "red"})),
            Some(Access {
                roles: vec![AdminRole::Developer],
                teams: BTreeSet::new(),
            })
        );
    }

    #[test]
    fn no_credential_is_refused() {
        assert_refused(rule().identify_now(&input(None, None)));
    }

    /// A rule for MCP at `https://gateway/mcp`, whose issuer also lists `shared-id`.
    fn mcp_rule(keys: bool, required: &[(&str, &str)]) -> SignInRule {
        SignInRule::new(&SignIn {
            issuers: vec![Issuer {
                issuer: "https://issuer".to_owned(),
                token_types: vec!["JWT".to_owned()],
                accept_untyped: false,
                audiences: Vec::new(),
                mcp_audiences: vec!["shared-id".to_owned()],
                mcp_required_claims: required
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                    .collect(),
            }],
            model_resource: Some("https://models".to_owned()),
            mcp_resource: Some("https://gateway/mcp".to_owned()),
            mcp_api_keys: keys,
            ..SignIn::default()
        })
    }

    fn mcp(rule: &SignInRule, claims: Option<Value>, key: Option<Value>) -> Identified {
        let input = input(claims.map(|claims| (claims, Some("JWT"))), key);
        rule.identify_mcp(input.token.as_ref(), input.api_key.as_ref())
    }

    fn reason(identified: Identified) -> String {
        match identified {
            Identified::Refused(refusal) => refusal.reason,
            other => panic!("not refused: {other:?}"),
        }
    }

    fn shared(extra: Value) -> Value {
        let mut claims = json!({"iss": "https://issuer", "sub": "alice", "aud": "shared-id"});
        if let (Value::Object(claims), Value::Object(extra)) = (&mut claims, extra) {
            claims.extend(extra);
        }
        claims
    }

    #[test]
    fn a_key_signs_in_to_mcp_only_when_the_settings_turn_keys_on() {
        let key = || Some(json!({"team": "blue"}));
        let refused = reason(mcp(&mcp_rule(false, &[]), None, key()));
        assert!(refused.contains("sign_in.mcp_api_keys"), "{refused}");
        // A token beside the key does not hide that keys are off.
        assert_refused(mcp(&mcp_rule(false, &[]), Some(shared(json!({}))), key()));
        // Without a name the key is its team's, as for models.
        assert_eq!(
            caller(mcp(&mcp_rule(true, &[]), None, key())),
            Caller {
                kind: CallerKind::ApiKey,
                user: None,
                team: Some("blue".to_owned()),
                org: None,
                roles: Vec::new(),
            }
        );
        assert_refused(mcp(&mcp_rule(true, &[]), None, Some(json!({"name": "ci"}))));
        assert_refused(mcp(&mcp_rule(true, &[]), None, None));
    }

    #[test]
    fn a_named_key_is_a_caller_of_its_own_and_is_used_before_a_token() {
        let rule = mcp_rule(true, &[]);
        let key = json!({"team": "blue", "name": "ci", "roles": ["analyst"]});
        for token in [None, Some(shared(json!({})))] {
            let found = caller(mcp(&rule, token, Some(key.clone())));
            assert_eq!(found.kind, CallerKind::ApiKey);
            assert_eq!(found.user.as_deref(), Some("key:blue#ci"));
            assert_eq!(found.team.as_deref(), Some("blue"));
            assert_eq!(found.roles, ["analyst"]);
        }
        // Model requests are unchanged: the key counts as its team.
        assert_eq!(
            caller(rule.identify_now(&input(None, Some(key)))).user,
            None
        );
        let long = "x".repeat(MAX_IDENTITY_BYTES);
        assert_refused(mcp(
            &rule,
            None,
            Some(json!({"team": "blue", "name": long})),
        ));
    }

    #[test]
    fn no_two_keys_share_an_id_whatever_their_teams_are_called() {
        let pairs = [
            ("a", "b#c"),
            ("a#b", "c"),
            ("a%23b", "c"),
            ("a%2523b", "c"),
            ("a", "b%23c"),
            ("a:b", "c"),
            ("a", "b:c"),
        ];
        let ids: BTreeSet<String> = pairs
            .iter()
            .map(|(team, name)| named_key_id(team, name))
            .collect();
        assert_eq!(ids.len(), pairs.len(), "{ids:?}");
        assert!(ids.iter().all(|id| !id.starts_with(API_KEY_SUBJECT_PREFIX)));
        assert!(!ids.iter().any(|id| is_http_url(id)));
    }

    #[test]
    fn an_issuer_can_ask_for_a_claim_that_its_id_tokens_lack() {
        // Without the setting, only the audience and the type count.
        caller(mcp(&mcp_rule(false, &[]), Some(shared(json!({}))), None));
        let rule = mcp_rule(false, &[("scope", "tools")]);
        let refused = reason(mcp(&rule, Some(shared(json!({}))), None));
        assert!(refused.contains("scope"), "{refused}");
        assert_refused(mcp(&rule, Some(shared(json!({"scope": "tools2 x"}))), None));
        for scope in [json!("tools"), json!("openid tools"), json!(["x", "tools"])] {
            caller(mcp(&rule, Some(shared(json!({"scope": scope}))), None));
        }
        // Words count only in the scope claims; another claim is compared whole.
        let rule = mcp_rule(false, &[("use", "access")]);
        assert_refused(mcp(&rule, Some(shared(json!({"use": "no access"}))), None));
        caller(mcp(&rule, Some(shared(json!({"use": "access"}))), None));
        // The check is for MCP; the same token still works for models.
        let models = json!({"iss": "https://issuer", "sub": "alice", "aud": "https://models"});
        caller(rule.identify_now(&input(Some((models, Some("JWT"))), None)));
    }

    #[test]
    fn mcp_refuses_a_token_for_an_audience_the_operator_did_not_list_for_it() {
        let rule = mcp_rule(true, &[]);
        for audience in [json!("https://models"), json!("other"), json!(null)] {
            assert_refused(mcp(&rule, Some(shared(json!({"aud": audience}))), None));
        }
        caller(mcp(
            &rule,
            Some(shared(json!({"aud": ["https://models", "shared-id"]}))),
            None,
        ));
    }
}
