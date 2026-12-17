//! The identity provider the stack signs in with, as the tests reach it.
//!
//! The tests take nothing about the provider from its product: they find it from the stack's own
//! configuration and from the standards.
//!
//! - The issuer comes from the mounted gateway file (`jwtAuth.issuer`).
//! - The token endpoint and the signing-key set come from the provider's OpenID Connect discovery
//!   document (`<issuer>/.well-known/openid-configuration`). The document gives addresses as the
//!   containers see them; the tests send the same paths to the port Compose publishes.
//! - A caller is recorded as `<issuer>#<sub>`, built from the discovered issuer.
//!
//! What has no standard way differs per provider and lives in [`TokenSource`]: how a test signs
//! in as a demo user, how it exchanges a token as the gateway, and how it gets a token that is not
//! an access token. Keycloak's admin API is for Keycloak only: a test that needs it asks for it
//! with [`IdentityProvider::keycloak_admin`], which names the reason.

use base64ct::{Base64UrlUnpadded, Encoding};
use reqwest::{StatusCode, Url};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use yaml_rust2::YamlLoader;

use crate::{GATEWAY_AUDIENCE, Stack, example_setting, repository};

/// The identity provider of a running stack, with its endpoints found through discovery.
pub(crate) struct IdentityProvider {
    /// The issuer, exactly as the provider's tokens name it.
    issuer: String,
    /// The `scheme://host:port` the containers reach the provider at, which starts the issuer.
    origin: String,
    /// The `127.0.0.1:port` address the tests reach the provider at.
    published: String,
    token_endpoint: String,
    authorization_endpoint: String,
    jwks_uri: String,
    tokens: TokenSource,
}

/// How the tests get tokens from a provider: one variant per provider, chosen by the name of its
/// Compose service. A provider added to the tests adds a variant here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenSource {
    /// The default Keycloak clients disable authorization code sign-in and have no registered
    /// redirects. The password grant is only a test shortcut for these isolated clients.
    KeycloakDemoRealm,
    Navikt,
}

impl TokenSource {
    /// The token source for the provider behind the Compose service `service`.
    fn for_service(service: &str) -> Self {
        match service {
            "keycloak" => Self::KeycloakDemoRealm,
            "oauth" => Self::Navikt,
            other => panic!(
                "the tests have no token source for the identity provider service {other:?}: add \
                 one to TokenSource in crates/behaviour-tests/tests/compose/provider.rs"
            ),
        }
    }
}

impl IdentityProvider {
    /// Finds the provider of `stack` from the issuer the example gateway trusts, and reads its
    /// endpoints from its discovery document. The document must name the same issuer (OpenID
    /// Connect Discovery 1.0, section 4.3), and its endpoints must be served by the same host.
    pub(crate) async fn discover(stack: &Stack) -> Self {
        let issuer = configured_issuer(stack);
        let url = reqwest::Url::parse(&issuer)
            .unwrap_or_else(|error| panic!("the issuer {issuer:?} is a URL: {error}"));
        let service = url
            .host_str()
            .unwrap_or_else(|| panic!("the issuer {issuer:?} names a host"));
        let port = url
            .port_or_known_default()
            .unwrap_or_else(|| panic!("the issuer {issuer:?} has a port"));
        let origin = url.origin().ascii_serialization();
        let tokens = TokenSource::for_service(service);
        let published = stack.published(service, &port.to_string());
        let mut provider = Self {
            issuer: issuer.clone(),
            origin,
            published,
            token_endpoint: String::new(),
            authorization_endpoint: String::new(),
            jwks_uri: String::new(),
            tokens,
        };
        let discovery = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
        let document: Value = provider
            .request(reqwest::Method::GET, &discovery)
            .send()
            .await
            .expect("the identity provider answers")
            .error_for_status()
            .expect("the identity provider serves its discovery document")
            .json()
            .await
            .expect("a JSON discovery document");
        assert_eq!(
            document["issuer"], issuer,
            "the discovery document names the issuer the gateway trusts"
        );
        let endpoint = |name: &str| {
            document[name]
                .as_str()
                .unwrap_or_else(|| panic!("the discovery document names its {name}"))
                .to_owned()
        };
        provider.token_endpoint = endpoint("token_endpoint");
        provider.authorization_endpoint = endpoint("authorization_endpoint");
        provider.jwks_uri = endpoint("jwks_uri");
        provider
    }

