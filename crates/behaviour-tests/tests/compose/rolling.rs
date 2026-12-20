//! Restarting and upgrading the companion service one instance at a time, under steady traffic,
//! refuses no request (crates/companion/README.md, "Restarting and upgrading").
//!
//! Both tests send model requests and model list requests with an API key from several clients
//! at once for the whole run, and check afterwards that every one was answered, that each was
//! checked exactly once (one gateway audit record each, so the check relay never had an instance
//! answer a check twice), that every chat was charged once, and that the cost agentgateway
//! counted equals the cost charged, as the reconciliation compares them, so the relay's own
//! requests reached neither side. The upgrade test also builds a newer companion image with two
//! more migrations (a column added in a transaction, and an index on the audit log built
//! concurrently while checks write to it), rolls the instances to it, and starts an instance of
//! the older version against the newer schema in between.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use reqwest::StatusCode;
use serde_json::json;

use crate::{
    API_KEY_TEAM, COMPANIONS, Credential, EXAMPLE_API_KEY, Stack, client, made_up_api_key,
    provider, repository, shown, write_config,
};

/// Clients sending requests at the same time.
const CLIENTS: usize = 4;

/// How long to wait after an instance is healthy before the next is stopped: agentgateway's
/// check relay sends checks to an instance again once the 2 seconds it leaves out an instance
/// whose connection failed have passed (see "Restarting and upgrading").
const BACK_IN_ROTATION: Duration = Duration::from_secs(10);

/// Audit log rows added before the upgrade. The test's index calls a function that pauses for a
/// millisecond on every row, so building it takes several seconds and overlaps the checks'
/// writes, without loading the database the way a large table would: an index built without
/// `CONCURRENTLY` blocks those writes for all that time, and requests are refused.
const FILLER_ROWS: u32 = 3_000;

/// Steady traffic through the gateway until stopped.
struct Traffic {
    running: Arc<AtomicBool>,
    clients: Vec<tokio::task::JoinHandle<Outcome>>,
}

/// What one client saw.
#[derive(Default)]
struct Outcome {
    chats: u64,
    lists: u64,
    refused: Vec<String>,
}

