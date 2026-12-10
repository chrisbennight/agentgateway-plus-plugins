//! The harness's own guarantee: a gateway under test can reach the test process and nothing else.
//!
//! Every upstream a test configures is a fake in the test process. If an agentgateway upgrade
//! started opening connections of its own, for example to fetch a price list or report usage,
//! the firewall described in `behaviour_tests::network` refuses them, so the gateway's feature
//! fails in the test instead of quietly reaching the internet. This test shows the firewall is in
//! place and refuses at once.

use std::time::Duration;

use behaviour_tests::gateway::Gateway;
use behaviour_tests::model_server::ModelServer;
use behaviour_tests::wait::poll_until;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::support::config_with_routes;

/// An internet address (Cloudflare's public DNS service) on a port that answers HTTP. The test
/// never reaches it: the firewall refuses the connection inside the gateway's network.
const INTERNET_ADDRESS: &str = "1.1.1.1:80";

/// How long the gateway's access log may take to show a request after it was answered.
const LOG_TIMEOUT: Duration = Duration::from_secs(10);

/// A route for each path in `targets`, sending it to that `host:port` address.
fn routes_to(targets: &[(&str, &str)]) -> Value {
    let routes: Vec<Value> = targets
        .iter()
        .map(|(path, address)| {
            json!({
                "name": path.trim_start_matches('/'),
                "matches": [{"path": {"exact": path}}],
                "backends": [{"host": address}],
            })
        })
        .collect();
    config_with_routes(Value::Array(routes))
}

/// Waits until the gateway's log shows a request to `address` refused while connecting, and
/// returns whether it did.
async fn logs_refused_connection(gateway: &Gateway, address: &str) -> bool {
    let endpoint = format!("endpoint={address} ");
    poll_until(LOG_TIMEOUT, Duration::from_millis(200), || {
        let endpoint = endpoint.clone();
        async move {
            let logs = gateway.logs_now().await;
            logs.lines()
                .any(|line| line.contains(&endpoint) && line.contains("Connection refused"))
                .then_some(())
        }
    })
    .await
    .is_some()
}

/// A gateway under test reaches a fake in the test process, but a connection to another container
/// or to an internet address is refused at once. The control, a gateway started without the
/// firewall, reaches the same container, so the refusal comes from the firewall and not from the
/// container being unreachable.
#[tokio::test(flavor = "multi_thread")]
async fn gateway_reaches_the_test_process_and_nothing_else() {
    let host_fake = ModelServer::start().await.expect("start the fake server");
    let outside = Gateway::start(config_with_routes(json!([{
        "name": "outside",
        "policies": {"directResponse": {"body": "outside", "status": 200}},
    }])))
    .await
    .expect("start the gateway that stands in for an address outside the test");
    let outside_address = outside
        .address_on_docker_network()
        .await
        .expect("find the stand-in's address on Docker's network");

    let host_address = host_fake.address_from_gateway();
    let targets = [
        ("/test-process", host_address.as_str()),
        ("/other-container", outside_address.as_str()),
        ("/internet", INTERNET_ADDRESS),
    ];
    let (confined, control) = tokio::join!(
        Gateway::start(routes_to(&targets)),
        Gateway::start_without_firewall(routes_to(&targets[1..2])),
    );
    let confined = confined.expect("start the gateway under test");
    let control = control.expect("start the control gateway without the firewall");

    let reached = control
        .client()
        .get(control.url("/other-container"))
        .send()
        .await
        .expect("the control gateway answers");
    assert_eq!(reached.status(), StatusCode::OK);
    assert_eq!(
        reached.text().await.expect("read the control's answer"),
        "outside",
        "without the firewall, a gateway reaches the other container"
    );

    let to_host = confined
        .client()
        .get(confined.url("/test-process"))
        .send()
        .await
        .expect("the gateway answers a request for the test process");
    assert_eq!(
        host_fake.request_count(),
        1,
        "the fake in the test process received the request (the gateway answered {})",
        to_host.status()
    );

    for (path, address) in &targets[1..] {
        let response = confined
            .client()
            .get(confined.url(path))
            .send()
            .await
            .unwrap_or_else(|error| panic!("the gateway answers a request for {path}: {error}"));
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "the gateway could not connect to {address}"
        );
        assert!(
            logs_refused_connection(&confined, address).await,
            "the gateway's connection to {address} was refused, not merely unanswered:\n{}",
            confined.logs_now().await
        );
    }
}
