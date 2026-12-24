//! Who is using the admin interface, and with which role.
//!
//! An admin signs in with an access token of an identity provider, or with an API key (see
//! [`crate::keys`]), in [`KEY_HEADER`] or as the bearer token. A request carries one of them,
//! never both.
//!
//! A key holds what its record gives it: a dashboard role, which works like a person holding
//! that role, or limited admin permissions, which work like an agent holding them (see
//! [`Admin::key`]). Its `roles` are for access policies and never reach the role mappings.
//!
//! The gateway is not in front of the admin interface, so the service verifies each admin's
//! access token itself, with the rules the gateway and the checks apply to callers:
//!
//! - **Signature.** The token's issuer must be listed in `admin.issuers`. Its signature must
//!   verify with a key the issuer publishes in its key set (`jwks_url`, over https unless the
//!   issuer is marked `allow_insecure_http_for_demo`), chosen by the token's
//!   `kid`, using only an algorithm that key is for: RSA keys with RS* or PS*, elliptic-curve keys
//!   with the ES algorithm of their curve, and Ed25519 keys with EdDSA. Shared-secret (HMAC)
//!   keys are never used, so a token signed with HMAC under a published public key is refused.
//! - **Claims.** `iss` must be the issuer, `aud` must name one of the issuer's `audiences`, `exp`
//!   must be present and not passed, and `nbf`, if present, must have arrived; up to
//!   [`LEEWAY_SECONDS`] of clock difference is allowed. The user claim (`sign_in.claims.user`)
//!   must name the admin.
//! - **Token type.** The `typ` header must be one the issuer is configured to accept in
//!   `sign_in.issuers` (by default `at+jwt` and `application/at+jwt`), as for callers.
//! - **Role.** Only a claim value listed in the role mappings grants a role (see
//!   [`super::roles`]). A valid token without one is refused with 403.
//!
//! Key sets are cached per issuer. A key set is fetched again when it is older than
//! [`REFRESH_AFTER`], or when a token names a key it does not hold, at most once per
//! [`MIN_REFETCH`]. A key set the issuer answers with replaces the cached one, even when it holds
//! no usable key, so a key the issuer withdraws stops being trusted at the next fetch. Only when a
//! fetch fails (no answer, an HTTP error, or a body that is not a key set) are the keys of the last
//! successful fetch used, for up to [`KEEP_STALE_FOR`] after it; past that, or with no successful
//! fetch at all, tokens are refused with 503, because the service cannot tell a valid token from
//! an invalid one. A token naming a key the issuer does not publish is refused with 401.
//!
//! The same keys verify the ID tokens of browser sign-in ([`Verifier::id_token`]), with the
//! client as the audience instead of the admin resource.
//!
//! Tokens and keys are never logged or stored; only the admin's `issuer#user`, or the key's id,
//! is recorded with each change.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, header};
use jsonwebtoken::jwk::{
    AlgorithmParameters, EllipticCurve, Jwk, KeyAlgorithm, KeyOperations, PublicKeyUse,
};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde_json::{Map, Value};
use tokio::sync::Mutex;

use super::operations::{Grant, Permission, Scope};
use super::roles::RoleMappings;
use crate::check::identity::{Access, Api, Caller, CallerKind, MAX_IDENTITY_BYTES, SignInRule};
use crate::config::{AdminIssuer, AdminRole, Config};
use crate::keys::{Found, KEY_PREFIX};

/// The header an API key is sent in, as for models and tools. `Authorization: Bearer` works too.
pub(crate) use crate::check::identity::KEY_HEADER;

/// Clock difference allowed when checking `exp` and `nbf`.
pub const LEEWAY_SECONDS: u64 = 30;

/// How old a key set may get before it is fetched again.
pub const REFRESH_AFTER: Duration = Duration::from_secs(15 * 60);

/// The shortest time between two fetches of one issuer's key set, so tokens naming unknown keys
/// cannot make the service fetch it over and over.
pub const MIN_REFETCH: Duration = Duration::from_secs(60);