impl Traffic {
    fn start(gateway: &str, key: &str) -> Self {
        let running = Arc::new(AtomicBool::new(true));
        let clients = (0..CLIENTS)
            .map(|client_index| {
                let running = running.clone();
                let gateway = gateway.to_owned();
                let key = key.to_owned();
                tokio::spawn(async move {
                    let client = client();
                    let mut outcome = Outcome::default();
                    let mut turn = client_index;
                    while running.load(Ordering::Relaxed) {
                        let chat = turn % 2 == 0;
                        turn += 1;
                        let request = if chat {
                            client
                                .post(format!("http://{gateway}/v1/chat/completions"))
                                .json(&json!({
                                    "model": "general-chat",
                                    "messages": [{"role": "user", "content": "Hello"}],
                                }))
                        } else {
                            client.get(format!("http://{gateway}/v1/models"))
                        };
                        let response = Credential::Key(&key).add_to(request).send().await;
                        match response {
                            Ok(response) if response.status() == StatusCode::OK => {
                                // Answered only once the whole body arrived, as a client
                                // reads it.
                                match response.bytes().await {
                                    Ok(_) if chat => outcome.chats += 1,
                                    Ok(_) => outcome.lists += 1,
                                    Err(error) => outcome
                                        .refused
                                        .push(format!("{} body lost: {error}", now())),
                                }
                            }
                            Ok(response) => {
                                let status = response.status();
                                let body = response.text().await.unwrap_or_default();
                                outcome.refused.push(format!("{} {status}: {body}", now()));
                            }
                            Err(error) => outcome.refused.push(format!("{} {error}", now())),
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    outcome
                })
            })
            .collect();
        Self { running, clients }
    }

    async fn stop(self) -> Outcome {
        self.running.store(false, Ordering::Relaxed);
        let mut total = Outcome::default();
        for client in self.clients {
            let outcome = client.await.expect("client");
            total.chats += outcome.chats;
            total.lists += outcome.lists;
            total.refused.extend(outcome.refused);
        }
        total
    }
}

/// The time of day, in UTC, as the services' logs write it, to match a refusal with them.
fn now() -> String {
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970");
    let seconds = since_epoch.as_secs() % 86_400;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        since_epoch.subsec_millis()
    )
}

/// Says what the test is doing, with the time, in its output.
fn step(what: &str) {
    eprintln!("{} {what}", now());
}

/// Starts the stack with a made-up API key in the team `support`, which has no budget, and
/// returns the gateway's address and the key.
fn start(stack: &mut Stack) -> (String, String) {
    let example = provider::gateway_config();
    let (key, digest) = made_up_api_key();
    assert!(example.contains(EXAMPLE_API_KEY), "the placeholder API key");
    let configured = example.replacen(
        EXAMPLE_API_KEY,
        &format!(
            "keyHash: sha256:{digest}\n        metadata:\n          name: rolling\n          \
             team: {API_KEY_TEAM}"
        ),
        1,
    );
    stack.gateway_config = Some(write_config(&stack.project, "gateway", &configured));
    stack.build_and_pull();
    stack.compose_ok(&["up", "--wait", "--wait-timeout", "600"]);
    (stack.published("agentgateway", "3000"), key)
}

/// Waits until `instance` is healthy, and then until the check relay uses it again.
async fn wait_until_serving(stack: &Stack, instance: &str) {
    stack.compose_ok(&[
        "up",
        "--wait",
        "--wait-timeout",
        "180",
        "--no-recreate",
        "--no-deps",
        instance,
    ]);
    tokio::time::sleep(BACK_IN_ROTATION).await;
}

/// The value of `metric` (with its labels) in `metrics`, or 0 when it is absent.
fn sample(metrics: &str, metric: &str) -> f64 {
    metrics
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{metric} ")))
        .map_or(0.0, |value| value.parse().expect("a number"))
}

/// The cost agentgateway counted, in dollars, over all its series.
fn gateway_cost(stack: &Stack) -> f64 {
    let metrics = stack.compose_ok(&[
        "exec",
        "-T",
        "agentgateway",
        "/probe/busybox",
        "wget",
        "-q",
        "-O",
        "-",
        "http://127.0.0.1:15020/metrics",
    ]);
    metrics
        .lines()
        .filter(|line| line.starts_with("agentgateway_gen_ai_client_cost_usd_total"))
        .filter_map(|line| line.rsplit_once(' '))
        .map(|(_, value)| value.parse::<f64>().expect("a number"))
        .sum()
}

/// Checks what the traffic and the database show after a roll (see the top of this file).
async fn assert_nothing_refused_and_everything_counted_once(stack: &Stack, outcome: &Outcome) {
    assert!(
        outcome.refused.is_empty(),
        "{} requests were refused, of {} answered: {:?}",
        outcome.refused.len(),
        outcome.chats + outcome.lists,
        &outcome.refused[..outcome.refused.len().min(10)]
    );
    assert!(
        outcome.chats > 50 && outcome.lists > 50,
        "too little traffic to show anything: {} chats, {} model lists",
        outcome.chats,
        outcome.lists
    );
    // One gateway check, so one gateway audit record, for each request.
    let requests = outcome.chats + outcome.lists;
    let checked = stack.sql("SELECT count(*) FROM audit_log WHERE point = 'gateway'");
    assert_eq!(
        checked.trim(),
        requests.to_string(),
        "gateway audit records"
    );
    // Every chat charged once, as its cost report arrives.
    crate::prices::sql_until(
        stack,
        "SELECT count(*) FROM charges",
        &outcome.chats.to_string(),
    )
    .await;
    // The relay's requests reached no cost report: the companion service received none without
    // a request id (every request here was allowed, so it had one).
    let metrics = stack.companion_metrics();
    assert_eq!(
        sample(
            &metrics,
            "companion_cost_report_records_total{outcome=\"without_id\"}"
        ),
        0.0,
        "{metrics}"
    );
    // And agentgateway's cost metric, which the reconciliation compares with the ledger, counted
    // exactly what was charged.
    let charged: f64 = stack
        .sql("SELECT coalesce(sum(cost_nanos), 0) FROM charges")
        .trim()
        .parse::<f64>()
        .expect("a number")
        / 1e9;
    let counted = gateway_cost(stack);
    assert!(
        (charged - counted).abs() < 1e-9,
        "charged {charged} dollars, agentgateway counted {counted}"
    );
    // Both instances answered checks after the roll.
    for instance in COMPANIONS {
        let metrics = stack.companion_metrics_of(instance);
        let answered: f64 = metrics
            .lines()
            .filter(|line| line.starts_with("companion_checks_total{"))
            .filter_map(|line| line.rsplit_once(' '))
            .map(|(_, value)| value.parse::<f64>().expect("a number"))
            .sum();
        assert!(answered > 0.0, "{instance} answered no check");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds and starts the whole Compose stack; run with the compose CI job"]
async fn a_rolling_restart_refuses_no_request() {
    crate::assert_compose_runs_the_pinned_agentgateway_image();
    let mut stack = Stack::new("restart");
    let (gateway, key) = start(&mut stack);
    let traffic = Traffic::start(&gateway, &key);
    tokio::time::sleep(Duration::from_secs(5)).await;
    for instance in COMPANIONS {
        step(&format!("restarting {instance}"));
        stack.compose_ok(&["restart", instance]);
        wait_until_serving(&stack, instance).await;
        step(&format!("{instance} serves again"));
    }
    let outcome = traffic.stop().await;
    assert_nothing_refused_and_everything_counted_once(&stack, &outcome).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds and starts the whole Compose stack; run with the compose CI job"]
async fn a_rolling_upgrade_with_migrations_refuses_no_request() {
    crate::assert_compose_runs_the_pinned_agentgateway_image();
    let mut stack = Stack::new("upgrade");
    let (gateway, key) = start(&mut stack);
    let image = build_newer_image(&stack);
    stack.sql(&format!(
        "INSERT INTO audit_log (recorded_at, point, allowed, status, reason)
         SELECT now(), 'server', false, 403, 'filler for the upgrade test'
         FROM generate_series(1, {FILLER_ROWS})"
    ));
    let before = latest_migration(&stack);

    let traffic = Traffic::start(&gateway, &key);
    tokio::time::sleep(Duration::from_secs(5)).await;

    // The first instance moves to the newer version, which applies its migrations while the
    // second, older instance keeps answering.
    step("moving companion-1 to the newer version");
    roll_to(&mut stack, &image, &COMPANIONS[..1]);
    wait_until_serving(&stack, COMPANIONS[0]).await;
    step("companion-1 serves the newer version");
    assert_eq!(
        latest_migration(&stack),
        before + 2,
        "both new migrations applied"
    );
    let index_valid = stack.sql(
        "SELECT indisvalid FROM pg_index WHERE indexrelid = 'audit_log_upgrade_test'::regclass",
    );
    assert_eq!(
        index_valid.trim(),
        "t",
        "the concurrently built index is valid"
    );

    // An instance of the older version starts against the newer schema, whose new migrations
    // both say it still works with it.
    step("restarting companion-2, still the older version");
    stack.compose_ok(&["restart", COMPANIONS[1]]);
    wait_until_serving(&stack, COMPANIONS[1]).await;
    step("companion-2 serves again");
    let logs = stack.companion_logs();
    assert!(
        logs.contains(&format!(
            "newer_compatible=[{}, {}]",
            before + 1,
            before + 2
        )),
        "the older instance reports the newer migrations it works with:\n{logs}"
    );

    // Then the second instance moves to the newer version too.
    step("moving companion-2 to the newer version");
    roll_to(&mut stack, &image, &COMPANIONS);
    wait_until_serving(&stack, COMPANIONS[1]).await;
    step("companion-2 serves the newer version");

    let outcome = traffic.stop().await;
    assert_nothing_refused_and_everything_counted_once(&stack, &outcome).await;
    let _ = std::process::Command::new("docker")
        .args(["image", "rm", "--force", &image])
        .output();
}

/// The highest migration recorded in the database.
fn latest_migration(stack: &Stack) -> i32 {
    stack
        .sql("SELECT max(version) FROM schema_migrations")
        .trim()
        .parse()
        .expect("a version")
}

/// Points `instances` at `image` with a Compose file read after `compose.yaml`, and recreates
/// the last of them with it: Compose stops the old container (waiting for its checks in
/// progress) and starts the new one.
fn roll_to(stack: &mut Stack, image: &str, instances: &[&str]) {
    let services: String = instances
        .iter()
        .map(|instance| {
            format!(
                "  {instance}:\n    image: {image}\n    pull_policy: never\n    build: !reset null\n"
            )
        })
        .collect();
    stack.override_file = Some(write_config(
        &stack.project,
        &format!("upgrade-{}", instances.len()),
        &format!("services:\n{services}"),
    ));
    let last = instances.last().expect("an instance");
    stack.compose_ok(&["up", "--detach", "--no-deps", last]);
}

/// Builds a companion image from a copy of this checkout with two more migrations, and returns
/// its tag: one adds a column (and the slow function, see [`FILLER_ROWS`]) in a transaction, the
/// other builds an index on the audit log concurrently, alone. Both say the current version still
/// works with them.
fn build_newer_image(stack: &Stack) -> String {
    let source = repository();
    let copy = source
        .join("target/behaviour-tests")
        .join(format!("{}-newer", stack.project));
    let _ = std::fs::remove_dir_all(&copy);
    copy_tree(&source.join("crates"), &copy.join("crates"));
    for file in ["Cargo.toml", "Cargo.lock"] {
        std::fs::copy(source.join(file), copy.join(file)).expect("copy the workspace files");
    }
    let latest = companion::migrations::MIGRATIONS
        .last()
        .expect("migrations")
        .version;
    let (column, index) = (latest + 1, latest + 2);
    let directory = copy.join("crates/companion/src/migrations");
    write_file_at(
        &directory.join(format!("{column:04}_upgrade_test_column.sql")),
        "ALTER TABLE audit_log ADD COLUMN upgrade_test_note text;\n\
         CREATE FUNCTION upgrade_test_slow(id bigint) RETURNS bigint IMMUTABLE LANGUAGE plpgsql \
         AS $$ BEGIN PERFORM pg_sleep(0.001); RETURN id; END $$;\n",
    );
    write_file_at(
        &directory.join(format!("{index:04}_upgrade_test_index.sql")),
        "CREATE INDEX CONCURRENTLY IF NOT EXISTS audit_log_upgrade_test \
         ON audit_log (upgrade_test_slow(id));\n",
    );
    let list = copy.join("crates/companion/src/migrations.rs");
    let text = std::fs::read_to_string(&list).expect("migrations.rs");
    let start = text
        .find("pub const MIGRATIONS: &[Migration] = &[")
        .expect("the migration list");
    let end = start + text[start..].find("\n];\n").expect("the end of the list");
    let added = format!(
        "\n    Migration {{\n        version: {column},\n        name: \"upgrade_test_column\",\n        \
         sql: include_str!(\"migrations/{column:04}_upgrade_test_column.sql\"),\n        \
         oldest_compatible: {latest},\n        runs: Runs::InTransaction,\n    }},\n    \
         Migration {{\n        version: {index},\n        name: \"upgrade_test_index\",\n        \
         sql: include_str!(\"migrations/{index:04}_upgrade_test_index.sql\"),\n        \
         oldest_compatible: {latest},\n        runs: Runs::Alone,\n    }},"
    );
    let text = format!("{}{added}{}", &text[..end], &text[end..]);
    write_file_at(&list, &text);

    let tag = format!("agw-plus-companion:{}-newer", stack.project);
    let output = std::process::Command::new("docker")
        .args([
            "build",
            "--file",
            "crates/companion/Dockerfile",
            "--tag",
            &tag,
            ".",
        ])
        .current_dir(&copy)
        .output()
        .expect("docker build runs");
    assert!(
        output.status.success(),
        "building the newer image: {}",
        shown(&output)
    );
    let _ = std::fs::remove_dir_all(&copy);
    tag
}

/// Copies the directory `from` to `to`, leaving out build output.
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create a directory");
    for entry in std::fs::read_dir(from).expect("read a directory") {
        let entry = entry.expect("a directory entry");
        let path = entry.path();
        let target: PathBuf = to.join(entry.file_name());
        let kind = entry.file_type().expect("a file type");
        if kind.is_dir() {
            if entry.file_name() != "target" {
                copy_tree(&path, &target);
            }
        } else if kind.is_file() {
            std::fs::copy(&path, &target).expect("copy a file");
        }
    }
}

fn write_file_at(path: &Path, text: &str) {
    std::fs::write(path, text).expect("write a file");
}
