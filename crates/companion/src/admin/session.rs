//! Browser sessions, and the two ways of starting one: with an API key, and at the identity
//! provider with OpenID Connect's authorization code flow with PKCE, completed on the server.
//!
//! - **With a key.** The sign-in page ([`SIGN_IN_PATH`]) posts the key to [`KEY_PATH`] from a
//!   page of the admin interface; a form from another site is refused. A key that may be used and
//!   has a dashboard role starts a session, and the browser gets only the session cookie. The key
//!   is kept nowhere: the session holds the digest of its secret, which is what
//!   [`crate::keys`] stores. An unknown key and one that may not sign in get the same answer.
//! - **At the identity provider.** Where `admin.browser_sign_in` names one, a page load without a
//!   session sends the browser straight there ([`LOGIN_PATH`]): the companion reads the
//!   provider's settings from `<issuer>/.well-known/openid-configuration`, stores a random
//!   `state`, PKCE verifier and nonce in `oidc_logins` (only a digest of `state`), and redirects.
//!   A person already signed in at the provider comes back without typing anything. On the way
//!   back ([`CALLBACK_PATH`], at either instance) the companion takes the stored row, at most once
//!   and within 10 minutes, exchanges the code with its client secret and the verifier, and
//!   verifies the ID token (issuer, audience, signature with the keys of its `admin.issuers`
//!   entry, nonce and expiry). The access and refresh tokens are dropped unread: the companion
//!   calls nothing on the person's behalf.
//! - **Sessions.** The cookie, [`COOKIE`], holds 256 random bits from the operating system and is
//!   `HttpOnly`, `Secure`, `SameSite=Lax`, `Path=/`, with no domain. The `sessions` table holds
//!   its SHA-256 digest, what signed in, and a CSRF token, so a session works at both instances
//!   and survives a restart. A session ends after `idle_minutes` without use or `max_hours` after
//!   it began. What it may do is worked out on every request: from the stored claims and the
//!   current role mappings, or from the key as it is then. A key's session also ends when the key
//!   is revoked, blocked or expires, when the secret that started it stops, and when its
//!   dashboard role changes.
//! - **Changes.** A change made with a session must carry the session's CSRF token (the
//!   `X-CSRF-Token` header for the API, a form field for signing out) and an `Origin` equal to
//!   the public address; requests with a bearer token or a key do not use the cookie and need
//!   neither.
//! - **Signing out** ([`LOGOUT_PATH`]) deletes the session, so it ends at both instances and
//!   clears the cookie. A session started at the identity provider is then sent to the provider's
//!   `end_session_endpoint`, which returns the browser to [`SIGNED_OUT_PATH`]; a key's session
//!   goes there directly.
//!
//! Where there is an identity provider, the sign-in page appears only when asked for, after
//! signing out, when the provider cannot be reached, and when a sign-in fails. No token from the
//! provider and no key is ever put in a page, a URL or the log.

use axum::body::{Body, Bytes};
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use deadpool_postgres::Pool;
use http_body_util::Full;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio_postgres::Transaction;

use super::AdminState;
use super::auth::{Admin, Refused, Verifier};
use crate::config::BrowserSignIn;
use crate::keys;

/// How long sessions last where the settings give no `admin.browser_sign_in`.
const DEFAULT_IDLE_MINUTES: u32 = 30;
const DEFAULT_MAX_HOURS: u32 = 12;

/// The session cookie's name. The `__Host-` prefix makes browsers accept it only when it is
/// `Secure`, has `Path=/` and names no domain.
pub const COOKIE: &str = "__Host-agwp_session";

/// The cookie that ties a sign-in in progress to the browser that started it: it holds the
/// sign-in's `state`, and the return from the provider must carry both. Without it, a return
/// address taken from someone else's sign-in would sign this browser in as that person.
const LOGIN_COOKIE: &str = "__Host-agwp_login";

/// The header carrying the session's CSRF token with a change made through the API.
pub const CSRF_HEADER: &str = "x-csrf-token";

/// Starts a sign-in.
pub const LOGIN_PATH: &str = "/auth/login";
/// Where the identity provider returns browsers.
pub const CALLBACK_PATH: &str = "/auth/callback";
/// Signs out.
pub const LOGOUT_PATH: &str = "/auth/logout";
/// The sign-in page shown after signing out.
pub const SIGNED_OUT_PATH: &str = "/auth/signed-out";
/// The sign-in page.
pub const SIGN_IN_PATH: &str = "/auth/sign-in";
/// Where the sign-in page posts an API key.
pub const KEY_PATH: &str = "/auth/key";
/// The signed-in landing page.
pub const HOME_PATH: &str = "/dashboard";

/// How long a sign-in may take at the identity provider, in seconds.
const LOGIN_SECONDS: f64 = 600.0;

/// The largest answer read from the identity provider, in bytes.
const MAX_ANSWER_BYTES: usize = 256 * 1024;

/// The longest return path accepted, in bytes.
const MAX_RETURN_BYTES: usize = 512;

/// The largest sign-in or sign-out form accepted, in bytes.
const MAX_FORM_BYTES: usize = 4 * 1024;

/// Claims of the ID token not kept with the session: they only served its verification.
const DROPPED_CLAIMS: [&str; 3] = ["nonce", "at_hash", "c_hash"];

/// Whether a role mapping can match this claim value: text a mapping could hold, or a list
/// holding such text. Only such claims are kept with the session; others, such as an address
/// object or a long profile field, could grant no role.
fn grants_roles(value: &Value) -> bool {
    match value {
        Value::String(text) => mappable(text),
        Value::Array(values) => values
            .iter()
            .any(|value| value.as_str().is_some_and(mappable)),
        _ => false,
    }
}

/// Whether a role mapping could hold `text` as its value.
fn mappable(text: &str) -> bool {
    crate::admin::roles::check_text("value", text).is_ok()
}

/// Keep only text that can match a role. Leave the first position empty if its
/// original value was dropped. Only that position can identify a budget owner.
fn kept_for_roles(value: Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(
            values
                .into_iter()
                .enumerate()
                .filter_map(|(index, value)| {
                    if value.as_str().is_some_and(mappable) {
                        Some(value)
                    } else {
                        (index == 0).then_some(Value::Null)
                    }
                })
                .collect(),
        ),
        other => other,
    }
}

