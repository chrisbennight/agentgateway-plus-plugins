//! Settings, from environment variables and an optional TOML file.
//!
//! One structure, [`Config`], holds the settings whichever source gave them. Most settings have
//! an environment variable (see `environment.rs`), which wins over the file; startup says which
//! settings both give. Lists whose entries have several parts are read from the file only. Every
//! setting a deployment without an identity provider needs has a variable, so it needs no file.
//!
//! Secrets are read from the environment only: the database password from
//! [`DATABASE_PASSWORD_ENV`] and the sign-in client secret from [`SIGN_IN_CLIENT_SECRET_ENV`].
//! A database URL that contains a password is refused, so a password cannot end up in a file or
//! a log by mistake.
//!
//! Unknown settings in the file are refused rather than ignored, so a misspelt setting cannot
//! silently fall back to a default. Error messages name the setting that is wrong and its
//! variable, never a secret value.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::Error;
use crate::environment::{Variables, name_variables, variable};

/// The environment variable holding the database password, if Postgres needs one.
pub const DATABASE_PASSWORD_ENV: &str = "COMPANION_DATABASE_PASSWORD";

/// The environment variable holding the client secret of browser sign-in
/// (`admin.browser_sign_in`). It is never read from the settings file.
pub const SIGN_IN_CLIENT_SECRET_ENV: &str = "COMPANION_SIGN_IN_CLIENT_SECRET";

/// The token types accepted from an issuer that is not configured otherwise: access tokens
/// (RFC 9068).
pub const DEFAULT_TOKEN_TYPES: [&str; 2] = ["at+jwt", "application/at+jwt"];

/// Where the settings file is read from when the command line and `COMPANION_CONFIG` name none,
/// if there is a file there.
pub const DEFAULT_SETTINGS_FILE: &str = "/etc/companion/companion.toml";

/// The policy service's address when none is given: its own default, on this machine.
pub const DEFAULT_POLICY_URL: &str = "http://127.0.0.1:8180";

/// The longest model or group name accepted, in bytes.
pub const MAX_NAME_BYTES: usize = 256;

/// The most models `model_groups` may list, and the registry may hold: the model list asks the
/// policy service about every approved model in one batch request, and the policy service accepts
/// at most this many questions in one.
pub const MAX_MODELS: usize = 1_000;

/// Every setting.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub listen: Listen,
    #[serde(default)]
    pub database: Database,
    #[serde(default)]
    pub sign_in: SignIn,
    /// Each server group and the models it serves: `group = ["model", ...]`. A model belongs to
    /// at most one group. Imported once, at the first start of a new deployment, as groups and as
    /// models pending approval; after that the registry is changed through the admin API (see
    /// [`crate::groups`]). None by default: an admin creates groups and models.
    #[serde(default)]
    pub model_groups: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub policy: Policy,
    #[serde(default)]
    pub budgets: BudgetSettings,
    #[serde(default)]
    pub mcp: McpSettings,
    /// Optional live voice relay using the database price catalog.
    pub live_voice: Option<crate::realtime::Settings>,
    /// Comparing the recorded usage counts with agentgateway's request and token counters (see
    /// [`crate::reconcile`]). Without it, no comparison is made.
    pub reconciliation: Option<crate::reconcile::ReconciliationSettings>,
    /// How long spending data is kept at each level of detail (see [`crate::rollups`]).
    #[serde(default)]
    pub retention: crate::rollups::RetentionSettings,
    /// Trusted upstream price lists, by name, read on a schedule and applied to their own
    /// provider's routes without review (see [`crate::sources`]). None by default.
    #[serde(default)]
    pub price_sources: BTreeMap<String, crate::sources::SourceSettings>,
    /// The admin interface. Left out, the service runs without one.
    pub admin: Option<AdminSettings>,
    #[serde(default)]
    pub log: Log,
    /// Where these settings came from, for [`Config::report_sources`].
    #[serde(skip)]
    sources: Sources,
}

/// Where the settings came from.
#[derive(Clone, Debug, Default)]
struct Sources {
    file: Option<PathBuf>,
    /// The settings the file and the environment both give.
    overridden: Vec<&'static str>,
    /// Environment variables with the service's prefix that are not settings.
    unknown: Vec<String>,
}

/// The admin interface: an HTTP JSON API and a small web page on a port of its own. Admins sign
/// in with an API key that has a dashboard role or admin permissions, or with OAuth access
/// tokens, which the service verifies itself against each issuer's published signing keys;
/// `sign_in.admin_claims` says which tokens grant which role.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminSettings {
    /// Restrict the admin MCP endpoint to tokens mapped to the agent role.
    #[serde(default)]
    pub mcp_agents_only: bool,
    /// The public URL of the admin API. Required for an admin interface.
    #[serde(default)]
    pub resource: String,
    /// Where the admin interface listens. On this machine only by default.
    #[serde(default = "default_admin_listen")]
    pub listen: SocketAddr,
    /// The issuers whose access tokens are accepted. Without any, only API keys sign in.
    #[serde(default)]
    pub issuers: Vec<AdminIssuer>,
    /// Signing people in through a browser: with which identity provider, if any, at which
    /// address, and for how long. Left out, people sign in with API keys at the origin of
    /// `resource`.
    pub browser_sign_in: Option<BrowserSignIn>,
}

impl AdminSettings {
    /// The origin people open the admin interface at, which a sign-in and every change made with
    /// a browser session must come from.
    pub fn public_origin(&self) -> String {
        match &self.browser_sign_in {
            Some(sign_in) => sign_in.public_origin(),
            None => origin_of(&self.resource),
        }
    }
}

/// The origin of the URL `address`, or nothing if it is not one.
fn origin_of(address: &str) -> String {
    reqwest::Url::parse(address)
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_default()
}

/// Whether browsers keep the `Secure` session cookie for `address`: an https address, or a plain
/// http one on the computer itself.
pub(crate) fn keeps_secure_cookies(address: &reqwest::Url) -> bool {
    let host = address.host_str().unwrap_or_default();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    address.scheme() == "https"
        || host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Signing people in through a browser, giving the browser only a session cookie (see
/// [`crate::admin::session`]). API keys always sign in; with `issuer`, `client_id` and
/// `display_name` an identity provider does too: the companion sends the browser there and
/// completes the sign-in itself, with the client secret from [`SIGN_IN_CLIENT_SECRET_ENV`].
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BrowserSignIn {
    /// The one address people open the admin interface at, such as
    /// `https://gateway-admin.example.com`: the identity provider returns browsers to
    /// `<public_url>/auth/callback`, and a change made with a session must come from a page of
    /// this address.
    #[serde(default)]
    pub public_url: String,
    /// The identity provider, exactly as in its tokens' `iss` claim. Its settings are read from
    /// `<issuer>/.well-known/openid-configuration`. It must also be in `admin.issuers`, whose
    /// published keys verify its ID tokens.
    pub issuer: Option<String>,
    /// The companion's client at the identity provider.
    pub client_id: Option<String>,
    /// Optional scopes needed to include the configured claims in the ID token.
    #[serde(default)]
    pub additional_scopes: Vec<String>,
    /// The provider's name as people know it, shown on the sign-in page as "Sign in with ...".
    pub display_name: Option<String>,
    /// A session ends after this many minutes without use.
    #[serde(default = "default_idle_minutes")]
    pub idle_minutes: u32,
    /// A session ends this many hours after it began, however much it is used.
    #[serde(default = "default_max_hours")]
    pub max_hours: u32,
}

fn default_idle_minutes() -> u32 {
    30
}

fn default_max_hours() -> u32 {
    12
}

/// The longest a session may last, in hours: thirty days.
const MAX_SESSION_HOURS: u32 = 30 * 24;

impl BrowserSignIn {
    /// OpenID Connect always needs the openid scope.
    pub(crate) fn scope(&self) -> String {
        let mut scope = String::from("openid");
        for name in &self.additional_scopes {
            scope.push(' ');
            scope.push_str(name);
        }
        scope
    }

    /// The origin of [`Self::public_url`], such as `https://gateway-admin.example.com`, as
    /// browsers send it in the `Origin` header.
    pub fn public_origin(&self) -> String {
        origin_of(&self.public_url)
    }

    /// The identity provider people also sign in with, if the settings name one.
    pub fn provider(&self) -> Option<SignInProvider<'_>> {
        Some(SignInProvider {
            issuer: self.issuer.as_deref()?,
            client_id: self.client_id.as_deref()?,
            display_name: self.display_name.as_deref()?,
        })
    }

    /// Where the identity provider returns browsers.
    pub fn callback_url(&self) -> String {
        format!("{}/auth/callback", self.public_origin())
    }

    fn check(&self, admin: &AdminSettings) -> Result<(), Error> {
        if self.public_url.is_empty() {
            return Err(missing("admin.browser_sign_in.public_url"));
        }
        let public = reqwest::Url::parse(&self.public_url)
            .map_err(|_| "admin.browser_sign_in.public_url is not a valid URL")?;
        if !matches!(public.scheme(), "http" | "https")
            || public.host_str().is_none_or(str::is_empty)
            || !public.username().is_empty()
            || public.password().is_some()
            || public.path() != "/"
            || public.query().is_some()
            || public.fragment().is_some()
        {
            return Err(
                "admin.browser_sign_in.public_url must be an http or https address with a host \
                 and nothing after it, such as https://gateway-admin.example.com"
                    .into(),
            );
        }
        // The session cookie is Secure, and browsers keep a Secure cookie from a plain http
        // address only on the computer itself; anywhere else sign-in would loop.
        if !keeps_secure_cookies(&public) {
            return Err(
                "admin.browser_sign_in.public_url must be an https:// address; browsers keep the \
                 Secure session cookie from plain http only at localhost or 127.0.0.1"
                    .into(),
            );
        }
        if self.idle_minutes == 0 || self.max_hours == 0 || self.max_hours > MAX_SESSION_HOURS {
            return Err(format!(
                "admin.browser_sign_in.idle_minutes must be at least 1, and \
                 admin.browser_sign_in.max_hours from 1 to {MAX_SESSION_HOURS}"
            )
            .into());
        }
        let Some(provider) = self.provider() else {
            if self.issuer.is_some()
                || self.client_id.is_some()
                || self.display_name.is_some()
                || !self.additional_scopes.is_empty()
            {
                return Err(
                    "give admin.browser_sign_in.issuer, admin.browser_sign_in.client_id and \
                     admin.browser_sign_in.display_name together to sign in with an identity \
                     provider, or leave all of them and admin.browser_sign_in.additional_scopes \
                     out"
                    .into(),
                );
            }
            return Ok(());
        };
        let Some(issuer) = admin
            .issuers
            .iter()
            .find(|issuer| issuer.issuer == provider.issuer)
        else {
            return Err(
                "admin.browser_sign_in.issuer is not in admin.issuers, whose published keys \
                 verify its ID tokens"
                    .into(),
            );
        };
        let url = reqwest::Url::parse(provider.issuer)
            .map_err(|_| "admin.browser_sign_in.issuer is not a valid URL")?;
        if url.scheme() == "http" && !issuer.allow_insecure_http_for_demo {
            return Err(
                "admin.browser_sign_in.issuer must be an https:// URL; plain http is allowed only \
                 when its admin.issuers entry sets allow_insecure_http_for_demo"
                    .into(),
            );
        }
        if provider.client_id.trim().is_empty() || provider.display_name.trim().is_empty() {
            return Err(
                "admin.browser_sign_in.client_id and admin.browser_sign_in.display_name must not \
                 be empty"
                    .into(),
            );
        }
        if self
            .additional_scopes
            .iter()
            .any(|name| name.is_empty() || name == "openid" || name.contains(char::is_whitespace))
        {
            return Err("admin.browser_sign_in.additional_scopes must list individual scope names other than openid".into());
        }
        if provider.display_name.chars().count() > 100 {
            return Err("admin.browser_sign_in.display_name must be at most 100 characters".into());
        }
        Ok(())
    }

    /// The client secret, from [`SIGN_IN_CLIENT_SECRET_ENV`].
    pub fn client_secret() -> Result<String, Error> {
        match std::env::var(SIGN_IN_CLIENT_SECRET_ENV) {
            Ok(secret) if !secret.is_empty() => Ok(secret),
            Ok(_) | Err(std::env::VarError::NotPresent) => Err(format!(
                "admin.browser_sign_in needs the client secret in {SIGN_IN_CLIENT_SECRET_ENV}"
            )
            .into()),
            Err(std::env::VarError::NotUnicode(_)) => {
                Err(format!("{SIGN_IN_CLIENT_SECRET_ENV} is not valid text").into())
            }
        }
    }
}

/// The identity provider of `[admin.browser_sign_in]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignInProvider<'a> {
    pub issuer: &'a str,
    pub client_id: &'a str,
    pub display_name: &'a str,
}

