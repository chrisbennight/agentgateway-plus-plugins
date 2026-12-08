//! The example configuration in `examples/agentgateway/config.yaml` loads on the pinned image.
//!
//! The file is used as it is, with one exception: agentgateway fetches the identity provider's
//! signing keys when it starts and refuses to start if it cannot, so the address of the key set
//! is pointed at the fake token issuer. Every other upstream (the companion service, the model
//! servers, the collector) is left unreachable on purpose: the gateway must still start, and
//! must refuse requests whose authorization check cannot be made.

use behaviour_tests::gateway::Gateway;
use behaviour_tests::issuer::TokenIssuer;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::support::send;

const EXAMPLE_CONFIG: &str = include_str!("../../../../examples/agentgateway/config.yaml");

/// The key set address written in the example.
const EXAMPLE_JWKS_URL: &str = "http://keycloak:8080/realms/agw-plus/protocol/openid-connect/certs";

/// The issuer and audience the example expects in a token.
const EXAMPLE_ISSUER: &str = "http://keycloak:8080/realms/agw-plus";
const EXAMPLE_AUDIENCE: &str = "agw-plus-gateway";

/// The file the example reads the token exchange client secret from, relative to
/// `/etc/agentgateway`.
const CLIENT_SECRET_FILE: &str = "secrets/keycloak-client-secret";

/// The `agentgateway` log lines at warning level or above, other than request log entries.
fn startup_problems(logs: &str) -> Vec<&str> {
    logs.lines()
        .filter(|line| {
            let entry = line
                .split_once(' ')
                .and_then(|(_, entry)| serde_json::from_str::<Value>(entry).ok());
            match entry {
                Some(entry) => {
                    entry["scope"] != "request"
                        && matches!(entry["level"].as_str(), Some("warn" | "error"))
                }
                // A line that is not JSON is unexpected with `logging.format: json`; show it.
                None => true,
            }
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn example_configuration_loads_and_refuses_unchecked_requests() {
    let issuer = TokenIssuer::start().await.expect("start issuer");
    assert_eq!(
        EXAMPLE_CONFIG.matches(EXAMPLE_JWKS_URL).count(),
        1,
        "the example should name the key set address once"
    );
    let config = EXAMPLE_CONFIG.replace(EXAMPLE_JWKS_URL, &issuer.jwks_url_from_gateway());
    let gateway = Gateway::start_with_text(
        &config,
        &[(
            CLIENT_SECRET_FILE,
            b"demo-gateway-secret-change-me".as_slice(),
        )],
    )
    .await
    .expect("the example configuration loads and the gateway becomes ready");

    let logs = gateway.logs();
    assert!(
        logs.contains("loaded config from"),
        "the gateway did not report loading the configuration:\n{logs}"
    );
    let problems = startup_problems(&logs);
    assert!(
        problems.is_empty(),
        "the gateway logged warnings or errors while loading the example:\n{}",
        problems.join("\n")
    );

    let chat = |authorization: Option<String>| {
        let mut request = gateway
            .client()
            .post(gateway.url("/v1/chat/completions"))
            .json(
                &json!({"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]}),
            );
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
        }
        send(request)
    };

    // No credential: strict token checks refuse the request.
    let (status, body) = chat(None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "no token; body: {body}");

    // A valid access token passes the token checks, but the companion service cannot be reached,
    // so the route check fails and the request is refused.
    let mut claims = issuer.standard_claims("alice");
    claims["iss"] = json!(EXAMPLE_ISSUER);
    claims["aud"] = json!(EXAMPLE_AUDIENCE);
    let token = issuer.mint(Some("at+jwt"), &claims).expect("mint token");
    let (status, body) = chat(Some(format!("Bearer {token}"))).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "valid token, unreachable companion service; body: {body}"
    );

    // A credential with the API key prefix goes to the API key route, which refuses an unknown
    // key.
    let (status, body) = chat(Some("Bearer agwp_not-a-configured-key".to_owned())).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unknown API key; body: {body}"
    );
    let logs = gateway.logs();
    assert!(
        logs.lines()
            .any(|line| line.contains(r#""route":"default/chat-api-key""#)
                && line.contains(r#""http.status":401"#)),
        "the unknown API key was not handled by the API key route:\n{logs}"
    );
}