/// Browser sessions as configured, and the identity provider people also sign in with, if any.
#[derive(Debug)]
pub struct SignIn {
    /// The origin every sign-in and change must come from.
    origin: String,
    idle_minutes: u32,
    max_hours: u32,
    provider: Option<Oidc>,
}

/// The identity provider, with the client secret.
struct Oidc {
    issuer: String,
    client_id: String,
    display_name: String,
    scope: String,
    callback_url: String,
    client_secret: String,
    /// Whether the provider's addresses may be plain http (see `allow_insecure_http_for_demo`).
    allow_http: bool,
}

impl std::fmt::Debug for Oidc {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Oidc")
            .field("issuer", &self.issuer)
            .field("display_name", &self.display_name)
            .finish_non_exhaustive()
    }
}

impl SignIn {
    /// Browser sign-in of `config`'s admin interface, which must have one; reads the client
    /// secret if the settings name an identity provider.
    pub fn from_config(config: &crate::config::Config) -> Result<Self, crate::Error> {
        let admin = config
            .admin
            .as_ref()
            .ok_or("the settings have no admin interface")?;
        let browser = admin.browser_sign_in.as_ref();
        let provider = match browser.and_then(|settings| Some((settings, settings.provider()?))) {
            Some((settings, provider)) => Some(Oidc {
                issuer: provider.issuer.to_owned(),
                client_id: provider.client_id.to_owned(),
                display_name: provider.display_name.to_owned(),
                scope: settings.scope(),
                callback_url: settings.callback_url(),
                client_secret: BrowserSignIn::client_secret()?,
                allow_http: admin.issuers.iter().any(|issuer| {
                    issuer.issuer == provider.issuer && issuer.allow_insecure_http_for_demo
                }),
            }),
            None => None,
        };
        let sign_in = Self {
            origin: admin.public_origin(),
            idle_minutes: browser.map_or(DEFAULT_IDLE_MINUTES, |settings| settings.idle_minutes),
            max_hours: browser.map_or(DEFAULT_MAX_HOURS, |settings| settings.max_hours),
            provider,
        };
        if !reqwest::Url::parse(&sign_in.origin)
            .is_ok_and(|address| crate::config::keeps_secure_cookies(&address))
        {
            tracing::warn!(
                address = %sign_in.origin,
                "browsers keep the session cookie only from https, or from plain http on the \
                 computer itself, so signing in to the dashboard at this address will not work"
            );
        }
        Ok(sign_in)
    }

    /// The origin every change made with a session must come from.
    pub fn public_origin(&self) -> &str {
        &self.origin
    }

    /// Whether an identity provider signs people in too.
    pub fn has_provider(&self) -> bool {
        self.provider.is_some()
    }

    /// The sign-in pages load local dashboard assets. Forms go only to this
    /// address and, for signing out, the identity provider.
    fn page_policy(&self) -> String {
        let provider = self
            .provider
            .as_ref()
            .and_then(|provider| reqwest::Url::parse(&provider.issuer).ok())
            .map(|url| format!(" {}", url.origin().ascii_serialization()))
            .unwrap_or_default();
        format!(
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self'; font-src 'self'; form-action 'self'{provider}; base-uri 'none'; \
             frame-ancestors 'none'"
        )
    }

    /// The `Set-Cookie` of a new session holding `value`.
    fn session_cookie(&self, value: &str) -> String {
        format!(
            "{COOKIE}={value}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age={}",
            u64::from(self.max_hours) * 3600
        )
    }

    /// The idle time and the lifetime of a session, in seconds.
    fn lifetimes(&self) -> (f64, f64) {
        (
            f64::from(self.idle_minutes) * 60.0,
            f64::from(self.max_hours) * 3600.0,
        )
    }
}

impl Oidc {
    /// The provider's endpoints, read from its discovery document.
    async fn discover(&self, verifier: &Verifier) -> Result<Endpoints, crate::Error> {
        let address = format!(
            "{}/.well-known/openid-configuration",
            self.issuer.trim_end_matches('/')
        );
        let request = axum::http::Request::get(address.as_str())
            .header(header::ACCEPT, "application/json")
            .body(Full::default())?;
        let (status, body) = verifier.send(request, MAX_ANSWER_BYTES).await?;
        if !status.is_success() {
            return Err(format!("the discovery document answered {}", status.as_u16()).into());
        }
        let document: Value =
            serde_json::from_slice(&body).map_err(|_| "the discovery document is not JSON")?;
        if document.get("issuer").and_then(Value::as_str) != Some(self.issuer.as_str()) {
            return Err("the discovery document names another issuer".into());
        }
        let endpoint = |name: &str| -> Result<Option<reqwest::Url>, crate::Error> {
            let Some(text) = document.get(name).and_then(Value::as_str) else {
                return Ok(None);
            };
            let url = reqwest::Url::parse(text)
                .map_err(|_| format!("the discovery document's {name} is not a URL"))?;
            let allowed = url.scheme() == "https" || (self.allow_http && url.scheme() == "http");
            if !allowed || url.host_str().is_none_or(str::is_empty) || url.fragment().is_some() {
                return Err(format!(
                    "the discovery document's {name} is not an https URL with a host"
                )
                .into());
            }
            Ok(Some(url))
        };
        Ok(Endpoints {
            authorization: endpoint("authorization_endpoint")?
                .ok_or("the discovery document has no authorization_endpoint")?,
            token: endpoint("token_endpoint")?
                .ok_or("the discovery document has no token_endpoint")?,
            end_session: endpoint("end_session_endpoint")?,
        })
    }

