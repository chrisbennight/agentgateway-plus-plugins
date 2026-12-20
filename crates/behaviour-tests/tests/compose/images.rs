//! Image generation and edits through the running stack. The companion service charges exactly
//! the cost agentgateway reports: a reply with token usage is priced at the model's catalog rates
//! and charged once; a reply without usage (agentgateway has no per-image price) is reported at
//! a cost of zero, charged as nothing, and refuses nothing.

use super::{IdentityProvider, Stack, StatusCode, client, json, post, prices::sql_until};

#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds the Compose stack"]
async fn images_are_charged_the_cost_agentgateway_reports_once() {
    super::assert_compose_runs_the_pinned_agentgateway_image();
    let stack = Stack::new("images");
    stack.build_and_pull();
    stack.compose_ok(&["up", "--wait", "--wait-timeout", "600"]);
    let gateway = stack.published("agentgateway", "3000");
    let token = IdentityProvider::discover(&stack)
        .await
        .user_token("alice")
        .await;
    let anonymous = client()
        .post(format!("http://{gateway}/v1/images/generations"))
        .json(&json!({"model":"general-chat","prompt":"sky"}))
        .send()
        .await
        .expect("anonymous");
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
    for (request, expected) in [
        (
            json!({"model":"general-chat","prompt":"sky","size":"1024x1024","quality":"standard","n":2}),
            StatusCode::OK,
        ),
        // No per-image price exists anywhere now, so an unusual quality is simply passed on.
        (
            json!({"model":"general-chat","prompt":"sky","size":"1024x1024","quality":"unlisted"}),
            StatusCode::OK,
        ),
        (
            json!({"model":"general-embed","prompt":"sky"}),
            StatusCode::OK,
        ),
    ] {
        let (status, body) = post(&gateway, "/v1/images/generations", &token, request).await;
        assert_eq!(status, expected, "{body}");
        assert!(body.contains("b64_json"), "{body}");
    }
    let upload = |model: &str| {
        [b"--sample\r\nContent-Disposition: form-data; name=\"image\"; filename=\"test.png\"\r\nContent-Type: image/png\r\n\r\n\x89PNG\x00\xff\r\n--sample\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n".as_slice(),model.as_bytes(),b"\r\n--sample--\r\n"].concat()
    };
    let anonymous = client()
        .post(format!("http://{gateway}/v1/images/edits"))
        .header("content-type", "multipart/form-data; boundary=sample")
        .body(upload("general-chat"))
        .send()
        .await
        .expect("anonymous edit");
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
    let response = client()
        .post(format!("http://{gateway}/v1/images/edits"))
        .bearer_auth(&token)
        .header("content-type", "multipart/form-data; boundary=sample")
        .body(upload("general-chat"))
        .send()
        .await
        .expect("edit");
    let status = response.status();
    let body = response.text().await.expect("body");
    assert_eq!(status, StatusCode::OK, "{body}");
    let token_edit = upload("general-embed");
    let response = client()
        .post(format!("http://{gateway}/v1/images/edits"))
        .bearer_auth(&token)
        .header("content-type", "multipart/form-data; boundary=sample")
        .body(token_edit)
        .send()
        .await
        .expect("token edit");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-mock-binary-sample"], "intact");
    assert_eq!(
        stack
            .sql("SELECT count(image_rate_nanos) FROM audit_log")
            .trim(),
        "0"
    );
    assert_eq!(stack.sql("SELECT image_size, image_quality, image_count FROM audit_log WHERE point='gateway' AND action='generate_image' AND allowed AND model='general-chat' ORDER BY id").trim(),"1024x1024|standard|2\n1024x1024|unlisted|1");
    // The embedding model's replies report token usage, priced at its catalog rates (100 input
    // tokens at $0.02 per million); the chat model's replies report none, so agentgateway reports
    // them at a cost of zero, charged as nothing.
    sql_until(&stack, "SELECT a.action, c.cost_nanos, c.price_source FROM charges c JOIN audit_log a USING (request_id) WHERE a.point = 'gateway' ORDER BY a.action, c.cost_nanos", "edit_image|0|cost_report\nedit_image|2000|cost_report\ngenerate_image|0|cost_report\ngenerate_image|0|cost_report\ngenerate_image|2000|cost_report").await;
    assert_eq!(stack.sql("SELECT sum(u.spent_nanos) FROM budget_usage u JOIN budgets b ON b.id=u.budget_id WHERE b.owner_kind='team' AND b.owner_id='ml-platform'").trim(),"4000");
    assert_eq!(
        stack.sql("SELECT count(*) FROM unpriced_models").trim(),
        "0"
    );
    assert_eq!(stack.sql("SELECT action,status FROM audit_log WHERE point='gateway' AND NOT allowed ORDER BY action,status").trim(),"edit_image|401\ngenerate_image|401");
    assert_eq!(stack.sql("SELECT count(*) FROM audit_log WHERE point='server' AND action IN ('generate_image','edit_image')").trim(),"5");
}