    /// The issuer, exactly as the provider's tokens name it.
    pub(crate) fn issuer(&self) -> &str {
        &self.issuer
    }

    /// How the companion service records the caller of `token`: the issuer and the token's
    /// subject, joined by `#`.
    pub(crate) fn user_id(&self, token: &str) -> String {
        format!("{}#{}", self.issuer, crate::subject(token))
    }

    /// The address the tests reach `url` at: the same path and query on the port Compose
    /// publishes. `url` must be on the provider's own origin, as the containers see it, with no
    /// user information, so a misleading discovery document cannot send the tests elsewhere.
    fn reachable(&self, url: &str) -> String {
        let parsed = reqwest::Url::parse(url)
            .unwrap_or_else(|error| panic!("the provider's address {url:?} is a URL: {error}"));
        assert!(
            parsed.origin().ascii_serialization() == self.origin
                && parsed.username().is_empty()
                && parsed.password().is_none(),
            "{url} is not served by the identity provider at {}",
            self.origin
        );
        let query = parsed
            .query()
            .map(|query| format!("?{query}"))
            .unwrap_or_default();
        format!("http://{}{}{query}", self.published, parsed.path())
    }

    pub(crate) fn authorization_url(&self) -> &str {
        &self.authorization_endpoint
    }

    pub(crate) fn token_url(&self) -> &str {
        &self.token_endpoint
    }

    pub(crate) fn is_keycloak(&self) -> bool {
        self.tokens == TokenSource::KeycloakDemoRealm
    }

    /// The mock gets its public origin from the Host header. Connect only to the published
    /// loopback port after checking the endpoint origin.
    pub(crate) fn request(
        &self,
        method: reqwest::Method,
        endpoint: &str,
    ) -> reqwest::RequestBuilder {
        let request = provider_client().request(method, self.reachable(endpoint));
        match self.tokens {
            TokenSource::Navikt => request.header(
                reqwest::header::HOST,
                self.origin.trim_start_matches("http://"),
            ),
            TokenSource::KeycloakDemoRealm => request,
        }
    }

    /// The test client selects a scripted identity, and the server returns the authorization
    /// code directly without showing a login form.
    async fn navikt_sign_in(&self, client: &str, user: &str) -> String {
        let client = format!("{client}-{user}");
        let redirect = "http://127.0.0.1:3000/callback";
        let mut random = [0u8; 32];
        getrandom::fill(&mut random).expect("PKCE randomness");
        let verifier = Base64UrlUnpadded::encode_string(&random);
        let challenge = Base64UrlUnpadded::encode_string(&Sha256::digest(verifier.as_bytes()));
        let mut url = Url::parse(self.authorization_url()).expect("authorization URL");
        url.query_pairs_mut().extend_pairs([
            ("client_id", client.as_str()),
            ("response_type", "code"),
            ("redirect_uri", redirect),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ]);
        let result = self
            .request(reqwest::Method::GET, url.as_str())
            .send()
            .await
            .expect("authorization response");
        assert!(
            result.status().is_redirection(),
            "authorization returned {}",
            result.status()
        );
        let location = result.headers()[reqwest::header::LOCATION]
            .to_str()
            .expect("redirect");
        let redirect_url = Url::parse(location).expect("redirect URL");
        assert!(
            location.starts_with(&format!("{redirect}?")),
            "unexpected redirect"
        );
        let code = redirect_url
            .query_pairs()
            .find(|(key, _)| key == "code")
            .expect("authorization code")
            .1;
        let form = [
            ("grant_type", "authorization_code"),
            ("client_id", client.as_str()),
            ("redirect_uri", redirect),
            ("code", code.as_ref()),
            ("code_verifier", verifier.as_str()),
        ];
        token_request(
            self.request(reqwest::Method::POST, self.token_url()),
            &form,
            "authorization code",
        )
        .await
    }

