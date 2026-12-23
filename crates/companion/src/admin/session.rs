//! Browser sign-in: OpenID Connect's authorization code flow with PKCE, completed on the server,
//! and the sessions it starts.
//!
//! - **Signing in.** A page load without a session sends the browser straight to the identity
//!   provider ([`LOGIN_PATH`]): the companion reads the provider's settings from
//!   `<issuer>/.well-known/openid-configuration`, stores a random `state`, PKCE verifier and
//!   nonce in `oidc_logins` (only a digest of `state`), and redirects. A person already signed in
//!   at the provider comes back without typing anything. On the way back ([`CALLBACK_PATH`],
//!   at either instance) the companion takes the stored row, at most once and within 10
//!   minutes, exchanges the code with its client secret and the verifier, and verifies the ID
//!   token (issuer, audience, signature with the keys of its `admin.issuers` entry, nonce and
//!   expiry). The access and refresh tokens are dropped unread: the companion calls nothing on
//!   the person's behalf.
//! - **Sessions.** The browser gets only a cookie, [`COOKIE`]: 256 random bits from the operating
//!   system, `HttpOnly`, `Secure`, `SameSite=Lax`, `Path=/`, with no domain. The `sessions` table
//!   holds its SHA-256 digest, the ID token's claims, and a CSRF token, so a session works at
//!   both instances and survives a restart. A session ends after `idle_minutes` without use or
//!   `max_hours` after it began. Roles are worked out on every request from the stored claims
//!   and the current role mappings.
//! - **Changes.** A change made with a session must carry the session's CSRF token (the
//!   `X-CSRF-Token` header for the API, a form field for signing out) and an `Origin` equal to
//!   `public_url`; requests with a bearer token do not use the cookie and need neither.
//! - **Signing out** ([`LOGOUT_PATH`]) deletes the session, so it ends at both instances, clears
//!   the cookie, and sends the browser to the provider's `end_session_endpoint`, which returns it
//!   to the sign-in page ([`SIGNED_OUT_PATH`]).
//!
//! The sign-in page appears only after signing out, when the provider cannot be reached, and when
//! a sign-in fails. No token from the provider is ever put in a page, a URL or the log.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use deadpool_postgres::Pool;
use http_body_util::Full;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::AdminState;
use super::auth::{Refused, Verifier};
use crate::config::BrowserSignIn;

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
/// The signed-in landing page.
pub const HOME_PATH: &str = "/dashboard";

/// How long a sign-in may take at the identity provider, in seconds.
const LOGIN_SECONDS: f64 = 600.0;

/// The largest answer read from the identity provider, in bytes.
const MAX_ANSWER_BYTES: usize = 256 * 1024;

/// The longest return path accepted, in bytes.
const MAX_RETURN_BYTES: usize = 512;

/// The largest sign-out form accepted, in bytes.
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

/// Browser sign-in, as configured, with the client secret.
pub struct SignIn {
    settings: BrowserSignIn,
    client_secret: String,
    /// Whether the provider's addresses may be plain http (see `allow_insecure_http_for_demo`).
    allow_http: bool,
}

