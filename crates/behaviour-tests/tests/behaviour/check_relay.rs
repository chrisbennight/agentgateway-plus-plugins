//! The check relay in `examples/agentgateway/config.yaml` keeps every check answered while one
//! companion instance stops and starts again.
//!
//! agentgateway's `extAuthz` sends a check to one address and never tries another, and refuses the
//! request when that check fails. The example therefore sends every check to a loopback-only
//! gateway of its own, whose single route sends it on to a `service` made of the companion
//! instances, tries another instance when a connection fails, and stops using an instance whose
//! connection failed for a moment. `services` and `workloads` are documented by agentgateway as
//! an advanced feature, so this test pins what the deployment relies on: with steady traffic, an
//! instance that stops (as a container does on a stop signal) and starts again refuses no
//! request, and every request is checked exactly once.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use behaviour_tests::HOST_FROM_GATEWAY;
use behaviour_tests::ext_authz::ExtAuthzServer;
use behaviour_tests::gateway::{Gateway, LISTENER_PORT};
use behaviour_tests::wait::poll_until;
use serde_json::{Map, Value, json};
use yaml_rust2::{Yaml, YamlLoader};

const EXAMPLE_CONFIG: &str = include_str!("../../../../examples/agentgateway/config.yaml");

/// Requests sent at the same time, as steady traffic.
const CLIENTS: usize = 4;

/// How long each phase of the test lasts: longer than the example's 2 second eviction, so every
/// phase also covers an instance coming back into use.
const PHASE: Duration = Duration::from_secs(3);

/// The longest a restarted instance may take to be used again: the example's 2 second eviction,
/// with room for a loaded machine.
const BACK_IN_USE: Duration = Duration::from_secs(15);

/// A YAML value as JSON, which is how the harness writes configurations.
fn to_json(yaml: &Yaml) -> Value {
    match yaml {
        Yaml::Hash(hash) => Value::Object(
            hash.iter()
                .map(|(key, value)| {
                    let key = match key {
                        Yaml::String(key) => key.clone(),
                        Yaml::Integer(key) => key.to_string(),
                        other => panic!("unexpected key {other:?}"),
                    };
                    (key, to_json(value))
                })
                .collect::<Map<_, _>>(),
        ),
        Yaml::Array(items) => Value::Array(items.iter().map(to_json).collect()),
        Yaml::String(text) => json!(text),
        Yaml::Integer(number) => json!(number),
        Yaml::Boolean(value) => json!(value),
        Yaml::Null => Value::Null,
        other => panic!("unexpected YAML value {other:?}"),
    }
}

/// The example configuration, as JSON.
fn example() -> Value {
    let documents = YamlLoader::load_from_str(EXAMPLE_CONFIG).expect("the example is YAML");
    to_json(&documents[0])
}

/// The example's companion instance named `name`, reached at the test process's `port`.
fn instance(example: &Value, name: &str, port: u16) -> Value {
    let mut instance = example["workloads"]
        .as_array()
        .expect("the example lists the instances")
        .iter()
        .find(|workload| workload["name"] == name)
        .unwrap_or_else(|| panic!("the example has no instance {name}"))
        .clone();
    instance["hostname"] = json!(HOST_FROM_GATEWAY);
    let services = instance["services"]
        .as_object_mut()
        .expect("the instance names its service");
    for ports in services.values_mut() {
        *ports = json!({"9000": port});
    }
    instance
}