/// How long the keys of the last successful fetch are still used while fetches fail.
pub const KEEP_STALE_FOR: Duration = Duration::from_secs(60 * 60);

/// How long one key set fetch may take.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// The largest key set accepted, in bytes.
const MAX_KEY_SET_BYTES: usize = 1 << 20;

/// The most keys read from one key set.
const MAX_KEYS: usize = 100;

/// The longest token accepted, in bytes.
const MAX_TOKEN_BYTES: usize = 16 * 1024;

/// A signed-in admin or agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Admin {
    /// `issuer#user`, or a key's id, as recorded with each change.
    pub id: String,
    /// Every role the role mappings grant, in the order of [`AdminRole::ALL`]. An agent holds
    /// the agent role alone.
    pub roles: Vec<AdminRole>,
    /// The teams the team lead role reads; empty without it.
    pub teams: BTreeSet<String>,
    /// For an agent, the permissions its data grants it now (see [`super::agents`]); empty for a
    /// person.
    pub granted: Vec<Permission>,
    /// Only a verified person, or a key, has model policy attributes.
    pub caller: Option<Caller>,
    /// Whether the models the policies allow are theirs to use: false for a key without model
    /// access.
    pub models: bool,
}

impl Admin {
    /// A person holding `roles`, with the team lead role over `teams`.
    pub fn person(id: String, roles: Vec<AdminRole>, teams: BTreeSet<String>) -> Self {
        Self {
            id,
            roles,
            teams,
            caller: None,
            granted: Vec::new(),
            models: true,
        }
    }

    /// An agent holding the permission sets `granted`.
    pub fn agent(id: String, granted: Vec<Permission>) -> Self {
        Self {
            id,
            roles: vec![AdminRole::Agent],
            teams: BTreeSet::new(),
            caller: None,
            granted,
            models: true,
        }
    }

    /// Who the API key `key` administers as, if it has admin access. A key with a dashboard role
    /// is a person holding that one role, the team lead role over the key's own team only, and
    /// over none if it has no team. A key with limited admin permissions works like an agent
    /// holding them. Its `roles` are for access policies and grant nothing here. Whether the key
    /// may be used at all is for the caller to check first (see [`Found::usable`]).
    pub fn key(key: Found) -> Option<Self> {
        let mut admin = match key.dashboard_role {
            Some(role) => {
                let teams = match role {
                    AdminRole::TeamLead => key.team.iter().cloned().collect(),
                    _ => BTreeSet::new(),
                };
                Self::person(key.id.clone(), vec![role], teams)
            }
            None if key.permission_sets.is_empty() => return None,
            None => Self::agent(key.id.clone(), super::agents::granted(&key.permission_sets)),
        };
        admin.models = key.model_access;
        admin.caller = Some(Caller {
            kind: CallerKind::ApiKey,
            user: Some(key.id),
            team: key.team,
            org: key.org,
            roles: key.roles,
        });
        Some(admin)
    }

    /// Whether this is an agent.
    pub fn is_agent(&self) -> bool {
        self.roles.contains(&AdminRole::Agent)
    }

    /// Whether this caller holds the admin role itself. Permissions granted one by one, also all
    /// of them, do not make a full admin.
    pub fn is_full_admin(&self) -> bool {
        self.roles.contains(&AdminRole::Admin)
    }

    /// The role shown first: the widest the person holds.
    pub fn main_role(&self) -> Option<AdminRole> {
        self.roles.first().copied()
    }

    /// Where this admin or agent holds `permission`, if anywhere: the widest scope any of its
    /// roles grants it at (see [`super::operations`]). An agent holds what its data grants among
    /// the agent permission sets, with [`Permission::Read`] including the narrower reads, over
    /// everything; and never an action reserved for people, whatever the data says.
    pub fn scope(&self, permission: Permission) -> Option<Scope> {
        if self.is_agent() {
            let held = !permission.reserved_for_people()
                && Permission::AGENT_SETS.contains(&permission)
                && (self.granted.contains(&permission)
                    || (permission.included_in_read() && self.granted.contains(&Permission::Read)));
            return held.then_some(Scope::All);
        }
        self.roles
            .iter()
            .filter_map(|role| role.grants(permission))
            .map(|grant| match grant {
                Grant::All => Scope::All,
                Grant::Teams => Scope::Teams(self.teams.clone()),
            })
            .reduce(Scope::widest)
    }