    /// Exchanges `code` for an ID token at the token endpoint. Only the ID token is read.
    async fn exchange(
        &self,
        verifier: &Verifier,
        provider: &Endpoints,
        code: &str,
        code_verifier: &str,
    ) -> Result<String, crate::Error> {
        let form: String = form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "authorization_code")
            .append_pair("code", code)
            .append_pair("redirect_uri", &self.callback_url)
            .append_pair("code_verifier", code_verifier)
            .finish();
        // client_secret_basic: both parts form-encoded, then Base64 (RFC 6749, section 2.3.1).
        let credentials = format!(
            "{}:{}",
            form_urlencoded::byte_serialize(self.client_id.as_bytes()).collect::<String>(),
            form_urlencoded::byte_serialize(self.client_secret.as_bytes()).collect::<String>()
        );
        let mut authorization = HeaderValue::try_from(format!(
            "Basic {}",
            <base64ct::Base64 as base64ct::Encoding>::encode_string(credentials.as_bytes())
        ))
        .map_err(|_| "the client credentials are not valid header text")?;
        authorization.set_sensitive(true);
        let request = axum::http::Request::post(provider.token.as_str())
            .header(header::ACCEPT, "application/json")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::AUTHORIZATION, authorization)
            .body(Full::new(Bytes::from(form)))?;
        let (status, body) = verifier.send(request, MAX_ANSWER_BYTES).await?;
        if !status.is_success() {
            return Err(format!("the token endpoint answered {}", status.as_u16()).into());
        }
        let answer: Value =
            serde_json::from_slice(&body).map_err(|_| "the token endpoint's answer is not JSON")?;
        answer
            .get("id_token")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "the token endpoint's answer has no ID token".into())
    }
}

/// The identity provider's endpoints.
struct Endpoints {
    authorization: reqwest::Url,
    token: reqwest::Url,
    end_session: Option<reqwest::Url>,
}

/// A signed-in browser session.
#[derive(Debug)]
pub struct Session {
    who: Who,
    csrf_token: String,
}

/// What a session was started with.
#[derive(Debug)]
enum Who {
    /// A sign-in at the identity provider: `issuer#user`, and the ID token's claims that roles
    /// are worked out from.
    Provider {
        admin: String,
        claims: Map<String, Value>,
    },
    /// An API key: who the key is now.
    Key(Admin),
}

impl Session {
    /// Who the session signs in, with what they may do now.
    pub fn admin(&self, verifier: &Verifier) -> Result<Admin, Refused> {
        match &self.who {
            Who::Provider { admin, claims } => verifier.person(admin.clone(), claims),
            Who::Key(admin) => Ok(admin.clone()),
        }
    }

    /// `issuer#user`, or the key's id.
    fn id(&self) -> &str {
        match &self.who {
            Who::Provider { admin, .. } => admin,
            Who::Key(admin) => &admin.id,
        }
    }

    /// Whether `token` is this session's CSRF token.
    pub fn csrf_matches(&self, token: Option<&str>) -> bool {
        same_token(&self.csrf_token, token)
    }
}

/// Whether `token` is the CSRF token `expected`. Digests of both are compared, so the time taken
/// says nothing about how much of the token was right.
fn same_token(expected: &str, token: Option<&str>) -> bool {
    token.is_some_and(|token| {
        Sha256::digest(token.as_bytes()) == Sha256::digest(expected.as_bytes())
    })
}

/// Ends every session the key `id` started. Run in the transaction of a change that takes access,
/// after which none of them may go on, not even if a later change undoes this one.
pub(super) async fn end_for_key(
    transaction: &Transaction<'_>,
    id: &str,
) -> Result<(), tokio_postgres::Error> {
    transaction
        .execute("DELETE FROM sessions WHERE key_id = $1", &[&id])
        .await?;
    Ok(())
}

/// Ends the sessions of the key `id` no later than the key expires. Run in the transaction that
/// starts a session or writes the key's expiry, holding the key's record. A session then ends by
/// every expiry its key has had since it began, so a key that lapsed gets none of them back with a
/// later expiry, however long the change that extends it takes to commit.
pub(super) async fn bound_to_key(
    transaction: &Transaction<'_>,
    id: &str,
) -> Result<(), tokio_postgres::Error> {
    transaction
        .execute(
            "UPDATE sessions s
             SET expires_at = u.expires_at,
                 idle_expires_at = least(s.idle_expires_at, u.expires_at)
             FROM users u
             WHERE s.key_id = $1 AND u.id = s.key_id AND s.expires_at > u.expires_at",
            &[&id],
        )
        .await?;
    Ok(())
}

/// Whether a change made with a session comes from a page of the admin interface: its `Origin`
/// is the public address and it carries the session's CSRF token in [`CSRF_HEADER`].
pub fn change_allowed(sign_in: &SignIn, session: &Session, headers: &HeaderMap) -> bool {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    let mut tokens = headers.get_all(CSRF_HEADER).iter();
    let token = tokens.next().and_then(|value| value.to_str().ok());
    origin == Some(sign_in.public_origin())
        && tokens.next().is_none()
        && session.csrf_matches(token)
}

/// The session cookie's value, if the request carries a well-formed one.
pub fn cookie_value(headers: &HeaderMap) -> Option<String> {
    named_cookie(headers, COOKIE)
}

