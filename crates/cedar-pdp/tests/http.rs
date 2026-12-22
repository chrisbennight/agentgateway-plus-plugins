//! Exercises the HTTP interface in-process against the example schema and policies.

use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use cedar_pdp::authzen::Metadata;
use cedar_pdp::http::{AppState, router};
use cedar_pdp::policy::PolicyStore;
use serde_json::{Value, json};
use tower::ServiceExt;

fn app() -> (Router, String) {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let store = PolicyStore::load(
        &fixtures.join("schema.cedarschema"),
        &fixtures.join("policies"),
    )
    .expect("fixtures load");
    let version = store.version().to_owned();
    let metadata = Metadata::new("https://pdp.example.com").expect("valid URL");
    (router(Arc::new(AppState::new(store, metadata))), version)
}

struct Reply {
    status: StatusCode,
    content_type: String,
    request_id: Option<String>,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("JSON body")
    }

    fn text(&self) -> String {
        String::from_utf8(self.body.clone()).expect("UTF-8 body")
    }
}

async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.expect("infallible");
    let status = response.status();
    let header_text = |name| {
        response
            .headers()
            .get(name)
            .map(|value: &header::HeaderValue| value.to_str().expect("ASCII").to_owned())
    };
    let content_type = header_text(header::CONTENT_TYPE).unwrap_or_default();
    let request_id = header_text(header::HeaderName::from_static("x-request-id"));
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body")
        .to_vec();
    Reply {
        status,
        content_type,
        request_id,
        body,
    }
}

fn post(path: &str, body: impl Into<Body>) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.into())
        .expect("request")
}

fn post_json(path: &str, value: &Value) -> Request<Body> {
    post(path, value.to_string())
}

fn alice() -> Value {
    json!({"type": "user", "id": "https://idp.example|alice",
           "properties": {"team": "sales", "organization": "acme", "roles": []}})
}

fn model(id: &str, group: &str) -> Value {
    json!({"type": "model", "id": id, "properties": {"group": group}})
}

