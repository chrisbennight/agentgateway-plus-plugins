use super::{IdentityProvider, Stack, StatusCode, client, json, post, prices::sql_until};

#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds the Compose stack"]
async fn audio_is_charged_after_success_and_missing_rates_are_refused() {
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
    for (model, expected) in [
        ("general-chat", StatusCode::OK),
        ("general-embed", StatusCode::FORBIDDEN),
    ] {
        let (status, body) = post(
            &gateway,
            "/v1/audio/speech",
            &token,
            json!({"model":model,"voice":"alloy","input":"aé🌎"}),
        )
        .await;
        assert_eq!(status, expected, "{body}");
        if expected == StatusCode::OK {
            assert_eq!(body, "ID3mock");
        } else {
            assert!(body.contains("model_not_priced"));
        }
    }
    for (model, expected) in [
        ("general-embed", StatusCode::OK),
        ("general-chat", StatusCode::FORBIDDEN),
    ] {
        let mut upload = b"--sample\r\nContent-Disposition: form-data; name=\"file\"; filename=\"hello.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFF\x00\xff".to_vec();
        upload.extend_from_slice(format!("\r\n--sample\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n--sample--\r\n").as_bytes());
        let anonymous = client()
            .post(format!("http://{gateway}/v1/audio/transcriptions"))
            .header("content-type", "multipart/form-data; boundary=sample")
            .body(upload.clone())
            .send()
            .await
            .expect("upload refusal");
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
        let response = client()
            .post(format!("http://{gateway}/v1/audio/transcriptions"))
            .bearer_auth(&token)
            .header("content-type", "multipart/form-data; boundary=sample")
            .body(upload)
            .send()
            .await
            .expect("transcription");
        let status = response.status();
        let body = response.text().await.expect("body");
        assert_eq!(status, expected, "{body}");
        if expected == StatusCode::OK {
            assert!(body.contains("Hello"));
        } else {
            assert!(body.contains("model_not_priced"));
        }
    }
    assert_eq!(
        stack
            .sql("SELECT count(audio_rate_nanos) FROM audit_log")
            .trim(),
        "0"
    );
    // Three Unicode scalar values, and twelve seconds at $0.006 per minute.
    sql_until(&stack, "SELECT a.action, c.cost_nanos, c.price_source FROM charges c JOIN audit_log a USING (request_id) WHERE a.point = 'gateway' ORDER BY a.action", "speech|45000|price_list\ntranscribe|1200000|cost_report").await;
    assert_eq!(stack.sql("SELECT count(*) FROM audit_log WHERE point='server' AND action IN ('speech','transcribe')").trim(),"2");
}