fn default_admin_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 9200))
}

/// One issuer of admins' access tokens.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AdminIssuer {
    /// The issuer, exactly as in the token's `iss` claim.
    pub issuer: String,
    /// Where the issuer publishes its signing keys (a JSON Web Key Set), over https.
    pub jwks_url: String,
    /// Extra audience identifiers. Parsing adds the admin resource URL.
    #[serde(default, deserialize_with = "audience_list")]
    pub audiences: Vec<String>,
    /// Allows `jwks_url` to be plain http. For a local demo only: anyone who can change the keys
    /// on the way could sign admin tokens of their own. Off by default, and warned about at
    /// startup when on.
    #[serde(default)]
    pub allow_insecure_http_for_demo: bool,
}

/// What to change when a list of audiences is empty or holds an empty one.
const EMPTY_AUDIENCE: &str = "an audience list needs a value: list at least one identifier and \
                              leave none empty, or remove the setting";

fn audience_list<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    let values = Vec::<String>::deserialize(deserializer)?;
    if values.is_empty() || values.iter().any(|value| value.trim().is_empty()) {
        return Err(serde::de::Error::custom(EMPTY_AUDIENCE));
    }
    Ok(values)
}

/// The error for a setting that is required and was not given.
fn missing(path: &str) -> Error {
    format!(
        "{path} is missing: set {}, or give it in the settings file",
        variable(path)
    )
    .into()
}

fn check_resource(setting: &str, value: &str) -> Result<(), Error> {
    let url = reqwest::Url::parse(value).map_err(|_| format!("{setting}: invalid resource URL"))?;
    if !crate::check::identity::is_http_url(value)
        || !url.username().is_empty()
        || url.password().is_some()
        || value.chars().any(char::is_whitespace)
    {
        return Err(format!(
            "{setting}: expected an HTTP or HTTPS resource URL without credentials, query or \
             fragment"
        )
        .into());
    }
    Ok(())
}

impl AdminIssuer {
    /// The key set's URL, checked: https (or plain http when
    /// `allow_insecure_http_for_demo` is set), with a host, and without a user name, password, or
    /// fragment.
    pub fn jwks_url(&self) -> Result<reqwest::Url, Error> {
        // The parser's message can quote the URL, so it is not passed on.
        let url = reqwest::Url::parse(&self.jwks_url)
            .map_err(|_| "jwks_url is not a valid https:// URL")?;
        if url.scheme() == "http" && !self.allow_insecure_http_for_demo {
            return Err(
                "jwks_url must be an https:// URL: over plain http anyone on the way could swap \
                 the signing keys and sign admin tokens; allow_insecure_http_for_demo = true \
                 permits http for a local demo only"
                    .into(),
            );
        }
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none_or(str::is_empty)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(
                "jwks_url must be an https:// URL with a host, and without a user name, \
                 password, or fragment"
                    .into(),
            );
        }
        Ok(url)
    }
}

/// Where each server listens.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Listen {
    /// The `ext_authz` gRPC service agentgateway calls for both checks.
    #[serde(default = "default_checks")]
    pub checks: SocketAddr,
    /// The OpenTelemetry (OTLP) log receiver for cost reports, over gRPC.
    #[serde(default = "default_cost_reports")]
    pub cost_reports: SocketAddr,
    /// HTTP: health, readiness, metrics, and the model list and budget routes. The admin
    /// interface has its own address, `admin.listen`.
    #[serde(default = "default_http")]
    pub http: SocketAddr,
}

// The defaults listen on this machine only: the service has no authentication of its own on
// these ports, so listening more widely must be a choice, made in the file.
fn default_checks() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 9000))
}

fn default_cost_reports() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 4317))
}

fn default_http() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 9100))
}

impl Default for Listen {
    fn default() -> Self {
        Self {
            checks: default_checks(),
            cost_reports: default_cost_reports(),
            http: default_http(),
        }
    }
}

/// The Postgres database.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Database {
    /// A `postgres://user@host:port/database` URL without a password. Required.
    #[serde(default)]
    pub url: String,
    /// The most connections open at once.
    #[serde(default = "default_pool_size")]
    pub pool_size: usize,
    /// How many audit batches are written at the same time.
    #[serde(default = "default_audit_writers")]
    pub audit_writers: usize,
    /// How long to wait at startup for Postgres to accept connections, in seconds.
    #[serde(default = "default_startup_wait")]
    pub startup_wait_seconds: u64,
    /// The most connections open at once for charging cost reports. They are a pool of their
    /// own, so a burst of checks cannot keep cost reports from being charged, and the other way
    /// round.
    #[serde(default = "default_charge_pool_size")]
    pub charge_pool_size: usize,
}

fn default_pool_size() -> usize {
    48
}

fn default_audit_writers() -> usize {
    4
}

fn default_startup_wait() -> u64 {
    60
}

fn default_charge_pool_size() -> usize {
    4
}

impl Default for Database {
    fn default() -> Self {
        Self {
            url: String::new(),
            pool_size: default_pool_size(),
            audit_writers: default_audit_writers(),
            startup_wait_seconds: default_startup_wait(),
            charge_pool_size: default_charge_pool_size(),
        }
    }
}

/// Budgets: the time zone their periods follow, the budgets every new user, team, or
/// organization receives, and budgets given to named owners, both written at the first start. See
/// [`crate::budgets`].
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetSettings {
    /// The IANA time zone in which hours, days, weeks, and months start, and in which custom
    /// periods' `start` is read. Every instance must use the same one. After a change, a period
    /// whose start moves to another moment begins again from zero; one whose start is the same
    /// moment in both zones keeps its spending.
    #[serde(default = "default_time_zone")]
    pub time_zone: String,
    /// The default budgets of new users, teams, and organizations, written at the first start.
    pub defaults: Option<Vec<BudgetEntry>>,
    /// Budgets of named users, teams, and organizations, added at the first start if the owner
    /// has no budget with the same period yet. Existing budgets are never changed.
    #[serde(default)]
    pub initial: Vec<BudgetEntry>,
}

fn default_time_zone() -> String {
    "UTC".to_owned()
}

impl Default for BudgetSettings {
    fn default() -> Self {
        Self {
            time_zone: default_time_zone(),
            defaults: None,
            initial: Vec::new(),
        }
    }
}

/// One budget in the settings file.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BudgetEntry {
    /// `user`, `team`, or `organization`.
    pub owner: String,
    /// The owner's id: `issuer#subject` for a user, the team or organization name otherwise.
    /// Only for initial budgets; defaults apply to every new owner of their kind.
    pub id: Option<String>,
    /// `hour`, `day`, `week`, `month`, or `custom`.
    pub period: String,
    /// The most that may be spent in each period, in dollars, as text such as `"5.00"`.
    pub limit: String,
    /// For a custom period only: its length, such as `"6h"`, `"90m"`, or `"1h 30m"`.
    pub length: Option<String>,
    /// For a custom period only: when one of its periods starts, as a local time in
    /// `time_zone` such as `"2026-01-01T09:00:00"`, or with its offset from UTC such as
    /// `"2026-01-01T09:00:00-05:00"`.
    pub start: Option<String>,
}

/// Which signed-in callers the gateway check accepts.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignIn {
    /// Required when the admin API or MCP is enabled.
    pub model_resource: Option<String>,
    /// The public MCP URL, shared by every tool and server behind the gateway.
    pub mcp_resource: Option<String>,
    /// Issuer-specific token types and additional model audience identifiers.
    #[serde(default)]
    pub issuers: Vec<Issuer>,
    /// Which token claims name the caller's user, team,
    /// organization, and roles.
    #[serde(default)]
    pub claims: Claims,
    /// The token claims that grant a role in the admin interface. Empty by default: no claim
    /// grants anything unless it is listed here.
    #[serde(default)]
    pub admin_claims: Vec<AdminClaim>,
}

/// One token claim value that grants an admin interface role to tokens of one issuer.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AdminClaim {
    /// The issuer, exactly as in the token's `iss` claim.
    pub issuer: String,
    /// The claim's name, such as `roles`.
    pub claim: String,
    /// The value that grants the role: the claim's text, or one entry of a list.
    pub value: String,
    /// The role granted.
    pub role: AdminRole,
    /// For a team lead, the teams whose data the role reads. A team lead's mapping names either
    /// its teams or a [`team_claim`](Self::team_claim); no other role's mapping has either.
    #[serde(default)]
    pub teams: Option<Vec<String>>,
    /// For a team lead, the claim of the person's token whose values (its text, or each entry of
    /// its list) are the teams the role reads.
    #[serde(default)]
    pub team_claim: Option<String>,
}

impl AdminClaim {
    /// A mapping granting `role` to tokens of `issuer` whose `claim` holds `value`, with no team
    /// scope.
    pub fn new(issuer: &str, claim: &str, value: &str, role: AdminRole) -> Self {
        Self {
            issuer: issuer.to_owned(),
            claim: claim.to_owned(),
            value: value.to_owned(),
            role,
            teams: None,
            team_claim: None,
        }
    }
}

/// A role in the admin interface. A person may hold several, granted by several mappings, and
/// holds every permission any of them grants (see [`crate::admin::operations`]).
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AdminRole {
    /// May read everything and change nothing.
    Viewer,
    /// May read and make changes.
    Admin,
    /// An agent: a program whose permissions are the permission sets a platform admin grants it
    /// (see [`crate::admin::agents`]), never the actions reserved for people.
    Agent,
    /// Reads the spending, budgets, requests and refusals of the teams its mapping names, and
    /// changes nothing.
    TeamLead,
    /// Reads spending of everything, prices, and exports, and changes nothing.
    FinanceViewer,
    /// Reads their own usage, budgets and requests.
    Developer,
}

impl AdminRole {
    /// Every role.
    pub const ALL: [Self; 6] = [
        Self::Admin,
        Self::Viewer,
        Self::FinanceViewer,
        Self::TeamLead,
        Self::Developer,
        Self::Agent,
    ];

    /// The role's name, as the settings, the database and the API write it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Viewer => "viewer",
            Self::Agent => "agent",
            Self::TeamLead => "team_lead",
            Self::FinanceViewer => "finance_viewer",
            Self::Developer => "developer",
        }
    }

    /// The role named `name`, if there is one.
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|role| role.name() == name)
    }
}

/// Top-level claim names shared across issuers.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Claims {
    /// The user within the issuer; the caller is `issuer#<this claim>`.
    #[serde(default = "default_user_claim")]
    pub user: String,
    #[serde(default = "default_team_claim")]
    pub team: String,
    #[serde(default = "default_organization_claim")]
    pub organization: String,
    /// Only strings in a flat list grant roles.
    #[serde(default = "default_roles_claim")]
    pub roles: String,
}

fn default_user_claim() -> String {
    "sub".to_owned()
}

fn default_team_claim() -> String {
    "team".to_owned()
}

fn default_organization_claim() -> String {
    "organization".to_owned()
}

fn default_roles_claim() -> String {
    "roles".to_owned()
}

