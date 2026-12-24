//! Starting the companion with environment variables and no settings file, as a deployment without
//! an identity provider does. These tests run the program itself, with nothing but the variables
//! given, so what they show is what an operator gets.

use std::net::TcpListener;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use behaviour_tests::wait::poll_until;
use companion::check::input::build::check_request;
use companion::check::input::{CHECK_CONTEXT, GATEWAY_CHECK, MODEL_ENTRY};
use envoy_types::ext_authz::v3::pb::HttpResponse;
use envoy_types::pb::envoy::service::auth::v3::authorization_client::AuthorizationClient;
use reqwest::StatusCode;
use reqwest::header::{CONTENT_TYPE, ORIGIN, SET_COOKIE};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::support::Database;

/// The companion's command line, built for these tests from its own source.
const PROGRAM: &str = env!("CARGO_BIN_EXE_companion-under-test");

/// Where the admin interface is opened: an address at which a browser keeps the session cookie.
const PUBLIC: &str = "http://localhost:9200";

/// The program with these environment variables and no others.
fn program(variables: &[(&str, String)]) -> Command {
    let mut command = Command::new(PROGRAM);
    command
        .env_clear()
        .envs(variables.iter().map(|(name, value)| (name, value)))
        .kill_on_drop(true);
    command
}

/// What a finished run printed: whether it succeeded, standard output, and standard error.
async fn run(arguments: &[&str], variables: &[(&str, String)]) -> (bool, String, String) {
    let output = tokio::time::timeout(
        Duration::from_secs(60),
        program(variables).args(arguments).output(),
    )
    .await
    .expect("the program ends")
    .expect("the program runs");
    (
        output.status.success(),
        String::from_utf8(output.stdout).expect("text"),
        String::from_utf8(output.stderr).expect("text"),
    )
}

/// A port that was free a moment ago, for the readiness check to find the service at.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("a port")
        .local_addr()
        .expect("an address")
        .port()
}

/// The address the service logged for `what`.
fn logged_address(log: &str, what: &str) -> String {
    log.lines()
        .find(|line| line.contains(what))
        .and_then(|line| line.split_once("address="))
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("no address of {what} in:\n{log}"))
        .to_owned()
}

