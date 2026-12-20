//! Prices through the running stack. agentgateway's catalog is the only source of prices, and the
//! companion service charges exactly the cost agentgateway reports. A catalog entry replaces
//! agentgateway's built-in price and is what gets charged; a model with no price raises an alert
//! and is refused after its first cost report; a price changed in agentgateway's configuration
//! applies to the next request with no restart anywhere; an admin lifts a refusal through the
//! admin interface, again with no restart; a model group changed through the admin interface
//! routes requests at once; every charge links to its request and its audit records; and cost
//! reports that are lost or delivered twice raise the reconciliation alert without anything being
//! charged twice.

use std::time::Duration;

use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::admin::{api, encoded};
use crate::provider::IdentityProvider;
use crate::{Stack, post, write_config, write_file};

/// A model agentgateway 1.8.1 has a built-in price for, under the provider `openai`.
const BUILT_IN_MODEL: &str = "gpt-4o-mini";

/// Another model with a built-in price, in no group until the test adds it through the admin
/// interface.
const ADDED_MODEL: &str = "gpt-4o";

/// What one chat with the built-in model costs at this test's first price ($1,000 and $2,000 per
/// million input and output tokens; the mock model server reports 11 and 7), in nano-dollars, and
/// at its second price (twice as much). At the built-in price it would cost 5,850.
const FIRST_CHAT_NANOS: i64 = 25_000_000;
const SECOND_CHAT_NANOS: i64 = 50_000_000;

/// agentgateway's prices: the built-in model at `built_in` (input and output dollars per million
/// tokens) and the general group's models, each with the tiers that replace agentgateway's
/// built-in ones. The general group's primary server is an `openAI` provider in this test, so its
/// models are priced under `openai`; with `embedding_priced` false the embedding model is listed
/// under the wrong provider, as a mistake would, so agentgateway has no price for it.
fn catalog(built_in: (&str, &str), embedding_priced: bool) -> String {
    let built_in_rates = format!(
        "              rates: {{input: \"{}\", output: \"{}\"}}",
        built_in.0, built_in.1
    );
    let mut lines = vec![
        "  modelCatalog:",
        "  - inline:",
        "      providers:",
        "        openai:",
        "          models:",
        "            gpt-4o-mini:",
        &built_in_rates,
        "              tiers: &no-built-in-tiers",
        "              - {rates: {}}",
        "              - {serviceTier: standard, rates: {}}",
        "              - {serviceTier: flex, rates: {}}",
        "              - {serviceTier: priority, rates: {}}",
        "              - {serviceTier: reserved, rates: {}}",
        "              - {serviceTier: ultrafast, rates: {}}",
        "              - {serviceTier: fast, rates: {}}",
        "            general-chat:",
        "              rates: {input: \"0.15\", output: \"0.60\"}",
        "              tiers: *no-built-in-tiers",
    ];
    if embedding_priced {
        lines.extend([
            "            general-embed:",
            "              rates: {input: \"0.02\", output: \"0\"}",
            "              tiers: *no-built-in-tiers",
        ]);
    } else {
        lines.extend([
            "        custom:",
            "          models:",
            "            general-embed:",
            "              rates: {input: \"0.02\", output: \"0\"}",
            "              tiers: *no-built-in-tiers",
        ]);
    }
    format!("{}\n\n", lines.join("\n"))
}

/// The example agentgateway configuration with the general group's primary server as an `openAI`
/// provider, so a model with a built-in price can be served, and with `catalog` as its prices.
fn gateway_config(catalog: &str) -> String {
    let example = crate::provider::gateway_config();
    let start = example
        .find("  modelCatalog:\n")
        .expect("the example's prices");
    let end = example.find("frontendPolicies:").expect("the next section");
    let primary = "        - name: general-primary\n          provider:\n            custom:\n              formats: [{type: completions}, {type: embeddings}]\n";
    assert!(example.contains(primary), "the general primary server");
    format!("{}{}{}", &example[..start], catalog, &example[end..]).replacen(
        primary,
        "        - name: general-primary\n          provider:\n            openAI: {}\n",
        1,
    )
}