impl Default for Claims {
    fn default() -> Self {
        Self {
            user: default_user_claim(),
            team: default_team_claim(),
            organization: default_organization_claim(),
            roles: default_roles_claim(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Issuer {
    /// The issuer, exactly as in the token's `iss` claim.
    pub issuer: String,
    /// Extra identifiers for the model API.
    #[serde(default, deserialize_with = "audience_list")]
    pub audiences: Vec<String>,
    /// Extra identifiers for MCP, beside the MCP URL. The same identifier can also be listed for
    /// the model API, for a provider that issues one audience for everything a client does.
    #[serde(default, deserialize_with = "audience_list")]
    pub mcp_audiences: Vec<String>,
    /// Claims a token of this issuer must hold to be used for MCP, each with the value it must
    /// hold. For an issuer whose ID tokens have the audience and type of its access tokens: an ID
    /// token lacks the access token's scope. Empty by default, which checks nothing more.
    #[serde(default)]
    pub mcp_required_claims: BTreeMap<String, String>,
    /// The token types (`typ` header) accepted from this issuer.
    #[serde(default = "default_token_types")]
    pub token_types: Vec<String>,
    /// Accept tokens without a `typ` header from this issuer.
    #[serde(default)]
    pub accept_untyped: bool,
}

fn default_token_types() -> Vec<String> {
    DEFAULT_TOKEN_TYPES.map(str::to_owned).to_vec()
}

/// What decides whether a signed-in caller may use a model: the Cedar policy service unless
/// the settings say otherwise, so that nothing is allowed that its rules do not allow.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(try_from = "PolicySettings")]
pub enum Policy {
    /// Every signed-in caller may use every model in a group. It must be chosen explicitly,
    /// because it allows more than a real policy would; it suits tests and trying things out.
    /// Written with braces so that settings of another policy given with it are refused.
    AllowSignedIn {},
    /// Ask the Cedar policy service over AuthZEN on every check.
    Cedar(CedarSettings),
}

impl Default for Policy {
    fn default() -> Self {
        Self::Cedar(CedarSettings::default())
    }
}

/// `[policy]` as written: its settings beside its kind, which is Cedar when left out.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicySettings {
    #[serde(default)]
    kind: PolicyKind,
    url: Option<String>,
    timeout_ms: Option<u64>,
    tool_call_timeout_ms: Option<u64>,
    tool_list_timeout_ms: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum PolicyKind {
    AllowSignedIn,
    #[default]
    Cedar,
}

/// What `[policy]` says when settings of the Cedar policy come with another kind.
const ONLY_CEDAR_SETTINGS: &str = "policy.kind \"allow-signed-in\" takes no other policy setting: \
                                   remove policy.url and the policy time limits, or set \
                                   policy.kind to \"cedar\"";

impl TryFrom<PolicySettings> for Policy {
    type Error = &'static str;

    fn try_from(settings: PolicySettings) -> Result<Self, Self::Error> {
        let PolicySettings {
            kind,
            url,
            timeout_ms,
            tool_call_timeout_ms,
            tool_list_timeout_ms,
        } = settings;
        match kind {
            PolicyKind::AllowSignedIn => {
                if url.is_some()
                    || timeout_ms.is_some()
                    || tool_call_timeout_ms.is_some()
                    || tool_list_timeout_ms.is_some()
                {
                    return Err(ONLY_CEDAR_SETTINGS);
                }
                Ok(Self::AllowSignedIn {})
            }
            PolicyKind::Cedar => {
                let default = CedarSettings::default();
                Ok(Self::Cedar(CedarSettings {
                    url: url.unwrap_or(default.url),
                    timeout_ms: timeout_ms.unwrap_or(default.timeout_ms),
                    tool_call_timeout_ms: tool_call_timeout_ms
                        .unwrap_or(default.tool_call_timeout_ms),
                    tool_list_timeout_ms: tool_list_timeout_ms
                        .unwrap_or(default.tool_list_timeout_ms),
                }))
            }
        }
    }
}

/// The longest time limit for one question to the policy service, in milliseconds. It is
/// well inside the time agentgateway allows a check, because the budget and the audit record
/// still need time after the policy answers.
pub const MAX_POLICY_TIMEOUT_MS: u64 = 250;

/// Where the Cedar policy service is, and how long to wait for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CedarSettings {
    /// `http://host:port` of the policy service, on a private network: no path, user name,
    /// password, query, or fragment. Only plain HTTP is supported.
    pub url: String,
    /// How long to wait for each answer before refusing the request, in milliseconds.
    pub timeout_ms: u64,
    /// How long to wait for the answer about one MCP tool call, in milliseconds. It is longer than
    /// `timeout_ms` because the question carries the arguments, which can be megabytes.
    pub tool_call_timeout_ms: u64,
    /// How long the answers about all the tools of one MCP tool list may take together, in
    /// milliseconds.
    pub tool_list_timeout_ms: u64,
}

impl Default for CedarSettings {
    fn default() -> Self {
        Self {
            url: DEFAULT_POLICY_URL.to_owned(),
            timeout_ms: 150,
            tool_call_timeout_ms: 1_500,
            tool_list_timeout_ms: 5_000,
        }
    }
}

impl CedarSettings {
    /// The policy service's URL, checked.
    pub fn url(&self) -> Result<reqwest::Url, Error> {
        // The parser's message can quote the URL, so it is not passed on.
        let url =
            reqwest::Url::parse(&self.url).map_err(|_| "policy.url is not a valid http:// URL")?;
        if url.scheme() != "http" {
            return Err(
                "policy.url must start with http://; the policy service is reached over plain \
                 HTTP on a private network"
                    .into(),
            );
        }
        if url.host_str().is_none_or(str::is_empty)
            || !url.username().is_empty()
            || url.password().is_some()
            || !matches!(url.path(), "" | "/")
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(
                "policy.url must be http://host:port only, without a path, user name, password, \
                 query, or fragment"
                    .into(),
            );
        }
        Ok(url)
    }
}

/// The MCP servers behind the gateway: the limits for tool lists and calls, and how tools are
/// reviewed.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpSettings {
    /// The most tools one answer to a tool list may hold.
    pub max_tools_per_list: usize,
    /// The largest message the MCP hook takes from the gateway, in bytes: a tool list, or a tool
    /// call with its arguments.
    pub max_message_bytes: usize,
    pub tool_reviews: ToolReviewSettings,
}

impl Default for McpSettings {
    fn default() -> Self {
        Self {
            max_tools_per_list: 10_000,
            // The example gateway passes on 16 MiB at most; the rest is room for what it adds.
            max_message_bytes: 17 * 1024 * 1024,
            tool_reviews: ToolReviewSettings::default(),
        }
    }
}

/// How strictly tool definitions are reviewed (see [`crate::mcp::reviews`]). An admin can choose
/// other modes while the service runs; those are kept in the database and come before these.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolReviewSettings {
    /// The mode of every server without one of its own: `record` when left out.
    pub mode: Option<ReviewMode>,
    /// The modes of single servers, by the target name agentgateway gives them.
    #[serde(default)]
    pub servers: BTreeMap<String, ReviewMode>,
}

/// What review does with a new or changed tool definition.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReviewMode {
    /// Definitions are not recorded, and no decision applies.
    Off,
    /// Definitions are recorded for review and stay usable unless a person rejects them.
    #[default]
    Record,
    /// New tools and changed behaviour wait for approval.
    Require,
}