/// The value of the cookie `name`, if the request carries a well-formed one: 64 hex digits, as
/// [`random`] makes them.
fn named_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(found, _)| *found == name)
        .map(|(_, value)| value.to_owned())
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// The session the request's cookie names, if it has not expired; using it pushes its idle expiry
/// back. A session from an identity provider since replaced no longer counts. A key's session
/// counts only while the secret that started it signs its key in and the key has the dashboard
/// role it had then, and is ended otherwise.
pub async fn find(
    pool: &Pool,
    sign_in: &SignIn,
    headers: &HeaderMap,
) -> Result<Option<Session>, crate::Error> {
    let Some(value) = cookie_value(headers) else {
        return Ok(None);
    };
    let (idle, _) = sign_in.lifetimes();
    let issuer = sign_in
        .provider
        .as_ref()
        .map(|provider| provider.issuer.as_str());
    let client = pool.get().await?;
    let row = client
        .query_opt(
            "UPDATE sessions
             SET last_used_at = now(),
                 idle_expires_at = least(now() + make_interval(secs => $2), expires_at)
             WHERE id_digest = $1 AND (issuer = $3 OR key_id IS NOT NULL)
               AND idle_expires_at > now() AND expires_at > now()
             RETURNING issuer, subject, claims::text, csrf_token, key_id, key_secret, key_role",
            &[&digest(&value), &idle, &issuer],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let csrf_token: String = row.try_get(3)?;
    let who = match row.try_get::<_, Option<String>>(4)? {
        Some(key_id) => {
            let secret: Vec<u8> = row.try_get(5)?;
            let role: String = row.try_get(6)?;
            // The role is compared here too, so it does not matter whether whoever changed it
            // ended the key's sessions.
            let admin = keys::find_by_hash(&client, &secret)
                .await?
                .filter(|key| {
                    key.id == key_id
                        && key.usable()
                        && key.dashboard_role.is_some_and(|held| held.name() == role)
                })
                .and_then(Admin::key);
            let Some(admin) = admin else {
                client
                    .execute(
                        "DELETE FROM sessions WHERE id_digest = $1",
                        &[&digest(&value)],
                    )
                    .await?;
                return Ok(None);
            };
            // A change that takes access ends the key's sessions as it commits, and may have
            // come between reading the session and reading the key, as may the session's end:
            // the session must still be there and not over, or what was just read is not for it.
            if client
                .query_opt(
                    "SELECT 1 FROM sessions WHERE id_digest = $1
                     AND idle_expires_at > now() AND expires_at > now()",
                    &[&digest(&value)],
                )
                .await?
                .is_none()
            {
                return Ok(None);
            }
            Who::Key(admin)
        }
        None => {
            let issuer: String = row.try_get(0)?;
            let subject: String = row.try_get(1)?;
            Who::Provider {
                admin: format!("{issuer}#{subject}"),
                claims: serde_json::from_str(row.try_get(2)?)?,
            }
        }
    };
    Ok(Some(Session { who, csrf_token }))
}

/// The SHA-256 digest of `text`.
fn digest(text: &str) -> Vec<u8> {
    Sha256::digest(text.as_bytes()).to_vec()
}

/// 256 random bits from the operating system's secure generator, as hex.
pub(super) fn random() -> Result<String, crate::Error> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// A return path for after signing in: a path on this address, never another site.
fn return_path(text: Option<&str>) -> String {
    match text {
        Some(path)
            if path.starts_with('/')
                && !path.starts_with("//")
                && !path.starts_with("/\\")
                && path.len() <= MAX_RETURN_BYTES
                && path.bytes().all(|byte| byte.is_ascii_graphic()) =>
        {
            path.to_owned()
        }
        _ => HOME_PATH.to_owned(),
    }
}

/// The first value of each query parameter.
fn parameters(raw: Option<&str>) -> std::collections::HashMap<String, String> {
    let mut found = std::collections::HashMap::new();
    for (name, value) in form_urlencoded::parse(raw.unwrap_or_default().as_bytes()) {
        found
            .entry(name.into_owned())
            .or_insert_with(|| value.into_owned());
    }
    found
}

/// `text` with the characters HTML gives meaning to written as references.
fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// An HTML page of `body`, with the sign-in pages' content security policy.
fn page(sign_in: &SignIn, status: StatusCode, title: &str, body: &str) -> Response {
    let html = format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{title}</title><link rel=\"stylesheet\" href=\"/ui/app.css\"></head>\
         <body class=\"signin-body\"><div class=\"band\"></div><main class=\"signin\">\
         <img src=\"/ui/seal.svg\" alt=\"\" width=\"152\" height=\"152\">\
         <h1>agentgateway-plus-plugins <span>{title}</span></h1>{body}</main>\
         </body>\n</html>\n",
        title = escaped(title)
    );
    html_response(sign_in, status, html)
}

