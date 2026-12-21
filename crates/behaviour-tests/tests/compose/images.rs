//! Image generation and edits through the running stack. The companion service charges each
//! request from its usage counts at its own prices: a reply with token usage is priced at the
//! model's token rates and charged once; images, counted by the gateway check, have no rate in
//! the example prices, so they are recorded as unpriced, charged as nothing, and refuse nothing.

use super::{IdentityProvider, Stack, StatusCode, client, json, post, prices::sql_until};

#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds the Compose stack"]
async fn images_are_charged_from_their_usage_once() {
    super::assert_compose_runs_the_pinned_agentgateway_image();
    let stack = Stack::new("images");
    stack.build_and_pull();
    stack.up();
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
        // An unusual quality is simply passed on.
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
    // The embedding model's replies report token usage, priced at its rates (100 input tokens at
    // $0.02 per million, output tokens free); the chat model's replies report none, so they are
    // charged nothing.
    sql_until(&stack, "SELECT a.action, c.cost_nanos, c.price_source FROM charges c JOIN audit_log a USING (request_id) WHERE a.point = 'gateway' ORDER BY a.action, c.cost_nanos", "edit_image|0|price_list\nedit_image|2000|price_list\ngenerate_image|0|price_list\ngenerate_image|0|price_list\ngenerate_image|2000|price_list").await;
    assert_eq!(stack.sql("SELECT sum(u.spent_nanos) FROM budget_usage u JOIN budgets b ON b.id=u.budget_id WHERE b.owner_kind='team' AND b.owner_id='ml-platform'").trim(),"4000");
    // The images of every generation and edit, which the gateway check counts, have no rate.
    assert_eq!(
        stack
            .sql("SELECT usage_kind, quantity, reason FROM unpriced_usage ORDER BY 1, 2")
            .trim(),
        "images|1|no_rate\nimages|1|no_rate\nimages|1|no_rate\nimages|1|no_rate\nimages|2|no_rate"
    );
    assert_eq!(stack.sql("SELECT action,status FROM audit_log WHERE point='gateway' AND NOT allowed ORDER BY action,status").trim(),"edit_image|401\ngenerate_image|401");
    assert_eq!(stack.sql("SELECT count(*) FROM audit_log WHERE point='server' AND action IN ('generate_image','edit_image')").trim(),"5");
}
