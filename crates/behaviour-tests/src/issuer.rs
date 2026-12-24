//! A fake OAuth token issuer.
//!
//! It publishes its public signing keys as a JSON Web Key Set (JWKS) and mints RS256-signed
//! tokens with whatever claims and token type (`typ` header) a test asks for. Keys can be rotated
//! and retired so tests can check how the gateway follows key rotation.
//!
//! It also answers OAuth token exchange requests (RFC 8693) at [`TOKEN_PATH`]: each request is
//! recorded, and the reply is a new access token whose audience is the one requested and whose
//! subject is the exchanged token's, unless the test has told the issuer to refuse every exchange.
//!
//! It describes itself with authorization server metadata (RFC 8414) at [`METADATA_PATH`],
//! naming only what it really serves: its key set, its token and authorization endpoints, and the
//! grants below. It accepts any client registration at [`REGISTRATION_PATH`].
//!
//! It signs a person in without asking anything: [`AUTHORIZATION_PATH`] answers at once with a
//! code, and [`TOKEN_PATH`] gives a token of [`SIGNED_IN_USER`] for it.
//!
//! The signing keys are generated fresh in memory for each issuer and never written anywhere.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64ct::{Base64UrlUnpadded, Encoding};
use jsonwebtoken::jwk::{AlgorithmParameters, Jwk, JwkSet, PublicKeyUse};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use rsa::pkcs1::EncodeRsaPrivateKey;
use serde_json::{Value, json};

use crate::recording::Recorder;
use crate::{AbortOnDrop, Result, address_from_gateway, bind_any_port};

/// The path at which the issuer publishes its key set.
pub const JWKS_PATH: &str = "/.well-known/jwks.json";

/// The path of the token endpoint, which answers token exchange requests.
pub const TOKEN_PATH: &str = "/token";

/// The path to which a client sends a person to sign in.
pub const AUTHORIZATION_PATH: &str = "/authorize";

/// The `sub` and `team` claims of the token a sign-in ends with.
pub const SIGNED_IN_USER: (&str, &str) = ("dave", "support");

/// The path at which the issuer publishes its authorization server metadata (RFC 8414), which an
/// MCP client reads after finding the issuer in a resource's protected resource metadata.
pub const METADATA_PATH: &str = "/.well-known/oauth-authorization-server";

/// The path to which agentgateway passes client registrations (RFC 7591) unless it is told of
/// another provider.
pub const REGISTRATION_PATH: &str = "/clients-registrations/openid-connect";

/// The client ID every registration gets.
pub const REGISTERED_CLIENT_ID: &str = "registered-by-issuer";

/// The `grant_type` value of an RFC 8693 token exchange request.
pub const TOKEN_EXCHANGE_GRANT: &str = "urn:ietf:params:oauth:grant-type:token-exchange";

/// The token type URN for access tokens in token exchange requests and replies (RFC 8693).
pub const ACCESS_TOKEN_TYPE_URN: &str = "urn:ietf:params:oauth:token-type:access_token";

/// The audience the harness puts in tokens by default.
pub const DEFAULT_AUDIENCE: &str = "agentgateway-behaviour-tests";

/// The token type that marks an OAuth access token (RFC 9068).
pub const ACCESS_TOKEN_TYPE: &str = "at+jwt";

/// RSA key size. 2048 bits is the smallest size identity providers commonly use and keeps key
/// generation quick.
const KEY_BITS: usize = 2048;

/// How long minted tokens stay valid.
const TOKEN_LIFETIME_SECONDS: u64 = 600;

struct SigningKey {
    kid: String,
    encoding: EncodingKey,
    public: Jwk,
}

#[derive(Default)]
struct KeyState {
    /// Keys published in the key set, oldest first.
    published: Vec<SigningKey>,
    /// The `kid` of the key used to sign new tokens.
    current: String,
    /// Counter used to give each key a distinct `kid`.
    generated: u32,
    /// Whether the key set endpoint answers with an error instead of the keys.
    failing: bool,
}

