//! Sign-in for MCP clients with `mcpAuthentication`, as the MCP authorization specification
//! describes it: a request without a valid token gets 401 with a `WWW-Authenticate` header
//! pointing at the protected resource metadata (RFC 9728), which names the authorization server,
//! whose own metadata (RFC 8414) the client reads next.
//!
//! The authorization server is the fake issuer in the test process, which follows only those
//! standards, and no `provider` is configured, so nothing here depends on one identity provider's
//! behaviour.

use behaviour_tests::gateway::Gateway;
use behaviour_tests::issuer::{ACCESS_TOKEN_TYPE, TokenIssuer};
use behaviour_tests::mcp_server::McpServer;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::mcp_client::{METADATA_PATH, McpClient, mcp_route, mcp_sign_in};
use crate::support::config_with_routes;

/// The resource identifier the tests configure: the MCP endpoint's public URL, which is also the
/// audience tokens must carry (RFC 8707).
const RESOURCE: &str = "https://mcp.example.test/mcp";

/// The metadata URL a client is pointed at for [`RESOURCE`].
const RESOURCE_METADATA_URL: &str =
    "https://mcp.example.test/.well-known/oauth-protected-resource/mcp";

/// The gateway can advertise itself as the authorization server even with no provider
/// adapter. Check both sources of overrides against the pinned image.
#[tokio::test(flavor = "multi_thread")]
async fn client_id_and_metadata_can_override_the_advertised_issuer() {
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let server = McpServer::start("alpha", &["search"])
        .await
        .expect("start server");
    let mut client_id = mcp_sign_in(&issuer, RESOURCE, json!({"resource": RESOURCE}));
    client_id["clientId"] = json!("demo-client");
    let override_server = mcp_sign_in(
        &issuer,
        RESOURCE,
        json!({
            "resource": RESOURCE,
            "authorizationServers": ["https://other.example.test"],
        }),
    );
    for (sign_in, expected) in [
        (client_id, "http://gateway.example.test/mcp"),
        (override_server, "https://other.example.test"),
    ] {
        let gateway = Gateway::start(config_with_routes(json!([mcp_route(
            &[&server],
            Value::Null,
            json!({"mcpAuthentication": sign_in}),
        )])))
        .await
        .expect("start gateway");
        let published = metadata(&gateway, "gateway.example.test").await;
        assert_eq!(published["authorization_servers"], json!([expected]));
        assert_eq!(published["resource"], RESOURCE);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn challenge_uses_the_request_path_even_if_the_resource_path_differs() {
    let issuer = TokenIssuer::start().await.expect("issuer");
    let server = McpServer::start("alpha", &["search"])
        .await
        .expect("server");
    let resource = "https://mcp.example.test/tools";
    let auth = mcp_sign_in(&issuer, resource, json!({"resource": resource}));
    let gateway = Gateway::start(config_with_routes(json!([mcp_route(
        &[&server],
        Value::Null,
        json!({"mcpAuthentication": auth}),
    )])))
    .await
    .expect("gateway");
    let answer = McpClient::stateless(&gateway, None).list_tools().await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        answer.header("www-authenticate").unwrap_or_default(),
        format!("Bearer resource_metadata=\"{RESOURCE_METADATA_URL}\"")
    );
    assert_eq!(
        metadata(&gateway, "elsewhere.example.test").await["resource"],
        resource
    );
}

/// Fetches the protected resource metadata with `host` as the `Host` header.
async fn metadata(gateway: &Gateway, host: &str) -> Value {
    let response = gateway
        .client()
        .get(gateway.url(METADATA_PATH))
        .header("host", host)
        .send()
        .await
        .expect("request reaches the gateway");
    assert_eq!(response.status(), StatusCode::OK);
    response.json().await.expect("metadata is JSON")
}

/// With the resource configured, a request without a token is refused with 401 and a bearer
/// challenge naming the metadata URL; the metadata names the resource and the issuer, whatever
/// `Host` the client sent; and the issuer's own metadata names the same issuer, so a client can
/// check it. A token for another audience, an expired token, a token from another issuer, or one
/// signed with a key the issuer does not publish is refused with 401 and `error="invalid_token"`,
/// still pointing at the metadata. A valid token is accepted, and it does not reach the server.
/// A session id does not replace the token: a call on a valid session without a valid token is
/// refused with 401.
#[tokio::test(flavor = "multi_thread")]
async fn sign_in_follows_the_mcp_authorization_specification() {
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let other_issuer = TokenIssuer::start().await.expect("start other issuer");
    let server = McpServer::start("alpha", &["search"])
        .await
        .expect("start server");
    let sign_in = mcp_sign_in(&issuer, RESOURCE, json!({"resource": RESOURCE}));
    let gateway = Gateway::start(config_with_routes(json!([mcp_route(
        &[&server],
        Value::Null,
        json!({"mcpAuthentication": sign_in}),
    )])))
    .await
    .expect("start gateway");

    let answer = McpClient::new(&gateway, None).initialize().await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{}", answer.body);
    let challenge = answer.header("www-authenticate").unwrap_or_default();
    assert_eq!(
        challenge,
        format!("Bearer resource_metadata=\"{RESOURCE_METADATA_URL}\"")
    );

    for host in ["127.0.0.1", "elsewhere.example.test"] {
        let published = metadata(&gateway, host).await;
        assert_eq!(published["resource"], RESOURCE, "Host {host}");
        assert_eq!(
            published["authorization_servers"],
            json!([issuer.issuer()]),
            "Host {host}"
        );
        // A fixed value agentgateway adds, which is not part of RFC 9728.
        assert_eq!(published["mcp_protocol_version"], "2025-06-18");
    }
    let authorization_server: Value = gateway
        .client()
        .get(issuer.metadata_url_from_test())
        .send()
        .await
        .expect("issuer metadata is served")
        .json()
        .await
        .expect("issuer metadata is JSON");
    assert_eq!(authorization_server["issuer"], issuer.issuer());

    let mut claims = issuer.standard_claims("alice");
    claims["aud"] = json!(RESOURCE);
    let valid = issuer
        .mint(Some(ACCESS_TOKEN_TYPE), &claims)
        .expect("mint token");
    let other_audience = issuer.access_token("alice").expect("mint token");
    let mut expired_claims = claims.clone();
    expired_claims["iat"] = json!(1_000_000_000);
    expired_claims["nbf"] = json!(1_000_000_000);
    expired_claims["exp"] = json!(1_000_000_600);
    let expired = issuer
        .mint(Some(ACCESS_TOKEN_TYPE), &expired_claims)
        .expect("mint token");
    // Signed with the trusted key, so only the issuer claim can refuse it.
    let mut foreign_claims = claims.clone();
    foreign_claims["iss"] = json!(other_issuer.issuer());
    let foreign = issuer
        .mint(Some(ACCESS_TOKEN_TYPE), &foreign_claims)
        .expect("mint token");
    // Signed by the other issuer's key but claiming to come from the trusted issuer.
    let unknown_key = other_issuer
        .mint(Some(ACCESS_TOKEN_TYPE), &claims)
        .expect("mint token");
    for (token, what) in [
        (&other_audience, "another audience"),
        (&expired, "an expired token"),
        (&foreign, "another issuer, signed with the trusted key"),
        (&unknown_key, "an unknown signing key"),
    ] {
        let answer = McpClient::new(&gateway, Some(token)).initialize().await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{what}");
        let challenge = answer.header("www-authenticate").unwrap_or_default();
        // The challenge's parameters, in any order, each matched whole by name and value.
        let parameters: Vec<&str> = challenge
            .strip_prefix("Bearer ")
            .map(|rest| rest.split(", ").collect())
            .unwrap_or_default();
        let metadata = format!("resource_metadata=\"{RESOURCE_METADATA_URL}\"");
        assert!(
            parameters.contains(&metadata.as_str())
                && parameters.contains(&"error=\"invalid_token\""),
            "{what}: {challenge}"
        );
    }
    assert!(
        server.requests().is_empty(),
        "a refused request reached the server"
    );

    let mut client = McpClient::connect(&gateway, Some(&valid)).await;
    assert_eq!(
        client.call_tool("search", json!({})).await.tool_text(),
        server.result_text("search")
    );
    // A valid session id does not stand in for a token: every request needs one.
    for (token, what) in [(None, "no token"), (Some(&expired), "an expired token")] {
        let mut holder = McpClient::new(&gateway, token.map(String::as_str));
        holder.session = client.session.clone();
        let answer = holder.call_tool("search", json!({})).await;
        assert_eq!(
            answer.status,
            StatusCode::UNAUTHORIZED,
            "session with {what}"
        );
    }
    assert_eq!(
        server.tool_calls().len(),
        1,
        "a call without a valid token ran"
    );
    for request in server.requests() {
        // No header at all may carry the token; not assert_eq!, so a failure does not print it.
        assert!(
            request
                .headers
                .values()
                .all(|value| !String::from_utf8_lossy(value.as_bytes()).contains(&valid)),
            "the caller's token reached the server"
        );
    }
}

/// Without a configured `resource`, the gateway builds the resource and the metadata URL from the
/// request's `Host` header, so a client that sends another host name is told another resource.
/// A deployment should therefore always configure the resource.
#[tokio::test(flavor = "multi_thread")]
async fn without_a_configured_resource_the_metadata_follows_the_host_header() {
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let server = McpServer::start("alpha", &["search"])
        .await
        .expect("start server");
    let sign_in = mcp_sign_in(&issuer, RESOURCE, json!({}));
    let gateway = Gateway::start(config_with_routes(json!([mcp_route(
        &[&server],
        Value::Null,
        json!({"mcpAuthentication": sign_in}),
    )])))
    .await
    .expect("start gateway");

    let published = metadata(&gateway, "elsewhere.example.test").await;
    assert_eq!(published["resource"], "http://elsewhere.example.test/mcp");

    let response = gateway
        .client()
        .post(gateway.url("/mcp"))
        .header("host", "elsewhere.example.test")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
        .send()
        .await
        .expect("request reaches the gateway");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let challenge = response
        .headers()
        .get("www-authenticate")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert_eq!(
        challenge,
        "Bearer resource_metadata=\"http://elsewhere.example.test/.well-known/oauth-protected-resource/mcp\""
    );
}