/// The example companion settings with the built-in model in the general group, a quick
/// reconciliation with a tolerance below the cost of one chat.
fn companion_settings() -> String {
    let example = crate::provider::companion_config();
    let edits = [
        (
            "general = [\"general-chat\", \"general-embed\"]",
            "general = [\"general-chat\", \"general-embed\", \"gpt-4o-mini\"]",
        ),
        (
            "interval_seconds = 15\nsettle_seconds = 60\nhorizon_seconds = 86400\ntolerance = \"0.01\"",
            "interval_seconds = 1\nsettle_seconds = 8\nhorizon_seconds = 86400\ntolerance = \"0.000001\"",
        ),
    ];
    let mut settings = example;
    for (from, to) in edits {
        assert!(
            settings.contains(from),
            "the example settings have {from:?}"
        );
        settings = settings.replacen(from, to, 1);
    }
    settings
}

/// Writes `text` over the file at `target` in place, keeping the file, as an operator does with
/// `cp`. The write is made by a container, from inside the machine that runs Docker: where that
/// is a virtual machine (Colima, Docker Desktop), a write made on the host may not reach
/// agentgateway's file watcher, while on a Linux host either way works.
fn write_in_place(stack: &Stack, target: &std::path::Path, text: &str) {
    let staged = write_file(&stack.project, "staged-gateway.yaml", text);
    let output = std::process::Command::new("docker")
        .args(["run", "--rm", "--network", "none", "--volume"])
        .arg(format!("{}:/config.yaml", target.display()))
        .arg("--volume")
        .arg(format!("{}:/staged.yaml:ro", staged.display()))
        .arg(stack.service_image("volume-setup"))
        .args(["sh", "-c", "cat /staged.yaml > /config.yaml"])
        .output()
        .expect("docker runs");
    assert!(output.status.success(), "writing in place: {output:?}");
}

/// When the agentgateway and companion containers last started, and how often Docker restarted
/// them: the same answer later means neither was restarted or replaced.
fn started_at(stack: &Stack) -> String {
    let ids = stack.compose_ok(&["ps", "--quiet", "agentgateway", "companion"]);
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
    assert_eq!(lines.len(), 2, "{lines:?}");
    lines.join("\n")
}

/// The collector of the example stack, changed for this test: it drops the reports of
/// `general-chat`, as if they were lost, and delivers every other report twice, through two
/// exporters, as a collector retrying an export that was already received would.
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
processors:
  filter/lose-general-chat:
    error_mode: ignore
    logs:
      log_record:
        - 'attributes["gen_ai.request.model"] == "general-chat"'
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
      processors: [filter/lose-general-chat]
      exporters: [otlp_grpc, otlp_grpc/again]
"#;