impl ReviewMode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Record => "record",
            Self::Require => "require",
        }
    }

    pub fn named(name: &str) -> Option<Self> {
        [Self::Off, Self::Record, Self::Require]
            .into_iter()
            .find(|mode| mode.name() == name)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Log {
    /// `error`, `warn`, `info`, `debug`, or `trace`.
    #[serde(default = "default_log_level")]
    pub level: String,
}

fn default_log_level() -> String {
    "info".to_owned()
}

impl Default for Log {
    fn default() -> Self {
        Self {
            level: default_log_level(),
        }
    }
}

impl Config {
    /// Reads and checks the settings: the file at `path`, if one is given, and the environment
    /// variables of this process.
    pub fn load(path: Option<&Path>) -> Result<Self, Error> {
        let text = path.map(read_file).transpose()?;
        Self::from_sources(path.zip(text.as_deref()), std::env::vars_os())
    }

    /// Parses and checks settings written in TOML, without any environment variable.
    pub fn parse(text: &str) -> Result<Self, Error> {
        Self::from_sources(Some((Path::new(""), text)), std::iter::empty())
    }

    /// Parses and checks the settings of `file` (its path and text), if there is one, with the
    /// `environment` variables over them.
    pub fn from_sources(
        file: Option<(&Path, &str)>,
        environment: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Result<Self, Error> {
        let variables = Variables::read(environment)?;
        // The file is read on its own first, so a mistake in it is reported with its place.
        let alone: Option<Self> = file
            .map(|(path, text)| {
                toml::from_str(text).map_err(|error| {
                    let error = describe_toml(text, &error);
                    if path.as_os_str().is_empty() {
                        error
                    } else {
                        format!("{}: {error}", path.display()).into()
                    }
                })
            })
            .transpose()?;
        let password_in_file = alone.as_ref().is_some_and(|config| {
            config
                .database_url()
                .is_ok_and(|url| url.get_password().is_some())
        });
        let mut overridden = Vec::new();
        let mut config = match alone {
            Some(config) if variables.is_empty() => config,
            _ => {
                let mut table: toml::Table = match file {
                    Some((_, text)) => {
                        toml::from_str(text).map_err(|error| describe_toml(text, &error))?
                    }
                    None => toml::Table::new(),
                };
                overridden = variables.overlay(&mut table);
                toml::Value::Table(table)
                    .try_into()
                    .map_err(|error: toml::de::Error| {
                        // Each source was accepted on its own, so this is a combination of
                        // them: name the variables that are part of it.
                        let (reason, section) = if error.message().starts_with(ONLY_CEDAR_SETTINGS)
                        {
                            (ONLY_CEDAR_SETTINGS, "policy.")
                        } else {
                            (
                                "the settings file and the environment variables do not go \
                                     together",
                                "",
                            )
                        };
                        format!("{reason} (variables given: {})", variables.given(section))
                    })?
            }
        };
        // A password in the file is refused even where a variable replaces its URL.
        if password_in_file && overridden.contains(&"database.url") {
            return Err(format!(
                "the settings file's database.url must not contain a password, even where \
                 {} replaces it; set {DATABASE_PASSWORD_ENV} instead",
                variable("database.url")
            )
            .into());
        }
        config.sources = Sources {
            file: file
                .map(|(path, _)| path.to_owned())
                .filter(|path| !path.as_os_str().is_empty()),
            overridden,
            unknown: variables.unknown,
        };
        config.finish().map_err(|error| {
            let message = name_variables(&error.to_string());
            match &config.sources.file {
                Some(file) => format!("{}: {message}", file.display()),
                None => message,
            }
        })?;
        Ok(config)
    }

    /// What an operator should know about where the settings came from: each setting given both
    /// in the file and in the environment, and each variable that is not a setting.
    pub fn source_warnings(&self) -> Vec<String> {
        let overridden = self
            .sources
            .overridden
            .iter()
            .map(|path| format!("{} wins over the settings file's {path}", variable(path)));
        let unknown = self
            .sources
            .unknown
            .iter()
            .map(|name| format!("{name} is not a setting and is ignored"));
        overridden.chain(unknown).collect()
    }

    /// Logs where the settings came from, with [`Config::source_warnings`].
    pub fn report_sources(&self) {
        match &self.sources.file {
            Some(file) => tracing::info!(
                file = %file.display(),
                "settings from the file and environment variables"
            ),
            None => tracing::info!("no settings file: settings from environment variables"),
        }
        for warning in self.source_warnings() {
            tracing::warn!("{warning}");
        }
    }

    /// Checks the settings and completes those that follow from others.
    fn finish(&mut self) -> Result<(), Error> {
        if self.database.url.is_empty() {
            return Err(missing("database.url"));
        }
        if let Some(model) = &self.sign_in.model_resource {
            check_resource("sign_in.model_resource", model)?;
        }
        if let Some(mcp) = &self.sign_in.mcp_resource {
            check_resource("sign_in.mcp_resource", mcp)?;
            let model = self.sign_in.model_resource.as_ref().ok_or(
                "sign_in.mcp_resource needs sign_in.model_resource: set it to the public model URL",
            )?;
            if mcp == model
                || self
                    .sign_in
                    .issuers
                    .iter()
                    .any(|issuer| issuer.audiences.contains(mcp))
                || self.admin.as_ref().is_some_and(|admin| {
                    mcp == &admin.resource
                        || admin
                            .issuers
                            .iter()
                            .any(|issuer| issuer.audiences.contains(mcp))
                })
            {
                return Err(
                    "sign_in.mcp_resource is also a model or admin audience: give MCP a URL of \
                     its own. To accept a model or admin audience for MCP as well, list it in the \
                     issuer's mcp_audiences"
                        .into(),
                );
            }
        } else {
            let unused = |setting: &str| {
                format!(
                    "{setting} needs sign_in.mcp_resource: set it to the public MCP URL, or \
                     remove the setting"
                )
            };
            for (index, issuer) in self.sign_in.issuers.iter().enumerate() {
                for (name, set) in [
                    ("mcp_audiences", !issuer.mcp_audiences.is_empty()),
                    (
                        "mcp_required_claims",
                        !issuer.mcp_required_claims.is_empty(),
                    ),
                ] {
                    if set {
                        return Err(unused(&format!("sign_in.issuers[{index}].{name}")).into());
                    }
                }
            }
        }
        if let Some(admin) = &mut self.admin {
            if admin.resource.is_empty() {
                return Err(missing("admin.resource"));
            }
            check_resource("admin.resource", &admin.resource)?;
            // Also without admin issuers: a model token that names the admin URL is refused.
            if self.sign_in.model_resource.as_ref() == Some(&admin.resource)
                || self
                    .sign_in
                    .issuers
                    .iter()
                    .any(|i| i.audiences.contains(&admin.resource))
            {
                return Err(
                    "admin.resource cannot be a model audience: it must differ from \
                     sign_in.model_resource and every audience of sign_in.issuers"
                        .into(),
                );
            }
            for issuer in &mut admin.issuers {
                // Admins' tokens are kept apart from callers' by their audiences.
                let model = self
                    .sign_in
                    .model_resource
                    .as_ref()
                    .ok_or("admin.issuers requires sign_in.model_resource")?;
                issuer.audiences.push(admin.resource.clone());
                if issuer.audiences.contains(model)
                    || self.sign_in.issuers.iter().any(|other| {
                        other.issuer == issuer.issuer
                            && other.audiences.iter().any(|a| issuer.audiences.contains(a))
                    })
                {
                    return Err(
                        "model and admin audiences overlap for the same issuer: keep \
                                sign_in.model_resource and admin.resource, and the audiences of \
                                sign_in.issuers and admin.issuers, apart"
                            .into(),
                    );
                }
            }
        }
        self.check()
    }

    fn check(&self) -> Result<(), Error> {
        let url = self.database_url()?;
        if url.get_password().is_some() {
            return Err(format!(
                "database.url must not contain a password; set {DATABASE_PASSWORD_ENV} instead"
            )
            .into());
        }
        if self.database.pool_size == 0 || self.database.audit_writers == 0 {
            return Err("database.pool_size and database.audit_writers must be at least 1".into());
        }
        if self.database.charge_pool_size == 0 {
            return Err("database.charge_pool_size must be at least 1".into());
        }
        if self.database.audit_writers >= self.database.pool_size {
            return Err(
                "database.audit_writers must be smaller than database.pool_size, so checks and \
                 charges still get connections"
                    .into(),
            );
        }
        self.model_routes()?;
        if let Some(voice) = &self.live_voice {
            voice.checked()?;
        }
        if let Policy::Cedar(cedar) = &self.policy {
            cedar.url()?;
            if !(1..=MAX_POLICY_TIMEOUT_MS).contains(&cedar.timeout_ms) {
                return Err(format!(
                    "policy.timeout_ms must be from 1 to {MAX_POLICY_TIMEOUT_MS}, within \
                     the per-check time allowance"
                )
                .into());
            }
            if cedar.tool_call_timeout_ms == 0 || cedar.tool_list_timeout_ms == 0 {
                return Err(
                    "policy.tool_call_timeout_ms and policy.tool_list_timeout_ms must be at least 1"
                        .into(),
                );
            }
        }
        if self.mcp.max_tools_per_list == 0 || self.mcp.max_message_bytes == 0 {
            return Err(
                "mcp.max_tools_per_list and mcp.max_message_bytes must be at least 1".into(),
            );
        }
        let claims = &self.sign_in.claims;
        for (setting, name) in [
            ("sign_in.claims.user", &claims.user),
            ("sign_in.claims.team", &claims.team),
            ("sign_in.claims.organization", &claims.organization),
            ("sign_in.claims.roles", &claims.roles),
        ] {
            if name.is_empty() {
                return Err(format!("{setting}: a claim name is empty").into());
            }
        }
        for (index, issuer) in self.sign_in.issuers.iter().enumerate() {
            if self.sign_in.issuers[..index]
                .iter()
                .any(|other| other.issuer == issuer.issuer)
            {
                return Err("duplicate sign_in issuer".into());
            }
            if !issuer.audiences.is_empty() && self.sign_in.model_resource.is_none() {
                return Err("model audiences require sign_in.model_resource".into());
            }
            if issuer.issuer.is_empty() {
                return Err(format!("sign_in.issuers[{index}]: the issuer is empty").into());
            }
            // Issuers are URLs. Requiring that keeps a token user's id (`issuer#subject`) from
            // ever taking the form of a key's (`key:<name>`).
            if !crate::check::identity::is_http_url(&issuer.issuer) {
                return Err(format!(
                    "sign_in.issuers[{index}]: the issuer must be an http or https URL with a host and no query or fragment"
                )
                .into());
            }
            if issuer
                .mcp_required_claims
                .iter()
                .any(|(name, value)| name.is_empty() || value.is_empty())
            {
                return Err(format!(
                    "sign_in.issuers[{index}].mcp_required_claims: give each claim a name and the \
                     value it must hold, such as {{ scope = \"tools\" }}"
                )
                .into());
            }
            if issuer.token_types.is_empty() && !issuer.accept_untyped {
                return Err(format!(
                    "sign_in.issuers[{index}]: the issuer accepts no token at all"
                )
                .into());
            }
        }
        let mut lead_mappings = std::collections::HashSet::new();
        for (index, entry) in self.sign_in.admin_claims.iter().enumerate() {
            if entry.role == AdminRole::TeamLead
                && !lead_mappings.insert((&entry.issuer, &entry.claim, &entry.value))
            {
                return Err(format!("sign_in.admin_claims[{index}]: combine the teams for the same issuer, claim and value in one team lead mapping").into());
            }
            if !crate::check::identity::is_http_url(&entry.issuer) {
                return Err(format!(
                    "sign_in.admin_claims[{index}]: the issuer must be an http or https URL with a host and no query or fragment"
                )
                .into());
            }
            for (name, text) in [
                ("issuer", &entry.issuer),
                ("claim", &entry.claim),
                ("value", &entry.value),
            ] {
                crate::admin::roles::check_text(name, text)
                    .map_err(|error| format!("sign_in.admin_claims[{index}]: {error}"))?;
            }
            crate::admin::roles::check_scope(entry)
                .map_err(|error| format!("sign_in.admin_claims[{index}]: {error}"))?;
        }
        crate::budgets::Budgets::from_settings(&self.budgets)?;
        if let Some(reconciliation) = &self.reconciliation {
            reconciliation.checked()?;
        }
        self.retention.check()?;
        for (name, source) in &self.price_sources {
            source
                .checked(name)
                .map_err(|error| format!("price_sources.{name}: {error}"))?;
        }
        if let Some(admin) = &self.admin {
            self.check_admin(admin)?;
        }
        if self.log.level.parse::<tracing::Level>().is_err() {
            return Err("log.level must be error, warn, info, debug, or trace".into());
        }
        Ok(())
    }

    fn check_admin(&self, admin: &AdminSettings) -> Result<(), Error> {
        for (index, issuer) in admin.issuers.iter().enumerate() {
            if !crate::check::identity::is_http_url(&issuer.issuer) {
                return Err(format!(
                    "admin.issuers[{index}]: the issuer must be an http or https URL with a host and no query or fragment"
                )
                .into());
            }
            if admin.issuers[..index]
                .iter()
                .any(|other| other.issuer == issuer.issuer)
            {
                return Err(format!("admin.issuers[{index}]: the issuer is listed twice").into());
            }
            issuer
                .jwks_url()
                .map_err(|error| format!("admin.issuers[{index}]: {error}"))?;
        }
        // A claim from an issuer whose tokens are never verified could grant nothing; listing one
        // is a mistake.
        for (index, entry) in self.sign_in.admin_claims.iter().enumerate() {
            if !admin
                .issuers
                .iter()
                .any(|issuer| issuer.issuer == entry.issuer)
            {
                return Err(format!(
                    "sign_in.admin_claims[{index}]: the issuer is not in admin.issuers, so its \
                     tokens are not accepted by the admin interface"
                )
                .into());
            }
        }
        if let Some(sign_in) = &admin.browser_sign_in {
            sign_in.check(admin)?;
        }
        Ok(())
    }

    /// The database connection settings, without a password.
    pub fn database_url(&self) -> Result<tokio_postgres::Config, Error> {
        self.database
            .url
            .parse::<tokio_postgres::Config>()
            // The parser's message can quote the URL, so it is not passed on.
            .map_err(|_| "database.url is not a valid postgres:// URL".into())
    }

    /// The database connection settings, with the password from [`DATABASE_PASSWORD_ENV`] if it
    /// is set.
    pub fn database_connection(&self) -> Result<tokio_postgres::Config, Error> {
        let mut url = self.database_url()?;
        match std::env::var(DATABASE_PASSWORD_ENV) {
            Ok(password) => {
                url.password(password);
            }
            Err(std::env::VarError::NotPresent) => {}
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(format!("{DATABASE_PASSWORD_ENV} is not valid text").into());
            }
        }
        Ok(url)
    }

    /// Each model's server group, checked: names are non-empty and at most [`MAX_NAME_BYTES`]
    /// long, without control characters, quotes, or backslashes; group names are also printable
    /// ASCII without spaces (a group name becomes a header value that routes match exactly); and
    /// no model is in two groups.
    pub fn model_routes(&self) -> Result<HashMap<String, String>, Error> {
        let mut routes = HashMap::new();
        for (group, models) in &self.model_groups {
            if !is_plain_name(group) {
                return Err(format!(
                    "model_groups: a group name must be 1 to {MAX_NAME_BYTES} printable ASCII \
                     characters without spaces, quotes, or backslashes"
                )
                .into());
            }
            for model in models {
                if !is_model_name(model) {
                    return Err(format!(
                        "model_groups: model names must be 1 to {MAX_NAME_BYTES} bytes without \
                         control characters, quotes, or backslashes"
                    )
                    .into());
                }
                if routes.insert(model.clone(), group.clone()).is_some() {
                    return Err("model_groups: a model is listed in two groups, or twice".into());
                }
            }
        }
        if routes.len() > MAX_MODELS {
            return Err(format!("model_groups: at most {MAX_MODELS} models may be listed").into());
        }
        Ok(routes)
    }
}

impl Listen {
    /// The address the running service answers `GET /readyz` on, from the settings file at
    /// `path` and the environment. Nothing else of either is checked: the running service keeps
    /// its settings when an edit to the file is not valid, so such an edit must not make the
    /// health check fail.
    pub fn http_address(
        path: Option<&Path>,
        environment: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Result<SocketAddr, Error> {
        #[derive(Deserialize)]
        struct Settings {
            #[serde(default)]
            listen: Listen,
        }
        let mut listen = match path {
            Some(path) => {
                toml::from_str::<Settings>(&read_file(path)?)
                    .map_err(|_| "the settings file's [listen] section cannot be read")?
                    .listen
            }
            None => Listen::default(),
        };
        let name = variable("listen.http");
        if let Some((_, value)) = environment
            .into_iter()
            .find(|(key, value)| key.to_str() == Some(&name) && !value.is_empty())
        {
            listen.http = value
                .to_str()
                .and_then(|text| text.parse().ok())
                .ok_or_else(|| format!("{name}: invalid value for listen.http"))?;
        }
        Ok(listen.http)
    }
}

fn read_file(path: &Path) -> Result<String, Error> {
    std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()).into())
}

/// A description of a settings file error: where it is (line and column) and a fixed category. The parser's own message is never
/// shown, because it can quote the file's text or the value it rejects, and the line could hold a
/// secret pasted by mistake.
fn describe_toml(text: &str, error: &toml::de::Error) -> Error {
    let message = error.message();
    // The parser's message is only classified, never shown.
    let category = if message == EMPTY_AUDIENCE {
        // A fixed text of this file, which quotes nothing.
        EMPTY_AUDIENCE
    } else if message.starts_with(ONLY_CEDAR_SETTINGS) {
        ONLY_CEDAR_SETTINGS
    } else if message.starts_with("unknown field") {
        "unknown setting"
    } else if message.starts_with("missing field") {
        "missing setting"
    } else if message.starts_with("invalid type") {
        "wrong type"
    } else if message.starts_with("invalid value")
        || message.starts_with("unknown variant")
        || message.starts_with("invalid length")
    {
        "invalid value"
    } else {
        "invalid syntax"
    };
    let mut place = Vec::new();
    if let Some(span) = error.span() {
        let start = span.start.min(text.len());
        let before = text.get(..start).unwrap_or_default();
        let line = before.matches('\n').count() + 1;
        let column = before
            .rsplit('\n')
            .next()
            .map_or(0, |part| part.chars().count())
            + 1;
        place.push(format!("line {line}, column {column}"));
    }
    if place.is_empty() {
        category.into()
    } else {
        format!("{}: {category}", place.join(", ")).into()
    }
}

/// A group name: printable ASCII without spaces, quotes, or backslashes.
pub(crate) fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b'"' && byte != b'\\')
}