    /// Signs in the demo user `user` and returns the access token.
    pub(crate) async fn user_token(&self, user: &str) -> String {
        match self.tokens {
            TokenSource::Navikt => self.navikt_sign_in("model", user).await,
            TokenSource::KeycloakDemoRealm => {
                self.keycloak_password_sign_in("agw-plus-demo-cli", user)
                    .await
            }
        }
    }

    pub(crate) async fn admin_token(&self, user: &str) -> String {
        match self.tokens {
            TokenSource::Navikt => self.navikt_sign_in("admin", user).await,
            TokenSource::KeycloakDemoRealm => {
                self.keycloak_password_sign_in("agw-plus-admin-cli", user)
                    .await
            }
        }
    }

    /// Only the isolated test realm gets a client that issues a token for both APIs.
    pub(crate) async fn dual_token(&self, user: &str) -> String {
        match self.tokens {
            TokenSource::Navikt => self.navikt_sign_in("dual", user).await,
            TokenSource::KeycloakDemoRealm => {
                let id = "agw-plus-test-both";
                KeycloakAdmin { provider: self }
                    .add_test_client(id, true)
                    .await;
                self.keycloak_password_sign_in(id, user).await
            }
        }
    }

    /// Exchanges `token`, as the gateway's client, for a token addressed to the server group
    /// `audience`, as the gateway does before a request reaches that group.
    pub(crate) async fn exchanged_token(&self, token: &str, audience: &str) -> String {
        access_token(self.exchange(token, audience).await, "token exchange")
    }

