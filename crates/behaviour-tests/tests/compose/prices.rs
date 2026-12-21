//! Prices through the running stack. The companion service charges every request from its usage
//! counts at the prices saved in its own price catalog, not at agentgateway's: a report the
//! collector delivers twice is charged once; usage without a rate is served, recorded as
//! unpriced, and never refused; and a price an admin saves through the admin interface while
//! everything runs applies from its effective time, with no restart, and is not applied to
//! usage recorded before it.

use std::time::Duration;

use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::admin::api;
use crate::provider::IdentityProvider;
use crate::{Stack, post, write_config};

/// What one chat costs at the example's price (11 input tokens at $0.15 and 7 output tokens at
/// $0.60 per million, as the mock model server reports), and at the price the admin saves in
/// this test ($1,000 and $2,000 per million), in nano-dollars.
const EXAMPLE_CHAT_NANOS: i64 = 5_850;
const SAVED_CHAT_NANOS: i64 = 25_000_000;

/// The example stack's collector, changed for this test to deliver every report twice, through
/// two exporters, as a collector retrying an export that was already received would.
const COLLECTOR: &str = r#"extensions:
  file_storage:
    directory: /var/lib/otelcol/queue
  health_check:
    endpoint: 127.0.0.1:13133
receivers:
  otlp:
    protocols:
      grpc:
        endpoint: 0.0.0.0:4317
exporters:
  otlp_grpc:
    endpoint: companion:4317
    tls:
      insecure: true
    compression: gzip
    sending_queue:
      enabled: true
      storage: file_storage
    retry_on_failure:
      enabled: true
      max_elapsed_time: 0s
  otlp_grpc/again:
    endpoint: companion:4317
    tls:
      insecure: true
    compression: gzip
    retry_on_failure:
      enabled: true
      max_elapsed_time: 0s
service:
  extensions: [file_storage, health_check]
  pipelines:
    logs:
      receivers: [otlp]
      exporters: [otlp_grpc, otlp_grpc/again]
"#;

/// When the agentgateway and companion containers last started, and how often Docker restarted
/// them: the same answer later means neither was restarted or replaced.
fn started_at(stack: &Stack) -> String {
    let ids = stack.compose_ok(&[
        "ps",
        "--quiet",
        "agentgateway",
        "companion-1",
        "companion-2",
    ]);
    let mut command = std::process::Command::new("docker");
    command
        .args([
            "inspect",
            "--format",
            "{{.Name}} {{.State.StartedAt}} {{.RestartCount}}",
        ])
        .args(ids.split_whitespace());
    let output = command.output().expect("docker inspect runs");
    assert!(output.status.success(), "docker inspect: {output:?}");
    let mut lines: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    lines.sort();
    assert_eq!(lines.len(), 3, "{lines:?}");
    lines.join("\n")
}

/// The value of the series `series` (a metric name with its labels, if any) in `metrics`.
fn value(metrics: &str, series: &str) -> Option<f64> {
    metrics
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{series} ")))
        .map(|value| value.parse().expect("a number"))
}