/// The example's check relay (its gateway, route, and companion service) and the example's
/// instances at `ports`, in front of a gateway whose check goes through the relay with the
/// example's gateway check timeout, and whose only route answers by itself.
fn config(ports: [u16; 2]) -> Value {
    let example = example();
    let relay = example["routes"]
        .as_array()
        .expect("the example has routes")
        .iter()
        .find(|route| route["name"] == "check-relay")
        .expect("the example has the check relay route")
        .clone();
    let check = &example["gateways"]["default"]["extAuthz"]["conditional"][1];
    assert_eq!(
        check["host"], "127.0.0.1:9001",
        "the gateway check uses the relay"
    );
    json!({
        "workloads": [
            instance(&example, "companion-1", ports[0]),
            instance(&example, "companion-2", ports[1]),
        ],
        "services": example["services"],
        "gateways": {
            "checks": example["gateways"]["checks"],
            "default": {
                "port": LISTENER_PORT,
                "extAuthz": {
                    "host": check["host"],
                    "policies": check["policies"],
                    "protocol": {"grpc": {}},
                },
            },
        },
        "routes": [
            relay,
            {
                "name": "answer",
                "matches": [{"path": {"pathPrefix": "/"}}],
                "policies": {"directResponse": {"body": "ok", "status": 200}},
            },
        ],
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn an_instance_restarting_under_steady_traffic_refuses_no_request() {
    let mut instances = [
        Some(ExtAuthzServer::start().await.expect("instance 1")),
        Some(ExtAuthzServer::start().await.expect("instance 2")),
    ];
    let ports = [
        instances[0].as_ref().expect("running").port(),
        instances[1].as_ref().expect("running").port(),
    ];
    let gateway = Arc::new(Gateway::start(config(ports)).await.expect("gateway starts"));

    // Steady traffic: each client sends one request after another until told to stop.
    let running = Arc::new(AtomicBool::new(true));
    let clients: Vec<_> = (0..CLIENTS)
        .map(|_| {
            let gateway = gateway.clone();
            let running = running.clone();
            tokio::spawn(async move {
                let mut answered = 0_u64;
                let mut refused = Vec::new();
                while running.load(Ordering::Relaxed) {
                    let response = gateway.client().get(gateway.url("/")).send().await;
                    match response {
                        Ok(response) if response.status().is_success() => answered += 1,
                        Ok(response) => refused.push(response.status().to_string()),
                        Err(error) => refused.push(error.to_string()),
                    }
                }
                (answered, refused)
            })
        })
        .collect();

    // Each instance in turn stops, stays down, and starts again on its port; the counts of the
    // instances that stop are kept.
    let mut checked = 0;
    tokio::time::sleep(PHASE).await;
    for index in 0..2 {
        let stopping = instances[index].take().expect("running");
        let before = stopping.stop().await;
        assert!(
            before > 0,
            "instance {} answered no check before it stopped",
            index + 1
        );
        checked += before;
        tokio::time::sleep(PHASE).await;
        let started = ExtAuthzServer::start_on_port(ports[index])
            .await
            .expect("the instance starts again on its port");
        // Back in use once the 2 second eviction has passed; the next instance is stopped only
        // then, as the rolling restart procedure says.
        let back = poll_until(BACK_IN_USE, Duration::from_millis(100), || {
            let count = started.check_count();
            async move { (count > 0).then_some(()) }
        })
        .await;
        assert!(back.is_some(), "instance {} was not used again", index + 1);
        instances[index] = Some(started);
        tokio::time::sleep(PHASE).await;
    }
    running.store(false, Ordering::Relaxed);

    let mut answered = 0;
    let mut refused = Vec::new();
    for client in clients {
        let (count, failures) = client.await.expect("client");
        answered += count;
        refused.extend(failures);
    }
    assert!(
        refused.is_empty(),
        "{} of {} requests were refused: {:?}\n{}",
        refused.len(),
        answered as usize + refused.len(),
        &refused[..refused.len().min(10)],
        gateway.logs()
    );
    assert!(
        answered > 100,
        "too little traffic to show anything: {answered}"
    );
    for (index, instance) in instances.iter().enumerate() {
        let count = instance.as_ref().expect("running").check_count();
        assert!(
            count > 0,
            "instance {} answered no check after it started again",
            index + 1
        );
        checked += count;
    }
    // Each request was checked once: a check is tried again only when its connection failed,
    // never after an instance answered it.
    assert_eq!(
        checked as u64, answered,
        "checks answered against requests answered"
    );
}