/// The status of the gateway check of a chat request for `model` with the API key `secret`, and
/// the refusal's type.
async fn gateway_check(address: &str, secret: &str, model: &str) -> (i32, String) {
    let mut checks = AuthorizationClient::connect(format!("http://{address}"))
        .await
        .expect("connect");
    let request = check_request(
        &[(CHECK_CONTEXT, GATEWAY_CHECK)],
        "/v1/chat/completions",
        &[("authorization", &format!("Bearer {secret}"))],
        &[(MODEL_ENTRY, json!({"model": model}))],
    );
    let answer = checks.check(request).await.expect("answered").into_inner();
    match answer.http_response.expect("an HTTP answer") {
        HttpResponse::DeniedResponse(denied) => {
            let body: Value = serde_json::from_str(&denied.body).expect("a JSON refusal");
            (
                denied.status.map_or(0, |status| status.code),
                body["error"]["type"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        }
        other => panic!("an unexpected answer: {other:?}"),
    }
}

/// The database, the admin interface's address and a key are all it takes: the service starts with
/// no model groups, the key the command made creates one, and a key it issues signs in model
/// requests.
#[tokio::test(flavor = "multi_thread")]
async fn environment_variables_alone_start_a_deployment_an_admin_key_can_set_up() {
    let database = Database::empty().await;
    let http_port = free_port();
    // Every listener on a port of its own, so the test leaves the machine's other services alone.
    let variables = [
        ("COMPANION_DATABASE_URL", database.url.clone()),
        ("COMPANION_ADMIN_RESOURCE", PUBLIC.to_owned()),
        ("COMPANION_ADMIN_LISTEN", "127.0.0.1:0".to_owned()),
        ("COMPANION_LISTEN_CHECKS", "127.0.0.1:0".to_owned()),
        ("COMPANION_LISTEN_COST_REPORTS", "127.0.0.1:0".to_owned()),
        ("COMPANION_LISTEN_HTTP", format!("127.0.0.1:{http_port}")),
    ];
    let mut service = program(&variables)
        .stderr(Stdio::piped())
        .spawn()
        .expect("the service starts");
    let log = Arc::new(Mutex::new(String::new()));
    let mut lines = BufReader::new(service.stderr.take().expect("piped")).lines();
    let written = log.clone();
    tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            let mut log = written.lock().expect("log");
            log.push_str(&line);
            log.push('\n');
        }
    });
    let ready = poll_until(
        Duration::from_secs(60),
        Duration::from_millis(100),
        || async { run(&["--ready"], &variables).await.0.then_some(()) },
    )
    .await;
    let started = log.lock().expect("log").clone();
    assert!(ready.is_some(), "never ready:\n{started}");
    assert!(started.contains("no settings file"), "{started}");
    let admin = logged_address(&started, "admin interface listening");
    let checks = logged_address(&started, "check service listening");

    let (succeeded, secret, errors) = run(&["--create-admin-key", "first"], &variables).await;
    assert!(succeeded, "{errors}");
    let secret = secret.trim();

    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("a client");
    // The key signs in to the dashboard.
    let signed_in = http
        .post(format!("http://{admin}/auth/key"))
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(ORIGIN, PUBLIC)
        .body(format!("key={secret}"))
        .send()
        .await
        .expect("sign-in answers");
    assert_eq!(signed_in.status(), StatusCode::SEE_OTHER);
    assert!(signed_in.headers().contains_key(SET_COOKIE));

    let groups = async || {
        let answer = http
            .get(format!(
                "http://{admin}{}/model-groups",
                companion::admin::API
            ))
            .bearer_auth(secret)
            .send()
            .await
            .expect("the admin API answers");
        assert_eq!(answer.status(), StatusCode::OK);
        let text = answer.text().await.expect("body");
        serde_json::from_str::<Value>(&text).expect("JSON")["items"].clone()
    };
    assert_eq!(groups().await, json!([]));
    let issued = http
        .post(format!("http://{admin}{}/keys", companion::admin::API))
        .bearer_auth(secret)
        .json(&json!({"name": "app"}))
        .send()
        .await
        .expect("the admin API answers");
    assert_eq!(issued.status(), StatusCode::CREATED);
    let issued = issued.text().await.expect("body");
    let issued: Value = serde_json::from_str(&issued).expect("JSON");
    let app = issued["secret"].as_str().expect("a secret");
    // With no model groups, a model request is refused for what it is.
    assert_eq!(
        gateway_check(&checks, app, "model-a").await,
        (403, "model_not_registered".to_owned())
    );
    let created = http
        .post(format!(
            "http://{admin}{}/model-groups",
            companion::admin::API
        ))
        .bearer_auth(secret)
        .json(&json!({"name": "group-a"}))
        .send()
        .await
        .expect("the admin API answers");
    assert!(created.status().is_success(), "{}", created.status());
    assert_eq!(groups().await[0]["name"], "group-a");
    service.kill().await.expect("stopped");
}

/// Startup stops and names the variable for a setting that is missing or wrong, without printing
/// its value; a setting given twice takes the variable's value and is reported.
#[tokio::test]
async fn the_program_names_the_variable_of_a_setting_that_stops_it_or_wins() {
    let (succeeded, _, errors) = run(&["--check"], &[]).await;
    assert!(!succeeded);
    assert!(errors.contains("COMPANION_DATABASE_URL"), "{errors}");

    let url = "postgres://companion@db:5432/companion".to_owned();
    for (name, value) in [
        ("COMPANION_DATABASE_POOL_SIZE", "FakeSecret123"),
        (
            "COMPANION_DATABASE_URL",
            "postgres://companion:FakeSecret123@db/companion",
        ),
    ] {
        let mut variables = vec![("COMPANION_DATABASE_URL", url.clone())];
        variables.retain(|(given, _)| *given != name);
        variables.push((name, value.to_owned()));
        let (succeeded, output, errors) = run(&[], &variables).await;
        assert!(!succeeded);
        assert!(errors.contains(name), "{errors}");
        assert!(
            !errors.contains("FakeSecret123") && output.is_empty(),
            "{errors}"
        );
    }

    // The example settings file, with one of its settings given again.
    let file = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/companion/companion.toml"
    );
    let (succeeded, _, errors) = run(
        &["--check", "--config", file],
        &[("COMPANION_DATABASE_URL", url)],
    )
    .await;
    assert!(succeeded, "{errors}");
    assert!(
        errors.contains("COMPANION_DATABASE_URL wins over the settings file"),
        "{errors}"
    );
}
