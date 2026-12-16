//! A mock OpenAI-compatible model server.
//!
//! Every reply is fixed and reports the same token usage ([`INPUT_TOKENS`] and
//! [`OUTPUT_TOKENS`]), so tests of cost reports and budgets get the same numbers on every run. It
//! answers chat completions (including streaming), embeddings, the Responses API, Anthropic
//! messages, and the model list. Any other path gets a plain success, so the server can also stand
//! in for an ordinary HTTP backend.
//!
//! The behaviour tests use [`reply`] inside their own recording fake; the `mock-model-server`
//! binary serves [`router`] for the examples.
//!
//! So that token exchange can be checked end to end, [`router`] logs some claims of the bearer
//! token each request arrives with ([`REPORTED_CLAIMS`]), never the token itself. The token is
//! decoded WITHOUT checking its signature, issuer, audience, or expiry: it is only reported, never
//! trusted. A real model server that relies on the caller's identity must verify the token first.

use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64ct::{Base64UrlUnpadded, Encoding};
use serde_json::{Value, json};

/// Input tokens reported in every reply.
pub const INPUT_TOKENS: u64 = 11;
/// Output tokens reported in every reply.
pub const OUTPUT_TOKENS: u64 = 7;
/// The text of every generated reply.
pub const REPLY_TEXT: &str = "Reply from the fake model server.";
/// The model name used when a request names none.
const DEFAULT_MODEL: &str = "fake-model";