/// A model name: no control characters, quotes, or backslashes, which no model name needs. JSON
/// writes each of them as an escape of up to six bytes, so leaving them out keeps the policy
/// service's batch request for every model within its size limit (a behaviour test checks the
/// largest one).
pub(crate) fn is_model_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && !name
            .chars()
            .any(|character| character.is_control() || matches!(character, '"' | '\\'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::environment::{Form, SETTINGS};

    const MINIMAL: &str = r#"
        [database]
        url = "postgres://companion@db:5432/companion"

        [model_groups]
        group-a = ["model-a", "model-b"]
        group-k = ["fraud-detector"]

        [policy]
        kind = "allow-signed-in"
    "#;

    #[test]
    fn a_minimal_file_gets_safe_defaults() {
        let config = Config::parse(MINIMAL).expect("valid");
        assert_eq!(config.listen.checks, "127.0.0.1:9000".parse().unwrap());
        assert_eq!(
            config.listen.cost_reports,
            "127.0.0.1:4317".parse().unwrap()
        );
        assert_eq!(config.listen.http, "127.0.0.1:9100".parse().unwrap());
        assert_eq!(config.database.pool_size, 48);
        assert_eq!(config.policy, Policy::AllowSignedIn {});
        let routes = config.model_routes().expect("routes");
        assert_eq!(routes["model-b"], "group-a");
        assert_eq!(routes["fraud-detector"], "group-k");
        assert!(config.sign_in.issuers.is_empty());
        assert_eq!(config.sign_in.claims.organization, "organization");
        assert_eq!(config.sign_in.claims.user, "sub");
        assert!(
            config.sign_in.admin_claims.is_empty(),
            "no claim grants admin rights by default"
        );
    }

    #[test]
    fn tool_definitions_are_recorded_unless_a_mode_says_otherwise() {
        let reviews = |settings: &str| {
            Config::parse(&format!("{MINIMAL}\n{settings}")).map(|config| config.mcp.tool_reviews)
        };
        assert_eq!(
            reviews("").expect("valid").mode.unwrap_or_default(),
            ReviewMode::Record
        );
        let chosen = reviews(
            "[mcp.tool_reviews]\nmode = \"off\"\n\
             [mcp.tool_reviews.servers]\npayments = \"require\"",
        )
        .expect("valid");
        assert_eq!(chosen.mode, Some(ReviewMode::Off));
        assert_eq!(chosen.servers["payments"], ReviewMode::Require);
        assert!(reviews("[mcp.tool_reviews]\nmode = \"strict\"").is_err());
    }

    #[test]
    fn admin_claims_name_an_issuer_a_claim_a_value_and_a_role() {
        let entry = |issuer: &str, claim: &str, value: &str, role: &str| {
            format!(
                "{MINIMAL}\n[[sign_in.admin_claims]]\nissuer = \"{issuer}\"\nclaim = \"{claim}\"\n\
                 value = \"{value}\"\nrole = \"{role}\"\n"
            )
        };
        let config = Config::parse(&entry("https://issuer", "roles", "gateway-admin", "admin"))
            .expect("valid");
        assert_eq!(
            config.sign_in.admin_claims,
            vec![AdminClaim::new(
                "https://issuer",
                "roles",
                "gateway-admin",
                AdminRole::Admin
            )]
        );
        let viewer =
            Config::parse(&entry("https://issuer", "groups", "auditors", "viewer")).expect("valid");
        assert_eq!(viewer.sign_in.admin_claims[0].role, AdminRole::Viewer);
        for broken in [
            entry("https://issuer", "roles", "gateway-admin", "owner"),
            entry("apikey:blue", "roles", "gateway-admin", "admin"),
            entry("https://issuer", "", "gateway-admin", "admin"),
            entry("https://issuer", "roles", "", "admin"),
            // Longer than the role mappings table stores, so it could not be seeded.
            entry("https://issuer", "roles", &"x".repeat(513), "admin"),
        ] {
            assert!(Config::parse(&broken).is_err(), "{broken}");
        }
    }

    /// The settings of a gateway whose issuer lists `mcp_audiences`.
    fn mcp_settings(sign_in: &str, issuer: &str) -> String {
        format!(
            r#"{MINIMAL}
            [sign_in]
            model_resource = "https://models"
            {sign_in}
            [[sign_in.issuers]]
            issuer = "https://issuer"
            audiences = ["shared-id"]
            {issuer}
            [admin]
            resource = "https://admin"
            [[admin.issuers]]
            issuer = "https://issuer"
            jwks_url = "https://issuer/keys"
            audiences = ["admin-id"]
        "#
        )
    }

    const MCP_URL: &str = r#"mcp_resource = "https://gateway/mcp""#;

    #[test]
    fn one_audience_can_serve_models_and_mcp_where_it_is_listed_for_both() {
        use crate::check::identity::{Api, SignInRule};
        let accepted = |issuer: &str, token_issuer: &str, aud: serde_json::Value| {
            let config = Config::parse(&mcp_settings(MCP_URL, issuer)).expect("settings");
            let rule = SignInRule::from_config(&config);
            [Api::Model, Api::Admin, Api::Mcp]
                .map(|api| rule.valid_audience(token_issuer, Some(&aud), api))
        };
        let id = || serde_json::json!("shared-id");
        // Listed for models only: models only.
        assert_eq!(accepted("", "https://issuer", id()), [true, false, false]);
        let both = r#"mcp_audiences = ["shared-id", "tools-id"]"#;
        assert_eq!(accepted(both, "https://issuer", id()), [true, false, true]);
        assert_eq!(
            accepted(both, "https://issuer", serde_json::json!("tools-id")),
            [false, false, true]
        );
        // The list belongs to one issuer.
        assert_eq!(accepted(both, "https://other", id()), [false, false, false]);
        // The admin audience counts for MCP only when the operator lists it there.
        let admin = || serde_json::json!("admin-id");
        assert_eq!(
            accepted(both, "https://issuer", admin()),
            [false, true, false]
        );
        assert_eq!(
            accepted(r#"mcp_audiences = ["admin-id"]"#, "https://issuer", admin()),
            [false, true, true]
        );
    }

    #[test]
    fn a_mistake_in_the_mcp_sign_in_settings_says_what_to_change() {
        let error = |text: &str| Config::parse(text).expect_err("a mistake").to_string();
        for (sign_in, issuer, expected) in [
            (
                "",
                r#"mcp_audiences = ["shared-id"]"#,
                "sign_in.issuers[0].mcp_audiences needs sign_in.mcp_resource",
            ),
            (
                "",
                r#"mcp_required_claims = { scope = "tools" }"#,
                "sign_in.issuers[0].mcp_required_claims needs sign_in.mcp_resource",
            ),
            (
                MCP_URL,
                r#"mcp_required_claims = { scope = "" }"#,
                "give each claim a name and the value it must hold",
            ),
            (
                MCP_URL,
                r#"mcp_audiences = [""]"#,
                "list at least one identifier and leave none empty, or remove the setting",
            ),
            (
                r#"mcp_resource = "https://models""#,
                "",
                "give MCP a URL of its own",
            ),
        ] {
            let error = error(&mcp_settings(sign_in, issuer));
            assert!(error.contains(expected), "{error}");
        }
        let without_model = mcp_settings(MCP_URL, "").replace("model_resource", "# ");
        let error = error(&without_model);
        assert!(error.contains("set it to the public model URL"), "{error}");
    }

    #[test]
    fn each_api_accepts_its_url_and_only_its_own_issuer_aliases() {
        use crate::check::identity::Api;
        let text = format!(
            r#"{MINIMAL}
            [sign_in]
            model_resource = "https://models"
            mcp_resource = "https://gateway/mcp"
            [[sign_in.issuers]]
            issuer = "https://issuer"
            audiences = ["model-id"]
            [admin]
            resource = "https://admin"
            [[admin.issuers]]
            issuer = "https://issuer"
            jwks_url = "https://issuer/keys"
            audiences = ["admin-id"]
        "#
        );
        let config = Config::parse(&text).expect("separate audiences");
        let rule = crate::check::identity::SignInRule::from_config(&config);
        let cases: [(serde_json::Value, &[Api]); 15] = [
            (serde_json::json!("https://models"), &[Api::Model]),
            (serde_json::json!("https://admin"), &[Api::Admin]),
            (serde_json::json!("https://gateway/mcp"), &[Api::Mcp]),
            (
                serde_json::json!(["https://gateway/mcp", "account"]),
                &[Api::Mcp],
            ),
            (serde_json::json!(["model-id", "account"]), &[Api::Model]),
            (serde_json::json!("admin-id"), &[Api::Admin]),
            (serde_json::json!(["admin-id", "model-id"]), &[]),
            (serde_json::json!(["https://admin", "https://models"]), &[]),
            // A token that names MCP is for MCP, whatever else it names, and still works for
            // models. The admin API stays separate from both.
            (
                serde_json::json!(["https://models", "https://gateway/mcp"]),
                &[Api::Model, Api::Mcp],
            ),
            (
                serde_json::json!(["model-id", "https://gateway/mcp"]),
                &[Api::Model, Api::Mcp],
            ),
            (
                serde_json::json!(["https://admin", "https://gateway/mcp"]),
                &[Api::Mcp],
            ),
            (
                serde_json::json!(["admin-id", "https://gateway/mcp"]),
                &[Api::Mcp],
            ),
            (
                serde_json::json!(["admin-id", "model-id", "https://gateway/mcp"]),
                &[Api::Mcp],
            ),
            (serde_json::json!(["model-id", 1]), &[]),
            (serde_json::json!(null), &[]),
        ];
        for (aud, allowed) in cases {
            for api in [Api::Model, Api::Admin, Api::Mcp] {
                assert_eq!(
                    rule.valid_audience("https://issuer", Some(&aud), api),
                    allowed.contains(&api),
                    "{aud} for {api:?}"
                );
            }
        }
        let both = serde_json::json!(["https://models", "https://admin"]);
        assert!(!rule.valid_audience("https://other", Some(&both), Api::Model));
        assert!(!rule.valid_audience(
            "https://other",
            Some(&serde_json::json!("model-id")),
            Api::Model
        ));
        for overlap in ["https://models", "https://admin"] {
            assert!(Config::parse(&text.replace("https://gateway/mcp", overlap)).is_err());
        }
        for id in ["model-id", "admin-id"] {
            assert!(Config::parse(&text.replace(id, "https://gateway/mcp")).is_err());
        }
        for bad in [
            "invalid",
            "https://models?q",
            "https://user@models",
            "https://models#x",
        ] {
            assert!(Config::parse(&text.replace("https://models", bad)).is_err());
        }
    }

    #[test]
    fn the_admin_interface_is_off_unless_configured_and_needs_verifiable_issuers() {
        assert!(Config::parse(MINIMAL).expect("valid").admin.is_none());
        let admin = |issuer: &str| {
            format!(
                "{MINIMAL}\n[sign_in]\nmodel_resource = 'https://models'\n[admin]\nresource = 'https://admin'\n[[admin.issuers]]\n{issuer}\n\
                 [[sign_in.admin_claims]]\nissuer = \"https://issuer\"\nclaim = \"roles\"\n\
                 value = \"gateway-admin\"\nrole = \"admin\"\n"
            )
        };
        let valid = "issuer = \"https://issuer\"\njwks_url = \"https://issuer/keys\"\n\
                     audiences = [\"gateway\"]";
        // Plain http only with the demo opt-in.
        let http = valid.replace("https://issuer/keys", "http://issuer/keys");
        let error = Config::parse(&admin(&http)).expect_err("http").to_string();
        assert!(error.contains("allow_insecure_http_for_demo"), "{error}");
        let demo = Config::parse(&admin(&format!(
            "{http}\nallow_insecure_http_for_demo = true"
        )))
        .expect("http with the demo opt-in");
        assert!(demo.admin.expect("admin").issuers[0].allow_insecure_http_for_demo);
        let config = Config::parse(&admin(valid)).expect("valid");
        let settings = config.admin.expect("admin settings");
        assert_eq!(settings.listen, "127.0.0.1:9200".parse().unwrap());
        assert_eq!(settings.issuers[0].audiences, ["gateway", "https://admin"]);
        assert!(Config::parse(&admin(valid).replace("https://models", "https://admin")).is_err());
        let aliases = format!(
            "{}\n[[sign_in.issuers]]\nissuer = 'https://issuer'\naudiences = ['gateway']",
            admin(valid)
        );
        assert!(Config::parse(&aliases).is_err());
        assert!(Config::parse(&aliases.replace("['gateway']", "['model-id']")).is_ok());
        for broken in [
            valid.replace("https://issuer/keys", "ftp://issuer/keys"),
            valid.replace(
                "https://issuer/keys",
                "https://someone:FakeSecret123@issuer/keys",
            ),
            valid.replace("https://issuer/keys", "not a url FakeSecret123"),
            valid.replace("[\"gateway\"]", "[]"),
            valid.replace("[\"gateway\"]", "[\"\"]"),
            valid.replace("issuer = \"https://issuer\"", "issuer = \"apikey:blue\""),
            // The admin claim's issuer is then not one whose tokens are verified.
            valid.replace("issuer = \"https://issuer\"", "issuer = \"https://other\""),
            format!("{valid}\n[[admin.issuers]]\n{valid}"),
        ] {
            let error = Config::parse(&admin(&broken))
                .expect_err(&broken)
                .to_string();
            assert!(!error.contains("FakeSecret123"), "{error}");
        }
        let no_issuers = format!(
            "{MINIMAL}\n[sign_in]\nmodel_resource = 'https://models'\n[admin]\nresource = 'https://admin'\nissuers = []\n"
        );
        Config::parse(&no_issuers).expect("API keys sign in without an issuer");
    }

    #[test]
    fn without_an_identity_provider_the_admin_interface_needs_only_its_address() {
        let admin = |resource: &str, more: &str| {
            Config::parse(&format!(
                "{MINIMAL}\n[admin]\nresource = '{resource}'\n{more}"
            ))
        };
        let origin = |config: Config| config.admin.expect("admin").public_origin();
        assert_eq!(
            origin(admin("https://admin.example.test/api", "").expect("valid")),
            "https://admin.example.test"
        );
        // A model token that named the admin URL would be refused, so the two stay apart.
        let shared = Config::parse(&format!(
            "{MINIMAL}\n[sign_in]\nmodel_resource = 'https://admin.example.test'\n\
             [admin]\nresource = 'https://admin.example.test'\n"
        ))
        .expect_err("the admin URL is the model URL");
        assert!(shared.to_string().contains("model audience"), "{shared}");
        // The address and session lifetimes can be set without naming a provider.
        let sign_in = "[admin.browser_sign_in]\npublic_url = 'http://localhost:9200'\n\
                       idle_minutes = 5\n";
        let config = admin("https://admin.example.test", sign_in).expect("valid");
        let settings = config.admin.as_ref().expect("admin");
        let browser = settings.browser_sign_in.as_ref().expect("set");
        assert_eq!(browser.provider(), None);
        assert_eq!((browser.idle_minutes, browser.max_hours), (5, 12));
        assert_eq!(settings.public_origin(), "http://localhost:9200");
        // Naming only a part of a provider is a mistake.
        for part in [
            "issuer = 'https://issuer'",
            "client_id = 'dashboard'",
            "display_name = 'Example ID'",
            "additional_scopes = ['profile']",
        ] {
            let error = admin("https://admin", &format!("{sign_in}{part}\n")).expect_err(part);
            assert!(error.to_string().contains("together"), "{part}: {error}");
        }
        for broken in ["public_url = 'http://admin.example.test'", "max_hours = 0"] {
            let text = match broken.starts_with("public_url") {
                true => format!("[admin.browser_sign_in]\n{broken}\n"),
                false => format!("{sign_in}{broken}\n"),
            };
            assert!(admin("https://admin", &text).is_err(), "{broken}");
        }
    }

    #[test]
    fn browser_sign_in_names_its_address_its_provider_and_session_lifetimes() {
        let admin = |issuer: &str, sign_in: &str| {
            format!(
                "{MINIMAL}\n[sign_in]\nmodel_resource = 'https://models'\n[admin]\n\
                 resource = 'https://admin'\n[[admin.issuers]]\n{issuer}\n\
                 [admin.browser_sign_in]\n{sign_in}\n"
            )
        };
        let issuer = "issuer = \"https://issuer\"\njwks_url = \"https://issuer/keys\"";
        let valid = "public_url = \"https://admin.example.test\"\nissuer = \"https://issuer\"\n\
                     client_id = \"dashboard\"\ndisplay_name = \"Example ID\"";
        let config = Config::parse(&admin(issuer, valid)).expect("valid");
        let sign_in = config
            .admin
            .expect("admin")
            .browser_sign_in
            .expect("browser sign-in");
        assert_eq!((sign_in.idle_minutes, sign_in.max_hours), (30, 12));
        assert_eq!(sign_in.public_origin(), "https://admin.example.test");
        assert_eq!(
            sign_in.callback_url(),
            "https://admin.example.test/auth/callback"
        );
        assert_eq!(sign_in.scope(), "openid");
        let longer =
            format!("{valid}\nidle_minutes = 5\nmax_hours = 24\nadditional_scopes = ['profile']");
        let config = Config::parse(&admin(issuer, &longer)).expect("valid");
        let sign_in = config.admin.expect("admin").browser_sign_in.expect("set");
        assert_eq!((sign_in.idle_minutes, sign_in.max_hours), (5, 24));
        assert_eq!(sign_in.scope(), "openid profile");
        // A plain http provider only with its issuer's demo opt-in.
        let http_issuer = "issuer = \"http://issuer\"\njwks_url = \"http://issuer/keys\"\n\
                           allow_insecure_http_for_demo = true";
        let http = valid.replace("https://issuer", "http://issuer");
        assert!(Config::parse(&admin(http_issuer, &http)).is_ok());
        assert!(
            Config::parse(&admin(
                &http_issuer.replace("allow_insecure_http_for_demo = true", ""),
                &http
            ))
            .is_err()
        );
        // Plain http only at the computer itself, where browsers keep a Secure cookie from it.
        for local in [
            "http://127.0.0.1:9200",
            "http://localhost:9200",
            "http://[::1]:9200",
        ] {
            let local = valid.replace("https://admin.example.test", local);
            assert!(Config::parse(&admin(issuer, &local)).is_ok(), "{local}");
        }
        for broken in [
            valid.replace("https://admin.example.test", "http://admin.example.test"),
            valid.replace(
                "https://admin.example.test",
                "https://admin.example.test/sub",
            ),
            valid.replace(
                "https://admin.example.test",
                "https://admin.example.test/?a=b",
            ),
            valid.replace("https://admin.example.test", "ftp://admin.example.test"),
            valid.replace("https://admin.example.test", "not a url"),
            valid.replace("issuer = \"https://issuer\"", "issuer = \"https://other\""),
            valid.replace("\"dashboard\"", "\" \""),
            valid.replace("\"Example ID\"", "\"\""),
            valid.replace("\"Example ID\"", &format!("\"{}\"", "x".repeat(101))),
            format!("{valid}\nidle_minutes = 0"),
            format!("{valid}\nmax_hours = 0"),
            format!("{valid}\nmax_hours = 721"),
            format!("{valid}\nclient_secret = \"FakeSecret123\""),
        ] {
            let error = Config::parse(&admin(issuer, &broken))
                .expect_err(&broken)
                .to_string();
            assert!(!error.contains("FakeSecret123"), "{error}");
        }
    }

    #[test]
    fn claim_names_can_be_changed() {
        let text = format!("{MINIMAL}\n[sign_in.claims]\norganization = \"org\"\n");
        let config = Config::parse(&text).expect("valid");
        assert_eq!(config.sign_in.claims.organization, "org");
        assert_eq!(config.sign_in.claims.team, "team");
        let empty = format!("{MINIMAL}\n[sign_in.claims]\nteam = \"\"\n");
        assert!(Config::parse(&empty).is_err());
    }

    #[test]
    fn allowing_every_signed_in_caller_must_be_chosen_explicitly() {
        let without_policy = MINIMAL.replace("[policy]\n        kind = \"allow-signed-in\"", "");
        let config = Config::parse(&without_policy).expect("valid");
        assert_eq!(config.policy, Policy::Cedar(CedarSettings::default()));
        let unknown = MINIMAL.replace("allow-signed-in", "allow-everyone");
        assert!(Config::parse(&unknown).is_err());
        let extra = MINIMAL.replace(
            "kind = \"allow-signed-in\"",
            "kind = \"allow-signed-in\"\nurl = \"http://cedar-pdp:8180\"",
        );
        let error = Config::parse(&extra).expect_err("settings of another policy are refused");
        assert!(error.to_string().contains("policy.url"), "{error}");
    }

    #[test]
    fn the_cedar_policy_needs_a_plain_http_url_and_a_short_time_limit() {
        let cedar = |policy: &str| {
            MINIMAL.replace(
                "[policy]\n        kind = \"allow-signed-in\"",
                &format!("[policy]\nkind = \"cedar\"\n{policy}"),
            )
        };
        let config = Config::parse(&cedar("url = \"http://cedar-pdp:8180\"")).expect("valid");
        assert_eq!(
            config.policy,
            Policy::Cedar(CedarSettings {
                url: "http://cedar-pdp:8180".to_owned(),
                timeout_ms: 150,
                tool_call_timeout_ms: 1_500,
                tool_list_timeout_ms: 5_000,
            })
        );
        let config = Config::parse(&cedar("url = \"http://10.0.0.5:8180/\"\ntimeout_ms = 250"))
            .expect("valid");
        assert!(matches!(
            config.policy,
            Policy::Cedar(CedarSettings {
                timeout_ms: 250,
                tool_call_timeout_ms: 1_500,
                tool_list_timeout_ms: 5_000,
                ..
            })
        ));
        // Without an address, the policy service's own default on this machine.
        let config = Config::parse(&cedar("")).expect("valid");
        assert_eq!(config.policy, Policy::Cedar(CedarSettings::default()));
        for broken in [
            "url = \"https://cedar-pdp:8180\"",
            "url = \"http://cedar-pdp:8180/access\"",
            "url = \"http://someone:FakeSecret123@cedar-pdp:8180\"",
            "url = \"http://cedar-pdp:8180?x=1\"",
            "url = \"not a url\"",
            "url = \"http://cedar-pdp:8180\"\ntimeout_ms = 0",
            "url = \"http://cedar-pdp:8180\"\ntimeout_ms = 300",
            "url = \"http://cedar-pdp:8180\"\ntool_call_timeout_ms = 0",
            "url = \"http://cedar-pdp:8180\"\ntool_list_timeout_ms = 0",
            "url = \"http://cedar-pdp:8180\"\ntimeuot_ms = 100",
        ] {
            let error = Config::parse(&cedar(broken)).expect_err(broken).to_string();
            assert!(!error.contains("FakeSecret123"), "{error}");
        }
    }

    #[test]
    fn budgets_default_to_utc_with_stored_defaults_kept() {
        let config = Config::parse(MINIMAL).expect("valid");
        assert_eq!(config.budgets.time_zone, "UTC");
        assert_eq!(config.budgets.defaults, None);
        assert!(config.budgets.initial.is_empty());
        assert_eq!(config.database.charge_pool_size, 4);
        let text = format!(
            "{MINIMAL}\n[budgets]\ntime_zone = \"Europe/Berlin\"\ndefaults = []\n\
             [[budgets.initial]]\nowner = \"team\"\nid = \"blue\"\nperiod = \"custom\"\n\
             limit = \"2\"\nlength = \"6h\"\nstart = \"2026-01-01T06:00:00\"\n"
        );
        let config = Config::parse(&text).expect("valid");
        assert_eq!(config.budgets.defaults, Some(Vec::new()));
        assert_eq!(config.budgets.initial[0].length.as_deref(), Some("6h"));
        let broken = text.replace("Europe/Berlin", "Europe/Nowhere");
        let error = Config::parse(&broken).expect_err("refused").to_string();
        assert!(error.starts_with("budgets.time_zone"), "{error}");
        let misspelt = text.replace("length =", "lenght =");
        assert!(Config::parse(&misspelt).is_err());
        let no_pool = MINIMAL.replace(
            "url = \"postgres://companion@db:5432/companion\"",
            "url = \"postgres://companion@db:5432/companion\"\ncharge_pool_size = 0",
        );
        assert!(Config::parse(&no_pool).is_err());
    }

    #[test]
    fn no_more_models_than_one_policy_batch_holds_are_accepted() {
        let names = |count: usize| {
            (0..count)
                .map(|index| format!("\"model-{index}\""))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let with = |count: usize| {
            MINIMAL.replace(
                r#"group-a = ["model-a", "model-b"]"#,
                &format!("group-a = [{}]", names(count)),
            )
        };
        // The KServe group's model counts too.
        assert!(Config::parse(&with(MAX_MODELS - 1)).is_ok());
        let error = Config::parse(&with(MAX_MODELS))
            .expect_err("too many")
            .to_string();
        assert!(error.contains("at most"), "{error}");
    }

    #[test]
    fn removed_settings_are_refused_as_unknown() {
        for section in [
            "[prices]\nfile = \"/etc/prices.toml\"",
            "[realtime]\nendpoint = \"ws://x\"\nmodel = \"m\"",
        ] {
            let error = Config::parse(&format!("{MINIMAL}\n{section}\n")).expect_err(section);
            assert!(error.to_string().ends_with("unknown setting"), "{error}");
        }
    }

    #[test]
    fn team_lead_mappings_name_their_teams_or_a_team_claim_and_no_other_role_does() {
        let entry = |role: &str, scope: &str| {
            format!(
                "{MINIMAL}\n[[sign_in.admin_claims]]\nissuer = \"https://issuer\"\nclaim = \"roles\"\n\
                 value = \"x\"\nrole = \"{role}\"\n{scope}\n"
            )
        };
        let named =
            Config::parse(&entry("team_lead", "teams = [\"blue\", \"green\"]")).expect("valid");
        assert_eq!(named.sign_in.admin_claims[0].role, AdminRole::TeamLead);
        assert_eq!(
            named.sign_in.admin_claims[0].teams,
            Some(vec!["blue".to_owned(), "green".to_owned()])
        );
        let claimed = Config::parse(&entry("team_lead", "team_claim = \"team\"")).expect("valid");
        assert_eq!(
            claimed.sign_in.admin_claims[0].team_claim.as_deref(),
            Some("team")
        );
        for role in ["finance_viewer", "developer"] {
            Config::parse(&entry(role, "")).expect("valid");
        }
        for broken in [
            entry("team_lead", ""),
            entry("team_lead", "teams = []"),
            entry("team_lead", "teams = [\"blue\"]\nteam_claim = \"team\""),
            entry("team_lead", "teams = [\"\"]"),
            entry("viewer", "teams = [\"blue\"]"),
            entry("developer", "team_claim = \"team\""),
        ] {
            assert!(Config::parse(&broken).is_err(), "{broken}");
        }
    }

    #[test]
    fn retention_defaults_and_refuses_a_detail_window_under_two_days() {
        let defaults = Config::parse(MINIMAL).expect("valid");
        assert_eq!(
            defaults.retention,
            crate::rollups::RetentionSettings::default()
        );
        let set = Config::parse(&format!(
            "{MINIMAL}\n[retention]\ndetail_days = 3\nmonthly_months = 60\n"
        ))
        .expect("valid");
        assert_eq!(set.retention.detail_days, 3);
        assert_eq!(set.retention.daily_months, 14);
        assert_eq!(set.retention.monthly_months, 60);
        assert!(Config::parse(&format!("{MINIMAL}\n[retention]\ndetail_days = 1\n")).is_err());
    }

    #[test]
    fn the_first_slice_example_settings_are_valid() {
        let config = Config::parse(include_str!("../../../examples/companion/companion.toml"))
            .expect("the example settings are valid");
        let budgets = crate::budgets::Budgets::from_settings(&config.budgets).expect("budgets");
        assert_eq!(budgets.initial.len(), 1);
        assert_eq!(budgets.initial[0].limit_nanos, 1_000_000_000);
        assert_eq!(budgets.defaults, None);
        assert!(matches!(config.policy, Policy::Cedar(_)));
        let routes = config.model_routes().expect("routes");
        assert_eq!(routes["general-chat"], "general");
        assert_eq!(routes["general-embed"], "general");
        assert_eq!(routes["fraud-detector"], "kserve-fraud");
        // The example shows the reconciliation commented out: its gateways depend on the
        // deployment.
        assert!(config.reconciliation.is_none());
        let admin = config.admin.expect("the example has an admin interface");
        assert_eq!(admin.listen, "0.0.0.0:9200".parse().unwrap());
        assert_eq!(config.sign_in.admin_claims.len(), 3);
        assert_eq!(config.sign_in.admin_claims[2].role, AdminRole::Agent);
    }

    #[test]
    fn a_password_in_the_file_is_refused_without_repeating_it() {
        let with_password = MINIMAL.replace("companion@db", "companion:hunter2@db");
        let error = Config::parse(&with_password)
            .expect_err("refused")
            .to_string();
        assert!(error.contains(DATABASE_PASSWORD_ENV), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
        let broken = MINIMAL.replace("postgres://companion@db:5432/companion", "nonsense:x:y@");
        let error = Config::parse(&broken).expect_err("refused").to_string();
        assert!(!error.contains("nonsense"), "{error}");
    }

    #[test]
    fn errors_name_the_place_and_rule_but_never_the_text_or_values() {
        for (broken, place) in [
            // An unterminated string on a line holding something secret-looking.
            (
                MINIMAL.replace(
                    "url = \"postgres://companion@db:5432/companion\"",
                    "url = \"postgres://companion:FakeSecret123@db",
                ),
                "line 3",
            ),
            // A value of the wrong kind.
            (
                MINIMAL.replace(
                    "url = \"postgres://companion@db:5432/companion\"",
                    "url = \"postgres://companion@db/companion\"\npool_size = \"FakeSecret123\"",
                ),
                "line 4",
            ),
            (
                MINIMAL.replace(
                    "url = \"postgres://companion@db:5432/companion\"",
                    "url = \"postgres://companion@db/companion\"\npool_size = -98765",
                ),
                "line 4",
            ),
            // A value with an escaped quote inside it.
            (
                MINIMAL.replace(
                    "url = \"postgres://companion@db:5432/companion\"",
                    "url = \"postgres://companion@db/companion\"\npool_size = \"Fake\\\"Secret123\"",
                ),
                "line 4",
            ),
            // An unterminated value that contains an escaped quote.
            (
                MINIMAL.replace(
                    "url = \"postgres://companion@db:5432/companion\"",
                    "url = \"postgres://companion:Fake\\\"Secret123@db",
                ),
                "line 3",
            ),
        ] {
            let error = Config::parse(&broken).expect_err("refused").to_string();
            assert!(!error.contains("FakeSecret123"), "{error}");
            assert!(!error.contains("Secret123"), "{error}");
            assert!(!error.contains("98765"), "{error}");
            assert!(!error.contains("postgres://"), "{error}");
            assert!(error.contains(place), "{error}");
        }
        let wrong_type = MINIMAL.replace(
            "url = \"postgres://companion@db:5432/companion\"",
            "url = \"postgres://companion@db/companion\"\npool_size = \"many\"",
        );
        assert_eq!(
            Config::parse(&wrong_type).expect_err("refused").to_string(),
            "line 4, column 13: wrong type"
        );
        // A bracketed line inside a multi-line string, then a wrong type: only the place and
        // the category are reported.
        let bracketed = MINIMAL
            .replace(
                "[policy]",
                "[log]\nlevel = \"\"\"\n[FakeSecret123]\nx\"\"\"\n\n[policy]",
            )
            .replace(
                "url = \"postgres://companion@db:5432/companion\"",
                "url = \"postgres://companion@db/companion\"\npool_size = \"many\"",
            );
        let error = Config::parse(&bracketed).expect_err("refused").to_string();
        assert_eq!(error, "line 4, column 13: wrong type");
        let unknown = format!("{MINIMAL}\n[log]\nlevle = \"debug\"\n");
        let error = Config::parse(&unknown).expect_err("refused").to_string();
        assert!(
            error.ends_with(": unknown setting") && !error.contains("levle"),
            "{error}"
        );
        let missing = format!("{MINIMAL}\n[[sign_in.issuers]]\naccept_untyped = true\n");
        let error = Config::parse(&missing).expect_err("refused").to_string();
        assert!(error.ends_with("missing setting"), "{error}");
        let twice = MINIMAL.replace("[\"fraud-detector\"]", "[\"fraud-detector\", \"model-a\"]");
        let error = Config::parse(&twice).expect_err("refused").to_string();
        assert!(
            !error.contains("model-a") && !error.contains("group-"),
            "{error}"
        );
    }

    #[test]
    fn unknown_settings_are_refused() {
        let misspelt = format!("{MINIMAL}\n[log]\nlevle = \"debug\"\n");
        assert!(Config::parse(&misspelt).is_err());
    }

    #[test]
    fn a_model_in_two_groups_or_an_unroutable_group_name_is_refused() {
        let twice = MINIMAL.replace("[\"fraud-detector\"]", "[\"fraud-detector\", \"model-a\"]");
        assert!(Config::parse(&twice).is_err());
        let spaced = MINIMAL.replace("group-k =", "\"group k\" =");
        assert!(Config::parse(&spaced).is_err());
        let empty_model = MINIMAL.replace("[\"fraud-detector\"]", "[\"\"]");
        assert!(Config::parse(&empty_model).is_err());
        // Written as TOML escapes: a tab, an escape character, DEL, a quote, and a backslash in a
        // model name; a quote and a backslash in a group name.
        for model in [
            r"fraud\tdetector",
            r"fraud\u001b",
            r"fraud\u007f",
            r#"fraud\"x"#,
            r"fraud\\x",
        ] {
            let text = MINIMAL.replace("\"fraud-detector\"", &format!("\"{model}\""));
            assert!(Config::parse(&text).is_err(), "{model}");
        }
        for group in [r#""group\"k""#, r#""group\\k""#] {
            let text = MINIMAL.replace("group-k =", &format!("{group} ="));
            assert!(Config::parse(&text).is_err(), "{group}");
        }
        let unicode = MINIMAL.replace("\"fraud-detector\"", "\"détecteur-de-fraude\"");
        assert!(Config::parse(&unicode).is_ok(), "other characters are fine");
    }

    #[test]
    fn issuers_can_accept_other_token_types() {
        let text = format!(
            "{MINIMAL}\n[[sign_in.issuers]]\nissuer = \"https://legacy\"\naccept_untyped = true\n"
        );
        let config = Config::parse(&text).expect("valid");
        let issuer = &config.sign_in.issuers[0];
        assert_eq!(issuer.token_types, DEFAULT_TOKEN_TYPES.map(str::to_owned));
        assert!(issuer.accept_untyped);
        let none = format!(
            "{MINIMAL}\n[[sign_in.issuers]]\nissuer = \"https://legacy\"\ntoken_types = []\n"
        );
        assert!(Config::parse(&none).is_err());
    }

    #[test]
    fn issuers_must_be_urls_so_users_never_look_like_api_keys() {
        for issuer in [
            "apikey:blue",
            "legacy",
            "ftp://issuer",
            "https://",
            "http:///path",
            "https://:8080",
            "https://user@/x",
            "https://issuer#part",
            "https://issuer/?tenant=a",
        ] {
            let text = format!("{MINIMAL}\n[[sign_in.issuers]]\nissuer = \"{issuer}\"\n");
            let error = Config::parse(&text).expect_err(issuer).to_string();
            assert!(
                error.contains("must be an http or https URL"),
                "{issuer}: {error}"
            );
        }
    }

    #[test]
    fn audit_writers_leave_connections_for_checks() {
        let text = MINIMAL.replace(
            "url = \"postgres://companion@db:5432/companion\"",
            "url = \"postgres://companion@db:5432/companion\"\npool_size = 4\naudit_writers = 4",
        );
        assert!(Config::parse(&text).is_err());
    }

    fn variables(set: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        set.iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect()
    }

    /// The settings of `file`, if any, with these variables over them.
    fn with(file: Option<&str>, set: &[(&str, &str)]) -> Result<Config, Error> {
        Config::from_sources(
            file.map(|text| (Path::new("companion.toml"), text)),
            variables(set),
        )
    }

    fn refused(file: Option<&str>, set: &[(&str, &str)]) -> String {
        with(file, set).expect_err("refused").to_string()
    }

    const URL: (&str, &str) = (
        "COMPANION_DATABASE_URL",
        "postgres://companion@db:5432/companion",
    );

    #[test]
    fn a_deployment_without_an_identity_provider_needs_only_variables() {
        let config = with(
            None,
            &[URL, ("COMPANION_ADMIN_RESOURCE", "http://localhost:9200")],
        )
        .expect("enough to start");
        assert_eq!(config.database.url, URL.1);
        assert_eq!(config.database.pool_size, 48);
        assert_eq!(config.listen.http, "127.0.0.1:9100".parse().unwrap());
        assert!(config.model_groups.is_empty());
        assert!(config.model_routes().expect("no models").is_empty());
        assert_eq!(config.policy, Policy::Cedar(CedarSettings::default()));
        assert!(config.sign_in.issuers.is_empty());
        let admin = config.admin.expect("an admin interface");
        assert!(admin.issuers.is_empty());
        assert_eq!(admin.listen, "127.0.0.1:9200".parse().unwrap());
        assert_eq!(admin.public_origin(), "http://localhost:9200");
        // Without the address there is no admin interface, and the service still starts.
        assert!(with(None, &[URL]).expect("valid").admin.is_none());
    }

    #[test]
    fn a_variable_wins_over_the_file_and_is_reported() {
        let file = format!("{MINIMAL}\n[log]\nlevel = \"warn\"\n");
        let config = with(
            Some(&file),
            &[
                ("COMPANION_LOG_LEVEL", "debug"),
                ("COMPANION_DATABASE_POOL_SIZE", "7"),
                (
                    "COMPANION_DATABASE_URL",
                    "postgres://other@elsewhere/companion",
                ),
            ],
        )
        .expect("valid");
        assert_eq!(config.log.level, "debug");
        assert_eq!(config.database.pool_size, 7);
        assert_eq!(config.database.url, "postgres://other@elsewhere/companion");
        // The rest of the file stands.
        assert_eq!(config.model_groups.len(), 2);
        // Only the settings both give are reported: the file leaves pool_size out.
        assert_eq!(
            config.source_warnings(),
            [
                "COMPANION_DATABASE_URL wins over the settings file's database.url",
                "COMPANION_LOG_LEVEL wins over the settings file's log.level",
            ]
        );
        assert!(
            Config::parse(&file)
                .expect("valid")
                .source_warnings()
                .is_empty()
        );
    }

    #[test]
    fn variables_complete_what_the_file_leaves_out() {
        let file = "[admin]\nlisten = \"0.0.0.0:9200\"\n";
        let config = with(
            Some(file),
            &[URL, ("COMPANION_ADMIN_RESOURCE", "https://admin")],
        )
        .expect("valid");
        let admin = config.admin.expect("admin");
        assert_eq!(admin.resource, "https://admin");
        assert_eq!(admin.listen, "0.0.0.0:9200".parse().unwrap());
    }

    #[test]
    fn an_empty_variable_is_not_set() {
        let config = with(
            Some(MINIMAL),
            &[("COMPANION_DATABASE_URL", ""), ("COMPANION_LOG_LEVEL", "")],
        )
        .expect("valid");
        assert_eq!(
            config.database.url,
            "postgres://companion@db:5432/companion"
        );
        assert!(config.source_warnings().is_empty());
    }

    #[test]
    fn allowing_every_caller_in_the_environment_replaces_the_files_policy() {
        let file = MINIMAL.replace(
            "kind = \"allow-signed-in\"",
            "kind = \"cedar\"\nurl = \"http://cedar-pdp:8180\"",
        );
        let config =
            with(Some(&file), &[("COMPANION_POLICY_KIND", "allow-signed-in")]).expect("valid");
        assert_eq!(config.policy, Policy::AllowSignedIn {});
        let reported = ["COMPANION_POLICY_KIND wins over the settings file's policy.kind"];
        assert_eq!(config.source_warnings(), reported);
        // Also where the file's section leaves its kind out.
        let unnamed = file.replace("kind = \"cedar\"\n", "");
        let config = with(
            Some(&unnamed),
            &[("COMPANION_POLICY_KIND", "allow-signed-in")],
        )
        .expect("valid");
        assert_eq!(config.source_warnings(), reported);
        // A Cedar setting beside that choice is still a mistake, wherever it comes from.
        for (file, set) in [
            (
                Some(MINIMAL),
                vec![URL, ("COMPANION_POLICY_URL", "http://cedar-pdp:8180")],
            ),
            (
                None,
                vec![
                    URL,
                    ("COMPANION_POLICY_KIND", "allow-signed-in"),
                    ("COMPANION_POLICY_TIMEOUT_MS", "100"),
                ],
            ),
        ] {
            let error = refused(file, &set);
            // The variables that are part of the mistake, and no other.
            for name in [
                "COMPANION_POLICY_KIND",
                "COMPANION_POLICY_URL",
                "COMPANION_POLICY_TIMEOUT_MS",
            ] {
                let given = set.iter().any(|(given, _)| *given == name);
                assert_eq!(error.contains(name), given, "{name}: {error}");
            }
        }
    }

    #[test]
    fn a_setting_the_checks_refuse_is_reported_with_the_file_that_was_read() {
        let file = "[database]\npool_size = 0\n";
        let error = refused(Some(file), &[URL]);
        assert!(
            error.starts_with("companion.toml: database.pool_size"),
            "{error}"
        );
        // With no file there is none to name.
        let error = refused(None, &[URL, ("COMPANION_DATABASE_POOL_SIZE", "0")]);
        assert!(error.starts_with("database.pool_size"), "{error}");
    }

    #[test]
    fn a_password_in_the_file_is_refused_where_a_variable_replaces_the_url() {
        let file = "[database]\nurl = \"postgres://companion:FakeSecret123@db/companion\"\n";
        let error = refused(Some(file), &[URL]);
        assert!(error.contains("COMPANION_DATABASE_PASSWORD"), "{error}");
        assert!(!error.contains("FakeSecret123"), "{error}");
    }

    #[test]
    fn a_model_audience_given_to_the_admin_interface_too_is_named() {
        let file = "[[admin.issuers]]\nissuer = \"https://issuer\"\n\
                    jwks_url = \"https://issuer/keys\"\naudiences = [\"https://models\"]\n";
        let error = refused(
            Some(file),
            &[
                URL,
                ("COMPANION_SIGN_IN_MODEL_RESOURCE", "https://models"),
                ("COMPANION_ADMIN_RESOURCE", "https://admin"),
            ],
        );
        for name in [
            "COMPANION_SIGN_IN_MODEL_RESOURCE",
            "COMPANION_ADMIN_RESOURCE",
        ] {
            assert!(error.contains(name), "{name}: {error}");
        }
    }

    #[test]
    fn a_missing_setting_is_named_with_its_variable() {
        for (set, expected) in [
            (vec![], "COMPANION_DATABASE_URL"),
            (
                vec![URL, ("COMPANION_ADMIN_LISTEN", "127.0.0.1:9200")],
                "COMPANION_ADMIN_RESOURCE",
            ),
            (
                vec![
                    URL,
                    ("COMPANION_ADMIN_RESOURCE", "https://admin"),
                    ("COMPANION_ADMIN_BROWSER_SIGN_IN_IDLE_MINUTES", "5"),
                ],
                "COMPANION_ADMIN_BROWSER_SIGN_IN_PUBLIC_URL",
            ),
            (
                vec![URL, ("COMPANION_LIVE_VOICE_MODEL", "voice")],
                "COMPANION_LIVE_VOICE_ENDPOINT",
            ),
            (
                vec![URL, ("COMPANION_RECONCILIATION_INTERVAL_SECONDS", "15")],
                "COMPANION_RECONCILIATION_GATEWAYS",
            ),
            (
                vec![
                    URL,
                    ("COMPANION_SIGN_IN_MCP_RESOURCE", "https://gateway/mcp"),
                ],
                "COMPANION_SIGN_IN_MODEL_RESOURCE",
            ),
        ] {
            let error = refused(None, &set);
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }

    #[test]
    fn a_wrong_value_is_named_by_its_variable_and_never_repeated() {
        const SECRET: &str = "FakeSecret123";
        for name in [
            "COMPANION_LISTEN_HTTP",
            "COMPANION_DATABASE_POOL_SIZE",
            "COMPANION_ADMIN_MCP_AGENTS_ONLY",
            "COMPANION_POLICY_KIND",
            "COMPANION_MCP_TOOL_REVIEWS_MODE",
            "COMPANION_LIVE_VOICE_MAX_SECONDS",
            "COMPANION_ADMIN_LISTEN",
        ] {
            let error = refused(None, &[URL, (name, SECRET)]);
            assert!(error.starts_with(name), "{error}");
            assert!(!error.contains(SECRET), "{error}");
        }
        // Values that only the checks of the whole refuse.
        for (name, value) in [
            ("COMPANION_DATABASE_URL", "FakeSecret123"),
            (
                "COMPANION_DATABASE_URL",
                "postgres://companion:FakeSecret123@db/companion",
            ),
            (
                "COMPANION_POLICY_URL",
                "http://user:FakeSecret123@cedar:8180",
            ),
            ("COMPANION_POLICY_TIMEOUT_MS", "98765"),
            (
                "COMPANION_SIGN_IN_MODEL_RESOURCE",
                "https://u:FakeSecret123@models",
            ),
            ("COMPANION_BUDGETS_TIME_ZONE", "FakeSecret123"),
            ("COMPANION_LOG_LEVEL", "FakeSecret123"),
            ("COMPANION_DATABASE_AUDIT_WRITERS", "0"),
            ("COMPANION_RETENTION_DETAIL_DAYS", "1"),
        ] {
            let mut set = vec![(name, value)];
            if name != URL.0 {
                set.push(URL);
            }
            let error = refused(None, &set);
            assert!(error.contains(name), "{name}: {error}");
            assert!(!error.contains(SECRET), "{error}");
            assert!(!error.contains("98765"), "{error}");
        }
        // A mistake in the file is reported with its place, whatever the environment holds.
        let file = "[database]\npool_size = \"FakeSecret123\"\n";
        assert_eq!(
            refused(Some(file), &[URL]),
            "companion.toml: line 2, column 13: wrong type"
        );
    }

    #[test]
    fn every_variable_reaches_its_setting() {
        for (path, form) in SETTINGS {
            let value = match form {
                Form::Number => "3",
                Form::Switch => "true",
                Form::List => "a, b",
                Form::Text => match *path {
                    "policy.kind" => "cedar",
                    "mcp.tool_reviews.mode" => "require",
                    path if path.starts_with("listen.") || path == "admin.listen" => "127.0.0.1:1",
                    _ => "text",
                },
            };
            // Reading checks each value against the settings, so a path they do not have fails.
            let name = variable(path);
            Variables::read(variables(&[(&name, value)]))
                .unwrap_or_else(|error| panic!("{name}: {error}"));
        }
        let config = with(
            None,
            &[
                URL,
                (
                    "COMPANION_RECONCILIATION_GATEWAYS",
                    "http://a:15020/metrics, http://b:15020/metrics",
                ),
            ],
        )
        .expect("valid");
        assert_eq!(
            config.reconciliation.expect("set").gateways,
            ["http://a:15020/metrics", "http://b:15020/metrics"]
        );
    }

    #[test]
    fn variables_that_are_not_settings_are_noted_and_secrets_are_not() {
        let read = Variables::read(variables(&[
            ("COMPANION_LOG_LEVLE", "debug"),
            (DATABASE_PASSWORD_ENV, "x"),
            (SIGN_IN_CLIENT_SECRET_ENV, "x"),
            ("COMPANION_CONFIG", "companion.toml"),
            ("PATH", "/bin"),
        ]))
        .expect("read");
        assert_eq!(read.unknown, ["COMPANION_LOG_LEVLE"]);
    }

    #[test]
    fn the_readiness_address_comes_from_the_environment_before_the_file() {
        let address = |set: &[(&str, &str)]| Listen::http_address(None, variables(set));
        assert_eq!(address(&[]).unwrap(), "127.0.0.1:9100".parse().unwrap());
        assert_eq!(
            address(&[("COMPANION_LISTEN_HTTP", "0.0.0.0:9999")]).unwrap(),
            "0.0.0.0:9999".parse().unwrap()
        );
        let error = address(&[("COMPANION_LISTEN_HTTP", "nonsense")]).unwrap_err();
        assert!(error.to_string().starts_with("COMPANION_LISTEN_HTTP"));
    }

    #[test]
    fn a_message_names_the_variables_of_the_settings_it_names() {
        assert_eq!(
            name_variables("database.url is wrong."),
            "database.url is wrong. (COMPANION_DATABASE_URL)"
        );
        for unchanged in [
            "sign_in.issuers[0].mcp_audiences needs something",
            "nothing.database.url and database.urls",
            "set COMPANION_DATABASE_URL for database.url",
        ] {
            assert_eq!(name_variables(unchanged), unchanged);
        }
    }

    #[test]
    fn the_guides_table_lists_every_variable() {
        let guide = include_str!("../README.md");
        let secrets = [DATABASE_PASSWORD_ENV, SIGN_IN_CLIENT_SECRET_ENV];
        for name in SETTINGS
            .iter()
            .map(|(path, _)| variable(path))
            .chain(secrets.map(str::to_owned))
        {
            assert!(
                guide
                    .lines()
                    .any(|line| line.starts_with('|') && line.contains(&format!("`{name}`"))),
                "{name} is missing from the settings table"
            );
        }
    }
}