/// Waits until `done` holds for the companion service's metrics, and returns them.
async fn metrics_until(stack: &Stack, what: &str, done: impl Fn(&str) -> bool) -> String {
    let mut metrics = String::new();
    for _ in 0..120 {
        metrics = stack.companion_metrics();
        if done(&metrics) {
            return metrics;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("{what}: never seen in\n{metrics}");
}

/// Waits until the SQL query answers `expected`.
pub(super) async fn sql_until(stack: &Stack, query: &str, expected: &str) {
    let mut found = String::new();
    for _ in 0..120 {
        found = stack.sql(query);
        if found.trim() == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("{query}: expected {expected}, found {found}");
}

fn chat() -> Value {
    json!({"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]})
}

/// Speech of three characters, for which the example prices have no rate.
fn speech() -> Value {
    json!({"model": "general-chat", "voice": "alloy", "input": "a\u{e9}\u{1f30e}"})
}

/// The cost of each charge of a request of `action`, oldest first, one per line.
fn costs(stack: &Stack, action: &str) -> String {
    stack
        .sql(&format!(
            "SELECT c.cost_nanos FROM charges c JOIN audit_log a \
               ON a.request_id = c.request_id AND a.point = 'gateway' \
             WHERE a.action = '{action}' ORDER BY a.id"
        ))
        .trim()
        .to_owned()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds and starts the whole Compose stack; run with the compose CI job"]
async fn requests_are_charged_at_the_companions_prices_which_change_without_a_restart() {
    crate::assert_compose_runs_the_pinned_agentgateway_image();
    let mut stack = Stack::new("prices");
    let collector = write_config(&stack.project, "collector", COLLECTOR);
    let override_text = format!(
        "services:\n\
         \x20 otel-collector:\n\
         \x20   volumes:\n\
         \x20     - type: bind\n\
         \x20       source: {collector}\n\
         \x20       target: /etc/otelcol-contrib/config.yaml\n\
         \x20       read_only: true\n",
        collector = collector.display(),
    );
    stack.override_file = Some(write_config(&stack.project, "override", &override_text));
    stack.build_and_pull();
    stack.up();
    let gateway = stack.published("agentgateway", "3000");
    let admin = stack.published("companion-1", "9200");
    let provider = IdentityProvider::discover(&stack).await;
    let dave = provider.user_token("dave").await;
    let erin = provider.admin_token("erin").await;
    let before_changes = started_at(&stack);

    // A chat is charged at the example price, once, although the collector delivers its report
    // twice.
    let (status, body) = post(&gateway, "/v1/chat/completions", &dave, chat()).await;
    assert_eq!(status, StatusCode::OK, "dave chats: {body}");
    sql_until(
        &stack,
        "SELECT count(*), sum(cost_nanos) FROM charges",
        &format!("1|{EXAMPLE_CHAT_NANOS}"),
    )
    .await;
    metrics_until(&stack, "the second delivery", |metrics| {
        value(
            metrics,
            "companion_cost_report_records_total{outcome=\"duplicate\"}",
        )
        .is_some_and(|count| count >= 1.0)
    })
    .await;

    // Speech has no rate per character in the example prices: each request is served, charged
    // nothing, and its characters recorded as unpriced and counted.
    for attempt in 0..2 {
        let (status, body) = post(&gateway, "/v1/audio/speech", &dave, speech()).await;
        assert_eq!(status, StatusCode::OK, "speech {attempt}: {body}");
    }
    sql_until(&stack, "SELECT count(*) FROM charges", "3").await;
    assert_eq!(costs(&stack, "speech"), "0\n0");
    let unpriced = "SELECT usage_kind, quantity, reason FROM unpriced_usage ORDER BY recorded_at";
    let recorded = "characters|3|no_rate\ncharacters|3|no_rate";
    assert_eq!(stack.sql(unpriced).trim(), recorded);
    let metrics = stack.companion_metrics();
    assert_eq!(
        value(
            &metrics,
            "companion_unpriced_usage_total{usage_kind=\"characters\",reason=\"no_rate\"}"
        ),
        Some(2.0),
        "{metrics}"
    );

    // An admin saves a new price for the chat model's primary server while everything runs: new
    // token rates and a rate per character, in effect two seconds after it is saved.
    let route = stack
        .sql(
            "SELECT id FROM provider_routes \
             WHERE model = 'general-chat' AND server_label = 'general-primary'",
        )
        .trim()
        .to_owned();
    let current = stack
        .sql(&format!(
            "SELECT max(id) FROM price_versions WHERE route_id = {route}"
        ))
        .trim()
        .parse::<i64>()
        .expect("the example price's version");
    let saved = api(
        &admin,
        &erin,
        "POST",
        &format!("/provider-routes/{route}/prices"),
        Some(json!({
            "based_on": current,
            "rates": [
                {"kind": "input_text", "rate": "1000"},
                {"kind": "output", "rate": "2000"},
                {"kind": "characters", "rate": "0.001"},
            ],
        })),
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(saved["standing"], "scheduled", "{saved}");
    tokio::time::sleep(Duration::from_secs(4)).await;

    // The next chat and speech are charged at the new price; the speech charged nothing before
    // stays so, and its usage stays unpriced.
    let (status, body) = post(&gateway, "/v1/chat/completions", &dave, chat()).await;
    assert_eq!(status, StatusCode::OK, "dave chats again: {body}");
    let (status, body) = post(&gateway, "/v1/audio/speech", &dave, speech()).await;
    assert_eq!(status, StatusCode::OK, "speech at the new price: {body}");
    sql_until(&stack, "SELECT count(*) FROM charges", "5").await;
    assert_eq!(
        costs(&stack, "chat"),
        format!("{EXAMPLE_CHAT_NANOS}\n{SAVED_CHAT_NANOS}")
    );
    // Three characters at $0.001.
    assert_eq!(costs(&stack, "speech"), "0\n0\n3000000");
    assert_eq!(stack.sql(unpriced).trim(), recorded);

    // Nothing was restarted for any of these changes: agentgateway and the companion service
    // run in the containers, and the processes, they started with.
    assert_eq!(started_at(&stack), before_changes, "nothing was restarted");

    // Every charge links to its request and its audit records (a gateway allow and a server
    // allow), records the price version it used, and nothing was charged twice.
    let unlinked = stack.sql(
        "SELECT count(*) FROM charges c WHERE \
           NOT EXISTS (SELECT 1 FROM audit_log g WHERE g.request_id = c.request_id \
                       AND g.point = 'gateway' AND g.allowed) \
           OR NOT EXISTS (SELECT 1 FROM audit_log s WHERE s.request_id = c.request_id \
                          AND s.point = 'server' AND s.allowed) \
           OR c.price_version_id IS NULL",
    );
    assert_eq!(unlinked.trim(), "0", "every charge links to its checks");
    let distinct = stack.sql("SELECT count(*) = count(DISTINCT request_id) FROM charges");
    assert_eq!(distinct.trim(), "t", "nothing was charged twice");

    stack.compose_ok(&["down", "--volumes", "--remove-orphans"]);
    for kind in ["ps", "network", "volume"] {
        assert_eq!(stack.leftovers(kind), "", "no {kind} left");
    }
}