/// Builds the reply to one request.
///
/// `listed_models` is what the model list (`GET .../models`) returns. A chat completion request
/// with `"stream": true` gets a server-sent event stream that ends with a usage chunk.
pub fn reply(method: &Method, path: &str, body: &[u8], listed_models: &[String]) -> Response {
    let request: Option<Value> = serde_json::from_slice(body).ok();
    let model = request
        .as_ref()
        .and_then(|body| body.get("model"))
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_MODEL);
    let streaming = request
        .as_ref()
        .and_then(|body| body.get("stream"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if path.ends_with("/chat/completions") {
        if streaming {
            return chat_completion_stream(model);
        }
        Json(chat_completion(model)).into_response()
    } else if path.ends_with("/images/generations") && model == "general-embed" {
        image_with_usage()
    } else if path.ends_with("/images/generations") || path.ends_with("/images/edits") {
        Json(json!({"created": 1, "data":[{"b64_json":"aW1hZ2U="}]})).into_response()
    } else if path.ends_with("/audio/speech") {
        (
            [(axum::http::header::CONTENT_TYPE, "audio/mpeg")],
            b"ID3mock".as_slice(),
        )
            .into_response()
    } else if path.ends_with("/audio/transcriptions") {
        Json(json!({"text":"Hello", "usage":{"type":"duration", "seconds": 12}})).into_response()
    } else if path.ends_with("/embeddings") {
        Json(embeddings(model)).into_response()
    } else if path.ends_with("/responses") {
        Json(responses(model)).into_response()
    } else if path.ends_with("/messages") {
        Json(anthropic_message(model)).into_response()
    } else if path.ends_with("/models") && method == Method::GET {
        Json(model_list(listed_models)).into_response()
    } else {
        Json(json!({"server": "fake model server", "path": path})).into_response()
    }
}

/// A router that serves [`reply`] on every path, listing `listed_models`, plus `GET /healthz`.
pub fn router(listed_models: Vec<String>) -> Router {
    router_failing_while(listed_models, None)
}

/// Like [`router`], but while the file `fail_file` exists every request other than
/// `GET /healthz` gets `503 Service Unavailable`, so a test can make a running server fail
/// and recover without restarting it.
pub fn router_failing_while(listed_models: Vec<String>, fail_file: Option<PathBuf>) -> Router {
    Router::new()
        .route("/v1/realtime",get(|State(settings):State<Arc<Settings>>,uri:Uri,ws:axum::extract::ws::WebSocketUpgrade|async move{
            if settings.fail_file.as_ref().is_some_and(|p|p.try_exists().unwrap_or(false)){
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            if uri.query()!=Some("model=general-chat") {
                return StatusCode::BAD_REQUEST.into_response();
            }
            ws.on_upgrade(|mut socket| async move {
                use axum::extract::ws::Message;
                let mut index=0u64;
                while let Some(Ok(Message::Text(text)))=socket.recv().await {
                    if let Ok(v)=serde_json::from_str::<serde_json::Value>(&text) && v["type"]=="response.create" {
                        if v["response"].is_string() {
                            let error=json!({"type":"error","error":{"event_id":v["event_id"]}});
                            if socket.send(Message::Text(error.to_string().into())).await.is_err(){break}
                            continue;
                        }
                        index+=1;
                        let event=serde_json::json!({"type":"response.done","response":{"id":format!("response_{index}"),"usage":{"input_tokens":10,"output_tokens":5}}});
                        if socket.send(Message::Text(event.to_string().into())).await.is_err(){break}
                    }
                }
            })
        }))
        .route("/healthz", get(|| async { Json(json!({"status": "ok"})) }))
        .fallback(serve)
        // Accept bodies as large as the example gateway buffers (16 MiB), so a request the
        // gateway lets through is never refused here for its size.
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(Arc::new(Settings {
            listed_models,
            fail_file,
        }))
}

struct Settings {
    listed_models: Vec<String>,
    fail_file: Option<PathBuf>,
}

/// The largest request body the mock server accepts, matching the example gateway's buffer.
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

fn image_with_usage() -> Response {
    Json(json!({"created": 1, "data":[{"b64_json":"aW1hZ2U="}], "usage":{"input_tokens":100, "output_tokens":200,"total_tokens":300}})).into_response()
}

async fn serve(
    State(settings): State<Arc<Settings>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let claims = unverified_claims(headers.get(header::AUTHORIZATION));
    let reported = |name: &str| {
        claims
            .as_ref()
            .map_or_else(String::new, |c| claim_text(c, name))
    };
    let model = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|body| body.get("model").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    // `?` writes each value quoted and escaped, so text a caller put in a token cannot forge
    // extra log lines.
    tracing::info!(
        path = ?uri.path(),
        model = ?model,
        // Any Authorization header counts, so a token that is not a JWT is not reported as
        // absent.
        token_present = headers.contains_key(header::AUTHORIZATION),
        iss = ?reported("iss"),
        aud = ?reported("aud"),
        sub = ?reported("sub"),
        client_id = ?reported("client_id"),
        act = ?reported("act"),
        "request"
    );
    if let Some(fail_file) = &settings.fail_file
        // A file that cannot be checked counts as absent: the switch is for tests only.
        && fail_file.try_exists().unwrap_or(false)
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": {"type": "unavailable", "message": "told to fail"}})),
        )
            .into_response();
    }
    if uri.path().ends_with("/images/edits")
        && headers
            .get("x-agw-plus-model")
            .is_some_and(|value| value == "general-embed")
    {
        let mut response = image_with_usage();
        let sample = b"\x89PNG\x00\xff";
        if body.windows(sample.len()).any(|part| part == sample) {
            response
                .headers_mut()
                .insert("x-mock-binary-sample", HeaderValue::from_static("intact"));
        }
        return response;
    }
    reply(&method, uri.path(), &body, &settings.listed_models)
}

/// The token claims logged for each request: the standard ones that show who the token is for and
/// which client asked for it (`client_id`, RFC 9068, and `act`, RFC 8693). Anything else in the
/// token, such as the user's team or roles, is left out of the logs.
pub const REPORTED_CLAIMS: [&str; 5] = ["iss", "aud", "sub", "client_id", "act"];

/// The payload of a bearer JWT in `authorization`, decoded without any verification, or `None`
/// if there is none. A header that is not a bearer token, or a token whose payload is not
/// base64url-encoded JSON, gives `None`: the server only reports tokens, so a malformed one is
/// reported as absent.
fn unverified_claims(
    authorization: Option<&HeaderValue>,
) -> Option<serde_json::Map<String, Value>> {
    let value = authorization?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let mut parts = token.split('.');
    let (Some(_), Some(payload), Some(_), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let decoded = Base64UrlUnpadded::decode_vec(payload.trim_end_matches('=')).ok()?;
    match serde_json::from_slice(&decoded).ok()? {
        Value::Object(claims) => Some(claims),
        _ => None,
    }
}

/// One claim as text: an audience list becomes its entries separated by spaces, an object (such as
/// `act`) its JSON, and a missing claim is empty.
fn claim_text(claims: &serde_json::Map<String, Value>, name: &str) -> String {
    match claims.get(name) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map_or_else(|| item.to_string(), str::to_owned)
            })
            .collect::<Vec<_>>()
            .join(" "),
        Some(other) => other.to_string(),
    }
}