fn html_response(sign_in: &SignIn, status: StatusCode, html: String) -> Response {
    let mut response = (
        status,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response();
    if let Ok(policy) = HeaderValue::try_from(sign_in.page_policy()) {
        response
            .headers_mut()
            .insert(header::CONTENT_SECURITY_POLICY, policy);
    }
    // Under `no-referrer`, browsers send `Origin: null` with a form's POST even to the same
    // address, so the sign-out form could never show where it came from. `same-origin` still
    // sends no address to other sites.
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    response
}

/// Whether the browser says its connection protects what it sends: browsers send the
/// `Sec-Fetch-Site` header only over https or to the computer itself, whatever stands between
/// them and this service.
fn protected(headers: &HeaderMap) -> bool {
    headers.contains_key("sec-fetch-site")
}

/// The sign-in page, with `message`, the identity provider's button if there is one, and, if the
/// request's connection [is protected](protected), the form for an API key.
fn sign_in_page(
    sign_in: &SignIn,
    headers: &HeaderMap,
    status: StatusCode,
    message: &str,
) -> Response {
    let mut body = format!("<p id=\"message\">{}</p>\n", escaped(message));
    if let Some(provider) = &sign_in.provider {
        let link = format!(
            "{LOGIN_PATH}?{}",
            form_urlencoded::Serializer::new(String::new())
                .append_pair("return", HOME_PATH)
                .finish()
        );
        body.push_str(&format!(
            "<p><a class=\"btn primary signin-btn\" id=\"sign-in\" href=\"{link}\">Sign in with \
             {name}</a></p>\n",
            link = escaped(&link),
            name = escaped(&provider.display_name),
        ));
    }
    let style = if sign_in.has_provider() {
        "btn"
    } else {
        "btn primary"
    };
    if !protected(headers) {
        body.push_str("<p>Signing in with a key needs an https:// address.</p>\n");
        return page(sign_in, status, "Sign in", &body);
    }
    body.push_str(&format!(
        "<form class=\"signin-key\" method=\"post\" action=\"{KEY_PATH}\">\n\
         <label for=\"key\">API key</label>\n\
         <input class=\"input\" id=\"key\" name=\"key\" type=\"password\" autocomplete=\"off\" \
         spellcheck=\"false\" autocapitalize=\"off\" required>\n\
         <button class=\"{style} signin-btn\" id=\"sign-in-key\" type=\"submit\">Sign in with a key\
         </button>\n</form>"
    ));
    page(sign_in, status, "Sign in", &body)
}

fn unreachable_page(sign_in: &SignIn, headers: &HeaderMap, provider: &Oidc) -> Response {
    sign_in_page(
        sign_in,
        headers,
        StatusCode::SERVICE_UNAVAILABLE,
        &format!(
            "{} cannot be reached right now. Try again shortly.",
            provider.display_name
        ),
    )
}

fn failed_page(sign_in: &SignIn, headers: &HeaderMap) -> Response {
    sign_in_page(
        sign_in,
        headers,
        StatusCode::BAD_REQUEST,
        "The sign-in did not complete. Sign in again.",
    )
}

fn starting_page(sign_in: &SignIn, headers: &HeaderMap) -> Response {
    sign_in_page(
        sign_in,
        headers,
        StatusCode::SERVICE_UNAVAILABLE,
        "The service is starting. Try again shortly.",
    )
}

/// The one answer to every key that does not sign in, so it tells nothing about the key.
fn key_refused_page(sign_in: &SignIn, headers: &HeaderMap) -> Response {
    sign_in_page(
        sign_in,
        headers,
        StatusCode::UNAUTHORIZED,
        "This key cannot sign in. Check that all of it was pasted, and that it has a dashboard \
         role and may still be used.",
    )
}

/// The refusal of a form that did not come from a page of the admin interface.
fn other_site_page(sign_in: &SignIn, title: &str) -> Response {
    page(
        sign_in,
        StatusCode::FORBIDDEN,
        title,
        &format!(
            "<p id=\"message\">This request did not come from a page of the admin interface at {}, \
             so it was refused.</p>",
            escaped(&sign_in.origin)
        ),
    )
}

/// Whether the request says it comes from a page of the admin interface.
fn from_this_site(sign_in: &SignIn, headers: &HeaderMap) -> bool {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let origin = origins.next().and_then(|value| value.to_str().ok());
    origin == Some(sign_in.public_origin()) && origins.next().is_none()
}

/// A redirect to `location`.
fn redirect(location: &str) -> Response {
    match HeaderValue::try_from(location) {
        Ok(location) => (StatusCode::SEE_OTHER, [(header::LOCATION, location)]).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// The identity provider of `state`; its routes are added only when there is one.
fn configured(state: &AdminState) -> &Oidc {
    state
        .sign_in
        .provider
        .as_ref()
        .expect("the provider's routes exist only with a provider")
}

/// Sends the browser to the identity provider, to come back to `return_to`.
async fn start(state: &AdminState, headers: &HeaderMap, return_to: String) -> Response {
    let (sign_in, oidc) = (&state.sign_in, configured(state));
    if !state.readiness.is_migrated() {
        return starting_page(sign_in, headers);
    }
    let provider = match oidc.discover(&state.verifier).await {
        Ok(provider) => provider,
        Err(error) => {
            tracing::warn!(
                error = %error,
                "browser sign-in: cannot read the identity provider's settings"
            );
            return unreachable_page(sign_in, headers, oidc);
        }
    };
    let (Ok(login_state), Ok(code_verifier), Ok(nonce)) = (random(), random(), random()) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let stored = async {
        let client = state.pool.get().await?;
        client
            .execute("DELETE FROM oidc_logins WHERE expires_at <= now()", &[])
            .await?;
        client
            .execute(
                "INSERT INTO oidc_logins (state_digest, code_verifier, nonce, return_path,
                                          expires_at)
                 VALUES ($1, $2, $3, $4, now() + make_interval(secs => $5))",
                &[
                    &digest(&login_state),
                    &code_verifier,
                    &nonce,
                    &return_to,
                    &LOGIN_SECONDS,
                ],
            )
            .await?;
        Ok::<_, crate::Error>(())
    };
    if let Err(error) = stored.await {
        tracing::warn!(error = %crate::db::describe_any(&error), "browser sign-in: cannot store a sign-in");
        return starting_page(sign_in, headers);
    }
    let challenge = <base64ct::Base64UrlUnpadded as base64ct::Encoding>::encode_string(
        &Sha256::digest(code_verifier.as_bytes()),
    );
    let mut location = provider.authorization;
    location
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &oidc.client_id)
        .append_pair("redirect_uri", &oidc.callback_url)
        .append_pair("scope", &oidc.scope)
        .append_pair("state", &login_state)
        .append_pair("nonce", &nonce)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256");
    let mut response = redirect(location.as_str());
    let cookie = format!(
        "{LOGIN_COOKIE}={login_state}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age={LOGIN_SECONDS}"
    );
    if let Ok(cookie) = HeaderValue::try_from(cookie) {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    response
}

/// `GET /auth/login`: starts a sign-in, returning to the `return` path afterwards.
pub async fn login(
    State(state): State<AdminState>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    let parameters = parameters(raw.as_deref());
    start(
        &state,
        &headers,
        return_path(parameters.get("return").map(String::as_str)),
    )
    .await
}

/// `GET /auth/callback`: completes a sign-in and starts a session.
pub async fn callback(
    State(state): State<AdminState>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    let (sign_in, oidc) = (&state.sign_in, configured(&state));
    if !state.readiness.is_migrated() {
        return starting_page(sign_in, &headers);
    }
    let parameters = parameters(raw.as_deref());
    let Some(login_state) = parameters.get("state") else {
        return failed_page(sign_in, &headers);
    };
    let started_here = named_cookie(&headers, LOGIN_COOKIE).is_some_and(|started| {
        Sha256::digest(started.as_bytes()) == Sha256::digest(login_state.as_bytes())
    });
    if !started_here {
        tracing::info!("browser sign-in: a return to a browser that did not start the sign-in");
        return failed_page(sign_in, &headers);
    }
    // The sign-in is taken, so it completes at most once, whatever happens next.
    let taken = async {
        let client = state.pool.get().await?;
        let row = client
            .query_opt(
                "DELETE FROM oidc_logins WHERE state_digest = $1 AND expires_at > now()
                 RETURNING code_verifier, nonce, return_path",
                &[&digest(login_state)],
            )
            .await?;
        row.map(|row| -> Result<(String, String, String), crate::Error> {
            Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?))
        })
        .transpose()
    };
    let (code_verifier, nonce, return_to) = match taken.await {
        Ok(Some(taken)) => taken,
        Ok(None) => {
            tracing::info!("browser sign-in: a return with an unknown or expired state");
            return failed_page(sign_in, &headers);
        }
        Err(error) => {
            tracing::warn!(error = %crate::db::describe_any(&error), "browser sign-in: cannot read a sign-in");
            return starting_page(sign_in, &headers);
        }
    };
    let Some(code) = parameters
        .get("code")
        .filter(|_| !parameters.contains_key("error"))
    else {
        tracing::info!("browser sign-in: the identity provider returned no code");
        return failed_page(sign_in, &headers);
    };
    let provider = match oidc.discover(&state.verifier).await {
        Ok(provider) => provider,
        Err(error) => {
            tracing::warn!(error = %error, "browser sign-in: cannot read the identity provider's settings");
            return unreachable_page(sign_in, &headers, oidc);
        }
    };
    let id_token = match oidc
        .exchange(&state.verifier, &provider, code, &code_verifier)
        .await
    {
        Ok(token) => token,
        Err(error) => {
            tracing::warn!(error = %error, "browser sign-in: the code could not be exchanged");
            return failed_page(sign_in, &headers);
        }
    };
    let (claims, admin) = match state
        .verifier
        .id_token(&id_token, &oidc.issuer, &oidc.client_id, &nonce)
        .await
    {
        Ok(verified) => verified,
        Err(Refused::Unavailable) => return unreachable_page(sign_in, &headers, oidc),
        Err(Refused::Unauthenticated(reason)) => {
            tracing::warn!(reason, "browser sign-in: the ID token was refused");
            return failed_page(sign_in, &headers);
        }
        Err(Refused::Forbidden | Refused::Ambiguous) => return failed_page(sign_in, &headers),
    };
    drop(id_token);
    let claims: Map<String, Value> = claims
        .into_iter()
        .filter(|(name, value)| !DROPPED_CLAIMS.contains(&name.as_str()) && grants_roles(value))
        .map(|(name, value)| (name, kept_for_roles(value)))
        .collect();
    let subject = admin
        .strip_prefix(&format!("{}#", oidc.issuer))
        .unwrap_or_default()
        .to_owned();
    let (Ok(value), Ok(csrf_token)) = (random(), random()) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let (idle, lifetime) = sign_in.lifetimes();
    let created = async {
        let client = state.pool.get().await?;
        client
            .execute("DELETE FROM sessions WHERE idle_expires_at <= now()", &[])
            .await?;
        client
            .execute(
                "INSERT INTO sessions (id_digest, issuer, subject, claims, csrf_token,
                                       idle_expires_at, expires_at)
                 VALUES ($1, $2, $3, $4::text::jsonb, $5,
                         now() + make_interval(secs => least($6::float8, $7::float8)),
                         now() + make_interval(secs => $7::float8))",
                &[
                    &digest(&value),
                    &oidc.issuer,
                    &subject,
                    &Value::Object(claims).to_string(),
                    &csrf_token,
                    &idle,
                    &lifetime,
                ],
            )
            .await?;
        Ok::<_, crate::Error>(())
    };
    if let Err(error) = created.await {
        tracing::warn!(error = %crate::db::describe_any(&error), "browser sign-in: cannot store the session");
        return starting_page(sign_in, &headers);
    }
    tracing::info!("browser sign-in: signed in");
    let mut response = redirect(&return_to);
    if let Ok(cookie) = HeaderValue::try_from(sign_in.session_cookie(&value)) {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_static(
            "__Host-agwp_login=; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=0",
        ),
    );
    response
}