impl std::fmt::Debug for SignIn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SignIn")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl SignIn {
    /// Browser sign-in of `config`'s admin interface, if it has one; reads the client secret.
    pub fn from_config(config: &crate::config::Config) -> Result<Option<Self>, crate::Error> {
        let Some(admin) = &config.admin else {
            return Ok(None);
        };
        let Some(settings) = &admin.browser_sign_in else {
            return Ok(None);
        };
        let allow_http = admin
            .issuers
            .iter()
            .any(|issuer| issuer.issuer == settings.issuer && issuer.allow_insecure_http_for_demo);
        Ok(Some(Self {
            settings: settings.clone(),
            client_secret: BrowserSignIn::client_secret()?,
            allow_http,
        }))
    }

    /// The origin every change made with a session must come from.
    pub fn public_origin(&self) -> String {
        self.settings.public_origin()
    }

    /// The sign-in pages load local dashboard assets. Forms go only to this
    /// address and, for signing out, the identity provider.
    fn page_policy(&self) -> String {
        let provider = reqwest::Url::parse(&self.settings.issuer)
            .map(|url| url.origin().ascii_serialization())
            .unwrap_or_default();
        format!(
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self'; font-src 'self'; form-action 'self' {provider}; base-uri 'none'; \
             frame-ancestors 'none'"
        )
    }

    /// The provider's endpoints, read from its discovery document.
    async fn discover(&self, verifier: &Verifier) -> Result<Provider, crate::Error> {
        let address = format!(
            "{}/.well-known/openid-configuration",
            self.settings.issuer.trim_end_matches('/')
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
        if document.get("issuer").and_then(Value::as_str) != Some(self.settings.issuer.as_str()) {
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
        Ok(Provider {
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
        provider: &Provider,
        code: &str,
        code_verifier: &str,
    ) -> Result<String, crate::Error> {
        let form: String = form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "authorization_code")
            .append_pair("code", code)
            .append_pair("redirect_uri", &self.settings.callback_url())
            .append_pair("code_verifier", code_verifier)
            .finish();
        // client_secret_basic: both parts form-encoded, then Base64 (RFC 6749, section 2.3.1).
        let credentials = format!(
            "{}:{}",
            form_urlencoded::byte_serialize(self.settings.client_id.as_bytes()).collect::<String>(),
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
struct Provider {
    authorization: reqwest::Url,
    token: reqwest::Url,
    end_session: Option<reqwest::Url>,
}

/// A signed-in browser session.
#[derive(Debug)]
pub struct Session {
    /// `issuer#user`.
    pub admin: String,
    pub claims: Map<String, Value>,
    csrf_token: String,
}

impl Session {
    /// Whether `token` is this session's CSRF token. Digests of both are compared, so the time
    /// taken says nothing about how much of the token was right.
    pub fn csrf_matches(&self, token: Option<&str>) -> bool {
        token.is_some_and(|token| {
            Sha256::digest(token.as_bytes()) == Sha256::digest(self.csrf_token.as_bytes())
        })
    }
}

/// Whether a change made with a session comes from a page of the admin interface: its `Origin`
/// is the public address and it carries the session's CSRF token in [`CSRF_HEADER`].
pub fn change_allowed(sign_in: &SignIn, session: &Session, headers: &HeaderMap) -> bool {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    let mut tokens = headers.get_all(CSRF_HEADER).iter();
    let token = tokens.next().and_then(|value| value.to_str().ok());
    origin == Some(sign_in.public_origin().as_str())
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

/// The session the request's cookie names, if it has not expired and came from the provider
/// configured now (a session from a provider since replaced no longer counts); using it pushes
/// its idle expiry back.
pub async fn find(
    pool: &Pool,
    sign_in: &SignIn,
    headers: &HeaderMap,
) -> Result<Option<Session>, crate::Error> {
    let Some(value) = cookie_value(headers) else {
        return Ok(None);
    };
    let idle = f64::from(sign_in.settings.idle_minutes) * 60.0;
    let client = pool.get().await?;
    let row = client
        .query_opt(
            "UPDATE sessions
             SET last_used_at = now(),
                 idle_expires_at = least(now() + make_interval(secs => $2), expires_at)
             WHERE id_digest = $1 AND issuer = $3
               AND idle_expires_at > now() AND expires_at > now()
             RETURNING issuer, subject, claims::text, csrf_token",
            &[&digest(&value), &idle, &sign_in.settings.issuer],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let issuer: String = row.try_get(0)?;
    let subject: String = row.try_get(1)?;
    let claims: Map<String, Value> = serde_json::from_str(row.try_get(2)?)?;
    Ok(Some(Session {
        admin: format!("{issuer}#{subject}"),
        claims,
        csrf_token: row.try_get(3)?,
    }))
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

/// The sign-in page, with `message` and one button to the identity provider.
fn sign_in_page(sign_in: &SignIn, status: StatusCode, message: &str) -> Response {
    let link = format!(
        "{LOGIN_PATH}?{}",
        form_urlencoded::Serializer::new(String::new())
            .append_pair("return", HOME_PATH)
            .finish()
    );
    page(
        sign_in,
        status,
        "Sign in",
        &format!(
            "<p id=\"message\">{message}</p>\n<p><a class=\"btn primary signin-btn\" id=\"sign-in\" href=\"{link}\">Sign in with \
             {name}</a></p>",
            message = escaped(message),
            link = escaped(&link),
            name = escaped(&sign_in.settings.display_name),
        ),
    )
}

fn unreachable_page(sign_in: &SignIn) -> Response {
    sign_in_page(
        sign_in,
        StatusCode::SERVICE_UNAVAILABLE,
        &format!(
            "{} cannot be reached right now. Try again shortly.",
            sign_in.settings.display_name
        ),
    )
}

fn failed_page(sign_in: &SignIn) -> Response {
    sign_in_page(
        sign_in,
        StatusCode::BAD_REQUEST,
        "The sign-in did not complete. Sign in again.",
    )
}

fn starting_page(sign_in: &SignIn) -> Response {
    sign_in_page(
        sign_in,
        StatusCode::SERVICE_UNAVAILABLE,
        "The service is starting. Try again shortly.",
    )
}

/// A redirect to `location`.
fn redirect(location: &str) -> Response {
    match HeaderValue::try_from(location) {
        Ok(location) => (StatusCode::SEE_OTHER, [(header::LOCATION, location)]).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// The browser sign-in of `state`; the routes are added only when there is one.
fn configured(state: &AdminState) -> &Arc<SignIn> {
    state
        .sign_in
        .as_ref()
        .expect("the sign-in routes exist only with browser sign-in")
}

/// Sends the browser to the identity provider, to come back to `return_to`.
async fn start(state: &AdminState, return_to: String) -> Response {
    let sign_in = configured(state);
    if !state.readiness.is_migrated() {
        return starting_page(sign_in);
    }
    let provider = match sign_in.discover(&state.verifier).await {
        Ok(provider) => provider,
        Err(error) => {
            tracing::warn!(
                error = %error,
                "browser sign-in: cannot read the identity provider's settings"
            );
            return unreachable_page(sign_in);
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
        return starting_page(sign_in);
    }
    let challenge = <base64ct::Base64UrlUnpadded as base64ct::Encoding>::encode_string(
        &Sha256::digest(code_verifier.as_bytes()),
    );
    let mut location = provider.authorization;
    location
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &sign_in.settings.client_id)
        .append_pair("redirect_uri", &sign_in.settings.callback_url())
        .append_pair("scope", &sign_in.settings.scope())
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
pub async fn login(State(state): State<AdminState>, RawQuery(raw): RawQuery) -> Response {
    let parameters = parameters(raw.as_deref());
    start(
        &state,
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
    let sign_in = configured(&state);
    if !state.readiness.is_migrated() {
        return starting_page(sign_in);
    }
    let parameters = parameters(raw.as_deref());
    let Some(login_state) = parameters.get("state") else {
        return failed_page(sign_in);
    };
    let started_here = named_cookie(&headers, LOGIN_COOKIE).is_some_and(|started| {
        Sha256::digest(started.as_bytes()) == Sha256::digest(login_state.as_bytes())
    });
    if !started_here {
        tracing::info!("browser sign-in: a return to a browser that did not start the sign-in");
        return failed_page(sign_in);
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
            return failed_page(sign_in);
        }
        Err(error) => {
            tracing::warn!(error = %crate::db::describe_any(&error), "browser sign-in: cannot read a sign-in");
            return starting_page(sign_in);
        }
    };
    let Some(code) = parameters
        .get("code")
        .filter(|_| !parameters.contains_key("error"))
    else {
        tracing::info!("browser sign-in: the identity provider returned no code");
        return failed_page(sign_in);
    };
    let provider = match sign_in.discover(&state.verifier).await {
        Ok(provider) => provider,
        Err(error) => {
            tracing::warn!(error = %error, "browser sign-in: cannot read the identity provider's settings");
            return unreachable_page(sign_in);
        }
    };
    let id_token = match sign_in
        .exchange(&state.verifier, &provider, code, &code_verifier)
        .await
    {
        Ok(token) => token,
        Err(error) => {
            tracing::warn!(error = %error, "browser sign-in: the code could not be exchanged");
            return failed_page(sign_in);
        }
    };
    let (claims, admin) = match state
        .verifier
        .id_token(
            &id_token,
            &sign_in.settings.issuer,
            &sign_in.settings.client_id,
            &nonce,
        )
        .await
    {
        Ok(verified) => verified,
        Err(Refused::Unavailable) => return unreachable_page(sign_in),
        Err(Refused::Unauthenticated(reason)) => {
            tracing::warn!(reason, "browser sign-in: the ID token was refused");
            return failed_page(sign_in);
        }
        Err(Refused::Forbidden) => return failed_page(sign_in),
    };
    drop(id_token);
    let claims: Map<String, Value> = claims
        .into_iter()
        .filter(|(name, value)| !DROPPED_CLAIMS.contains(&name.as_str()) && grants_roles(value))
        .map(|(name, value)| (name, kept_for_roles(value)))
        .collect();
    let subject = admin
        .strip_prefix(&format!("{}#", sign_in.settings.issuer))
        .unwrap_or_default()
        .to_owned();
    let (Ok(value), Ok(csrf_token)) = (random(), random()) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let idle = f64::from(sign_in.settings.idle_minutes) * 60.0;
    let lifetime = f64::from(sign_in.settings.max_hours) * 3600.0;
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
                    &sign_in.settings.issuer,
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
        return starting_page(sign_in);
    }
    tracing::info!("browser sign-in: signed in");
    let mut response = redirect(&return_to);
    let cookie = format!(
        "{COOKIE}={value}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age={}",
        u64::from(sign_in.settings.max_hours) * 3600
    );
    if let Ok(cookie) = HeaderValue::try_from(cookie) {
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

/// `GET /dashboard`: the signed-in landing page, or, without a session, straight to the
/// identity provider.
pub async fn home(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    let sign_in = configured(&state);
    if !state.readiness.is_migrated() {
        return starting_page(sign_in);
    }
    let session = match find(&state.pool, sign_in, &headers).await {
        Ok(Some(session)) => session,
        Ok(None) => return start(&state, HOME_PATH.to_owned()).await,
        Err(error) => {
            tracing::warn!(error = %crate::db::describe_any(&error), "browser sign-in: cannot read a session");
            return starting_page(sign_in);
        }
    };
    let sign_out = format!(
        "<form method=\"post\" action=\"{LOGOUT_PATH}\">\n<input type=\"hidden\" name=\"csrf\" \
         id=\"csrf\" value=\"{csrf}\">\n<button id=\"sign-out\" type=\"submit\">Sign out</button>\n\
         </form>",
        csrf = escaped(&session.csrf_token)
    );
    let shown = match state
        .verifier
        .person(session.admin.clone(), &session.claims)
    {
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
        Err(Refused::Unavailable) => return starting_page(sign_in),
        Err(_) => (
            StatusCode::FORBIDDEN,
            format!(
                "Signed in as {}. No role mapping grants you access to the admin interface.",
                session.admin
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

/// `POST /auth/logout`: ends the session at both instances, clears the cookie, and sends the
/// browser to the identity provider's sign-out, which returns it to the sign-in page.
pub async fn logout(State(state): State<AdminState>, headers: HeaderMap, body: Body) -> Response {
    let sign_in = configured(&state);
    if !state.readiness.is_migrated() {
        return starting_page(sign_in);
    }
    let refused = || {
        page(
            sign_in,
            StatusCode::FORBIDDEN,
            "Sign out",
            "<p id=\"message\">This request did not come from a page of the admin interface, so \
             it was refused.</p>",
        )
    };
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    if origin != Some(sign_in.public_origin().as_str()) {
        return refused();
    }
    let Ok(form) = axum::body::to_bytes(body, MAX_FORM_BYTES).await else {
        return refused();
    };
    let token = form_urlencoded::parse(&form)
        .find(|(name, _)| name == "csrf")
        .map(|(_, value)| value.into_owned());
    if let Some(value) = cookie_value(&headers) {
        let ended = async {
            let mut client = state.pool.get().await?;
            let transaction = client.transaction().await?;
            let row = transaction
                .query_opt(
                    "SELECT csrf_token FROM sessions WHERE id_digest = $1 FOR UPDATE",
                    &[&digest(&value)],
                )
                .await?;
            let Some(row) = row else {
                return Ok::<_, crate::Error>(true);
            };
            let session = Session {
                admin: String::new(),
                claims: Map::new(),
                csrf_token: row.try_get(0)?,
            };
            if !session.csrf_matches(token.as_deref()) {
                return Ok(false);
            }
            transaction
                .execute(
                    "DELETE FROM sessions WHERE id_digest = $1",
                    &[&digest(&value)],
                )
                .await?;
            transaction.commit().await?;
            Ok(true)
        };
        match ended.await {
            Ok(true) => {}
            Ok(false) => return refused(),
            Err(error) => {
                tracing::warn!(error = %crate::db::describe_any(&error), "browser sign-in: cannot end a session");
                return starting_page(sign_in);
            }
        }
    }
    let signed_out = format!("{}{SIGNED_OUT_PATH}", sign_in.public_origin());
    let location = match sign_in.discover(&state.verifier).await {
        Ok(Provider {
            end_session: Some(mut end_session),
            ..
        }) => {
            end_session
                .query_pairs_mut()
                .append_pair("client_id", &sign_in.settings.client_id)
                .append_pair("post_logout_redirect_uri", &signed_out);
            end_session.to_string()
        }
        Ok(_) => SIGNED_OUT_PATH.to_owned(),
        Err(error) => {
            tracing::warn!(error = %error, "browser sign-in: cannot read the identity provider's settings to sign out there");
            SIGNED_OUT_PATH.to_owned()
        }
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

/// `GET /auth/signed-out`: the sign-in page after signing out.
pub async fn signed_out(State(state): State<AdminState>) -> Response {
    sign_in_page(configured(&state), StatusCode::OK, "You are signed out.")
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
            settings: BrowserSignIn {
                additional_scopes: Vec::new(),
                public_url: "https://admin.example.test".to_owned(),
                issuer: "https://id.example.test".to_owned(),
                client_id: "dashboard".to_owned(),
                display_name: "Example".to_owned(),
                idle_minutes: 30,
                max_hours: 12,
            },
            client_secret: "not-a-real-secret".to_owned(),
            allow_http: false,
        };
        let session = Session {
            admin: "https://id.example.test#erin".to_owned(),
            claims: Map::new(),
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