/// One token exchange request as the token endpoint received it.
#[derive(Clone, Default)]
pub struct TokenExchangeRequest {
    pub grant_type: Option<String>,
    /// The token the caller presented, which the gateway asks to exchange.
    pub subject_token: Option<String>,
    pub subject_token_type: Option<String>,
    /// Every `audience` parameter, in the order sent.
    pub audiences: Vec<String>,
    /// The access token issued in reply, if the request was answered with one.
    pub issued_token: Option<String>,
}

/// Shows whether each token is present but never its value, so a failed assertion does not print
/// tokens into test output.
impl std::fmt::Debug for TokenExchangeRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hidden = |token: &Option<String>| token.as_ref().map(|_| "<hidden>");
        f.debug_struct("TokenExchangeRequest")
            .field("grant_type", &self.grant_type)
            .field("subject_token", &hidden(&self.subject_token))
            .field("subject_token_type", &self.subject_token_type)
            .field("audiences", &self.audiences)
            .field("issued_token", &hidden(&self.issued_token))
            .finish()
    }
}

/// A status and OAuth `error` value the token endpoint answers every exchange with.
type Refusal = Arc<Mutex<Option<(StatusCode, String)>>>;

/// What the token endpoint needs to answer: the signing keys, the issuer identifier to put in
/// issued tokens, the list of requests received, and the refusal a test asked for, if any.
#[derive(Clone)]
struct EndpointState {
    keys: Arc<Mutex<KeyState>>,
    issuer: String,
    exchanges: Recorder<TokenExchangeRequest>,
    refusal: Refusal,
}

/// A running fake token issuer. It stops when dropped.
pub struct TokenIssuer {
    port: u16,
    keys: Arc<Mutex<KeyState>>,
    exchanges: Recorder<TokenExchangeRequest>,
    refusal: Refusal,
    _task: AbortOnDrop,
}

impl TokenIssuer {
    /// Generates a first signing key and starts serving the key set and the token endpoint.
    pub async fn start() -> Result<Self> {
        let keys = Arc::new(Mutex::new(KeyState::default()));
        let (listener, port) = bind_any_port().await?;
        let state = EndpointState {
            keys: keys.clone(),
            issuer: issuer_for_port(port),
            exchanges: Recorder::default(),
            refusal: Refusal::default(),
        };
        let issuer = Self {
            port,
            keys: keys.clone(),
            exchanges: state.exchanges.clone(),
            refusal: state.refusal.clone(),
            _task: AbortOnDrop(tokio::spawn(async move {
                let app = Router::new()
                    .route(JWKS_PATH, get(serve_key_set))
                    .route(TOKEN_PATH, post(issue_token))
                    .route(AUTHORIZATION_PATH, get(sign_in))
                    .route(METADATA_PATH, get(serve_metadata))
                    .route(REGISTRATION_PATH, post(register_client))
                    .with_state(state);
                // The server only stops when the test drops it, so a serve error means the
                // gateway cannot fetch keys and the test reports that.
                let _ = axum::serve(listener, app).await;
            })),
        };
        issuer.rotate()?;
        Ok(issuer)
    }

    /// The issuer identifier (`iss` claim) as the gateway sees it.
    pub fn issuer(&self) -> String {
        issuer_for_port(self.port)
    }

    /// The URL of the issuer's authorization server metadata as the test process reaches it.
    pub fn metadata_url_from_test(&self) -> String {
        format!("http://127.0.0.1:{}{METADATA_PATH}", self.port)
    }

    /// The `host:port` address at which the gateway container reaches the issuer.
    pub fn address_from_gateway(&self) -> String {
        address_from_gateway(self.port)
    }

    /// Every token exchange request received so far, oldest first.
    pub fn exchanges(&self) -> Vec<TokenExchangeRequest> {
        self.exchanges.all()
    }

