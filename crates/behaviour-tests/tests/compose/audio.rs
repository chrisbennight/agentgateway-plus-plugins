//! Speech and transcription through the running stack. The companion service charges exactly the
//! cost agentgateway reports. agentgateway reports speech at a cost of zero (the reply carries no
//! usage), so it costs nothing. A transcription is priced per minute of audio by the catalog's
//! `perAudioMinute` rate; for a model without one, agentgateway reports a cost of zero, which is
//! charged as nothing and refuses nothing.

use super::{IdentityProvider, Stack, StatusCode, client, json, post, prices::sql_until};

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
async fn audio_is_charged_what_agentgateway_reports() {
    super::assert_compose_runs_the_pinned_agentgateway_image();
    let stack = Stack::new("audio");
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
    // Speech: answered, and reported without usage at a cost of zero.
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
    // The chat model has no per-minute rate: agentgateway reports its transcriptions at a cost
    // of zero, which is charged as nothing, and the model stays in service.
    for attempt in 0..2 {
        let (status, body) = transcribe(&gateway, Some(&token), "general-chat").await;
        assert_eq!(status, StatusCode::OK, "transcription {attempt}: {body}");
    }
    sql_until(
        &stack,
        "SELECT count(*), sum(cost_nanos), count(*) FILTER (WHERE cost_nanos > 0) FROM charges",
        "5|1200000|1",
    )
    .await;
    assert_eq!(
        stack.sql("SELECT count(*) FROM unpriced_models").trim(),
        "0"
    );
    // Each answered request passed a server check.
    assert_eq!(
        stack
            .sql(
                "SELECT action, count(*) FROM audit_log WHERE point = 'server' AND allowed \
                 AND action IN ('speech', 'transcribe') GROUP BY action ORDER BY action"
            )
            .trim(),
        "speech|2\ntranscribe|3"
    );
    assert_eq!(
        stack
            .sql("SELECT count(audio_rate_nanos) FROM audit_log")
            .trim(),
        "0"
    );
}
