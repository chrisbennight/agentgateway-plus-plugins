//! agentgateway defaults that the configuration check relies on when a setting is left out.
//!
//! The configuration check accepts a file that leaves out `config.adminAddr`, because agentgateway
//! then listens for its admin interface, which has no sign-in, on the loopback address only. An
//! upgrade that changed this default would open the admin interface without any configuration
//! change, so this test fails if it does. (The other default the check relies on, a left-out
//! `failureMode` refusing requests, is tested in `ext_authz_failure`.)

use behaviour_tests::gateway::Gateway;
use serde_json::json;

use crate::support::{config_with_routes, config_with_routes_and_admin};

/// A route that answers every request, so the gateway has something to serve.
fn routes() -> serde_json::Value {
    json!([{
        "name": "fixed-answer",
        "policies": {"directResponse": {"body": "ok", "status": 200}},
    }])
}

/// With `config.adminAddr` left out, the admin interface cannot be reached from outside the
/// container: the harness publishes the admin port, but nothing answers on it. The control, with
/// the admin interface on every interface, answers through the same published port, so the test
/// can tell the two apart.
#[tokio::test(flavor = "multi_thread")]
async fn admin_interface_left_unset_listens_on_loopback_only() {
    let (default, open) = tokio::join!(
        Gateway::start(config_with_routes(routes())),
        Gateway::start(config_with_routes_and_admin(routes())),
    );
    let default = default.expect("start gateway with the default admin address");
    let open = open.expect("start gateway with the admin interface on every interface");

    let control = open
        .client()
        .get(open.admin_url("/config_dump"))
        .send()
        .await
        .expect("the admin interface on every interface is reachable");
    assert!(
        control.status().is_success(),
        "control: the open admin interface answered {}",
        control.status()
    );

    let answer = default
        .client()
        .get(default.admin_url("/config_dump"))
        .send()
        .await;
    if let Ok(response) = answer {
        panic!(
            "with config.adminAddr left out, the admin interface answered {} from outside the \
             container; the configuration check's rule for config.adminAddr relies on it \
             listening on the loopback address only",
            response.status()
        );
    }
}