    /// Makes the token endpoint answer every later exchange with `status` and the OAuth error
    /// `error`, as an identity provider does when it refuses the exchange (a 400 status) or the
    /// gateway's own client credentials (401), or when it is failing (a 5xx status). The requests
    /// are still recorded.
    pub fn refuse_exchanges(&self, status: StatusCode, error: &str) {
        *self.refusal.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((status, error.to_owned()));
    }

    /// Makes the token endpoint answer exchanges again after [`TokenIssuer::refuse_exchanges`].
    pub fn accept_exchanges(&self) {
        *self.refusal.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// The URL from which the gateway container fetches the key set.
    pub fn jwks_url_from_gateway(&self) -> String {
        format!("{}{JWKS_PATH}", self.issuer())
    }

    /// The local port the issuer listens on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The `kid` of the key that signs new tokens.
    pub fn current_kid(&self) -> String {
        self.lock().current.clone()
    }

    /// The published public key that signs new tokens.
    pub fn current_public_key(&self) -> Jwk {
        let state = self.lock();
        state
            .published
            .iter()
            .find(|key| key.kid == state.current)
            .map(|key| key.public.clone())
            .expect("the current signing key is published")
    }

    /// Generates a new key, publishes it next to the existing ones, and signs new tokens with it.
    /// Returns the new key's `kid`.
    pub fn rotate(&self) -> Result<String> {
        let private = rsa::PrivateKey::new(&mut getrandom::SysRng, KEY_BITS)?;
        let der = private.to_pkcs1_der()?;
        let encoding = EncodingKey::from_rsa_der(der.as_bytes());
        let mut state = self.lock();
        state.generated += 1;
        let kid = format!("key-{}", state.generated);
        let mut public = Jwk::from_encoding_key(&encoding, Algorithm::RS256)?;
        public.common.key_id = Some(kid.clone());
        public.common.public_key_use = Some(PublicKeyUse::Signature);
        state.published.push(SigningKey {
            kid: kid.clone(),
            encoding,
            public,
        });
        state.current = kid.clone();
        Ok(kid)
    }

    /// Makes the key set endpoint answer every request with 503 (`true`) instead of the keys, as
    /// an identity provider does while it is failing, or answer normally again (`false`).
    pub fn fail_key_set(&self, failing: bool) {
        self.lock().failing = failing;
    }

    /// Stops publishing the key with this `kid`. Tokens it signed can no longer be verified once
    /// the gateway refreshes its copy of the key set.
    pub fn retire(&self, kid: &str) {
        self.lock().published.retain(|key| key.kid != kid);
    }

    /// Returns standard claims for an access token from this issuer: `iss`, `aud`
    /// ([`DEFAULT_AUDIENCE`]), `sub`, `iat`, `nbf`, and `exp`.
    pub fn standard_claims(&self, subject: &str) -> Value {
        standard_claims(&self.issuer(), DEFAULT_AUDIENCE, subject)
    }

    /// Signs `claims` with the current key. `typ` sets the token type header; `None` leaves it
    /// out.
    pub fn mint(&self, typ: Option<&str>, claims: &Value) -> Result<String> {
        mint_with(&self.keys, typ, claims)
    }

    /// Mints an access token (`typ` [`ACCESS_TOKEN_TYPE`]) with the standard claims.
    pub fn access_token(&self, subject: &str) -> Result<String> {
        self.mint(Some(ACCESS_TOKEN_TYPE), &self.standard_claims(subject))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, KeyState> {
        lock_keys(&self.keys)
    }
}

/// Mints an HS256 token whose shared secret is the RSA public key `jwk` written as a PEM
/// document (`-----BEGIN PUBLIC KEY-----`), naming that key in `kid`.
///
/// This is the classic algorithm-confusion attack on token verifiers: the public key is
/// published, and a verifier that lets the token's `alg` header choose the algorithm, and passes
/// its configured key to HMAC as plain bytes, takes the PEM text as the shared secret and accepts
/// the token. A verifier that only allows key-pair algorithms for an RSA key refuses it.
pub fn mint_with_public_key_as_secret(jwk: &Jwk, typ: &str, claims: &Value) -> Result<String> {
    use rsa::pkcs8::{EncodePublicKey, LineEnding};
    let AlgorithmParameters::RSA(rsa_key) = &jwk.algorithm else {
        return Err("the published key is not an RSA key".into());
    };
    let number = |text: &str| -> Result<rsa::BoxedUint> {
        let bytes = Base64UrlUnpadded::decode_vec(text).map_err(|error| error.to_string())?;
        Ok(rsa::BoxedUint::from_be_slice_vartime(&bytes))
    };
    let public = rsa::PublicKey::new(number(&rsa_key.n)?, number(&rsa_key.e)?)?;
    let pem = public.to_public_key_pem(LineEnding::LF)?;
    let mut header = Header::new(Algorithm::HS256);
    header.typ = Some(typ.to_owned());
    header.kid = jwk.common.key_id.clone();
    Ok(jsonwebtoken::encode(
        &header,
        claims,
        &EncodingKey::from_secret(pem.as_bytes())?,
    )?)
}

fn issuer_for_port(port: u16) -> String {
    format!("http://{}", address_from_gateway(port))
}

fn standard_claims(issuer: &str, audience: &str, subject: &str) -> Value {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    json!({
        "iss": issuer,
        "aud": audience,
        "sub": subject,
        "iat": now,
        "nbf": now,
        "exp": now + TOKEN_LIFETIME_SECONDS,
    })
}

fn mint_with(keys: &Mutex<KeyState>, typ: Option<&str>, claims: &Value) -> Result<String> {
    let state = lock_keys(keys);
    let key = state
        .published
        .iter()
        .find(|key| key.kid == state.current)
        .ok_or("the current signing key has been retired; rotate to a new key first")?;
    let mut header = Header::new(Algorithm::RS256);
    header.typ = typ.map(str::to_owned);
    header.kid = Some(key.kid.clone());
    Ok(jsonwebtoken::encode(&header, claims, &key.encoding)?)
}

fn lock_keys(keys: &Mutex<KeyState>) -> std::sync::MutexGuard<'_, KeyState> {
    // Every update to the key state is a single push, retain, or assignment, so a panic while
    // holding the lock cannot leave it half changed.
    keys.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Answers with the issuer's authorization server metadata (RFC 8414). `issuer` is the same
/// identifier tokens carry, so a client can check that the metadata belongs to the issuer it
/// looked up (RFC 8414, section 3.3).
async fn serve_metadata(State(endpoint): State<EndpointState>) -> Response {
    let issuer = &endpoint.issuer;
    Json(json!({
        "issuer": issuer,
        "jwks_uri": format!("{issuer}{JWKS_PATH}"),
        "token_endpoint": format!("{issuer}{TOKEN_PATH}"),
        "authorization_endpoint": format!("{issuer}{AUTHORIZATION_PATH}"),
        "grant_types_supported": [TOKEN_EXCHANGE_GRANT, "authorization_code"],
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
    }))
    .into_response()
}

/// The code every sign-in gives.
const SIGN_IN_CODE: &str = "signed-in";

/// Signs a person in at once: sends them back to the client with a code.
async fn sign_in(uri: Uri) -> Response {
    let query = form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes());
    match query.into_owned().find(|(name, _)| name == "redirect_uri") {
        Some((_, back)) => Redirect::to(&format!("{back}?code={SIGN_IN_CODE}")).into_response(),
        None => StatusCode::BAD_REQUEST.into_response(),
    }
}

/// The token for a code from [`sign_in`], for the resource the client names (RFC 8707).
fn redeem_code(endpoint: &EndpointState, form: &HashMap<String, String>) -> Option<Response> {
    if form.get("code")? != SIGN_IN_CODE {
        return None;
    }
    let (user, team) = SIGNED_IN_USER;
    let mut claims = standard_claims(&endpoint.issuer, form.get("resource")?, user);
    claims["team"] = json!(team);
    let token = mint_with(&endpoint.keys, Some(ACCESS_TOKEN_TYPE), &claims).ok()?;
    let answer = json!({"access_token": token, "token_type": "Bearer"});
    Some(Json(answer).into_response())
}

/// Accepts any client registration.
async fn register_client() -> Response {
    let client = json!({"client_id": REGISTERED_CLIENT_ID});
    (StatusCode::CREATED, Json(client)).into_response()
}

/// Serves the published keys. The `Cache-Control` header asks clients to fetch the key set again
/// after one second. agentgateway refreshes a key set when that time runs out, but never more
/// often than once a minute (and every 15 minutes when the header is missing), so a gateway using
/// this issuer sees a rotation within about a minute.
async fn serve_key_set(State(endpoint): State<EndpointState>) -> Response {
    let state = lock_keys(&endpoint.keys);
    if state.failing {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let keys = JwkSet {
        keys: state
            .published
            .iter()
            .map(|key| key.public.clone())
            .collect(),
    };
    (
        [(axum::http::header::CACHE_CONTROL, "max-age=1")],
        Json(keys),
    )
        .into_response()
}

/// Answers with a token for a sign-in's code, or for another token.
async fn issue_token(state: State<EndpointState>, body: Bytes) -> Response {
    let form: HashMap<String, String> = form_urlencoded::parse(&body).into_owned().collect();
    if form.get("grant_type").map(String::as_str) == Some("authorization_code") {
        return redeem_code(&state, &form).unwrap_or_else(|| {
            let error = json!({"error": "invalid_grant"});
            (StatusCode::BAD_REQUEST, Json(error)).into_response()
        });
    }
    exchange_token(state, body).await
}

/// Answers an RFC 8693 token exchange: records the request and, if it is a well-formed token
/// exchange of a non-empty access token for exactly one audience, replies with a new access token
/// for that audience. Anything else is refused with 400, so a test cannot mistake a malformed
/// request from the gateway for a success: a grant type other than token exchange gets
/// `unsupported_grant_type`; a repeated `grant_type`, `subject_token`, or `subject_token_type`, a
/// missing or empty subject token, a subject token type other than access token, or other than
/// exactly one audience gets `invalid_request`.
///
/// The subject token is not verified. The tests check what the gateway sends and which token
/// reaches each server, not the issuer's own checks.
///
/// After [`TokenIssuer::refuse_exchanges`], every request gets the refusal the test chose.
async fn exchange_token(State(endpoint): State<EndpointState>, body: Bytes) -> Response {
    let mut request = TokenExchangeRequest::default();
    let mut repeated = false;
    for (name, value) in form_urlencoded::parse(&body) {
        let value = value.into_owned();
        let single = match name.as_ref() {
            "grant_type" => &mut request.grant_type,
            "subject_token" => &mut request.subject_token,
            "subject_token_type" => &mut request.subject_token_type,
            "audience" => {
                request.audiences.push(value);
                continue;
            }
            _ => continue,
        };
        repeated |= single.replace(value).is_some();
    }
    let refusal = if repeated {
        Some("invalid_request")
    } else if request.grant_type.as_deref() != Some(TOKEN_EXCHANGE_GRANT) {
        Some("unsupported_grant_type")
    } else if request.subject_token.as_deref().is_none_or(str::is_empty)
        || request.subject_token_type.as_deref() != Some(ACCESS_TOKEN_TYPE_URN)
        || request.audiences.len() != 1
    {
        Some("invalid_request")
    } else {
        None
    };
    if let Some(error) = refusal {
        endpoint.exchanges.push(request);
        return (StatusCode::BAD_REQUEST, Json(json!({"error": error}))).into_response();
    }
    let chosen = endpoint
        .refusal
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some((status, error)) = chosen {
        endpoint.exchanges.push(request);
        let description = "The fake issuer was told to refuse every exchange.";
        return (
            status,
            Json(json!({"error": error, "error_description": description})),
        )
            .into_response();
    }
    let audience = request.audiences[0].clone();
    // The issued token names the user of the token exchanged, as a real issuer's does.
    let subject = request
        .subject_token
        .as_deref()
        .and_then(subject_of)
        .unwrap_or_else(|| "exchanged-subject".to_owned());
    let mut claims = standard_claims(&endpoint.issuer, &audience, &subject);
    // A new token id makes every issued token different, even two issued within the same second
    // for the same audience, so a test can tell which exchange a token came from.
    let minted = crate::ext_authz::new_id()
        .map_err(crate::Error::from)
        .and_then(|id| {
            claims["jti"] = json!(id);
            mint_with(&endpoint.keys, Some(ACCESS_TOKEN_TYPE), &claims)
        });
    match minted {
        Ok(token) => {
            request.issued_token = Some(token.clone());
            endpoint.exchanges.push(request);
            Json(json!({
                "access_token": token,
                "issued_token_type": ACCESS_TOKEN_TYPE_URN,
                "token_type": "Bearer",
                "expires_in": TOKEN_LIFETIME_SECONDS,
            }))
            .into_response()
        }
        Err(error) => {
            endpoint.exchanges.push(request);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "server_error", "error_description": error.to_string()})),
            )
                .into_response()
        }
    }
}