/// Starts a session for the key `secret`, if it signs in: it may be used and has a dashboard
/// role. The session the browser held before, `old`, ends. Returns the new session's cookie value
/// and the key's id.
async fn start_key_session(
    pool: &Pool,
    sign_in: &SignIn,
    secret: &str,
    old: Option<String>,
) -> Result<Option<(String, String)>, crate::Error> {
    if !secret.starts_with(keys::KEY_PREFIX) {
        return Ok(None);
    }
    let hashed = keys::hash(secret);
    let mut client = pool.get().await?;
    let transaction = client.transaction().await?;
    // Holds the key's record, so a change to the key either is committed before it is read here,
    // or waits for the session and then ends it.
    transaction
        .execute(
            "SELECT 1 FROM users u JOIN key_secrets s ON s.key_id = u.id WHERE s.hash = $1
             FOR SHARE OF u",
            &[&hashed],
        )
        .await?;
    let Some(key) = keys::find_by_hash(&transaction, &hashed)
        .await?
        .filter(keys::Found::usable)
    else {
        return Ok(None);
    };
    let Some(role) = key.dashboard_role else {
        return Ok(None);
    };
    if let Some(old) = old {
        transaction
            .execute(
                "DELETE FROM sessions WHERE id_digest = $1",
                &[&digest(&old)],
            )
            .await?;
    }
    let (value, csrf_token) = (random()?, random()?);
    let (idle, lifetime) = sign_in.lifetimes();
    transaction
        .execute(
            "INSERT INTO sessions (id_digest, key_id, key_secret, key_role, csrf_token,
                                   idle_expires_at, expires_at)
             VALUES ($1, $2, $3, $4, $5,
                     now() + make_interval(secs => least($6::float8, $7::float8)),
                     now() + make_interval(secs => $7::float8))",
            &[
                &digest(&value),
                &key.id,
                &hashed,
                &role.name(),
                &csrf_token,
                &idle,
                &lifetime,
            ],
        )
        .await?;
    bound_to_key(&transaction, &key.id).await?;
    transaction.commit().await?;
    // Only a key that signs in gets this far, so no one else can make the service write. The
    // session is committed and the old one gone, so a failure here must not lose the cookie.
    if let Err(error) = client
        .execute("DELETE FROM sessions WHERE idle_expires_at <= now()", &[])
        .await
    {
        tracing::warn!(error = %crate::db::describe_any(&error.into()), "browser sign-in: cannot remove expired sessions");
    }
    Ok(Some((value, key.id)))
}

