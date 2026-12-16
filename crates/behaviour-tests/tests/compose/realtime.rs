use super::{IdentityProvider, Stack, repository, write_config};
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Error, Message, client::IntoClientRequest},
};

#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds the Compose stack"]
async fn realtime_charges_each_response_and_closes_at_the_budget_or_deadline() {
    super::assert_compose_runs_the_pinned_agentgateway_image();
    let mut stack = Stack::new("realtime");
    let settings = std::fs::read_to_string(repository().join("examples/companion/companion.toml"))
        .expect("example")
        .replace("max_seconds = 60", "max_seconds = 12")
        .replace(
            "[[budgets.initial]]",
            r#"[[budgets.initial]]
owner = "organization"
id = "globex"
period = "day"
limit = "0.000005"

[[budgets.initial]]"#,
        );
    let file = write_config(&stack.project, "companion", &settings);
    stack.override_file = Some(write_config(
        &stack.project,
        "override",
        &format!(
            "services:\n  companion:\n    volumes:\n      - {}:/etc/companion/companion.toml:ro\n",
            file.display()
        ),
    ));
    stack.build_and_pull();
    stack.compose_ok(&["up", "--wait", "--wait-timeout", "600"]);
    // Keep the budget period away from a calendar reset throughout this test.
    stack.sql("UPDATE budgets SET period_kind='custom',period_seconds=3600,period_anchor=date_trunc('second',now())-interval '1 minute' WHERE owner_id='globex'");
    let gateway = stack.published("agentgateway", "3000");
    let token = IdentityProvider::discover(&stack)
        .await
        .user_token("dave")
        .await;
    let request = |query: &str, auth: bool| {
        let mut req = format!("ws://{gateway}/v1/realtime?{query}")
            .into_client_request()
            .expect("url");
        if auth {
            req.headers_mut().insert(
                "authorization",
                format!("Bearer {token}").parse().expect("token"),
            );
        }
        req
    };
    let model = "model=general-chat";
    for (query, auth, status) in [
        (model, false, 401),
        ("model=general-chat&model=general-chat", true, 404),
        ("model=general-embed", true, 404),
    ] {
        match connect_async(request(query, auth)).await {
            Err(Error::Http(r)) => assert_eq!(r.status().as_u16(), status),
            _ => panic!("expected refusal"),
        }
    }
    let open = || async {
        match connect_async(request(model, true)).await {
            Ok((ws, _)) => ws,
            Err(Error::Http(r)) => panic!("upgrade refused with {}", r.status()),
            Err(_) => panic!("upgrade failed"),
        }
    };
    let idle_start = tokio::time::Instant::now();
    let mut idle = open().await;
    let mut socket = open().await;
    // A 768 KiB audio chunk expands to 1 MiB in base64 before adding the JSON wrapper.
    let append = serde_json::json!({
        "type": "input_audio_buffer.append",
        "audio": "A".repeat(1024 * 1024),
    });
    socket
        .send(Message::text(append.to_string()))
        .await
        .expect("audio append");
    socket
        .send(Message::text(
            r#"{"type":"response.create","event_id":"bad","response":"invalid"}"#,
        ))
        .await
        .expect("invalid request");
    let error = socket.next().await.expect("error event").expect("message");
    assert!(error.to_text().expect("text").contains("bad"));
    for count in 1..=2 {
        socket
            .send(Message::text(r#"{"type":"response.create"}"#))
            .await
            .expect("request");
        let event = tokio::time::timeout(Duration::from_secs(4), socket.next())
            .await
            .expect("event deadline")
            .expect("event")
            .expect("received");
        assert!(event.to_text().expect("text").contains("response.done"));
        assert_eq!(
            stack.sql("SELECT sum(cost_nanos) FROM charges").trim(),
            (4500 * count).to_string()
        );
        assert_eq!(stack.sql("SELECT count(*) FROM charges c JOIN audit_log a ON a.request_id=split_part(c.request_id, ':', 1) AND a.point='server' AND a.allowed AND c.price_version=a.price_version").trim(),count.to_string());
    }
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .expect("budget"),
        Some(Ok(Message::Close(_))) | None
    ));
    assert!(
        matches!(connect_async(request(model,true)).await,Err(Error::Http(r)) if r.status().as_u16()==429)
    );
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), idle.next())
            .await
            .expect("other session"),
        Some(Ok(Message::Close(_))) | None
    ));
    assert!(
        idle_start.elapsed() < Duration::from_secs(11),
        "budget must close idle session before deadline"
    );
    assert_eq!(stack.sql("SELECT count(DISTINCT s.request_id) FROM audit_log s JOIN realtime_sessions r USING(request_id) WHERE s.action='realtime' AND s.point='server' AND NOT s.allowed AND s.status=429").trim(),"2");
    stack.sql("UPDATE budgets SET limit_nanos=1000000 WHERE owner_id='globex'");
    let mut idle = open().await;
    let start = tokio::time::Instant::now();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(15), idle.next())
            .await
            .expect("duration"),
        Some(Ok(Message::Close(_))) | None
    ));
    assert!(start.elapsed() >= Duration::from_secs(11));
}