fn usage() -> Value {
    json!({
        "prompt_tokens": INPUT_TOKENS,
        "completion_tokens": OUTPUT_TOKENS,
        "total_tokens": INPUT_TOKENS + OUTPUT_TOKENS
    })
}

fn chat_completion(model: &str) -> Value {
    json!({
        "id": "chatcmpl-fake",
        "object": "chat.completion",
        "created": 0,
        "model": model,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": REPLY_TEXT},
            "finish_reason": "stop"
        }],
        "usage": usage()
    })
}

/// A complete chat completion stream, sent as one body: a chunk with the text, a chunk with the
/// finish reason, a chunk with the usage, and the `[DONE]` marker. The usage chunk is always sent,
/// whether or not the request asked for it with `stream_options.include_usage`, so the gateway
/// always has token counts to report.
fn chat_completion_stream(model: &str) -> Response {
    let chunk = |choices: Value, usage: Value| {
        json!({
            "id": "chatcmpl-fake",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": model,
            "choices": choices,
            "usage": usage
        })
    };
    let events = [
        chunk(
            json!([{"index": 0, "delta": {"role": "assistant", "content": REPLY_TEXT}, "finish_reason": null}]),
            Value::Null,
        ),
        chunk(
            json!([{"index": 0, "delta": {}, "finish_reason": "stop"}]),
            Value::Null,
        ),
        chunk(json!([]), usage()),
    ];
    let mut text = String::new();
    for event in events {
        text.push_str("data: ");
        text.push_str(&event.to_string());
        text.push_str("\n\n");
    }
    text.push_str("data: [DONE]\n\n");
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        )],
        text,
    )
        .into_response()
}

fn embeddings(model: &str) -> Value {
    json!({
        "object": "list",
        "data": [{"object": "embedding", "index": 0, "embedding": [0.25, 0.5, 0.75]}],
        "model": model,
        "usage": {"prompt_tokens": INPUT_TOKENS, "total_tokens": INPUT_TOKENS}
    })
}

fn responses(model: &str) -> Value {
    json!({
        "id": "resp_fake",
        "object": "response",
        "created_at": 0,
        "status": "completed",
        "model": model,
        "output": [{
            "type": "message",
            "id": "msg_fake",
            "status": "completed",
            "role": "assistant",
            "content": [{"type": "output_text", "text": REPLY_TEXT, "annotations": []}]
        }],
        "usage": {
            "input_tokens": INPUT_TOKENS,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens": OUTPUT_TOKENS,
            "output_tokens_details": {"reasoning_tokens": 0},
            "total_tokens": INPUT_TOKENS + OUTPUT_TOKENS
        }
    })
}

fn anthropic_message(model: &str) -> Value {
    json!({
        "id": "msg_fake",
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": [{"type": "text", "text": REPLY_TEXT}],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {"input_tokens": INPUT_TOKENS, "output_tokens": OUTPUT_TOKENS}
    })
}