/// `POST /auth/key`: signs in with the API key of the sign-in page's form. The key is read from
/// the form, used to look the key up, and kept nowhere.
pub async fn sign_in_with_key(
    State(state): State<AdminState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let sign_in = &state.sign_in;
    if !state.readiness.is_migrated() {
        return starting_page(sign_in, &headers);
    }
    if !from_this_site(sign_in, &headers) {
        return other_site_page(sign_in, "Sign in");
    }
    let form = match axum::body::to_bytes(body, MAX_FORM_BYTES).await {
        Ok(form) => form,
        Err(error) => {
            tracing::info!(error = %error, "browser sign-in: cannot read the sign-in form");
            return sign_in_page(
                sign_in,
                &headers,
                StatusCode::BAD_REQUEST,
                "The form could not be read. Sign in again.",
            );
        }
    };
    let Some(secret) = form_urlencoded::parse(&form)
        .find(|(name, _)| name == "key")
        .map(|(_, value)| value)
    else {
        return key_refused_page(sign_in, &headers);
    };
    let old = cookie_value(&headers);
    let (value, id) = match start_key_session(&state.pool, sign_in, secret.trim(), old).await {
        Ok(Some(started)) => started,
        Ok(None) => {
            tracing::info!("browser sign-in: a key was refused");
            return key_refused_page(sign_in, &headers);
        }
        Err(error) => {
            tracing::warn!(error = %crate::db::describe_any(&error), "browser sign-in: cannot start a session with a key");
            return starting_page(sign_in, &headers);
        }
    };
    tracing::info!(key = %id, "browser sign-in: signed in with a key");
    let mut response = redirect(HOME_PATH);
    if let Ok(cookie) = HeaderValue::try_from(sign_in.session_cookie(&value)) {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    response
}

/// `GET /auth/sign-in`: the sign-in page.
pub async fn sign_in(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    let message = if state.sign_in.has_provider() || !protected(&headers) {
        "Sign in to administer this deployment."
    } else {
        "Paste an API key that has a dashboard role."
    };
    sign_in_page(&state.sign_in, &headers, StatusCode::OK, message)
}

/// `GET /dashboard`: the signed-in landing page, or, without a session, straight to the
/// identity provider, or to the sign-in page where there is none.
pub async fn home(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    if !state.readiness.is_migrated() {
        return starting_page(&state.sign_in, &headers);
    }
    let session = match find(&state.pool, &state.sign_in, &headers).await {
        Ok(Some(session)) => session,
        Ok(None) if state.sign_in.has_provider() => {
            return start(&state, &headers, HOME_PATH.to_owned()).await;
        }
        Ok(None) => return sign_in(State(state), headers).await,
        Err(error) => {
            tracing::warn!(error = %crate::db::describe_any(&error), "browser sign-in: cannot read a session");
            return starting_page(&state.sign_in, &headers);
        }
    };
    let sign_in = &state.sign_in;
    let sign_out = format!(
        "<form method=\"post\" action=\"{LOGOUT_PATH}\">\n<input type=\"hidden\" name=\"csrf\" \
         id=\"csrf\" value=\"{csrf}\">\n<button id=\"sign-out\" type=\"submit\">Sign out</button>\n\
         </form>",
        csrf = escaped(&session.csrf_token)
    );
    let shown = match session.admin(&state.verifier) {
        Ok(admin) => (
            StatusCode::OK,
            format!(
                "Signed in as {} ({}).",
                admin.id,
                admin
                    .roles
                    .iter()
                    .map(|role| role.name())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
        Err(Refused::Unavailable) => return starting_page(sign_in, &headers),
        Err(_) => (
            StatusCode::FORBIDDEN,
            format!(
                "Signed in as {}. No role mapping grants you access to the admin interface.",
                session.id()
            ),
        ),
    };
    if shown.0 == StatusCode::OK {
        let html = super::PAGE
            .replace(
                "name=\"csrf\" value=\"\"",
                &format!("name=\"csrf\" value=\"{}\"", escaped(&session.csrf_token)),
            )
            .replace(
                "<span id=\"who\"></span>",
                &format!("<span id=\"who\">{}</span>", escaped(&shown.1)),
            );
        return html_response(sign_in, shown.0, html);
    }
    page(
        sign_in,
        shown.0,
        "Admin interface",
        &format!("<p id=\"who\">{}</p>\n{sign_out}", escaped(&shown.1)),
    )
}

/// `POST /auth/logout`: ends the session at both instances and clears the cookie. A session from
/// the identity provider is sent to its sign-out, which returns it to the sign-in page; any other
/// goes there directly.
pub async fn logout(State(state): State<AdminState>, headers: HeaderMap, body: Body) -> Response {
    let sign_in = &state.sign_in;
    if !state.readiness.is_migrated() {
        return starting_page(sign_in, &headers);
    }
    let refused = || other_site_page(sign_in, "Sign out");
    if !from_this_site(sign_in, &headers) {
        return refused();
    }
    let Ok(form) = axum::body::to_bytes(body, MAX_FORM_BYTES).await else {
        return refused();
    };
    let token = form_urlencoded::parse(&form)
        .find(|(name, _)| name == "csrf")
        .map(|(_, value)| value.into_owned());
    let mut with_key = false;
    if let Some(value) = cookie_value(&headers) {
        let ended = async {
            let mut client = state.pool.get().await?;
            let transaction = client.transaction().await?;
            let row = transaction
                .query_opt(
                    "SELECT csrf_token, key_id IS NOT NULL FROM sessions
                     WHERE id_digest = $1 FOR UPDATE",
                    &[&digest(&value)],
                )
                .await?;
            let Some(row) = row else {
                return Ok::<_, crate::Error>(Some(false));
            };
            if !same_token(row.try_get(0)?, token.as_deref()) {
                return Ok(None);
            }
            let with_key: bool = row.try_get(1)?;
            transaction
                .execute(
                    "DELETE FROM sessions WHERE id_digest = $1",
                    &[&digest(&value)],
                )
                .await?;
            transaction.commit().await?;
            Ok(Some(with_key))
        };
        match ended.await {
            Ok(Some(key)) => with_key = key,
            Ok(None) => return refused(),
            Err(error) => {
                tracing::warn!(error = %crate::db::describe_any(&error), "browser sign-in: cannot end a session");
                return starting_page(sign_in, &headers);
            }
        }
    }
    let location = match sign_in.provider.as_ref().filter(|_| !with_key) {
        Some(oidc) => provider_sign_out(&state.verifier, sign_in, oidc).await,
        None => SIGNED_OUT_PATH.to_owned(),
    };
    let mut response = redirect(&location);
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static(
            "__Host-agwp_session=; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=0",
        ),
    );
    response
}

/// Where to send a browser to sign out at the identity provider too: its sign-out, or, if it has
/// none or cannot be reached, the sign-in page.
async fn provider_sign_out(verifier: &Verifier, sign_in: &SignIn, oidc: &Oidc) -> String {
    let signed_out = format!("{}{SIGNED_OUT_PATH}", sign_in.public_origin());
    match oidc.discover(verifier).await {
        Ok(Endpoints {
            end_session: Some(mut end_session),
            ..
        }) => {
            end_session
                .query_pairs_mut()
                .append_pair("client_id", &oidc.client_id)
                .append_pair("post_logout_redirect_uri", &signed_out);
            end_session.to_string()
        }
        Ok(_) => SIGNED_OUT_PATH.to_owned(),
        Err(error) => {
            tracing::warn!(error = %error, "browser sign-in: cannot read the identity provider's settings to sign out there");
            SIGNED_OUT_PATH.to_owned()
        }
    }
}

/// `GET /auth/signed-out`: the sign-in page after signing out.
pub async fn signed_out(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    sign_in_page(
        &state.sign_in,
        &headers,
        StatusCode::OK,
        "You are signed out.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_claims_a_role_mapping_can_match_are_kept() {
        for kept in [json!("gateway-admin"), json!(["a", "b"]), json!(["a", 7])] {
            assert!(grants_roles(&kept), "{kept}");
        }
        assert_eq!(
            kept_for_roles(json!(["a", 7, {"b": "c"}, "", "x".repeat(513)])),
            json!(["a"])
        );
        for dropped in [
            json!(""),
            json!("x".repeat(513)),
            json!({"street_address": "1 Main St"}),
            json!(1_800_000_000),
            json!(true),
            json!(null),
            json!([1, 2]),
            json!([]),
        ] {
            assert!(!grants_roles(&dropped), "{dropped}");
        }
    }

    #[test]
    fn session_and_model_use_the_same_budget_owners() {
        let rule = crate::check::identity::SignInRule::new(&crate::config::SignIn::default());
        let original = json!({"team":[7,"late"], "organization":[7,"late"]});
        let claims = original.as_object().expect("claim map");
        let session = claims
            .iter()
            .map(|(name, value)| (name.clone(), kept_for_roles(value.clone())))
            .collect();
        let owners = |values| {
            crate::ledger::Owners::of(
                &rule
                    .verified_caller("https://issuer#alice", values)
                    .expect("valid identity"),
            )
        };
        assert_eq!(owners(&session), owners(claims));
    }

    #[test]
    fn return_paths_stay_on_this_address() {
        assert_eq!(return_path(Some("/dashboard?x=1")), "/dashboard?x=1");
        for elsewhere in [
            None,
            Some(""),
            Some("dashboard"),
            Some("//evil.example"),
            Some("/\\evil.example"),
            Some("https://evil.example/"),
            Some("/with space"),
            Some("/new\nline"),
        ] {
            assert_eq!(return_path(elsewhere), HOME_PATH, "{elsewhere:?}");
        }
        assert_eq!(
            return_path(Some(&format!("/{}", "a".repeat(600)))),
            HOME_PATH
        );
    }

    #[test]
    fn the_cookie_is_read_only_when_well_formed() {
        let value = "ab".repeat(32);
        let mut headers = HeaderMap::new();
        headers.append(
            header::COOKIE,
            HeaderValue::from_str(&format!("other=1; {COOKIE}={value}; more=2")).expect("header"),
        );
        assert_eq!(cookie_value(&headers), Some(value));
        for odd in ["short", &"zz".repeat(32), &"ab".repeat(33)] {
            let mut headers = HeaderMap::new();
            headers.append(
                header::COOKIE,
                HeaderValue::from_str(&format!("{COOKIE}={odd}")).expect("header"),
            );
            assert_eq!(cookie_value(&headers), None, "{odd}");
        }
        assert_eq!(cookie_value(&HeaderMap::new()), None);
    }

    #[test]
    fn page_text_is_escaped() {
        assert_eq!(
            escaped("<a href=\"x\">&'</a>"),
            "&lt;a href=&quot;x&quot;&gt;&amp;&#39;&lt;/a&gt;"
        );
    }

    #[test]
    fn changes_need_the_public_origin_and_the_csrf_token() {
        let sign_in = SignIn {
            origin: "https://admin.example.test".to_owned(),
            idle_minutes: 30,
            max_hours: 12,
            provider: Some(Oidc {
                issuer: "https://id.example.test".to_owned(),
                client_id: "dashboard".to_owned(),
                display_name: "Example".to_owned(),
                scope: "openid".to_owned(),
                callback_url: "https://admin.example.test/auth/callback".to_owned(),
                client_secret: "not-a-real-secret".to_owned(),
                allow_http: false,
            }),
        };
        let session = Session {
            who: Who::Provider {
                admin: "https://id.example.test#erin".to_owned(),
                claims: Map::new(),
            },
            csrf_token: "token".to_owned(),
        };
        let headers = |origin: Option<&str>, tokens: &[&str]| {
            let mut headers = HeaderMap::new();
            if let Some(origin) = origin {
                headers.insert(
                    header::ORIGIN,
                    HeaderValue::from_str(origin).expect("origin"),
                );
            }
            for token in tokens {
                headers.append(CSRF_HEADER, HeaderValue::from_str(token).expect("token"));
            }
            headers
        };
        let public = Some("https://admin.example.test");
        assert!(change_allowed(
            &sign_in,
            &session,
            &headers(public, &["token"])
        ));
        assert!(!change_allowed(&sign_in, &session, &headers(public, &[])));
        assert!(!change_allowed(
            &sign_in,
            &session,
            &headers(public, &["other"])
        ));
        assert!(!change_allowed(
            &sign_in,
            &session,
            &headers(public, &["token", "token"])
        ));
        assert!(!change_allowed(
            &sign_in,
            &session,
            &headers(None, &["token"])
        ));
        assert!(!change_allowed(
            &sign_in,
            &session,
            &headers(Some("https://evil.example"), &["token"])
        ));
        assert!(format!("{sign_in:?}").contains("Example"));
        assert!(!format!("{sign_in:?}").contains("not-a-real-secret"));
    }
}
