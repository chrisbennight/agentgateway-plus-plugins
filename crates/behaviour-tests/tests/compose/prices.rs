//! Our price list through the running stack: a price list entry replaces agentgateway's built-in
//! price and is what gets charged; a model with no price raises an alert and is refused after
//! its first cost report, until a price is added and the companion service restarted; a configured list
//! refuses a model the list does not name from its first request; every charge links to its
//! request, its audit records, and a price version; and cost reports that are lost or delivered
//! twice raise the reconciliation alert without anything being charged twice.

use std::time::Duration;

use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::provider::IdentityProvider;
use crate::{Stack, post, repository, write_config, write_file};

/// A model agentgateway 1.8.1 has a built-in price for, under the provider `openai`.
const BUILT_IN_MODEL: &str = "gpt-4o-mini";

/// What one chat with the built-in model costs at this test's price ($1,000 and $2,000 per million
/// input and output tokens; the mock model server reports 11 and 7), in nano-dollars. At the
/// built-in price it would cost 5,850.
const BUILT_IN_MODEL_CHAT_NANOS: i64 = 25_000_000;

/// The price lists of the two phases: the first lists the embedding model under the wrong
/// provider. The second corrects its provider. Both omit the premium model. The general
/// group's primary server is an `openAI` provider in this test, so its models are priced under
/// `openai`.
const FIRST_PRICES: &str = r#"# The price list of the first phase.
[tokens.openai.gpt-4o-mini]
input = "1000"
output = "2000"

[tokens.openai.general-chat]
input = "0.15"
output = "0.60"
"#;

const EMBEDDING_PRICE: &str = r#"
[tokens.openai.general-embed]
input = "0.02"
output = "0"
"#;