fn model_list(models: &[String]) -> Value {
    let data: Vec<Value> = models
        .iter()
        .map(|id| json!({"id": id, "object": "model", "created": 0, "owned_by": "mock"}))
        .collect();
    json!({"object": "list", "data": data})
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use super::*;

    async fn call(method: Method, path: &str, body: Value) -> (StatusCode, String, String) {
        let app = router(vec!["listed-a".to_owned(), "listed-b".to_owned()]);
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("request builds");
        let response = app.oneshot(request).await.expect("router answers");
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body reads");
        (
            status,
            content_type,
            String::from_utf8(bytes.to_vec()).expect("UTF-8"),
        )
    }

    #[tokio::test]
    async fn requests_fail_with_503_while_the_fail_file_exists() {
        let dir = std::env::temp_dir().join(format!("mock-model-fail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temporary directory");
        let fail_file = dir.join("fail");
        let app = router_failing_while(Vec::new(), Some(fail_file.clone()));
        let status = |path: &'static str| {
            let app = app.clone();
            async move {
                let request = Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .body(Body::from("{}"))
                    .expect("request builds");
                app.oneshot(request).await.expect("router answers").status()
            }
        };
        assert_eq!(status("/v1/chat/completions").await, StatusCode::OK);
        std::fs::write(&fail_file, "").expect("fail file");
        assert_eq!(
            status("/v1/chat/completions").await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        std::fs::remove_file(&fail_file).expect("fail file removed");
        assert_eq!(status("/v1/chat/completions").await, StatusCode::OK);
        let _ = std::fs::remove_dir(&dir);
    }

    #[tokio::test]
    async fn chat_reports_fixed_usage_for_the_requested_model() {
        let (status, _, body) = call(
            Method::POST,
            "/v1/chat/completions",
            json!({"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let reply: Value = serde_json::from_str(&body).expect("JSON");
        assert_eq!(reply["model"], "general-chat");
        assert_eq!(reply["usage"]["prompt_tokens"], INPUT_TOKENS);
        assert_eq!(reply["usage"]["completion_tokens"], OUTPUT_TOKENS);
    }

    #[tokio::test]
    async fn bodies_larger_than_axum_default_limit_are_accepted() {
        // 3 MiB of content: above axum's 2 MiB default, below the example gateway's buffer.
        let content = "x".repeat(3 * 1024 * 1024);
        let (status, _, _) = call(
            Method::POST,
            "/v1/chat/completions",
            json!({"model": "general-chat", "messages": [{"role": "user", "content": content}]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn streamed_chat_ends_with_usage_and_done() {
        let (status, content_type, body) = call(
            Method::POST,
            "/v1/chat/completions",
            json!({"model": "general-chat", "stream": true, "messages": []}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type, "text/event-stream");
        let events: Vec<&str> = body
            .split("\n\n")
            .filter_map(|event| event.strip_prefix("data: "))
            .collect();
        assert_eq!(events.last(), Some(&"[DONE]"));
        let usage: Value = serde_json::from_str(events[events.len() - 2]).expect("JSON");
        assert_eq!(usage["usage"]["total_tokens"], INPUT_TOKENS + OUTPUT_TOKENS);
        let text: String = events[..events.len() - 1]
            .iter()
            .map(|event| serde_json::from_str::<Value>(event).expect("JSON"))
            .filter_map(|chunk| {
                chunk["choices"][0]["delta"]["content"]
                    .as_str()
                    .map(str::to_owned)
            })
            .collect();
        assert_eq!(text, REPLY_TEXT);
    }

    #[tokio::test]
    async fn embeddings_report_input_tokens() {
        let (status, _, body) = call(
            Method::POST,
            "/v1/embeddings",
            json!({"model": "general-embed", "input": "Hi"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let reply: Value = serde_json::from_str(&body).expect("JSON");
        assert_eq!(reply["usage"]["prompt_tokens"], INPUT_TOKENS);
        assert!(reply["data"][0]["embedding"].is_array());
    }

    #[test]
    fn bearer_token_claims_are_read_without_verification() {
        let payload = Base64UrlUnpadded::encode_string(
            br#"{"iss":"https://issuer","aud":["premium","other"],"sub":"alice","team":"t","act":{"sub":"gw"}}"#,
        );
        let header = |value: &str| HeaderValue::from_str(value).expect("header value");
        let claims =
            unverified_claims(Some(&header(&format!("Bearer x.{payload}.sig")))).expect("claims");
        assert_eq!(claim_text(&claims, "aud"), "premium other");
        assert_eq!(claim_text(&claims, "sub"), "alice");
        assert_eq!(claim_text(&claims, "act"), r#"{"sub":"gw"}"#);
        assert_eq!(claim_text(&claims, "client_id"), "");
        for absent in [
            "Basic dXNlcjpwYXNz".to_owned(),
            "Bearer not-a-jwt".to_owned(),
            "Bearer a.b.c.d".to_owned(),
            format!("Bearer x.{}.sig", Base64UrlUnpadded::encode_string(b"[1]")),
        ] {
            assert!(
                unverified_claims(Some(&header(&absent))).is_none(),
                "{absent}"
            );
        }
        assert!(unverified_claims(None).is_none());
    }

    #[tokio::test]
    async fn model_list_and_health() {
        let (status, _, body) = call(Method::GET, "/v1/models", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        let reply: Value = serde_json::from_str(&body).expect("JSON");
        assert_eq!(reply["data"][0]["id"], "listed-a");
        assert_eq!(reply["data"][1]["id"], "listed-b");

        let (status, _, body) = call(Method::GET, "/healthz", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, r#"{"status":"ok"}"#);
    }
}