    /// Whether this admin or agent holds `permission` over everything.
    pub fn permits(&self, permission: Permission) -> bool {
        self.scope(permission) == Some(Scope::All)
    }

    /// Where this admin or agent may call `operation`: where it holds the operation's
    /// permission, if the operation applies that scope. A permission held over teams reaches only
    /// the operations marked as team scoped.
    pub fn scope_for(&self, operation: &super::Operation) -> Option<Scope> {
        match self.scope(operation.permission)? {
            Scope::All => Some(Scope::All),
            teams @ Scope::Teams(_) if operation.team_scoped => Some(teams),
            Scope::Teams(_) => None,
        }
    }

    /// What kind of actor this is, as change records say.
    pub fn kind(&self) -> super::store::ActorKind {
        if self.is_agent() {
            super::store::ActorKind::Agent
        } else {
            super::store::ActorKind::Person
        }
    }
}

/// A verified access token: its claims, and the `issuer#user` it names.
#[derive(Clone, Debug)]
pub struct Verified {
    pub claims: Map<String, Value>,
    pub id: String,
}

/// Why a request to the admin interface is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// No valid access token: 401. The reason is for the log, never shown in detail.
    Unauthenticated(&'static str),
    /// A valid token without the role needed: 403.
    Forbidden,
    /// The issuer's keys cannot be had, so the token cannot be checked: 503.
    Unavailable,
    /// An API key beside another credential: 401.
    Ambiguous,
}