/// The agentgateway prices that match each price list, each with the tiers that replace
/// agentgateway's built-in ones.
fn catalog(with_embedding: bool) -> String {
    let mut lines = vec![
        "  modelCatalog:",
        "  - inline:",
        "      providers:",
        "        openai:",
        "          models:",
        "            gpt-4o-mini:",
        "              rates: {input: \"1000\", output: \"2000\"}",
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
    if with_embedding {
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
fn gateway_config(with_embedding: bool) -> String {
    let example = std::fs::read_to_string(repository().join("examples/agentgateway/config.yaml"))
        .expect("the example configuration");
    let start = example
        .find("  modelCatalog:\n")
        .expect("the example's prices");
    let end = example.find("frontendPolicies:").expect("the next section");
    let primary = "        - name: general-primary\n          provider:\n            custom:\n              formats: [{type: completions}, {type: embeddings}]\n";
    assert!(example.contains(primary), "the general primary server");
    format!(
        "{}{}{}",
        &example[..start],
        catalog(with_embedding),
        &example[end..]
    )
    .replacen(
        primary,
        "        - name: general-primary\n          provider:\n            openAI: {}\n",
        1,
    )
}

/// The example companion settings with the built-in model in the general group, a quick
/// reconciliation with a tolerance below the cost of one chat.
fn companion_settings() -> String {
    let example = std::fs::read_to_string(repository().join("examples/companion/companion.toml"))
        .expect("the example settings");
    let edits = [
        // This fixture moves general-chat to the openai catalog.
        ("provider = \"custom\"", "provider = \"openai\"".to_owned()),
        (
            "general = [\"general-chat\", \"general-embed\"]",
            "general = [\"general-chat\", \"general-embed\", \"gpt-4o-mini\"]".to_owned(),
        ),
        (
            "interval_seconds = 15\nsettle_seconds = 60\nhorizon_seconds = 86400\ntolerance = \"0.01\"",
            "interval_seconds = 1\nsettle_seconds = 8\nhorizon_seconds = 86400\ntolerance = \"0.000001\""
                .to_owned(),
        ),
    ];
    let mut settings = example;
    for (from, to) in edits {
        assert!(
            settings.contains(from),
            "the example settings have {from:?}"
        );
        settings = settings.replacen(from, &to, 1);
    }
    settings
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
async fn prices_come_from_our_list_and_unpriced_or_lost_costs_raise_alerts() {
    crate::assert_compose_runs_the_pinned_agentgateway_image();
    let mut stack = Stack::new("prices");
    let first_prices = format!(
        "{FIRST_PRICES}{}",
        EMBEDDING_PRICE.replace("openai", "custom")
    );
    let second_prices = format!("{FIRST_PRICES}{EMBEDDING_PRICE}");
    let first_version = price_list::version_of(first_prices.as_bytes());
    let second_version = price_list::version_of(second_prices.as_bytes());
    let prices = write_file(&stack.project, "prices.toml", &first_prices);
    stack.prices = Some(prices.clone());
    let gateway = write_config(&stack.project, "gateway", &gateway_config(false));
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
    let mut gateway_address = stack.published("agentgateway", "3000");
    let provider = IdentityProvider::discover(&stack).await;
    let dave = provider.user_token("dave").await;
    let alice = provider.user_token("alice").await;

    // Our price replaces the built-in one, and is exactly what is charged, once, although the
    // collector delivers the report twice; the charge records the price list's version.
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
        "SELECT count(*), sum(cost_nanos), min(price_version) FROM charges",
        &format!("1|{BUILT_IN_MODEL_CHAT_NANOS}|{first_version}"),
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

    // The embedding model is listed under the wrong provider: its first request is answered, reported with
    // tokens but no cost, and raises the alert; from then on it is refused.
    let (status, body) = post(&gateway_address, "/v1/embeddings", &dave, embed()).await;
    assert_eq!(status, StatusCode::OK, "dave embeds: {body}");
    sql_until(
        &stack,
        "SELECT model, price_version FROM unpriced_models",
        &format!("general-embed|{first_version}"),
    )
    .await;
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
    // Priced models are still served.
    let (status, body) = post(
        &gateway_address,
        "/v1/chat/completions",
        &dave,
        chat(BUILT_IN_MODEL),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "dave chats again: {body}");
    sql_until(&stack, "SELECT count(*) FROM charges", "2").await;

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
    assert_eq!(
        value(&metrics, "companion_reconciliation_alerts_total"),
        Some(1.0),
        "{metrics}"
    );
    let logs = stack.compose_ok(&["logs", "--no-color", "companion"]);
    assert!(
        logs.contains("the ledger and agentgateway's cost metric disagree"),
        "the reconciliation alert is logged: {logs}"
    );
    // Nothing was charged twice: one charge for each of the two chats whose reports arrived.
    assert_eq!(
        stack
            .sql("SELECT count(*), count(DISTINCT request_id) FROM charges")
            .trim(),
        "2|2"
    );

    // An administrator adds the embedding model's price to the price list and to agentgateway's
    // configuration, runs the configuration check again, which writes the
    // approved copy agentgateway loads, and restarts agentgateway and then the companion service.
    // The files are rewritten in place, so the containers see the new contents. agentgateway is
    // restarted rather than left to reload the new copy by itself, which it is not certain to
    // notice, and a request it then still answered without a price would be refused again.
    write_file(&stack.project, "prices.toml", &second_prices);
    write_config(&stack.project, "gateway", &gateway_config(true));
    stack.compose_ok(&["run", "--rm", "gateway-config-check"]);
    for service in ["agentgateway", "companion"] {
        stack.compose_ok(&["restart", service]);
        stack.compose_ok(&[
            "up",
            "--wait",
            "--wait-timeout",
            "120",
            "--no-recreate",
            service,
        ]);
    }
    // A restarted container may be published on another free port.
    gateway_address = stack.published("agentgateway", "3000");
    // The refusal is lifted: the embedding model is served and charged at its new price, under
    // the new version.
    assert_eq!(
        stack.sql("SELECT count(*) FROM unpriced_models").trim(),
        "0"
    );
    let (status, body) = post(&gateway_address, "/v1/embeddings", &dave, embed()).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "dave embeds once it is priced: {body}"
    );
    sql_until(
        &stack,
        &format!(
            "SELECT count(*) FROM charges WHERE price_version = '{second_version}' \
             AND cost_nanos > 0"
        ),
        "1",
    )
    .await;
    // The premium model, which the price list does not name, is refused from its
    // very first request, although the example Cedar rules allow alice to use it.
    let (status, body) = post(
        &gateway_address,
        "/v1/chat/completions",
        &alice,
        chat("frontier-large"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "alice's premium chat: {body}"
    );
    assert_eq!(refusal_type(&body), "model_not_priced", "{body}");
    assert_eq!(
        stack
            .sql(
                "SELECT count(*) FROM audit_log WHERE model = 'frontier-large' AND allowed \
                 AND point = 'server'"
            )
            .trim(),
        "0",
        "no server attempt for the premium model"
    );

    // Every charge links to its request, its audit records (a gateway allow and the last server
    // allow), and the price version that server check recorded; every decision names a version.
    let unlinked = stack.sql(
        "SELECT count(*) FROM charges c WHERE c.price_version IS NULL \
           OR NOT EXISTS (SELECT 1 FROM audit_log g WHERE g.request_id = c.request_id \
                          AND g.point = 'gateway' AND g.allowed) \
           OR c.price_version IS DISTINCT FROM ( \
               SELECT s.price_version FROM audit_log s WHERE s.request_id = c.request_id \
                 AND s.point = 'server' AND s.allowed ORDER BY s.id DESC LIMIT 1)",
    );
    assert_eq!(unlinked.trim(), "0", "every charge links to its checks");
    assert_eq!(
        stack
            .sql("SELECT count(*) FROM audit_log WHERE price_version IS NULL")
            .trim(),
        "0",
        "every decision names a price version"
    );
    assert_eq!(
        stack
            .sql("SELECT count(DISTINCT price_version) FROM audit_log")
            .trim(),
        "2",
        "the decisions name the two versions"
    );

    stack.compose_ok(&["down", "--volumes", "--remove-orphans"]);
    for kind in ["ps", "network", "volume"] {
        assert_eq!(stack.leftovers(kind), "", "no {kind} left");
    }
}