/// The `sub` claim of a token, read without checking its signature (the fake issuer only needs
/// to name the same user in the token it issues in exchange).
fn subject_of(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let bytes = Base64UrlUnpadded::decode_vec(payload).ok()?;
    let claims: Value = serde_json::from_slice(&bytes).ok()?;
    claims["sub"].as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{DecodingKey, Validation};

    fn verify(issuer: &TokenIssuer, token: &str) -> jsonwebtoken::errors::Result<Value> {
        verify_for(issuer, token, DEFAULT_AUDIENCE)
    }

    fn verify_for(
        issuer: &TokenIssuer,
        token: &str,
        audience: &str,
    ) -> jsonwebtoken::errors::Result<Value> {
        let header = jsonwebtoken::decode_header(token)?;
        let state = issuer.lock();
        let key = state
            .published
            .iter()
            .find(|key| Some(&key.kid) == header.kid.as_ref())
            .ok_or(jsonwebtoken::errors::ErrorKind::InvalidKeyFormat)?;
        let decoding = DecodingKey::from_jwk(&key.public)?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&[audience]);
        validation.set_issuer(&[issuer.issuer()]);
        Ok(jsonwebtoken::decode::<Value>(token, &decoding, &validation)?.claims)
    }

    #[tokio::test]
    async fn minted_tokens_verify_against_the_published_keys_across_rotation() {
        let issuer = TokenIssuer::start().await.expect("start issuer");
        let first = issuer.access_token("alice").expect("mint first token");
        let header = jsonwebtoken::decode_header(&first).expect("decode header");
        assert_eq!(header.typ.as_deref(), Some(ACCESS_TOKEN_TYPE));
        assert_eq!(header.kid.as_deref(), Some("key-1"));

        let new_kid = issuer.rotate().expect("rotate");
        let second = issuer.access_token("bob").expect("mint second token");
        assert_eq!(
            jsonwebtoken::decode_header(&second).expect("decode").kid,
            Some(new_kid)
        );
        assert_eq!(
            verify(&issuer, &first).expect("first verifies")["sub"],
            "alice"
        );
        assert_eq!(
            verify(&issuer, &second).expect("second verifies")["sub"],
            "bob"
        );

        issuer.retire("key-1");
        assert!(
            verify(&issuer, &first).is_err(),
            "retired key still verifies"
        );

        let served: JwkSet = crate::gateway::http_client()
            .get(format!("http://127.0.0.1:{}{JWKS_PATH}", issuer.port()))
            .send()
            .await
            .expect("fetch key set")
            .json()
            .await
            .expect("parse key set");
        let kids: Vec<_> = served
            .keys
            .iter()
            .filter_map(|key| key.common.key_id.clone())
            .collect();
        assert_eq!(kids, vec!["key-2".to_owned()]);
    }

    /// The shared secret is exactly the PEM document of the published key, so the token is the
    /// real attack and not just a token signed with an unrelated secret.
    #[test]
    fn the_public_key_is_the_shared_secret_in_pem_form() {
        use rsa::pkcs8::{EncodePublicKey, LineEnding};
        let private = rsa::PrivateKey::new(&mut getrandom::SysRng, KEY_BITS).expect("key");
        let der = private.to_pkcs1_der().expect("DER");
        let encoding = EncodingKey::from_rsa_der(der.as_bytes());
        let mut public = Jwk::from_encoding_key(&encoding, Algorithm::RS256).expect("JWK");
        public.common.key_id = Some("key-1".to_owned());
        let claims = standard_claims("http://issuer.invalid", DEFAULT_AUDIENCE, "alice");
        let token =
            mint_with_public_key_as_secret(&public, ACCESS_TOKEN_TYPE, &claims).expect("mint");

        let header = jsonwebtoken::decode_header(&token).expect("header");
        assert_eq!(header.alg, Algorithm::HS256);
        assert_eq!(header.kid.as_deref(), Some("key-1"));
        let pem = rsa::PublicKey::from(&private)
            .to_public_key_pem(LineEnding::LF)
            .expect("PEM");
        assert!(pem.starts_with("-----BEGIN PUBLIC KEY-----\n"));
        let mut validation = Validation::new(Algorithm::HS256);
        validation.set_audience(&[DEFAULT_AUDIENCE]);
        validation.set_issuer(&["http://issuer.invalid"]);
        let secret = DecodingKey::from_secret(pem.as_bytes()).expect("secret key");
        assert!(jsonwebtoken::decode::<Value>(&token, &secret, &validation).is_ok());
    }

    #[tokio::test]
    async fn token_exchange_issues_a_token_for_the_requested_audience_and_records_the_request() {
        let issuer = TokenIssuer::start().await.expect("start issuer");
        let caller = issuer.access_token("alice").expect("mint caller token");
        let url = format!("http://127.0.0.1:{}{TOKEN_PATH}", issuer.port());
        let form = |audiences: &[&str]| {
            let mut form = form_urlencoded::Serializer::new(String::new());
            form.append_pair("grant_type", TOKEN_EXCHANGE_GRANT)
                .append_pair("subject_token", &caller)
                .append_pair("subject_token_type", ACCESS_TOKEN_TYPE_URN);
            for audience in audiences {
                form.append_pair("audience", audience);
            }
            form.finish()
        };
        let client = crate::gateway::http_client();
        let post = |body: String| {
            client
                .post(&url)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(body)
                .send()
        };

        let reply: Value = post(form(&["server-a"]))
            .await
            .expect("exchange")
            .json()
            .await
            .expect("reply is JSON");
        let issued = reply["access_token"].as_str().expect("an access token");
        assert_eq!(reply["issued_token_type"], ACCESS_TOKEN_TYPE_URN);
        assert!(verify_for(&issuer, issued, "server-a").is_ok());
        assert!(
            verify(&issuer, issued).is_err(),
            "issued for the wrong audience"
        );

        // A request naming no audience is refused, so a test cannot mistake it for a success.
        let refused = post(form(&[])).await.expect("exchange");
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);

        let recorded = issuer.exchanges();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].audiences, vec!["server-a".to_owned()]);
        // Compared without `assert_eq!`, so a mismatch does not print tokens.
        assert!(
            recorded[0].subject_token.as_deref() == Some(caller.as_str()),
            "the recorded subject token is not the caller's token"
        );
        assert!(
            recorded[0].issued_token.as_deref() == Some(issued),
            "the recorded issued token is not the one returned"
        );
        assert!(
            recorded[1].issued_token.is_none(),
            "a refused request has an issued token"
        );
    }

    #[tokio::test]
    async fn token_exchange_answers_with_the_refusal_a_test_chose() {
        let issuer = TokenIssuer::start().await.expect("start issuer");
        issuer.refuse_exchanges(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable");
        let body = form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", TOKEN_EXCHANGE_GRANT)
            .append_pair("subject_token", "caller-token")
            .append_pair("subject_token_type", ACCESS_TOKEN_TYPE_URN)
            .append_pair("audience", "server-a")
            .finish();
        let reply = crate::gateway::http_client()
            .post(format!("http://127.0.0.1:{}{TOKEN_PATH}", issuer.port()))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .expect("exchange");
        assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
        let reply: Value = reply.json().await.expect("reply is JSON");
        assert_eq!(reply["error"], "temporarily_unavailable");
        let recorded = issuer.exchanges();
        assert_eq!(recorded.len(), 1);
        assert!(
            recorded[0].issued_token.is_none(),
            "a refusal issued a token"
        );
    }

    #[tokio::test]
    async fn token_exchange_refuses_malformed_requests() {
        let issuer = TokenIssuer::start().await.expect("start issuer");
        let url = format!("http://127.0.0.1:{}{TOKEN_PATH}", issuer.port());
        let client = crate::gateway::http_client();
        let grant = ("grant_type", TOKEN_EXCHANGE_GRANT);
        let subject = ("subject_token", "caller-token");
        let subject_type = ("subject_token_type", ACCESS_TOKEN_TYPE_URN);
        let audience = ("audience", "server-a");
        // What the case shows, the form fields sent, and the expected `error` value.
        type Case<'a> = (&'a str, Vec<(&'a str, &'a str)>, &'a str);
        let cases: [Case; 6] = [
            (
                "wrong grant type",
                vec![
                    ("grant_type", "client_credentials"),
                    subject,
                    subject_type,
                    audience,
                ],
                "unsupported_grant_type",
            ),
            (
                "missing subject token",
                vec![grant, subject_type, audience],
                "invalid_request",
            ),
            (
                "empty subject token",
                vec![grant, ("subject_token", ""), subject_type, audience],
                "invalid_request",
            ),
            (
                "wrong subject token type",
                vec![
                    grant,
                    subject,
                    (
                        "subject_token_type",
                        "urn:ietf:params:oauth:token-type:id_token",
                    ),
                    audience,
                ],
                "invalid_request",
            ),
            (
                "missing subject token type",
                vec![grant, subject, audience],
                "invalid_request",
            ),
            (
                "repeated subject token",
                vec![
                    grant,
                    subject,
                    ("subject_token", "other-token"),
                    subject_type,
                    audience,
                ],
                "invalid_request",
            ),
        ];
        for (what, pairs, expected) in &cases {
            let mut form = form_urlencoded::Serializer::new(String::new());
            form.extend_pairs(pairs.iter().copied());
            let response = client
                .post(&url)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(form.finish())
                .send()
                .await
                .expect("exchange");
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{what}");
            let reply: Value = response.json().await.expect("reply is JSON");
            assert_eq!(reply["error"], *expected, "{what}");
        }
        let recorded = issuer.exchanges();
        assert_eq!(recorded.len(), cases.len());
        assert!(
            recorded
                .iter()
                .all(|exchange| exchange.issued_token.is_none())
        );
        let shown = format!("{:?}", recorded[0]);
        assert!(
            !shown.contains("caller-token"),
            "Debug output shows a token: {shown}"
        );
    }
}