/// What a request to the admin API or the MCP interface signs in with. It can hold a secret, so
/// it is never printed.
pub enum Credential<'a> {
    /// An API key, in [`KEY_HEADER`] or as the bearer token.
    Key(&'a str),
    /// The `Authorization` header, if any, to be read as an access token.
    Token(Option<&'a str>),
}

impl<'a> Credential<'a> {
    /// The credential of a request with `headers`. A key comes alone: beside a token, or a second
    /// key, the request is refused.
    pub fn of(headers: &'a HeaderMap) -> Result<Self, Refused> {
        let keys = headers.get_all(KEY_HEADER);
        let authorizations = headers.get_all(header::AUTHORIZATION);
        let text = |value: &'a axum::http::HeaderValue| value.to_str().unwrap_or_default();
        let as_bearer = authorizations
            .iter()
            .filter_map(|value| bearer_token(text(value)))
            .find(|token| token.starts_with(KEY_PREFIX));
        let Some(key) = keys.iter().next().map(text).or(as_bearer) else {
            return Ok(Self::Token(
                headers
                    .get(header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok()),
            ));
        };
        if keys.iter().count() + authorizations.iter().count() > 1 {
            return Err(Refused::Ambiguous);
        }
        Ok(Self::Key(key))
    }
}

/// The token of an `Authorization` header value with the `Bearer` scheme.
fn bearer_token(authorization: &str) -> Option<&str> {
    let (scheme, token) = authorization.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(token.trim())
}

/// One verification key and the algorithms it may verify.
struct Key {
    id: Option<String>,
    decoding: DecodingKey,
    algorithms: Vec<Algorithm>,
}

/// An issuer's cached key set.
#[derive(Default)]
struct KeyCache {
    keys: Vec<Key>,
    /// When the keys were last fetched successfully.
    fetched: Option<Instant>,
    /// When a fetch was last tried, successful or not.
    tried: Option<Instant>,
}

struct Issuer {
    settings: AdminIssuer,
    jwks_url: reqwest::Url,
    cache: Mutex<KeyCache>,
}

/// Verifies admins' access tokens (see the module documentation).
pub struct Verifier {
    issuers: HashMap<String, Issuer>,
    sign_in: SignInRule,
    roles: Arc<RoleMappings>,
    http: HttpsClient,
}

/// The client that fetches key sets, and talks to the identity provider for browser sign-in,
/// over http or https.
pub(crate) type HttpsClient = hyper_util::client::legacy::Client<
    hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
    http_body_util::Full<axum::body::Bytes>,
>;

/// A client for key sets, the identity provider, and trusted price lists. https uses rustls with
/// the ring key algorithms and checks certificates against the operating system's trusted ones. rustls marks the ring provider deprecated because
/// it has no post-quantum key exchange; the provider that has one (aws-lc-rs) carries the OpenSSL
/// licence, which the project's licence policy does not allow, and these connections only fetch
/// public keys and public price lists.
pub(crate) fn https_client() -> Result<HttpsClient, crate::Error> {
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_provider_and_platform_verifier(provider)?
        .https_or_http()
        .enable_http1()
        .build();
    Ok(
        hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
            .build(connector),
    )
}

impl Verifier {
    /// A verifier for the admin interface of `config`, which must have one, granting roles by
    /// `roles`.
    pub fn new(config: &Config, roles: Arc<RoleMappings>) -> Result<Self, crate::Error> {
        let admin = config
            .admin
            .as_ref()
            .ok_or("the settings have no admin interface")?;
        let mut issuers = HashMap::new();
        for issuer in &admin.issuers {
            if issuer.jwks_url()?.scheme() == "http" {
                tracing::warn!(
                    issuer = %issuer.issuer,
                    "the admin interface fetches this issuer's signing keys over plain http \
                     (allow_insecure_http_for_demo): anyone on the way could sign admin tokens; \
                     use this for a local demo only"
                );
            }
            issuers.insert(
                issuer.issuer.clone(),
                Issuer {
                    settings: issuer.clone(),
                    jwks_url: issuer.jwks_url()?,
                    cache: Mutex::new(KeyCache::default()),
                },
            );
        }
        let http = https_client()?;
        Ok(Self {
            issuers,
            sign_in: SignInRule::from_config(config),
            roles,
            http,
        })
    }

    /// Verifies the bearer token of an `Authorization` header value.
    pub async fn bearer(&self, authorization: Option<&str>) -> Result<Verified, Refused> {
        let token = authorization
            .and_then(bearer_token)
            .filter(|token| !token.is_empty())
            .ok_or(Refused::Unauthenticated("no bearer token"))?;
        if token.len() > MAX_TOKEN_BYTES {
            return Err(Refused::Unauthenticated("the token is too long"));
        }
        let (claims, id) = self.verify(token).await?;
        Ok(Verified { claims, id })
    }

    /// The roles the current role mappings grant to verified `claims`, if any.
    pub fn access_of(&self, claims: &Map<String, Value>) -> Result<Option<Access>, Refused> {
        self.roles
            .access_of(claims)
            .map_err(|_| Refused::Unavailable)
    }

    /// Every issuer of `admin.issuers`, in order of name.
    pub fn issuers(&self) -> Vec<&str> {
        let mut issuers: Vec<&str> = self.issuers.keys().map(String::as_str).collect();
        issuers.sort_unstable();
        issuers
    }

    /// Whether `issuer` is one of `admin.issuers`, whose tokens this interface accepts.
    pub fn accepts_issuer(&self, issuer: &str) -> bool {
        self.issuers.contains_key(issuer)
    }

    /// The person `id` with verified `claims` is, with every role the current mappings grant;
    /// refused when none matches. An agent's token is refused here: its permissions are data
    /// (see [`super::agents::sign_in`]), and browser sessions are for people.
    pub fn person(&self, id: String, claims: &Map<String, Value>) -> Result<Admin, Refused> {
        let access = self
            .roles
            .access_of(claims)
            .map_err(|_| Refused::Unavailable)?
            .ok_or(Refused::Forbidden)?;
        if access.roles.contains(&AdminRole::Agent) {
            return Err(Refused::Forbidden);
        }
        Ok(self.as_person(id, access, claims))
    }

    pub(super) fn as_person(
        &self,
        id: String,
        access: Access,
        claims: &Map<String, Value>,
    ) -> Admin {
        let mut person = Admin::person(id, access.roles, access.teams);
        person.caller = self.sign_in.verified_caller(&person.id, claims);
        person
    }

    /// Verifies an ID token from browser sign-in: issued by `issuer`, for the client
    /// `client_id`, carrying `nonce`, and signed with a key the issuer publishes in its
    /// `admin.issuers` entry. Returns its claims and the person's `issuer#user`.
    pub async fn id_token(
        &self,
        token: &str,
        issuer: &str,
        client_id: &str,
        nonce: &str,
    ) -> Result<(Map<String, Value>, String), Refused> {
        if token.len() > MAX_TOKEN_BYTES {
            return Err(Refused::Unauthenticated("the ID token is too long"));
        }
        let issuer = self
            .issuers
            .get(issuer)
            .ok_or(Refused::Unauthenticated("the issuer is not accepted"))?;
        let header = jsonwebtoken::decode_header(token)
            .map_err(|_| Refused::Unauthenticated("the ID token is not a signed token"))?;
        let claims = self
            .check_signature(issuer, &header, token, &[client_id])
            .await?;
        if claims.get("nonce").and_then(Value::as_str) != Some(nonce) {
            return Err(Refused::Unauthenticated(
                "the ID token's nonce does not match",
            ));
        }
        // With several audiences, the client the token was issued to must be named.
        if claims.get("aud").is_some_and(Value::is_array)
            && claims["aud"].as_array().is_some_and(|all| all.len() > 1)
            && claims.get("azp").and_then(Value::as_str) != Some(client_id)
        {
            return Err(Refused::Unauthenticated(
                "the ID token was not issued to this client",
            ));
        }
        let user = self.user_of(issuer, &claims)?;
        Ok((claims, user))
    }

    /// `issuer#user` of verified `claims`.
    fn user_of(&self, issuer: &Issuer, claims: &Map<String, Value>) -> Result<String, Refused> {
        let user = claims
            .get(self.sign_in.user_claim())
            .and_then(Value::as_str)
            .filter(|user| !user.is_empty())
            .ok_or(Refused::Unauthenticated("the token names no user"))?;
        let admin = format!("{}#{user}", issuer.settings.issuer);
        if admin.len() > MAX_IDENTITY_BYTES || admin.contains('\0') {
            return Err(Refused::Unauthenticated(
                "the token's user is too long or not storable text",
            ));
        }
        Ok(admin)
    }

    /// The user claim's value within `issuer#user`.
    pub fn user_claim(&self) -> &str {
        self.sign_in.user_claim()
    }

    /// Sends `request` and reads the answer's status and body, of at most `max_bytes`, each
    /// within a few seconds. Redirects are not followed. The errors are fixed text, never quoting
    /// the request or the answer.
    pub(crate) async fn send(
        &self,
        request: axum::http::Request<http_body_util::Full<axum::body::Bytes>>,
        max_bytes: usize,
    ) -> Result<(axum::http::StatusCode, axum::body::Bytes), crate::Error> {
        use http_body_util::BodyExt;
        let response = tokio::time::timeout(FETCH_TIMEOUT, self.http.request(request))
            .await
            .map_err(|_| "the request timed out")?
            .map_err(|_| "the request failed")?;
        let status = response.status();
        let body = http_body_util::Limited::new(response.into_body(), max_bytes);
        let body = tokio::time::timeout(FETCH_TIMEOUT, body.collect())
            .await
            .map_err(|_| "the answer timed out")?
            .map_err(|_| "the answer could not be read, or is too large")?
            .to_bytes();
        Ok((status, body))
    }

    /// Verifies `token` and returns its claims and the admin's `issuer#user`.
    async fn verify(&self, token: &str) -> Result<(Map<String, Value>, String), Refused> {
        let header = jsonwebtoken::decode_header(token)
            .map_err(|_| Refused::Unauthenticated("not a signed token"))?;
        // The issuer named in the unverified claims only chooses which keys to try; the
        // signature check below binds the claims, and the issuer is checked again then.
        let unverified: Map<String, Value> = jsonwebtoken::dangerous::insecure_decode_claims(token)
            .map_err(|_| Refused::Unauthenticated("the claims are not a JSON object"))?;
        let issuer_name = unverified
            .get("iss")
            .and_then(Value::as_str)
            .ok_or(Refused::Unauthenticated("the token names no issuer"))?;
        let issuer = self
            .issuers
            .get(issuer_name)
            .ok_or(Refused::Unauthenticated("the issuer is not accepted"))?;
        if !self
            .sign_in
            .accepts_token_type(issuer_name, header.typ.as_deref())
        {
            return Err(Refused::Unauthenticated(
                "the token's type is not accepted from its issuer",
            ));
        }
        let audiences: Vec<&str> = issuer
            .settings
            .audiences
            .iter()
            .map(String::as_str)
            .collect();
        let claims = self
            .check_signature(issuer, &header, token, &audiences)
            .await?;
        if !self
            .sign_in
            .valid_audience(issuer_name, claims.get("aud"), Api::Admin)
        {
            return Err(Refused::Unauthenticated("invalid admin token audience"));
        }
        let admin = self.user_of(issuer, &claims)?;
        Ok((claims, admin))
    }

    async fn check_signature(
        &self,
        issuer: &Issuer,
        header: &jsonwebtoken::Header,
        token: &str,
        audiences: &[&str],
    ) -> Result<Map<String, Value>, Refused> {
        let mut cache = issuer.cache.lock().await;
        let now = Instant::now();
        let stale = cache
            .fetched
            .is_none_or(|fetched| now.duration_since(fetched) >= REFRESH_AFTER);
        let unknown = find_key(&cache.keys, header.kid.as_deref()).is_none();
        let may_fetch = cache
            .tried
            .is_none_or(|tried| now.duration_since(tried) >= MIN_REFETCH);
        if (stale || unknown) && may_fetch {
            cache.tried = Some(now);
            match self.fetch(issuer).await {
                Ok(keys) => {
                    if keys.is_empty() {
                        tracing::warn!(
                            issuer = %issuer.settings.issuer,
                            "the issuer publishes no usable signing key; its tokens are refused"
                        );
                    }
                    cache.keys = keys;
                    cache.fetched = Some(Instant::now());
                }
                Err(error) => {
                    tracing::warn!(
                        issuer = %issuer.settings.issuer,
                        error = %error,
                        "cannot fetch the issuer's signing keys for the admin interface"
                    );
                }
            }
        }
        let usable = cache
            .fetched
            .is_some_and(|fetched| now.duration_since(fetched) < KEEP_STALE_FOR);
        if !usable {
            return Err(Refused::Unavailable);
        }
        let key = find_key(&cache.keys, header.kid.as_deref()).ok_or(Refused::Unauthenticated(
            "no published key matches the token",
        ))?;
        if !key.algorithms.contains(&header.alg) {
            return Err(Refused::Unauthenticated(
                "the token's algorithm is not one its key is for",
            ));
        }
        let mut validation = Validation::new(header.alg);
        validation.algorithms = vec![header.alg];
        validation.leeway = LEEWAY_SECONDS;
        validation.validate_exp = true;
        validation.validate_nbf = true;
        validation.set_issuer(&[&issuer.settings.issuer]);
        validation.set_audience(audiences);
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        jsonwebtoken::decode::<Map<String, Value>>(token, &key.decoding, &validation)
            .map(|data| data.claims)
            .map_err(|_| Refused::Unauthenticated("the token is not valid"))
    }

    /// Fetches and reads an issuer's key set. Redirects are not followed.
    async fn fetch(&self, issuer: &Issuer) -> Result<Vec<Key>, crate::Error> {
        let uri: axum::http::Uri = issuer
            .jwks_url
            .as_str()
            .parse()
            .map_err(|_| "the key set URL is not valid")?;
        let request = axum::http::Request::get(uri)
            .header(axum::http::header::ACCEPT, "application/json")
            .body(http_body_util::Full::default())?;
        // The errors can name the URL, which is not secret, but messages are kept fixed anyway.
        let (status, body) = self
            .send(request, MAX_KEY_SET_BYTES)
            .await
            .map_err(|error| format!("key set: {error}"))?;
        if !status.is_success() {
            return Err(format!("the key set answered {}", status.as_u16()).into());
        }
        // A key set the issuer answered with is authoritative, even with no usable key: keys it
        // has withdrawn must stop being trusted at once.
        read_key_set(&body)
    }
}

/// The key a token names: the one with its `kid`, or, for a token without one, the only key.
fn find_key<'a>(keys: &'a [Key], kid: Option<&str>) -> Option<&'a Key> {
    match kid {
        Some(kid) => keys.iter().find(|key| key.id.as_deref() == Some(kid)),
        None if keys.len() == 1 => keys.first(),
        None => None,
    }
}