    /// Only the Keycloak realm limits the gateway client's audience by scope.
    /// Navikt copies the requested audience into the token.
    pub(crate) async fn check_exchange_scope(&self, token: &str) {
        if self.is_keycloak() {
            let (status, body) = self.exchange(token, "agw-plus-demo-cli").await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["error"], "invalid_request");
        }
    }

    async fn exchange(&self, token: &str, audience: &str) -> (StatusCode, Value) {
        let secret = example_setting("TOKEN_EXCHANGE_CLIENT_SECRET");
        let form = [
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("client_id", GATEWAY_AUDIENCE),
            ("client_secret", secret.as_str()),
            ("subject_token", token),
            (
                "subject_token_type",
                "urn:ietf:params:oauth:token-type:access_token",
            ),
            ("audience", audience),
        ];
        token_response(self.request(reqwest::Method::POST, self.token_url()), &form).await
    }

    /// A token the provider signs for the gateway's audience, for the demo user `user`, whose
    /// header type is `JWT` instead of `at+jwt`: it passes the gateway's signature, issuer, and
    /// audience checks but is not an access token by RFC 9068. Call it once per stack.
    pub(crate) async fn untyped_user_token(&self, user: &str) -> String {
        match self.tokens {
            TokenSource::Navikt => self.navikt_sign_in("untyped", user).await,
            TokenSource::KeycloakDemoRealm => {
                // Keycloak sets the token type per client, so the test adds a client without the
                // `at+jwt` setting through the admin API.
                let client_id = "agw-plus-test-untyped-tokens";
                KeycloakAdmin { provider: self }
                    .add_test_client(client_id, false)
                    .await;
                self.keycloak_password_sign_in(client_id, user).await
            }
        }
    }

    /// The public key the provider publishes under `kid` in its signing-key set.
    pub(crate) async fn public_key(&self, kid: &str) -> jsonwebtoken::jwk::Jwk {
        let keys: jsonwebtoken::jwk::JwkSet = self
            .request(reqwest::Method::GET, &self.jwks_uri)
            .send()
            .await
            .expect("the identity provider answers")
            .json()
            .await
            .expect("a key set");
        keys.find(kid)
            .cloned()
            .unwrap_or_else(|| panic!("the identity provider publishes the key {kid}"))
    }

    /// The key ids in the provider's signing-key set, with every `Cache-Control` value of the
    /// answer and its `Expires` header, if any.
    pub(crate) async fn published_keys(&self) -> (Vec<String>, Vec<String>, Option<String>) {
        let response = self
            .request(reqwest::Method::GET, &self.jwks_uri)
            .send()
            .await
            .expect("the identity provider answers");
        assert_eq!(response.status(), StatusCode::OK, "the key set");
        let headers = response.headers();
        let cache_control = headers
            .get_all(reqwest::header::CACHE_CONTROL)
            .iter()
            .map(|value| value.to_str().unwrap_or("(not text)").to_owned())
            .collect();
        let expires = headers
            .get(reqwest::header::EXPIRES)
            .map(|value| value.to_str().unwrap_or("(not text)").to_owned());
        let keys: Value = response.json().await.expect("a key set");
        let kids = keys["keys"]
            .as_array()
            .expect("a list of keys")
            .iter()
            .filter_map(|key| key["kid"].as_str().map(str::to_owned))
            .collect();
        (kids, cache_control, expires)
    }

    /// Keycloak's admin API, for a test that needs it, or `None` for any other provider. KEYCLOAK
    /// ONLY: adding clients and rotating signing keys have no standard API, so a test that does
    /// them runs only against Keycloak.
    pub(crate) fn keycloak_admin(&self) -> Option<KeycloakAdmin<'_>> {
        self.is_keycloak()
            .then_some(KeycloakAdmin { provider: self })
    }

    /// Signs in the demo user `user` at Keycloak with the public client `client_id`, with the
    /// password grant (a test shortcut, see [`TokenSource::KeycloakDemoRealm`]).
    async fn keycloak_password_sign_in(&self, client_id: &str, user: &str) -> String {
        let password = format!("{user}-demo-password");
        let form = [
            ("grant_type", "password"),
            ("client_id", client_id),
            ("username", user),
            ("password", password.as_str()),
        ];
        token_request(
            self.request(reqwest::Method::POST, self.token_url()),
            &form,
            &format!("sign-in for {user}"),
        )
        .await
    }
}

/// Keycloak's admin API for the example realm, signed in as the demo administrator. KEYCLOAK
/// ONLY: see [`IdentityProvider::keycloak_admin`].
pub(crate) struct KeycloakAdmin<'a> {
    provider: &'a IdentityProvider,
}

impl KeycloakAdmin<'_> {
    /// An access token for the admin API, from the master realm's `admin-cli` client. Each call
    /// signs in again, so a slow test never holds an expired token.
    async fn token(&self) -> String {
        let password = example_setting("KEYCLOAK_ADMIN_PASSWORD");
        let form = [
            ("grant_type", "password"),
            ("client_id", "admin-cli"),
            ("username", "admin"),
            ("password", password.as_str()),
        ];
        let endpoint = format!(
            "http://{}/realms/master/protocol/openid-connect/token",
            self.provider.published
        );
        token_request(
            provider_client().post(endpoint),
            &form,
            "administrator sign-in",
        )
        .await
    }

    /// Sends a request to the example realm's admin API at `path`, and returns the status and the
    /// answer: JSON, `null` when empty, or the text when it is not JSON.
    pub(crate) async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = provider_client()
            .request(
                method,
                format!(
                    "http://{}/admin/realms/agw-plus{path}",
                    self.provider.published
                ),
            )
            .bearer_auth(self.token().await);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.expect("Keycloak answers");
        let status = response.status();
        let text = response.text().await.expect("body");
        let body = if text.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or(Value::String(text))
        };
        (status, body)
    }

    /// Issue either a normal access token with both audiences or a model token of type JWT.
    async fn add_test_client(&self, client_id: &str, both: bool) {
        let mut scopes = vec!["agw-plus-identity", "agw-plus-gateway-audience"];
        if both {
            scopes.push("agw-plus-admin-audience");
        }
        let (status, answer) = self
            .request(
                reqwest::Method::POST,
                "/clients",
                Some(json!({
                    "clientId": client_id,
                    "publicClient": true,
                    "standardFlowEnabled": false,
                    "directAccessGrantsEnabled": true,
                    "defaultClientScopes": scopes,
                    "attributes": {"access.token.header.type.rfc9068": both.to_string()},
                })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "adding a client: {answer}");
    }
}

