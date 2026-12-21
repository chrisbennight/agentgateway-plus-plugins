//! A fake upstream that answers every model API with the full usage its real counterpart
//! reports: OpenAI chat completions (unary and streamed) with cached, audio and reasoning tokens
//! and a service tier; the Responses API; Anthropic messages with cache writes and reads and web
//! searches; embeddings; image generation with text and image input tokens; transcription by
//! duration and by tokens; and speech, which reports no usage. The tests of which usage counts
//! the gateway reports, and of charging from them, use it.

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::http::{StatusCode as AxumStatus, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

/// The usage the fake OpenAI chat completion reports: 1,000 prompt tokens of which 300 were read
/// from the cache and 7 were audio, and 200 completion tokens of which 50 were reasoning and 9
/// were audio, served under the priority tier.
fn openai_chat_usage() -> Value {
    json!({
        "prompt_tokens": 1000,
        "completion_tokens": 200,
        "total_tokens": 1200,
        "prompt_tokens_details": {"cached_tokens": 300, "audio_tokens": 7},
        "completion_tokens_details": {"reasoning_tokens": 50, "audio_tokens": 9},
    })
}

/// The usage the fake Anthropic message reports: 100 uncached input tokens, 40 written to the
/// cache (10 for five minutes, 30 for an hour), 60 read from it, 20 output tokens, and two web
/// searches.
fn anthropic_usage() -> Value {
    json!({
        "input_tokens": 100,
        "cache_creation_input_tokens": 40,
        "cache_read_input_tokens": 60,
        "cache_creation": {"ephemeral_5m_input_tokens": 10, "ephemeral_1h_input_tokens": 30},
        "output_tokens": 20,
        "server_tool_use": {"web_search_requests": 2},
        "service_tier": "standard",
    })
}

/// Answers every API with the full usage its real counterpart reports.
pub async fn answer(uri: Uri, body: Bytes) -> Response {
    let path = uri.path().to_owned();
    let text = String::from_utf8_lossy(&body).into_owned();
    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let model = request["model"].as_str().unwrap_or_default().to_owned();
    if path.ends_with("/chat/completions") {
        if request["stream"] == true {
            let chunk = |choices: Value, usage: Value| {
                json!({"id": "c1", "object": "chat.completion.chunk", "created": 0,
                    "model": format!("{model}-served"), "service_tier": "priority",
                    "choices": choices, "usage": usage})
            };
            let events = [
                chunk(
                    json!([{"index": 0, "delta": {"role": "assistant", "content": "Hi"}}]),
                    Value::Null,
                ),
                chunk(
                    json!([{"index": 0, "delta": {}, "finish_reason": "stop"}]),
                    Value::Null,
                ),
                chunk(json!([]), openai_chat_usage()),
            ];
            let mut stream: String = events
                .iter()
                .map(|event| format!("data: {event}\n\n"))
                .collect();
            stream.push_str("data: [DONE]\n\n");
            return ([(header::CONTENT_TYPE, "text/event-stream")], stream).into_response();
        }
        return Json(json!({
            "id": "c1", "object": "chat.completion", "created": 0,
            // A dated model name, as providers answer for an alias.
            "model": format!("{model}-served"),
            "service_tier": "priority",
            "choices": [{"index": 0, "finish_reason": "stop",
                "message": {"role": "assistant", "content": "Hi"}}],
            "usage": openai_chat_usage(),
        }))
        .into_response();
    }
    if path.ends_with("/responses") {
        return Json(json!({
            "id": "r1", "object": "response", "status": "completed",
            "model": format!("{model}-served"), "service_tier": "priority",
            "output": [{"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "Hi"}]}],
            "usage": {
                "input_tokens": 1000,
                "input_tokens_details": {"cached_tokens": 300},
                "output_tokens": 200,
                "output_tokens_details": {"reasoning_tokens": 50},
                "total_tokens": 1200,
            },
        }))
        .into_response();
    }
    if path.ends_with("/messages") {
        return Json(json!({
            "id": "m1", "type": "message", "role": "assistant", "model": format!("{model}-served"),
            "content": [{"type": "text", "text": "Hi"}],
            "stop_reason": "end_turn", "stop_sequence": null,
            "usage": anthropic_usage(),
        }))
        .into_response();
    }
    if path.ends_with("/embeddings") {
        return Json(json!({
            "object": "list", "model": model,
            "data": [{"object": "embedding", "index": 0, "embedding": [0.5]}],
            "usage": {"prompt_tokens": 8, "total_tokens": 8},
        }))
        .into_response();
    }
    if path.ends_with("/images/generations") {
        return Json(json!({
            "created": 1,
            "data": [{"b64_json": "aW1hZ2U="}, {"b64_json": "aW1hZ2U="}],
            "usage": {
                "input_tokens": 50,
                "input_tokens_details": {"text_tokens": 40, "image_tokens": 10},
                "output_tokens": 4160,
                "total_tokens": 4210,
            },
        }))
        .into_response();
    }
    if path.ends_with("/audio/transcriptions") {
        let usage = if text.contains("token-transcribe") {
            json!({"type": "tokens", "input_tokens": 120,
                "input_token_details": {"text_tokens": 20, "audio_tokens": 100},
                "output_tokens": 30, "total_tokens": 150})
        } else {
            json!({"type": "duration", "seconds": 90})
        };
        return Json(json!({"text": "Hello", "usage": usage})).into_response();
    }
    if path.ends_with("/audio/speech") {
        return (
            [(header::CONTENT_TYPE, "audio/mpeg")],
            b"ID3fake".as_slice(),
        )
            .into_response();
    }
    (AxumStatus::NOT_FOUND, "no such path").into_response()
}

/// Starts the fake upstream and returns its port and the task serving it. A `failing` upstream
/// answers every request with 503, so a route can fail over from it.
pub async fn start(failing: bool) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", 0))
        .await
        .expect("bind the fake upstream");
    let port = listener.local_addr().expect("a local address").port();
    let app = if failing {
        Router::new().fallback(|| async { (AxumStatus::SERVICE_UNAVAILABLE, "failing on purpose") })
    } else {
        Router::new().fallback(answer)
    };
    let app = app.layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024));
    let task = tokio::spawn(async move {
        // Serves until the test ends; a serve error fails the test's requests.
        let _ = axum::serve(listener, app).await;
    });
    (port, task)
}