/// The companion service's metrics, read from inside the stack's private network.
fn companion_metrics(stack: &Stack) -> String {
    stack.compose_ok(&[
        "exec",
        "-T",
        "agentgateway",
        "/probe/busybox",
        "wget",
        "-q",
        "-O",
        "-",
        "http://companion:9100/metrics",
    ])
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
        metrics = companion_metrics(stack);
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

fn chat(model: &str) -> Value {
    json!({"model": model, "messages": [{"role": "user", "content": "Hi"}]})
}

fn embed() -> Value {
    json!({"model": "general-embed", "input": "Hi"})
}

/// The refusal type of a JSON refusal.
fn refusal_type(body: &str) -> String {
    let body: Value = serde_json::from_str(body).expect("a JSON refusal");
    body["error"]["type"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds and starts the whole Compose stack; run with the compose CI job"]
async fn prices_come_from_agentgateway_and_change_without_a_restart() {
    crate::assert_compose_runs_the_pinned_agentgateway_image();
    let mut stack = Stack::new("prices");
    let gateway = write_config(
        &stack.project,
        "gateway",
        &gateway_config(&catalog(("1000", "2000"), false)),
    );
    stack.gateway_config = Some(gateway.clone());
    let settings = write_file(&stack.project, "companion.toml", &companion_settings());
    let collector = write_config(&stack.project, "collector", COLLECTOR);
    let override_text = format!(
        "services:\n\
         \x20 companion:\n\
         \x20   volumes:\n\
         \x20     - type: bind\n\
         \x20       source: {settings}\n\
         \x20       target: /etc/companion/companion.toml\n\
         \x20       read_only: true\n\
         \x20 otel-collector:\n\
         \x20   volumes:\n\
         \x20     - type: bind\n\
         \x20       source: {collector}\n\
         \x20       target: /etc/otelcol-contrib/config.yaml\n\
         \x20       read_only: true\n",
        settings = settings.display(),
        collector = collector.display(),
    );
    stack.override_file = Some(write_config(&stack.project, "override", &override_text));
    stack.build_and_pull();
    stack.compose_ok(&["up", "--wait", "--wait-timeout", "600"]);
    let gateway_address = stack.published("agentgateway", "3000");
    let admin = stack.published("companion", "9200");
    let provider = IdentityProvider::discover(&stack).await;
    let dave = provider.user_token("dave").await;
    let erin = provider.admin_token("erin").await;
    let before_changes = started_at(&stack);

    // The catalog's price replaces the built-in one, and is exactly what is charged, once,
    // although the collector delivers the report twice.
    let (status, body) = post(
        &gateway_address,
        "/v1/chat/completions",
        &dave,
        chat(BUILT_IN_MODEL),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "dave chats: {body}");
    sql_until(
        &stack,
        "SELECT count(*), sum(cost_nanos) FROM charges",
        &format!("1|{FIRST_CHAT_NANOS}"),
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
    // Once the report has had time to arrive, the ledger agrees with agentgateway's cost metric:
    // the duplicate was not charged. An alert needs the interval to settle (8 seconds) and the
    // difference to last as long again, so this waits twice the settling time, one interval,
    // and a margin before looking.
    tokio::time::sleep(Duration::from_secs(2 * 8 + 1 + 3)).await;
    let metrics = companion_metrics(&stack);
    assert_eq!(
        value(&metrics, "companion_reconciliation_alert"),
        Some(0.0),
        "{metrics}"
    );
    assert!(
        value(&metrics, "companion_reconciliation_excess_dollars")
            .is_some_and(|excess| excess <= 0.0),
        "{metrics}"
    );

    // The embedding model is listed under the wrong provider: its first request is answered,
    // reported with tokens but no cost, and raises the alert; from then on it is refused.
    let (status, body) = post(&gateway_address, "/v1/embeddings", &dave, embed()).await;
    assert_eq!(status, StatusCode::OK, "dave embeds: {body}");
    sql_until(&stack, "SELECT model FROM unpriced_models", "general-embed").await;
    let metrics = companion_metrics(&stack);
    assert!(
        value(
            &metrics,
            "companion_unpriced_model_reports_total{model=\"general-embed\"}"
        )
        .is_some_and(|count| count >= 1.0),
        "{metrics}"
    );
    let logs = stack.compose_ok(&["logs", "--no-color", "companion"]);
    assert!(
        logs.contains("agentgateway has no price for this model"),
        "the alert is logged: {logs}"
    );
    let (status, body) = post(&gateway_address, "/v1/embeddings", &dave, embed()).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "dave's next embedding: {body}"
    );
    assert_eq!(refusal_type(&body), "model_not_priced", "{body}");
    let listed = api(
        &admin,
        &erin,
        "GET",
        "/unpriced-models",
        None,
        StatusCode::OK,
    )
    .await;
    assert_eq!(listed["items"][0]["model"], "general-embed", "{listed}");
    let refusal_request = listed["items"][0]["request_id"]
        .as_str()
        .expect("the refusal's request")
        .to_owned();

    // A chat whose cost report is lost: agentgateway's cost metric counts it, the ledger never
    // sees it, and once it should have arrived the reconciliation raises its alert.
    let (status, body) = post(
        &gateway_address,
        "/v1/chat/completions",
        &dave,
        chat("general-chat"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "dave's chat whose report is lost: {body}"
    );
    let metrics = metrics_until(&stack, "the reconciliation alert", |metrics| {
        value(metrics, "companion_reconciliation_alert") == Some(1.0)
    })
    .await;
    let shortfall =
        value(&metrics, "companion_reconciliation_shortfall_dollars").expect("a shortfall");
    assert!(
        (shortfall - 0.000_005_85).abs() < 1e-9,
        "the shortfall is the lost chat's cost: {shortfall}\n{metrics}"
    );
    let logs = stack.compose_ok(&["logs", "--no-color", "companion"]);
    assert!(
        logs.contains("the ledger and agentgateway's cost metric disagree"),
        "the reconciliation alert is logged: {logs}"
    );

    // Prices change while everything runs: the built-in model's price doubles and the embedding
    // model gets its price under the right provider. The file is written in place, which
    // agentgateway notices and reloads; nothing is restarted. Each round sends one chat, so the
    // first chat charged at the new price shows the reload has happened.
    write_in_place(
        &stack,
        &gateway,
        &gateway_config(&catalog(("2000", "4000"), true)),
    );
    let mut sent = 1;
    let mut repriced = false;
    for _ in 0..60 {
        let (status, body) = post(
            &gateway_address,
            "/v1/chat/completions",
            &dave,
            chat(BUILT_IN_MODEL),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "dave chats while prices change: {body}"
        );
        sent += 1;
        sql_until(
            &stack,
            &format!("SELECT count(*) FROM charges WHERE cost_nanos IN ({FIRST_CHAT_NANOS}, {SECOND_CHAT_NANOS})"),
            &sent.to_string(),
        )
        .await;
        let newest = stack.sql(
            "SELECT c.cost_nanos FROM charges c JOIN audit_log a \
               ON a.request_id = c.request_id AND a.point = 'gateway' \
             ORDER BY a.id DESC LIMIT 1",
        );
        if newest.trim() == SECOND_CHAT_NANOS.to_string() {
            repriced = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(repriced, "the new price never applied without a restart");

    // The embedding model now has a price, so an admin lifts its refusal; it is served and
    // charged at once, without a restart.
    let lifted = api(
        &admin,
        &erin,
        "POST",
        &format!(
            "/unpriced-models/{}/lift?request_id={refusal_request}",
            encoded("general-embed")
        ),
        None,
        StatusCode::OK,
    )
    .await;
    assert_eq!(lifted["model"], "general-embed", "{lifted}");
    let mut served = false;
    for _ in 0..20 {
        let (status, _) = post(&gateway_address, "/v1/embeddings", &dave, embed()).await;
        if status == StatusCode::OK {
            served = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(served, "the lifted model is served again within seconds");
    sql_until(
        &stack,
        "SELECT count(*) FROM charges c JOIN audit_log a \
           ON a.request_id = c.request_id AND a.point = 'gateway' \
         WHERE a.model = 'general-embed' AND c.cost_nanos > 0",
        "1",
    )
    .await;
    assert_eq!(
        stack.sql("SELECT count(*) FROM unpriced_models").trim(),
        "0",
        "the priced embedding's report refused nothing"
    );

    // A model added to a group through the admin interface routes at once, without a restart.
    let (status, body) = post(
        &gateway_address,
        "/v1/chat/completions",
        &dave,
        chat(ADDED_MODEL),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "a model in no group: {body}");
    assert_eq!(refusal_type(&body), "model_not_found", "{body}");
    let groups = api(&admin, &erin, "GET", "/model-groups", None, StatusCode::OK).await;
    let general = groups["items"]
        .as_array()
        .expect("groups")
        .iter()
        .find(|group| group["name"] == "general")
        .expect("the general group")
        .clone();
    let mut models: Vec<Value> = general["models"].as_array().expect("models").clone();
    models.push(json!(ADDED_MODEL));
    let written = api(
        &admin,
        &erin,
        "PUT",
        "/model-groups/general",
        Some(json!({"models": models, "version": general["version"]})),
        StatusCode::OK,
    )
    .await;
    assert_eq!(written["changed"], true, "{written}");
    let mut routed = false;
    for _ in 0..20 {
        let (status, _) = post(
            &gateway_address,
            "/v1/chat/completions",
            &dave,
            chat(ADDED_MODEL),
        )
        .await;
        if status == StatusCode::OK {
            routed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(routed, "the added model is routed within seconds");

    // Nothing was restarted for any of these changes: agentgateway and the companion service
    // run in the containers, and the processes, they started with.
    assert_eq!(started_at(&stack), before_changes, "nothing was restarted");

    // Every charge links to its request and its audit records (a gateway allow and a server
    // allow), and nothing was charged twice.
    let unlinked = stack.sql(
        "SELECT count(*) FROM charges c WHERE \
           NOT EXISTS (SELECT 1 FROM audit_log g WHERE g.request_id = c.request_id \
                       AND g.point = 'gateway' AND g.allowed) \
           OR NOT EXISTS (SELECT 1 FROM audit_log s WHERE s.request_id = c.request_id \
                          AND s.point = 'server' AND s.allowed)",
    );
    assert_eq!(unlinked.trim(), "0", "every charge links to its checks");
    let distinct = stack.sql("SELECT count(*) = count(DISTINCT request_id) FROM charges");
    assert_eq!(distinct.trim(), "t", "nothing was charged twice");

    stack.compose_ok(&["down", "--volumes", "--remove-orphans"]);
    for kind in ["ps", "network", "volume"] {
        assert_eq!(stack.leftovers(kind), "", "no {kind} left");
    }
}
