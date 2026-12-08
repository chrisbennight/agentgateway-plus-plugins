//! Access token checks done by agentgateway itself.

use behaviour_tests::gateway::Gateway;
use behaviour_tests::issuer::{DEFAULT_AUDIENCE, TokenIssuer};
use behaviour_tests::model_server::ModelServer;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::support::{config_with_routes, get};

/// A strict-mode `jwtAuth` policy that trusts `issuer`.
fn strict_jwt_auth(issuer: &TokenIssuer) -> Value {
    json!({
        "mode": "strict",
        "issuer": issuer.issuer(),
        "audiences": [DEFAULT_AUDIENCE],
        "jwks": {"url": issuer.jwks_url_from_gateway()},
    })
}

/// In strict mode, a request without a token is refused with 401 before it reaches a server.
#[tokio::test(flavor = "multi_thread")]
async fn strict_jwt_auth_rejects_a_request_without_a_token() {
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let model = ModelServer::start().await.expect("start model server");
    let gateway = Gateway::start(config_with_routes(json!([{
        "name": "protected",
        "policies": {"jwtAuth": strict_jwt_auth(&issuer)},
        "backends": [{"host": model.address_from_gateway()}],
    }])))
    .await
    .expect("start gateway");

    let (status, body) = get(&gateway, "/protected", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "body: {body}");
    assert_eq!(
        model.request_count(),
        0,
        "a request without a token reached the server"
    );

    // Control: the same route accepts a valid token, so the 401 above came from the missing
    // token and not from a broken configuration.
    let token = issuer.access_token("alice").expect("mint token");
    let (status, body) = get(&gateway, "/protected", Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(model.request_count(), 1);
}

/// The token type rule: accept only access tokens, whose `typ` header is `at+jwt` or
/// `application/at+jwt` (RFC 9068), and refuse other JWTs, such as ID tokens.
///
/// agentgateway 1.8.1 does not expose the token header to CEL: the `jwt` variable holds only the
/// verified claims, plus `jwt.rawToken`, the token exactly as the caller sent it. The rule
/// therefore reads the header from the raw token. `unvalidatedJwtPayload` base64url-decodes and
/// parses the middle part of a `header.payload.signature` string, so wrapping the real header
/// part as the middle part of a dummy token makes it decode the header instead. The signature was
/// already verified by `jwtAuth`, which runs before `authorization`, so the header is trusted.
pub const ACCESS_TOKEN_TYPE_RULE: &str = r#"unvalidatedJwtPayload("x." + jwt.rawToken.unredacted().split(".")[0] + ".x").typ in ["at+jwt", "application/at+jwt"]"#;

#[tokio::test(flavor = "multi_thread")]
async fn authorization_rule_accepts_only_access_token_types() {
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let model = ModelServer::start().await.expect("start model server");
    let gateway = Gateway::start(config_with_routes(json!([{
        "name": "protected",
        "policies": {
            "jwtAuth": strict_jwt_auth(&issuer),
            "authorization": {"rules": [ACCESS_TOKEN_TYPE_RULE]},
        },
        "backends": [{"host": model.address_from_gateway()}],
    }])))
    .await
    .expect("start gateway");

    let claims = issuer.standard_claims("alice");
    let cases = [
        (Some("at+jwt"), StatusCode::OK),
        (Some("application/at+jwt"), StatusCode::OK),
        (Some("JWT"), StatusCode::FORBIDDEN),
        // A token with no type is refused too: the rule cannot confirm it is an access token.
        (None, StatusCode::FORBIDDEN),
    ];
    for (typ, expected) in cases {
        let token = issuer.mint(typ, &claims).expect("mint token");
        let (status, body) = get(&gateway, "/protected", Some(&token)).await;
        assert_eq!(status, expected, "token type {typ:?}; body: {body}");
    }
    assert_eq!(
        model.request_count(),
        2,
        "only the two access tokens should reach the server"
    );
}
