//! Speech and transcription through the running stack. The companion service charges exactly the
//! cost agentgateway reports. agentgateway cannot price speech (the reply carries no usage), so
//! speech is not charged and refuses nothing. A transcription is priced per minute of audio by the
//! catalog's `perAudioMinute` rate; for a model without one, agentgateway reports the audio's
//! length at a cost of zero, which is no price, so the model is refused after its first call. The
//! test removes the chat model's per-minute rate from the example catalog to show that.

use std::time::Duration;

use super::{
    IdentityProvider, Stack, StatusCode, client, edited_example, json, post, prices::sql_until,
    write_config,
};

/// A transcription upload of a short WAV file for `model`.
fn upload(model: &str) -> Vec<u8> {
    let mut upload = b"--sample\r\nContent-Disposition: form-data; name=\"file\"; filename=\"hello.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFF\x00\xff".to_vec();
    upload.extend_from_slice(
        format!(
            "\r\n--sample\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n--sample--\r\n"
        )
        .as_bytes(),
    );
    upload
}

/// Sends a transcription of `model` with `token`, if given; the status and body.
async fn transcribe(gateway: &str, token: Option<&str>, model: &str) -> (StatusCode, String) {
    let mut request = client()
        .post(format!("http://{gateway}/v1/audio/transcriptions"))
        .header("content-type", "multipart/form-data; boundary=sample")
        .body(upload(model));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.expect("transcription");
    let status = response.status();
    (status, response.text().await.expect("body"))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds the Compose stack"]
async fn audio_is_charged_what_agentgateway_reports_and_a_zero_cost_is_refused() {
    super::assert_compose_runs_the_pinned_agentgateway_image();
    let mut stack = Stack::new("audio");
    let without_minute_rate = edited_example(
        "rates: {input: \"0.15\", output: \"0.60\", perAudioMinute: \"0.006\"}",
        "rates: {input: \"0.15\", output: \"0.60\"}",
        0,
    );
    stack.gateway_config = Some(write_config(&stack.project, "audio", &without_minute_rate));
    stack.build_and_pull();
    stack.compose_ok(&["up", "--wait", "--wait-timeout", "600"]);
    let gateway = stack.published("agentgateway", "3000");
    let token = IdentityProvider::discover(&stack)
        .await
        .user_token("dave")
        .await;
    let anonymous = client()
        .post(format!("http://{gateway}/v1/audio/speech"))
        .json(&json!({"model":"general-chat","input":"hello"}))
        .send()
        .await
        .expect("speech refusal");
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
    // Speech: answered, reported without usage at a cost of zero, so neither charged nor refused.
    for model in ["general-chat", "general-embed"] {
        let (status, body) = post(
            &gateway,
            "/v1/audio/speech",
            &token,
            json!({"model":model,"voice":"alloy","input":"aé🌎"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{model}: {body}");
        assert_eq!(body, "ID3mock");
    }
    let (status, _) = transcribe(&gateway, None, "general-embed").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // The embedding model has a per-minute rate in the example catalog: charged its reported cost,
    // twelve seconds at $0.006 per minute.
    let (status, body) = transcribe(&gateway, Some(&token), "general-embed").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Hello"), "{body}");
    sql_until(
        &stack,
        "SELECT a.action, c.cost_nanos, c.price_source FROM charges c JOIN audit_log a \
         USING (request_id) WHERE a.point = 'gateway' ORDER BY a.action",
        "transcribe|1200000|cost_report",
    )
    .await;
    // The chat model has no per-minute rate: its first transcription is answered and reported at
    // a cost of zero with the audio's length, so it is refused from then on.
    let (status, body) = transcribe(&gateway, Some(&token), "general-chat").await;
    assert_eq!(status, StatusCode::OK, "the first transcription: {body}");
    sql_until(&stack, "SELECT model FROM unpriced_models", "general-chat").await;
    let mut refused = String::new();
    for _ in 0..20 {
        let (status, body) = transcribe(&gateway, Some(&token), "general-chat").await;
        if status == StatusCode::FORBIDDEN {
            refused = body;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(refused.contains("model_not_priced"), "{refused}");
    // Nothing else was charged: speech and the zero-cost transcription cost nothing.
    assert_eq!(stack.sql("SELECT count(*) FROM charges").trim(), "1");
    // Each answered request passed a server check: both speech requests and the two answered
    // transcriptions. The refused transcription reached no server.
    assert_eq!(
        stack
            .sql(
                "SELECT action, count(*) FROM audit_log WHERE point = 'server' AND allowed \
                 AND action IN ('speech', 'transcribe') GROUP BY action ORDER BY action"
            )
            .trim(),
        "speech|2\ntranscribe|2"
    );
    assert_eq!(
        stack
            .sql("SELECT count(audio_rate_nanos) FROM audit_log")
            .trim(),
        "0"
    );
}
