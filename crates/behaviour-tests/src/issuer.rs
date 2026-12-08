//! A fake OAuth token issuer.
//!
//! It publishes its public signing keys as a JSON Web Key Set (JWKS) and mints RS256-signed
//! tokens with whatever claims and token type (`typ` header) a test asks for. Keys can be rotated
//! and retired so tests can check how the gateway follows key rotation.
//!
//! The signing keys are generated fresh in memory for each issuer and never written anywhere.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use jsonwebtoken::jwk::{Jwk, JwkSet, PublicKeyUse};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use rsa::pkcs1::EncodeRsaPrivateKey;
use serde_json::{Value, json};

use crate::{AbortOnDrop, Result, address_from_gateway, bind_any_port};

/// The path at which the issuer publishes its key set.
pub const JWKS_PATH: &str = "/.well-known/jwks.json";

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
}

/// A running fake token issuer. It stops when dropped.
pub struct TokenIssuer {
    port: u16,
    keys: Arc<Mutex<KeyState>>,
    _task: AbortOnDrop,
}

impl TokenIssuer {
    /// Generates a first signing key and starts serving the key set.
    pub async fn start() -> Result<Self> {
        let keys = Arc::new(Mutex::new(KeyState::default()));
        let (listener, port) = bind_any_port().await?;
        let issuer = Self {
            port,
            keys: keys.clone(),
            _task: AbortOnDrop(tokio::spawn(async move {
                let app = Router::new()
                    .route(JWKS_PATH, get(serve_key_set))
                    .with_state(keys);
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
        format!("http://{}", address_from_gateway(self.port))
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

    /// Stops publishing the key with this `kid`. Tokens it signed can no longer be verified once
    /// the gateway refreshes its copy of the key set.
    pub fn retire(&self, kid: &str) {
        self.lock().published.retain(|key| key.kid != kid);
    }

    /// Returns standard claims for an access token from this issuer: `iss`, `aud`
    /// ([`DEFAULT_AUDIENCE`]), `sub`, `iat`, `nbf`, and `exp`.
    pub fn standard_claims(&self, subject: &str) -> Value {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or_default();
        json!({
            "iss": self.issuer(),
            "aud": DEFAULT_AUDIENCE,
            "sub": subject,
            "iat": now,
            "nbf": now,
            "exp": now + TOKEN_LIFETIME_SECONDS,
        })
    }

    /// Signs `claims` with the current key. `typ` sets the token type header; `None` leaves it
    /// out.
    pub fn mint(&self, typ: Option<&str>, claims: &Value) -> Result<String> {
        let state = self.lock();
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

    /// Mints an access token (`typ` [`ACCESS_TOKEN_TYPE`]) with the standard claims.
    pub fn access_token(&self, subject: &str) -> Result<String> {
        self.mint(Some(ACCESS_TOKEN_TYPE), &self.standard_claims(subject))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, KeyState> {
        lock_keys(&self.keys)
    }
}

fn lock_keys(keys: &Mutex<KeyState>) -> std::sync::MutexGuard<'_, KeyState> {
    // Every update to the key state is a single push, retain, or assignment, so a panic while
    // holding the lock cannot leave it half changed.
    keys.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn serve_key_set(State(keys): State<Arc<Mutex<KeyState>>>) -> Json<JwkSet> {
    let state = lock_keys(&keys);
    Json(JwkSet {
        keys: state
            .published
            .iter()
            .map(|key| key.public.clone())
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{DecodingKey, Validation};

    fn verify(issuer: &TokenIssuer, token: &str) -> jsonwebtoken::errors::Result<Value> {
        let header = jsonwebtoken::decode_header(token)?;
        let state = issuer.lock();
        let key = state
            .published
            .iter()
            .find(|key| Some(&key.kid) == header.kid.as_ref())
            .ok_or(jsonwebtoken::errors::ErrorKind::InvalidKeyFormat)?;
        let decoding = DecodingKey::from_jwk(&key.public)?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&[DEFAULT_AUDIENCE]);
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
}