/// An HTTP client for the provider that follows no redirects, so a request checked to go to the
/// provider's own origin, with a password or a token in it, cannot be sent on elsewhere.
fn provider_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client")
}

/// Send the form to the provider and return its access token. On failure, report only the
/// provider's error code.
pub(crate) async fn token_request(
    request: reqwest::RequestBuilder,
    form: &[(&str, &str)],
    what: &str,
) -> String {
    access_token(token_response(request, form).await, what)
}

async fn token_response(
    request: reqwest::RequestBuilder,
    form: &[(&str, &str)],
) -> (StatusCode, Value) {
    let body = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish();
    let response = request
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .expect("the identity provider answers");
    let status = response.status();
    let body: Value = response.json().await.expect("a JSON answer");
    (status, body)
}

fn access_token((status, body): (StatusCode, Value), what: &str) -> String {
    assert_eq!(status, StatusCode::OK, "{what}: {}", body["error"]);
    body["access_token"]
        .as_str()
        .expect("an access token")
        .to_owned()
}

pub(crate) fn use_navikt() -> bool {
    match std::env::var("AGW_PLUS_TEST_PROVIDER").as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("keycloak") => false,
        Ok("navikt") => true,
        _ => panic!("AGW_PLUS_TEST_PROVIDER must be keycloak or navikt"),
    }
}

fn settings(path: &str) -> String {
    let text = std::fs::read_to_string(repository().join(path)).expect("example configuration");
    if !use_navikt() {
        return text;
    }
    text.replace("keycloak:8080", "oauth:8080")
        .replace(
            "/realms/agw-plus/protocol/openid-connect/certs",
            "/test/jwks",
        )
        .replace(
            "/realms/agw-plus/protocol/openid-connect/token",
            "/test/token",
        )
        .replace("/realms/agw-plus", "/test")
}

pub(crate) fn gateway_config() -> String {
    settings("examples/agentgateway/config.yaml")
}

pub(crate) fn companion_config() -> String {
    settings("examples/companion/companion.toml")
}

fn configured_issuer(stack: &Stack) -> String {
    let text = stack.gateway_text();
    let documents = YamlLoader::load_from_str(&text).expect("the example configuration is YAML");
    documents[0]["gateways"]["default"]["jwtAuth"]["issuer"]
        .as_str()
        .expect("the example gateway names the issuer it trusts")
        .to_owned()
}

/// Checks that a token the gateway got by exchange names the gateway's client as the party that
/// asked for it, through the standard claims a provider may add, as a model server reported them
/// (an empty text for a claim the token lacks): `client_id` (RFC 9068), or `act` (RFC 8693) as
/// JSON text whose `client_id` or `sub` is the client. A provider that adds neither, such as the
/// example Keycloak, leaves the audience and subject to tell the exchanged token apart, which the
/// callers check. `azp` is not used: it is an OpenID Connect ID-token claim.
pub(crate) fn assert_exchanged_by_gateway(client_id: &str, act: &str, what: &str) {
    if !client_id.is_empty() {
        assert_eq!(client_id, GATEWAY_AUDIENCE, "{what}: client_id");
    }
    if !act.is_empty() {
        let actor: Value = serde_json::from_str(act)
            .unwrap_or_else(|error| panic!("{what}: act is JSON ({error}): {act}"));
        let named = [&actor["client_id"], &actor["sub"]]
            .iter()
            .any(|value| value.as_str() == Some(GATEWAY_AUDIENCE));
        assert!(named, "{what}: act names the gateway's client: {act}");
    }
}