#[tokio::test]
async fn single_evaluation_returns_decision_with_version() {
    let (app, version) = app();
    let reply = send(
        &app,
        post_json(
            "/access/v1/evaluation",
            &json!({"subject": alice(), "action": {"name": "chat"},
                    "resource": model("general-small", "general")}),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.content_type, "application/json");
    assert_eq!(
        reply.json(),
        json!({"decision": true, "context": {
            "policy_version": version, "reason": "permitted", "policies": ["general-models"]
        }})
    );
}

#[tokio::test]
async fn denial_is_200_with_decision_false() {
    let (app, version) = app();
    let reply = send(
        &app,
        post_json(
            "/access/v1/evaluation",
            &json!({"subject": alice(), "action": {"name": "chat"},
                    "resource": model("frontier-large", "premium")}),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.json(),
        json!({"decision": false, "context": {
            "policy_version": version, "reason": "no_permitting_policy"
        }})
    );
}

#[tokio::test]
async fn unmappable_request_is_denied_not_rejected() {
    let (app, version) = app();
    let reply = send(
        &app,
        post_json(
            "/access/v1/evaluation",
            &json!({"subject": alice(), "action": {"name": "chat"},
                    "resource": {"type": "model", "id": "general-small"}}),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.json(),
        json!({"decision": false, "context": {
            "policy_version": version, "reason": "unmappable_request",
            "message": "resource property \"group\" is required"
        }})
    );
}

#[tokio::test]
async fn malformed_or_incomplete_bodies_are_400_never_a_decision() {
    let (app, _) = app();
    let bodies = [
        "{not json".to_owned(),
        "[]".to_owned(),
        json!({"action": {"name": "chat"}, "resource": model("m", "general")}).to_string(),
        json!({"subject": {"type": "user"}, "action": {"name": "chat"},
               "resource": model("m", "general")})
        .to_string(),
        json!({"subject": alice(), "action": {"name": "chat"},
               "resource": {"type": "model", "id": "m", "properties": "group=general"}})
        .to_string(),
    ];
    for path in ["/access/v1/evaluation", "/access/v1/evaluations"] {
        for body in &bodies {
            let reply = send(&app, post(path, body.clone())).await;
            assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{path} {body}");
            assert!(
                reply.content_type.starts_with("text/plain"),
                "{path} {body}"
            );
            assert!(!reply.text().is_empty(), "{path} {body}");
        }
    }
}

#[tokio::test]
async fn wrong_content_type_is_rejected() {
    let (app, _) = app();
    let request = Request::builder()
        .method(Method::POST)
        .uri("/access/v1/evaluation")
        .header(header::CONTENT_TYPE, "text/plain")
        .body(Body::from(
            json!({"subject": alice(), "action": {"name": "chat"},
                   "resource": model("general-small", "general")})
            .to_string(),
        ))
        .expect("request");
    let reply = send(&app, request).await;
    assert_eq!(reply.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    let with_charset = Request::builder()
        .method(Method::POST)
        .uri("/access/v1/evaluation")
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .body(Body::from(
            json!({"subject": alice(), "action": {"name": "chat"},
                   "resource": model("general-small", "general")})
            .to_string(),
        ))
        .expect("request");
    assert_eq!(send(&app, with_charset).await.status, StatusCode::OK);
}

#[tokio::test]
async fn batch_applies_defaults_and_keeps_order() {
    let (app, version) = app();
    let reply = send(
        &app,
        post_json(
            "/access/v1/evaluations",
            &json!({
                "subject": alice(),
                "action": {"name": "list"},
                "evaluations": [
                    {"resource": model("general-small", "general")},
                    {"resource": model("frontier-large", "premium")},
                    {"resource": model("general-large", "general")},
                    {"action": {"name": "nope"}, "resource": model("general-small", "general")},
                    {"subject": {"type": "user", "id": "bob", "properties": {"team": "ml-platform"}},
                     "resource": model("frontier-large", "premium")}
                ]
            }),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body = reply.json();
    assert!(body.get("decision").is_none(), "{body}");
    let evaluations = body["evaluations"].as_array().expect("array");
    let decisions: Vec<(bool, &str)> = evaluations
        .iter()
        .map(|e| {
            (
                e["decision"].as_bool().expect("bool"),
                e["context"]["reason"].as_str().expect("reason"),
            )
        })
        .collect();
    assert_eq!(
        decisions,
        [
            (true, "permitted"),
            (false, "no_permitting_policy"),
            (true, "permitted"),
            (false, "unmappable_request"),
            (true, "permitted"),
        ]
    );
    for evaluation in evaluations {
        assert_eq!(evaluation["context"]["policy_version"], json!(version));
    }
}

#[tokio::test]
async fn batch_short_circuit_semantics() {
    let (app, _) = app();
    let body = |semantic: &str| {
        json!({
            "subject": alice(),
            "action": {"name": "chat"},
            "options": {"evaluations_semantic": semantic},
            "evaluations": [
                {"resource": model("general-small", "general")},
                {"resource": model("frontier-large", "premium")},
                {"resource": model("general-large", "general")}
            ]
        })
    };
    let decisions = |reply: Reply| -> Vec<bool> {
        reply.json()["evaluations"]
            .as_array()
            .expect("array")
            .iter()
            .map(|e| e["decision"].as_bool().expect("bool"))
            .collect()
    };
    let all = send(
        &app,
        post_json("/access/v1/evaluations", &body("execute_all")),
    )
    .await;
    assert_eq!(decisions(all), [true, false, true]);
    let deny = send(
        &app,
        post_json("/access/v1/evaluations", &body("deny_on_first_deny")),
    )
    .await;
    assert_eq!(decisions(deny), [true, false]);
    let permit = send(
        &app,
        post_json("/access/v1/evaluations", &body("permit_on_first_permit")),
    )
    .await;
    assert_eq!(decisions(permit), [true]);
    let unknown = send(
        &app,
        post_json("/access/v1/evaluations", &body("first_maybe")),
    )
    .await;
    assert_eq!(unknown.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn batch_missing_default_is_400() {
    let (app, _) = app();
    let reply = send(
        &app,
        post_json(
            "/access/v1/evaluations",
            &json!({"subject": alice(), "evaluations": [
                {"action": {"name": "chat"}, "resource": model("general-small", "general")},
                {"resource": model("general-small", "general")}
            ]}),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.text(),
        "evaluations[1] has no action and the request has no top-level action"
    );
}

#[tokio::test]
async fn batch_without_evaluations_answers_like_the_single_endpoint() {
    let (app, version) = app();
    let reply = send(
        &app,
        post_json(
            "/access/v1/evaluations",
            &json!({"subject": alice(), "action": {"name": "chat"},
                    "resource": model("general-small", "general"), "evaluations": []}),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["decision"], json!(true));
    assert_eq!(reply.json()["context"]["policy_version"], json!(version));
}

#[tokio::test]
async fn metadata_document() {
    let (app, _) = app();
    let request = Request::builder()
        .uri("/.well-known/authzen-configuration")
        .body(Body::empty())
        .expect("request");
    let reply = send(&app, request).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.content_type, "application/json");
    assert_eq!(
        reply.json(),
        json!({
            "policy_decision_point": "https://pdp.example.com",
            "access_evaluation_endpoint": "https://pdp.example.com/access/v1/evaluation",
            "access_evaluations_endpoint": "https://pdp.example.com/access/v1/evaluations"
        })
    );
}

#[tokio::test]
async fn health_reports_the_policy_version() {
    let (app, version) = app();
    let request = Request::builder()
        .uri("/healthz")
        .body(Body::empty())
        .expect("request");
    let reply = send(&app, request).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.json(),
        json!({"status": "ok", "policy_version": version})
    );
}

#[tokio::test]
async fn request_id_is_echoed() {
    let (app, _) = app();
    let mut request = post_json(
        "/access/v1/evaluation",
        &json!({"subject": alice(), "action": {"name": "chat"},
                "resource": model("general-small", "general")}),
    );
    request.headers_mut().insert(
        "x-request-id",
        "bfe9eb29-ab87-4ca3-be83-a1d5d8305716"
            .parse()
            .expect("header"),
    );
    let reply = send(&app, request).await;
    assert_eq!(
        reply.request_id.as_deref(),
        Some("bfe9eb29-ab87-4ca3-be83-a1d5d8305716")
    );

    let bad = send(&app, post("/access/v1/evaluation", "{")).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert_eq!(bad.request_id, None);
}

#[tokio::test]
async fn oversized_body_is_rejected() {
    let (app, _) = app();
    let body = |padding: usize| format!("{{\"padding\": \"{}\"}}", "x".repeat(padding));
    let limit = cedar_pdp::http::DEFAULT_MAX_BODY_BYTES;
    // Read in full, and refused only because it is no question.
    let reply = send(&app, post("/access/v1/evaluation", body(limit - 100))).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let reply = send(&app, post("/access/v1/evaluation", body(limit))).await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn fields_given_as_arrays_are_400() {
    let (app, _) = app();
    let single = json!({"subject": alice(), "action": {"name": "chat"},
                        "resource": model("general-small", "general"), "context": {}});
    let positional = |field: &str| match field {
        "subject" => json!(["user", "https://idp.example|alice"]),
        "action" => json!(["chat"]),
        "resource" => json!(["model", "general-small"]),
        _ => json!([]),
    };
    for path in ["/access/v1/evaluation", "/access/v1/evaluations"] {
        for field in ["subject", "action", "resource", "context"] {
            let mut body = single.clone();
            body[field] = positional(field);
            let reply = send(&app, post_json(path, &body)).await;
            assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{path} {field}");
            assert_eq!(
                reply.text(),
                format!("invalid request body: {field} must be a JSON object"),
                "{path} {field}"
            );
        }
    }

    let batch = json!({"subject": alice(), "action": {"name": "chat"},
                       "evaluations": [{"resource": model("general-small", "general")}]});
    for field in ["subject", "action", "resource", "context"] {
        let mut body = batch.clone();
        body["evaluations"][0][field] = positional(field);
        let reply = send(&app, post_json("/access/v1/evaluations", &body)).await;
        assert_eq!(
            reply.status,
            StatusCode::BAD_REQUEST,
            "evaluations[0].{field}"
        );
        assert_eq!(
            reply.text(),
            format!("invalid request body: evaluations[0].{field} must be a JSON object")
        );
    }
    let mut item_array = batch.clone();
    item_array["evaluations"][0] = json!([alice(), {"name": "chat"}, model("m", "general")]);
    let reply = send(&app, post_json("/access/v1/evaluations", &item_array)).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.text(),
        "invalid request body: evaluations[0] must be a JSON object"
    );
}

#[tokio::test]
async fn decisions_never_echo_request_values_so_batch_responses_stay_small() {
    let (app, _) = app();
    // Every entry fails mapping on a large value; the response must not repeat it.
    let marker = "M".repeat(900);
    let entries: Vec<Value> = (0..1000)
        .map(|_| json!({"resource": {"type": marker, "id": "m"}}))
        .collect();
    let body = json!({"subject": alice(), "action": {"name": "chat"}, "evaluations": entries});
    let reply = send(&app, post_json("/access/v1/evaluations", &body)).await;
    assert_eq!(reply.status, StatusCode::OK);
    let text = reply.text();
    assert!(
        !text.contains(&marker[..20]),
        "response echoes the request value"
    );
    let evaluations = reply.json()["evaluations"].as_array().expect("array").len();
    assert_eq!(evaluations, 1000);
    // Each decision is a fixed-size denial, far smaller than the entry that caused it.
    assert!(text.len() < 1000 * 300, "response is {} bytes", text.len());

    for (field, value) in [
        ("subject", json!({"type": marker, "id": "a"})),
        ("action", json!({"name": marker})),
        ("resource", json!({"type": marker, "id": "m"})),
    ] {
        let mut single = json!({"subject": alice(), "action": {"name": "chat"},
                                "resource": model("general-small", "general")});
        single[field] = value;
        let reply = send(&app, post_json("/access/v1/evaluation", &single)).await;
        assert_eq!(reply.json()["decision"], json!(false), "{field}");
        assert!(!reply.text().contains(&marker[..20]), "{field}");
    }
}

#[tokio::test]
async fn single_endpoint_ignores_batch_only_and_unknown_fields() {
    let (app, _) = app();
    let body = json!({"subject": alice(), "action": {"name": "chat"},
                      "resource": model("general-small", "general"),
                      "options": "anything", "evaluations": 5, "extra": [1]});
    let reply = send(&app, post_json("/access/v1/evaluation", &body)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["decision"], json!(true));
}

#[tokio::test]
async fn explicit_null_is_400_and_never_inherits_a_default() {
    let (app, _) = app();
    for field in ["subject", "action", "resource", "context"] {
        let mut single = json!({"subject": alice(), "action": {"name": "chat"},
                                "resource": model("general-small", "general")});
        single[field] = Value::Null;
        let reply = send(&app, post_json("/access/v1/evaluation", &single)).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "single {field}");
    }
    // The top-level resource would be permitted; a null in the entry must not fall back to it.
    let batch = json!({"subject": alice(), "action": {"name": "chat"},
                       "resource": model("general-small", "general"),
                       "evaluations": [{"resource": null}]});
    let reply = send(&app, post_json("/access/v1/evaluations", &batch)).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.text(),
        "invalid request body: evaluations[0].resource must be a JSON object"
    );
    // Leaving the field out still inherits the default.
    let inherit = json!({"subject": alice(), "action": {"name": "chat"},
                         "resource": model("general-small", "general"),
                         "evaluations": [{}]});
    let reply = send(&app, post_json("/access/v1/evaluations", &inherit)).await;
    assert_eq!(reply.json()["evaluations"][0]["decision"], json!(true));
}