/// The signing keys of a JSON Web Key Set. Keys that are not for signatures, of a kind or
/// algorithm not supported, or that cannot be read are skipped, so one odd key (such as the
/// encryption key some issuers publish next to their signing keys) does not make the others
/// unusable.
fn read_key_set(body: &[u8]) -> Result<Vec<Key>, crate::Error> {
    let set: Value = serde_json::from_slice(body).map_err(|_| "the key set is not JSON")?;
    let entries = set
        .get("keys")
        .and_then(Value::as_array)
        .ok_or("the key set has no keys list")?;
    Ok(entries
        .iter()
        .take(MAX_KEYS)
        .filter_map(|entry| serde_json::from_value::<Jwk>(entry.clone()).ok())
        .filter_map(|jwk| {
            let algorithms = algorithms_for(&jwk)?;
            let decoding = DecodingKey::from_jwk(&jwk).ok()?;
            Some(Key {
                id: jwk.common.key_id.clone(),
                decoding,
                algorithms,
            })
        })
        .collect())
}

/// The algorithms a published key may verify, or `None` if it is not a signing key this service
/// uses.
fn algorithms_for(jwk: &Jwk) -> Option<Vec<Algorithm>> {
    if matches!(
        jwk.common.public_key_use,
        Some(PublicKeyUse::Encryption | PublicKeyUse::Other(_))
    ) {
        return None;
    }
    if let Some(operations) = &jwk.common.key_operations
        && !operations.contains(&KeyOperations::Verify)
    {
        return None;
    }
    let named = jwk.common.key_algorithm;
    let allowed: &[(KeyAlgorithm, Algorithm)] = match &jwk.algorithm {
        AlgorithmParameters::RSA(_) => &[
            (KeyAlgorithm::RS256, Algorithm::RS256),
            (KeyAlgorithm::RS384, Algorithm::RS384),
            (KeyAlgorithm::RS512, Algorithm::RS512),
            (KeyAlgorithm::PS256, Algorithm::PS256),
            (KeyAlgorithm::PS384, Algorithm::PS384),
            (KeyAlgorithm::PS512, Algorithm::PS512),
        ],
        AlgorithmParameters::EllipticCurve(parameters) => match parameters.curve {
            EllipticCurve::P256 => &[(KeyAlgorithm::ES256, Algorithm::ES256)],
            EllipticCurve::P384 => &[(KeyAlgorithm::ES384, Algorithm::ES384)],
            _ => return None,
        },
        AlgorithmParameters::OctetKeyPair(parameters)
            if parameters.curve == EllipticCurve::Ed25519 =>
        {
            &[(KeyAlgorithm::EdDSA, Algorithm::EdDSA)]
        }
        // Shared secrets and anything else are never used to verify a token.
        _ => return None,
    };
    let algorithms: Vec<Algorithm> = allowed
        .iter()
        .filter(|(key_algorithm, _)| named.is_none_or(|named| named == *key_algorithm))
        .map(|(_, algorithm)| *algorithm)
        .collect();
    (!algorithms.is_empty()).then_some(algorithms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rsa_key(extra: Value) -> Value {
        // A real RSA public key's numbers are not needed to test the selection rules: the
        // decoding key is built from them without checking them against a signature.
        let mut key = json!({"kty": "RSA", "kid": "r1", "n": "sXchDaQebHnPiGvyDOAT4saGEUetSyo9MKLOoWFsueri23bOdgWp4Dy1WlUzewbgBHod5pcM9H95GQRV3JDXboIRROSBigeC5yjU1hGzHHyXss8UDprecbAYxknTcQkhslANGRUZmdTOQ5qTRsLAt6BTYuyvVRdhS8exSZEy_c4gs_7svlJJQ4H9_NxsiIoLwAEk7-Q3UXERGYw_75IDrGA84-lA_-Ct4eTlXHBIY2EaV7t7LjJaynVJCpkv4LKjTTAumiGUIuQhrNhZLuF_RJLqHpM2kgWFLU7-VTdL1VbC2tejvcI2BlMkEpk1BzBZI0KQB0GaDWFLN-aEAw3vRw", "e": "AQAB"});
        for (name, value) in extra.as_object().expect("an object") {
            key[name] = value.clone();
        }
        key
    }

    fn algorithms(key: Value) -> Option<Vec<Algorithm>> {
        algorithms_for(&serde_json::from_value(key).expect("a key"))
    }

    #[test]
    fn rsa_keys_verify_rsa_algorithms_only() {
        assert_eq!(
            algorithms(rsa_key(json!({}))).expect("usable").len(),
            6,
            "an RSA key without alg: every RSA algorithm"
        );
        assert_eq!(
            algorithms(rsa_key(json!({"alg": "RS256", "use": "sig"}))),
            Some(vec![Algorithm::RS256])
        );
        assert_eq!(algorithms(rsa_key(json!({"alg": "HS256"}))), None);
        assert_eq!(
            algorithms(rsa_key(json!({"alg": "RSA-OAEP", "use": "enc"}))),
            None,
            "an encryption key"
        );
        assert_eq!(algorithms(rsa_key(json!({"use": "enc"}))), None);
        assert_eq!(
            algorithms(rsa_key(json!({"key_ops": ["encrypt"]}))),
            None,
            "a key not for verifying"
        );
    }

    #[test]
    fn shared_secrets_are_never_used() {
        let secret = json!({"kty": "oct", "kid": "s", "k": "c2VjcmV0", "alg": "HS256"});
        assert_eq!(algorithms(secret.clone()), None);
        let set = serde_json::to_vec(&json!({"keys": [secret, rsa_key(json!({}))]})).expect("json");
        let keys = read_key_set(&set).expect("read");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].id.as_deref(), Some("r1"));
    }

    #[test]
    fn odd_keys_are_skipped_and_a_token_without_kid_needs_a_single_key() {
        let set = serde_json::to_vec(&json!({"keys": [
            {"kty": "RSA", "kid": "broken"},
            {"kty": "unknown"},
            rsa_key(json!({"kid": "r1"})),
            rsa_key(json!({"kid": "r2"})),
        ]}))
        .expect("json");
        let keys = read_key_set(&set).expect("read");
        assert_eq!(keys.len(), 2);
        assert!(find_key(&keys, Some("r2")).is_some());
        assert!(find_key(&keys, Some("r3")).is_none());
        assert!(find_key(&keys, None).is_none(), "two keys: ambiguous");
        assert!(find_key(&keys[..1], None).is_some());
        assert!(read_key_set(b"not json").is_err());
        assert!(read_key_set(b"{\"no\": []}").is_err());
    }
}
