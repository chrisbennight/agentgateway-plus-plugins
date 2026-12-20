//! Both kinds of pre-registered client use one MCP resource. Only the issuer
//! runs in Compose. The checked listener reaches local test services.

use base64ct::{Base64UrlUnpadded, Encoding};
use behaviour_tests::{
    address_from_gateway,
    gateway::Gateway,
    mcp_server::{McpServer, Transport},
};
use companion::admin::store::{Actor, decide_tool, pending_tools};
use reqwest::{Method, StatusCode, Url};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    Stack,
    admin::browser,
    mcp_client::McpClient,
    policy::PolicyService,
    provider::{IdentityProvider, token_request, use_navikt},
    support::{Database, config_with_policy, wait_until_ready},
    tls,
};

const RESOURCE: &str = "https://mcp.example.test/mcp";
const HUMAN: &str = "agw-plus-mcp-user";
const SERVICE: &str = "agw-plus-mcp-service";
const USER: &str = "mcp-reader";

fn random() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("random bytes");
    Base64UrlUnpadded::encode_string(&bytes)
}

// Keycloak assigns the audience by client. The mock provider uses the
// resource parameter in its mapping. Neither registers clients on demand.
async fn provision(provider: &IdentityProvider, redirect: &str, password: &str, secret: &str) {
    let Some(admin) = provider.keycloak_admin() else {
        return;
    };
    let (status, _) = admin
        .request(
            Method::POST,
            "/users",
            Some(json!({
                "username": USER, "enabled": true, "firstName": "MCP", "lastName": "Reader",
                "email": "reader@example.test", "emailVerified": true,
                "credentials": [{"type":"password", "value":password, "temporary":false}]
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    for client in [HUMAN, SERVICE] {
        let human = client == HUMAN;
        let mut settings = json!({
            "clientId": client, "protocol":"openid-connect", "publicClient":human,
            "standardFlowEnabled":human, "serviceAccountsEnabled":!human,
            "directAccessGrantsEnabled":false, "defaultClientScopes":[],
            "attributes":{"access.token.header.type.rfc9068":"true"},
            "protocolMappers":[
                {"name":"Subject", "protocol":"openid-connect", "protocolMapper":"oidc-sub-mapper",
                 "config":{"access.token.claim":"true"}},
                {"name":"MCP resource", "protocol":"openid-connect",
                 "protocolMapper":"oidc-audience-mapper",
                 "config":{"included.custom.audience":RESOURCE, "access.token.claim":"true"}},
                {"name":"Support team", "protocol":"openid-connect",
                 "protocolMapper":"oidc-hardcoded-claim-mapper",
                 "config":{"claim.name":"team", "claim.value":"support",
                           "jsonType.label":"String", "access.token.claim":"true"}}
            ]
        });
        if human {
            settings["redirectUris"] = json!([redirect]);
            settings["attributes"]["pkce.code.challenge.method"] = json!("S256");
        } else {
            settings["secret"] = json!(secret);
        }
        let (status, _) = admin
            .request(Method::POST, "/clients", Some(settings))
            .await;
        assert_eq!(status, StatusCode::CREATED);
    }
}

async fn grants(stack: &Stack, provider: &IdentityProvider) -> [String; 2] {
    let password = random();
    let secret = random();
    // The headless browser stays on the local issuer. The authorization
    // code is a URL fragment and never reaches the callback's HTTP server.
    let redirect = if provider.is_keycloak() {
        format!("{}/protocol/openid-connect/certs", provider.issuer())
    } else {
        "http://127.0.0.1:3000/callback".into()
    };
    provision(provider, &redirect, &password, &secret).await;
    let verifier = random();
    let state = random();
    let challenge = Base64UrlUnpadded::encode_string(&Sha256::digest(verifier.as_bytes()));
    let mut url = Url::parse(provider.authorization_url()).expect("authorization URL");
    url.query_pairs_mut().extend_pairs([
        ("client_id", HUMAN),
        ("response_type", "code"),
        ("redirect_uri", &redirect),
        ("code_challenge_method", "S256"),
        ("code_challenge", &challenge),
        ("state", &state),
        ("resource", RESOURCE),
    ]);
    let location = if provider.is_keycloak() {
        url.query_pairs_mut()
            .append_pair("response_mode", "fragment");
        browser::login(
            &stack.published("browser", "4444"),
            url.as_str(),
            &redirect,
            USER,
            &password,
        )
        .await
    } else {
        let result = provider
            .request(Method::GET, url.as_str())
            .send()
            .await
            .expect("authorization");
        assert!(result.status().is_redirection());
        result.headers()[reqwest::header::LOCATION]
            .to_str()
            .expect("redirect")
            .to_owned()
    };
    let delimiter = if provider.is_keycloak() { '#' } else { '?' };
    let params = location
        .strip_prefix(&redirect)
        .and_then(|suffix| suffix.strip_prefix(delimiter))
        .expect("registered callback");
    let mut fields = form_urlencoded::parse(params.as_bytes());
    assert!(fields.clone().any(|(k, v)| k == "state" && v == state));
    let code = fields
        .find(|(key, _)| key == "code")
        .expect("authorization code")
        .1;
    let user = token_request(
        provider.request(Method::POST, provider.token_url()),
        &[
            ("grant_type", "authorization_code"),
            ("client_id", HUMAN),
            ("redirect_uri", &redirect),
            ("code", &code),
            ("code_verifier", &verifier),
            ("resource", RESOURCE),
        ],
        "MCP authorization code",
    )
    .await;
    let service = token_request(
        provider.request(Method::POST, provider.token_url()),
        &[
            ("grant_type", "client_credentials"),
            ("client_id", SERVICE),
            ("client_secret", &secret),
            ("resource", RESOURCE),
        ],
        "MCP client credentials",
    )
    .await;
    [user, service]
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs a local provider with Docker Compose"]
async fn human_and_service_grants_reach_the_same_approved_tool() {
    let mut stack = Stack::new("mcp-sign-in");
    if use_navikt() {
        stack.compose_ok(&["up", "--wait", "--wait-timeout", "600", "oauth"]);
    } else {
        browser::attach_browser(&mut stack, "edge");
        stack.compose_ok(&[
            "up",
            "--wait",
            "--wait-timeout",
            "600",
            "keycloak",
            "browser",
        ]);
    }
    let provider = IdentityProvider::discover(&stack).await;
    let tokens = grants(&stack, &provider).await;
    let mut keys = serde_json::Map::new();
    for token in &tokens {
        let payload = token.split('.').nth(1).expect("JWT");
        let claims: Value =
            serde_json::from_slice(&Base64UrlUnpadded::decode_vec(payload).expect("base64url"))
                .expect("claims");
        assert!(claims["iss"] == provider.issuer());
        assert!(
            claims["aud"] == RESOURCE
                || claims["aud"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v == RESOURCE)),
            "issuer returned the wrong MCP audience"
        );
        let kid = jsonwebtoken::decode_header(token)
            .expect("header")
            .kid
            .expect("key ID");
        keys.insert(kid.clone(), json!(provider.public_key(&kid).await));
    }
    assert!(provider.user_id(&tokens[0]) != provider.user_id(&tokens[1]));
    let jwks = json!({"keys":keys.values().collect::<Vec<_>>()}).to_string();
    let database = Database::empty().await;
    let mut policy = PolicyService::start().await;
    let shared = format!(
        r#"
        [policy]
        kind = "cedar"
        url = "http://{}"
        timeout_ms = 150
        [sign_in]
        model_resource = "http://127.0.0.1:3000"
        mcp_resource = "{RESOURCE}"
        [[sign_in.issuers]]
        issuer = "{}"
        "#,
        policy.address,
        provider.issuer()
    );
    let settings = config_with_policy(&database.url, &shared);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let started = companion::server::start(settings, async {
        let _ = stopped.await;
    })
    .await
    .expect("companion");
    wait_until_ready(&started).await;
    let check = address_from_gateway(started.checks.port());
    let tickets = McpServer::with_transport("tickets", &["read"], Transport::Stateless)
        .await
        .expect("tickets");
    let server = tls::Listener::start(tickets.port()).await;
    // Use the stored-key target alone. The provider's public keys come from
    // discovery and the gateway checks the signature on each call.
    let example = include_str!("../../../../examples/agentgateway/mcp.yaml");
    let (before, targets) = example.split_once("      - name: docs").expect("docs");
    let (_, tickets_config) = targets
        .split_once("      - name: tickets")
        .expect("tickets");
    let config = format!("{before}      - name: tickets{tickets_config}")
        .replace(
            "url: https://identity.example.test/jwks",
            "file: /etc/agentgateway/jwks.json",
        )
        .replace("https://identity.example.test", provider.issuer())
        .replace("companion:9000", &check)
        .replace("https://tickets.example.test/mcp", &server.url);
    let key = random();
    let gateway = Gateway::start_with_text(
        &config,
        &[
            ("tickets.key", key.as_bytes()),
            ("tickets.crt", server.certificate.as_bytes()),
            ("jwks.json", jwks.as_bytes()),
        ],
    )
    .await
    .expect("checked gateway");
    let mut reader = McpClient::stateless(&gateway, Some(&tokens[0]));
    assert!(reader.list_tools().await.tool_names().is_empty());
    let pending = pending_tools(&database.pool, i64::MAX, 10)
        .await
        .expect("pending tools");
    assert_eq!(pending.len(), 1);
    decide(&database.pool, pending[0]["id"].as_i64().unwrap(), true).await;
    for token in &tokens {
        let mut client = McpClient::stateless(&gateway, Some(token));
        assert_eq!(client.list_tools().await.tool_names(), ["read"]);
        assert_eq!(
            client
                .call_tool("read", json!({"id":"T-1"}))
                .await
                .tool_text(),
            tickets.result_text("read")
        );
    }
    assert_eq!(tickets.tool_calls().len(), 2);
    stop.send(()).expect("shutdown");
    started
        .finished
        .await
        .expect("task")
        .expect("companion stops");
    policy.stop().await;
}

/// Approves or rejects tool review `id` as the admin ada, as the admin API does.
async fn decide(pool: &deadpool_postgres::Pool, id: i64, approve: bool) {
    let mut client = pool.get().await.expect("connection");
    let transaction = client.transaction().await.expect("transaction");
    decide_tool(
        &transaction,
        &Actor::person("https://issuer#ada"),
        id,
        approve,
    )
    .await
    .expect("decided");
    transaction.commit().await.expect("committed");
}
