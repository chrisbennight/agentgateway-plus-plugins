//! Tests of the Compose stack in `compose.yaml`, run with Docker Compose exactly as a person
//! would: from the repository root, with the example environment file `.env.example` as the
//! only setting.
//!
//! The tests that start containers build every image of the stack and take several minutes, so
//! they are ignored in the normal behaviour test run and have a CI job of their own:
//!
//! ```sh
//! cargo test -p behaviour-tests --locked --test compose -- --include-ignored --test-threads=1
//! ```
//!
//! These are the project's end-to-end tests: real sign-ins at Keycloak, real requests through
//! agentgateway, and checks of what the callers receive, what reaches the model servers, and what
//! the companion service writes to the audit log and the spend ledger.
//!
//! Each test uses its own Compose project name, publishes its ports on free ports of 127.0.0.1
//! (so a stack a person is running is left alone), and removes its containers, networks, and
//! volumes when it ends, also when it fails. A failing test prints the last lines of every
//! service's log first.

use std::path::PathBuf;
use std::process::Output;
use std::time::Duration;

use behaviour_tests::issuer::mint_with_public_key_as_secret;
use reqwest::StatusCode;
use serde_json::{Value, json};
use yaml_rust2::YamlLoader;

/// The repository's root directory, where `compose.yaml` is.
fn repository() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the repository root exists")
}

/// The variables the environment file sets, and those Compose reads from the environment that
/// would change what the tests run. They are removed from the environment of every `docker
/// compose` call, because the caller's environment takes priority over the environment file.
const CLEARED_VARIABLES: [&str; 9] = [
    "POSTGRES_PASSWORD",
    "KEYCLOAK_ADMIN_PASSWORD",
    "KEYCLOAK_GATEWAY_CLIENT_SECRET",
    "AGW_PLUS_GATEWAY_CONFIG",
    "COMPOSE_FILE",
    "COMPOSE_PROJECT_NAME",
    "COMPOSE_PROFILES",
    "COMPOSE_ENV_FILES",
    "COMPOSE_PATH_SEPARATOR",
];

/// The forbidden settings the configuration check must refuse, each made by one edit of the
/// example agentgateway configuration: (description, text replaced, replacement, occurrence of
/// the replaced text counted from 0, the setting the refusal must name).
const FORBIDDEN: [(&str, &str, &str, usize, &str); 9] = [
    (
        "a gateway check that allows requests when it fails",
        "failureMode: deny",
        "failureMode: allow",
        0,
        "gateways.default.extAuthz.failureMode",
    ),
    (
        "a server check that allows requests when it fails",
        "failureMode: deny",
        "failureMode: allow",
        4,
        "routes[3].backends[0].ai.groups[0].providers[0].policies.extAuthz.failureMode",
    ),
    (
        "a decision cache on the gateway check",
        "      failureMode: deny\n      policies: &check-timeout",
        "      failureMode: deny\n      cache: {}\n      policies: &check-timeout",
        0,
        "gateways.default.extAuthz.cache",
    ),
    (
        "no gateway check",
        "    extAuthz:\n      host: companion:9000\n      # Refuse",
        "    notExtAuthz:\n      host: companion:9000\n      # Refuse",
        0,
        "gateways.default.extAuthz",
    ),
    (
        "a model server without its server check",
        "          policies:\n            # The server check,",
        "          notPolicies:\n            # The server check,",
        0,
        "routes[1].backends[0].ai.groups[0].providers[0].policies.extAuthz",
    ),
    (
        "no token verification",
        "    jwtAuth:\n",
        "    notJwtAuth:\n",
        0,
        "gateways.default.jwtAuth",
    ),
    (
        "the admin interface on every interface",
        "adminAddr: 127.0.0.1:15000",
        "adminAddr: 0.0.0.0:15000",
        0,
        "config.adminAddr",
    ),
    (
        "a gateway check sent somewhere other than the companion service",
        "    extAuthz:\n      host: companion:9000\n",
        "    extAuthz:\n      host: elsewhere:9000\n",
        0,
        "gateways.default.extAuthz.host",
    ),
    (
        "an MCP backend",
        "  backends:\n  - host: companion:9100",
        "  backends:\n  - mcp: {targets: []}",
        0,
        "routes[0].backends[0].mcp",
    ),
];

/// A test-only setting of the end-to-end scenario: the example price of the chat model,
/// and the price that replaces it. The mock model server reports 11 input and 7 output tokens
/// for every chat, so at the replacement price one chat costs $1.100007, more than the example's
/// one-dollar team budget, and a single charged chat uses the budget up.
const EXAMPLE_CHAT_PRICE: &str =
    "general-chat:\n              rates: {input: \"0.15\", output: \"0.60\"}";
const TEST_CHAT_PRICE: &str =
    "general-chat:\n              rates: {input: \"100000\", output: \"1\"}";

/// The example's placeholder API key entry, whose hash belongs to no key. The end-to-end scenario
/// replaces it with the hash of a key the test makes up, in the team `support`, which has no
/// budget, so the key's requests are not refused for the budget alice's chat uses up.
const EXAMPLE_API_KEY: &str = "keyHash: sha256:0000000000000000000000000000000000000000000000000000000000000000\n        metadata:\n          name: example-batch-job\n          team: ml-platform";
const API_KEY_TEAM: &str = "support";

/// The issuer and audience of the gateway's access tokens, as in the example configuration.
const ISSUER: &str = "http://keycloak:8080/realms/agw-plus";
const GATEWAY_AUDIENCE: &str = "agw-plus-gateway";

/// The example agentgateway configuration with one edit.
fn edited_example(from: &str, to: &str, occurrence: usize) -> String {
    let example = std::fs::read_to_string(repository().join("examples/agentgateway/config.yaml"))
        .expect("the example configuration");
    let (start, _) = example
        .match_indices(from)
        .nth(occurrence)
        .unwrap_or_else(|| panic!("the example contains {from:?} more than {occurrence} times"));
    format!(
        "{}{}{}",
        &example[..start],
        to,
        &example[start + from.len()..]
    )
}

/// Writes a configuration file where Docker can mount it: under `target/` in the checkout,
/// because Docker on macOS can mount only some host directories, and the checkout is normally
/// one of them.
fn write_config(project: &str, name: &str, text: &str) -> PathBuf {
    let directory = repository()
        .join("target/behaviour-tests/compose")
        .join(project);
    std::fs::create_dir_all(&directory).expect("configuration directory");
    let path = directory.join(format!("{name}.yaml"));
    std::fs::write(&path, text).expect("configuration file");
    path
}

/// One Compose project of the stack. Dropping it removes everything it started.
struct Stack {
    project: String,
    /// The agentgateway configuration to use instead of the example, if any.
    gateway_config: Option<PathBuf>,
}

impl Stack {
    fn new(name: &str) -> Self {
        let stack = Self {
            project: format!("agw-plus-test-{name}-{}", std::process::id()),
            gateway_config: None,
        };
        // Start from a clean state, whatever an earlier interrupted run left.
        stack.compose(&["down", "--volumes", "--remove-orphans"]);
        stack
    }

    /// Runs `docker compose` for this project with the example environment file, and returns
    /// its output. The arguments are passed as a list, never through a shell.
    fn compose(&self, args: &[&str]) -> Output {
        let root = repository();
        let mut command = std::process::Command::new("docker");
        command
            .current_dir(&root)
            .args(["compose", "--project-name", &self.project])
            .args(["--file", "compose.yaml", "--env-file", ".env.example"])
            .args(args)
            // Free ports on 127.0.0.1, so a stack a person is running is not in the way.
            .env("AGW_PLUS_GATEWAY_PORT", "0")
            .env("AGW_PLUS_KEYCLOAK_PORT", "0");
        for variable in CLEARED_VARIABLES {
            command.env_remove(variable);
        }
        if let Some(config) = &self.gateway_config {
            command.env("AGW_PLUS_GATEWAY_CONFIG", config);
        }
        command.output().expect("docker compose runs")
    }

    /// Like [`Stack::compose`], but fails the test, with Compose's output, unless it succeeds.
    fn compose_ok(&self, args: &[&str]) -> String {
        let output = self.compose(args);
        assert!(
            output.status.success(),
            "docker compose {args:?} failed: {}",
            shown(&output)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Builds the stack's own images and pulls the others, so a build or download problem fails
    /// the test as such, with Compose's output, before anything starts.
    fn build_and_pull(&self) {
        self.compose_ok(&["build"]);
        self.compose_ok(&["pull", "--ignore-buildable"]);
    }

    /// The `127.0.0.1:port` address a service's container port is published on.
    fn published(&self, service: &str, port: &str) -> String {
        self.compose_ok(&["port", service, port]).trim().to_owned()
    }

    /// Runs one SQL query in the companion service's database, inside the Postgres container,
    /// and returns its rows, one per line, with columns separated by `|`.
    fn sql(&self, query: &str) -> String {
        self.compose_ok(&[
            "exec",
            "-T",
            "postgres",
            "psql",
            "--no-psqlrc",
            "--tuples-only",
            "--no-align",
            "--username",
            "companion",
            "--dbname",
            "companion",
            "--command",
            query,
        ])
    }

    /// The services' logs, for a failing test's output.
    fn logs(&self) -> String {
        let output = self.compose(&["logs", "--no-color", "--tail", "200"]);
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Docker objects of `kind` (`ps`, `volume`, `network`) labelled with this project.
    fn leftovers(&self, kind: &str) -> String {
        let label = format!("label=com.docker.compose.project={}", self.project);
        let mut command = std::process::Command::new("docker");
        match kind {
            "ps" => command.args(["ps", "--all"]),
            other => command.args([other, "ls"]),
        };
        let output = command
            .args(["--quiet", "--filter", &label])
            .output()
            .expect("docker runs");
        assert!(output.status.success(), "docker {kind} failed");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("logs of {}:\n{}", self.project, self.logs());
        }
        self.compose(&["down", "--volumes", "--remove-orphans"]);
        let configs = repository()
            .join("target/behaviour-tests/compose")
            .join(&self.project);
        // Only test files live there; a failure to remove them leaves clutter, nothing else.
        let _ = std::fs::remove_dir_all(configs);
    }
}

/// A finished command's exit status and output, for a failing test's message.
fn shown(output: &Output) -> String {
    format!(
        "{}\nstandard output:\n{}\nstandard error:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// An HTTP client for the published ports.
fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client")
}

/// The `sub` claim of an access token. The signature is not checked: this reads a token the test
/// itself just received from Keycloak, to compare with what the audit log recorded.
fn subject(token: &str) -> String {
    let claims: Value = jsonwebtoken::dangerous::insecure_decode_claims(token).expect("a JWT");
    claims["sub"].as_str().expect("a subject").to_owned()
}

/// Signs in a demo user at Keycloak with the demo client and returns the access token.
async fn token(keycloak: &str, user: &str) -> String {
    token_from(keycloak, "agw-plus-demo-cli", user).await
}

/// Signs in a demo user at Keycloak with the public client `client_id` and returns the access
/// token.
async fn token_from(keycloak: &str, client_id: &str, user: &str) -> String {
    let password = format!("{user}-demo-password");
    let form = [
        ("grant_type", "password"),
        ("client_id", client_id),
        ("username", user),
        ("password", password.as_str()),
    ];
    token_request(keycloak, "agw-plus", &form, &format!("sign-in for {user}")).await
}

/// Sends `form` to the token endpoint of Keycloak's `realm` and returns the access token. A
/// failure shows Keycloak's answer, which carries no token.
async fn token_request(keycloak: &str, realm: &str, form: &[(&str, &str)], what: &str) -> String {
    let body = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish();
    let response = client()
        .post(format!(
            "http://{keycloak}/realms/{realm}/protocol/openid-connect/token"
        ))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .expect("Keycloak answers");
    let status = response.status();
    let body: Value = response.json().await.expect("a JSON answer");
    assert_eq!(status, StatusCode::OK, "{what}: {}", body["error"]);
    body["access_token"]
        .as_str()
        .expect("an access token")
        .to_owned()
}

/// A setting from the example environment file. Only demo values live there; the tests read
/// them to act as the demo administrator and the gateway, and never print them.
fn example_setting(name: &str) -> String {
    let file = std::fs::read_to_string(repository().join(".env.example"))
        .expect("the example environment file");
    file.lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
        .unwrap_or_else(|| panic!("the example environment file sets {name}"))
        .to_owned()
}

/// Adds a public client to the demo realm through Keycloak's admin API, signed in as the demo
/// administrator. The client lets demo users sign in with their password and gets the same
/// identity claims and gateway audience as the demo client, but it leaves Keycloak's access token
/// type at its default (`JWT`) instead of the access token type `at+jwt`.
async fn add_untyped_token_client(keycloak: &str, client_id: &str) {
    let password = example_setting("KEYCLOAK_ADMIN_PASSWORD");
    let form = [
        ("grant_type", "password"),
        ("client_id", "admin-cli"),
        ("username", "admin"),
        ("password", password.as_str()),
    ];
    let admin = token_request(keycloak, "master", &form, "administrator sign-in").await;
    let response = client()
        .post(format!("http://{keycloak}/admin/realms/agw-plus/clients"))
        .bearer_auth(admin)
        .json(&json!({
            "clientId": client_id,
            "publicClient": true,
            "standardFlowEnabled": false,
            "directAccessGrantsEnabled": true,
            "defaultClientScopes": ["agw-plus-identity", "agw-plus-gateway-audience"],
        }))
        .send()
        .await
        .expect("Keycloak answers");
    let status = response.status();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "adding a client: {}",
        response.text().await.unwrap_or_default()
    );
}

/// Exchanges `token` at Keycloak, as the gateway's client, for a token addressed to `audience`.
async fn exchanged_token(keycloak: &str, token: &str, audience: &str) -> String {
    let secret = example_setting("KEYCLOAK_GATEWAY_CLIENT_SECRET");
    let form = [
        (
            "grant_type",
            "urn:ietf:params:oauth:grant-type:token-exchange",
        ),
        ("client_id", GATEWAY_AUDIENCE),
        ("client_secret", secret.as_str()),
        ("subject_token", token),
        (
            "subject_token_type",
            "urn:ietf:params:oauth:token-type:access_token",
        ),
        ("audience", audience),
    ];
    token_request(keycloak, "agw-plus", &form, "token exchange").await
}

/// The seconds since 1970, for token claims.
fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_secs()
}

/// A made-up API key and the hex SHA-256 digest agentgateway's configuration holds for it.
fn made_up_api_key() -> (String, String) {
    use sha2::Digest;
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("random bytes");
    let hex = |bytes: &[u8]| {
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let key = format!("agw-plus-test-{}", hex(&bytes));
    let digest = hex(&sha2::Sha256::digest(key.as_bytes()));
    (key, digest)
}

/// Sends a JSON request through the gateway and returns the status and body.
async fn post(gateway: &str, path: &str, token: &str, body: Value) -> (StatusCode, String) {
    post_with(gateway, path, Some(token), body).await
}

/// Sends a JSON request through the gateway, with `credential` as the bearer token if given, and
/// returns the status and body.
async fn post_with(
    gateway: &str,
    path: &str,
    credential: Option<&str>,
    body: Value,
) -> (StatusCode, String) {
    let mut request = client().post(format!("http://{gateway}{path}")).json(&body);
    if let Some(credential) = credential {
        request = request.bearer_auth(credential);
    }
    let response = request.send().await.expect("the gateway answers");
    let status = response.status();
    (status, response.text().await.expect("body"))
}

/// Compose cannot read the agentgateway image from `deploy/agentgateway.image`, the one place the
/// project pins it, so `compose.yaml` repeats it; this keeps the two the same.
#[test]
fn compose_runs_the_pinned_agentgateway_image() {
    assert_compose_runs_the_pinned_agentgateway_image();
}

/// Also called before the stack starts, so a stack test never runs an agentgateway image other
/// than the one CI verified, whatever order the tests run in.
fn assert_compose_runs_the_pinned_agentgateway_image() {
    let root = repository();
    let pinned = std::fs::read_to_string(root.join("deploy/agentgateway.image"))
        .expect("deploy/agentgateway.image");
    let compose =
        std::fs::read_to_string(root.join("compose.yaml")).expect("compose.yaml in the root");
    let documents = YamlLoader::load_from_str(&compose).expect("compose.yaml is YAML");
    let image = documents[0]["services"]["agentgateway"]["image"]
        .as_str()
        .expect("the agentgateway service names its image");
    assert_eq!(image, pinned.trim());
}

/// The configuration check refuses each forbidden setting, naming it, when run as the stack's
/// own one-shot service on the very file agentgateway would load, and passes the example.
#[test]
#[ignore = "builds the configuration check image; run with the compose CI job"]
fn the_configuration_check_refuses_each_forbidden_setting_by_name() {
    let mut stack = Stack::new("check");
    stack.compose_ok(&["build", "gateway-config-check"]);
    let run = ["run", "--rm", "--no-deps", "gateway-config-check"];

    let output = stack.compose(&run);
    assert!(
        output.status.success(),
        "the example configuration passes: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    for (index, (what, from, to, occurrence, setting)) in FORBIDDEN.into_iter().enumerate() {
        let text = edited_example(from, to, occurrence);
        stack.gateway_config = Some(write_config(
            &stack.project,
            &format!("forbidden-{index}"),
            &text,
        ));
        let output = stack.compose(&run);
        let errors = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{what}: {errors}");
        assert!(
            errors.contains(&format!("  {setting}: ")),
            "{what}: the refusal names {setting}: {errors}"
        );
    }
}

/// The whole stack from a clean state, with the example environment file as the only setting:
/// it starts healthy; a forbidden setting keeps agentgateway from starting at all; the first
/// slice works end to end through the gateway (a signed-in caller reaches one chat model and one
/// KServe model, a Cedar rule allows one caller and refuses another, the one-dollar budget
/// refuses a request once a charge has used it up, and every request leaves its audit records);
/// sign-in refuses every request without a valid access token or a known API key with 401, and
/// accepts an API key; and `docker compose down -v` leaves nothing.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds and starts the whole Compose stack; run with the compose CI job"]
async fn the_stack_starts_healthy_serves_the_first_slice_and_is_removed() {
    assert_compose_runs_the_pinned_agentgateway_image();
    let mut stack = Stack::new("stack");
    stack.build_and_pull();
    let up = ["up", "--wait", "--wait-timeout", "600"];

    // A forbidden setting: `up` fails because the configuration check refuses it, and
    // agentgateway's container is never started.
    let (_, from, to, occurrence, setting) = FORBIDDEN[0];
    stack.gateway_config = Some(write_config(
        &stack.project,
        "forbidden",
        &edited_example(from, to, occurrence),
    ));
    let output = stack.compose(&up);
    let up_output = shown(&output);
    assert!(
        !output.status.success(),
        "up refuses the configuration: {up_output}"
    );
    let states = stack.compose_ok(&[
        "ps",
        "--all",
        "--format",
        "{{.Service}} {{.State}} {{.ExitCode}}",
    ]);
    assert!(
        states
            .lines()
            .any(|line| line == "gateway-config-check exited 1"),
        "the configuration check ran and refused the configuration: {states}\nup: {up_output}"
    );
    let check_logs = stack.compose_ok(&["logs", "--no-color", "gateway-config-check"]);
    assert!(
        check_logs.contains(setting),
        "the refusal names {setting}: {check_logs}\nup: {up_output}"
    );
    assert!(
        states
            .lines()
            .filter(|line| line.starts_with("agentgateway "))
            .all(|line| line.starts_with("agentgateway created ")),
        "agentgateway never ran: {states}\nup: {up_output}"
    );
    stack.compose_ok(&["down", "--volumes", "--remove-orphans"]);

    // The example configuration, with the chat model's test-only price and a made-up API key:
    // every service becomes healthy (or, for the one-shot services, finishes successfully).
    let priced = edited_example(EXAMPLE_CHAT_PRICE, TEST_CHAT_PRICE, 0);
    // A made-up API key in place of the example's placeholder; only its hash is written.
    let (api_key, api_key_digest) = made_up_api_key();
    assert!(
        priced.contains(EXAMPLE_API_KEY),
        "the example has the placeholder API key"
    );
    let configured = priced.replacen(
        EXAMPLE_API_KEY,
        &format!(
            "keyHash: sha256:{api_key_digest}\n        metadata:\n          \
             name: example-batch-job\n          team: {API_KEY_TEAM}"
        ),
        1,
    );
    stack.gateway_config = Some(write_config(&stack.project, "priced", &configured));
    stack.compose_ok(&up);

    // The model servers are on a network of their own with agentgateway: they cannot reach the
    // companion service, whose check and cost-report ports have no sign-in.
    let reach = stack.compose_ok(&[
        "exec",
        "-T",
        "kserve-model",
        "python",
        "-I",
        "-c",
        "import socket\n\
         try:\n    socket.create_connection(('companion', 9000), timeout=3)\n\
         except OSError:\n    print('unreachable')\n\
         else:\n    print('reachable')",
    ]);
    assert_eq!(
        reach.trim(),
        "unreachable",
        "a model server cannot reach the companion service"
    );
    let gateway = stack.published("agentgateway", "3000");
    let keycloak = stack.published("keycloak", "8080");

    // alice: team ml-platform (which has the one-dollar budget), researcher. dave: team support,
    // no role.
    let alice = token(&keycloak, "alice").await;
    let dave = token(&keycloak, "dave").await;

    // alice embeds and runs the KServe model before she chats, because her chat uses up her
    // team's budget.
    let embed = json!({"model": "general-embed", "input": "Hi"});
    let (status, body) = post(&gateway, "/v1/embeddings", &alice, embed).await;
    assert_eq!(status, StatusCode::OK, "alice embeds: {body}");

    let infer = json!({"inputs": [{
        "name": "input-0", "shape": [3], "datatype": "FP32", "data": [1.5, 2.0, -0.25],
    }]});
    let path = "/v2/models/fraud-detector/infer";
    let (status, body) = post(&gateway, path, &alice, infer.clone()).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "alice runs the KServe model: {body}"
    );
    // The KServe server received a token exchanged for its own group, not alice's token.
    let answer: Value = serde_json::from_str(&body).expect("a JSON answer");
    assert_eq!(answer["parameters"]["token_aud"], "kserve-fraud-primary");

    // The example Cedar rules allow the KServe model to researchers only: the gateway check
    // refuses dave before any server is tried (the audit log below has no server check for him).
    let (status, body) = post(&gateway, path, &dave, infer).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "dave is refused: {body}");
    let refusal: Value = serde_json::from_str(&body).expect("a JSON refusal");
    assert_eq!(refusal["error"]["type"], "forbidden", "{body}");

    let chat = json!({"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]});
    let (status, body) = post(&gateway, "/v1/chat/completions", &alice, chat.clone()).await;
    assert_eq!(status, StatusCode::OK, "alice chats: {body}");

    // Cost reports go from agentgateway through the collector to the companion service, which
    // charges alice's embedding (a positive cost: a pricing mistake that charged nothing would
    // fail here) and her chat (more than the whole budget).
    let query = "SELECT count(*), \
                        count(*) FILTER (WHERE cost_nanos > 0), \
                        count(*) FILTER (WHERE cost_nanos > 1000000000) \
                 FROM charges";
    let mut charged = String::new();
    for _ in 0..60 {
        charged = stack.sql(query);
        if charged.trim() == "2|2|1" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(
        charged.trim(),
        "2|2|1",
        "the embedding and the chat are charged, the chat above one dollar"
    );

    // The charge used up the team's one-dollar budget, so the server check refuses alice's next
    // chat with 429 before the model server is reached.
    let (status, body) = post(&gateway, "/v1/chat/completions", &alice, chat).await;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "alice's budget is used up: {body}"
    );
    let refusal: Value = serde_json::from_str(&body).expect("a JSON refusal");
    assert_eq!(refusal["error"]["type"], "budget_exceeded", "{body}");

    // Every request sent left its audit records, in order: a gateway check for each of the five
    // requests, and a server check for each request the gateway check allowed. The refusals are
    // there too: dave's at the gateway check (403), and alice's last chat at the server check
    // (429). Each request's records share one request id, and no two requests share one.
    let issuer = "http://keycloak:8080/realms/agw-plus#";
    let records = stack.sql(
        "SELECT request_id, point, coalesce(server_label, '-'), user_id, coalesce(team_id, '-'), \
                coalesce(model, '-'), allowed, status, coalesce(policy_reason, '-') \
         FROM audit_log ORDER BY id",
    );
    let records: Vec<Vec<&str>> = records
        .lines()
        .map(|line| line.split('|').collect())
        .collect();
    let summary: Vec<String> = records
        .iter()
        .map(|record| {
            assert_eq!(record.len(), 9, "one audit record: {record:?}");
            assert!(
                record[3].starts_with(issuer),
                "the user is the Keycloak issuer and subject: {record:?}"
            );
            [&record[1..3], &record[4..]].concat().join(" ")
        })
        .collect();
    assert_eq!(
        summary,
        [
            "gateway - ml-platform general-embed t 200 permitted",
            "server general-primary ml-platform general-embed t 200 permitted",
            "gateway - ml-platform fraud-detector t 200 permitted",
            "server kserve-fraud-primary ml-platform fraud-detector t 200 permitted",
            "gateway - support fraud-detector f 403 no_permitting_policy",
            "gateway - ml-platform general-chat t 200 permitted",
            "server general-primary ml-platform general-chat t 200 permitted",
            "gateway - ml-platform general-chat t 200 permitted",
            "server general-primary ml-platform general-chat f 429 permitted",
        ],
        "the audit log: {records:?}"
    );
    // The records of each request, by position in the list above.
    let requests: [&[usize]; 5] = [&[0, 1], &[2, 3], &[4], &[5, 6], &[7, 8]];
    let mut ids = Vec::new();
    for request in requests {
        let id = records[request[0]][0];
        assert!(!id.is_empty(), "every record has a request id: {records:?}");
        assert!(
            request.iter().all(|&index| records[index][0] == id),
            "a request's records share its id: {records:?}"
        );
        ids.push(id);
    }
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 5, "each request has its own id: {records:?}");
    // Every record names the caller whose token sent the request: the issuer and the token's
    // subject.
    let alice_user = format!("{issuer}{}", subject(&alice));
    let dave_user = format!("{issuer}{}", subject(&dave));
    assert_ne!(alice_user, dave_user);
    for (index, record) in records.iter().enumerate() {
        let user = if index == 4 { &dave_user } else { &alice_user };
        assert_eq!(record[3], user, "record {index}: {records:?}");
    }

    // Each charge is for the request it priced: the embedding (record 0) at a positive cost
    // below the budget, and the first chat (record 5) above it.
    let mut charges: Vec<String> = stack
        .sql("SELECT request_id, cost_nanos > 1000000000 FROM charges")
        .lines()
        .map(|line| line.trim().to_owned())
        .collect();
    charges.sort_unstable();
    let mut expected = vec![
        format!("{}|f", records[0][0]),
        format!("{}|t", records[5][0]),
    ];
    expected.sort_unstable();
    assert_eq!(charges, expected, "the charges, by request id");

    sign_in_takes_an_access_token_or_an_api_key(&stack, &gateway, &keycloak, &api_key).await;

    // Callers are recorded when first seen, and a blocked caller is refused on the next request:
    // dave chatted earlier, so he has a user record; once it is blocked, his next chat is refused
    // with 403, and once unblocked he is allowed again. The statements name no value from
    // outside: dave is the one token user whose KServe request the policy refused, and the test
    // checks that is him by the subject of his token.
    let dave_user = format!("http://keycloak:8080/realms/agw-plus#{}", subject(&dave));
    let dave_record = "SELECT user_id FROM audit_log WHERE point = 'gateway' AND status = 403 \
                       AND model = 'fraud-detector' AND user_id LIKE 'http%'";
    let blocked = stack.sql(&format!(
        "WITH changed AS (UPDATE users SET blocked = true WHERE id IN ({dave_record}) AND NOT blocked \
         RETURNING id) SELECT id FROM changed"
    ));
    assert_eq!(blocked.trim(), dave_user, "dave's user record is blocked");
    let chat = json!({"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]});
    let (status, body) = post(&gateway, "/v1/chat/completions", &dave, chat.clone()).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a blocked user is refused: {body}"
    );
    let refusal: Value = serde_json::from_str(&body).expect("a JSON refusal");
    assert_eq!(refusal["error"]["type"], "blocked", "{body}");
    let unblocked = stack.sql(&format!(
        "WITH changed AS (UPDATE users SET blocked = false WHERE id IN ({dave_record}) \
         RETURNING id) SELECT id FROM changed"
    ));
    assert_eq!(
        unblocked.trim(),
        dave_user,
        "dave's user record is unblocked"
    );
    let (status, body) = post(&gateway, "/v1/chat/completions", &dave, chat).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unblocked user is allowed again: {body}"
    );

    model_servers_receive_tokens_issued_for_them(&stack, &gateway, &keycloak).await;
    model_lists_are_filtered_and_no_token_is_recorded(&stack, &gateway, &[&alice, &dave, &api_key])
        .await;

    // `down -v` removes every container, network, and volume of the project.
    stack.compose_ok(&["down", "--volumes", "--remove-orphans"]);
    for kind in ["ps", "network", "volume"] {
        assert_eq!(stack.leftovers(kind), "", "no {kind} left");
    }
}

/// Sign-in through the running stack. Every request below without a valid access token or a known
/// API key is refused with 401, on the chat path and on the KServe path alike, and none reaches a
/// model server (the audit log has no server check for any of them). Keycloak signs some of the
/// bad tokens itself: one for another audience (from a token exchange) and one that is not an
/// access token (from a client added for the test, which leaves Keycloak's token type at `JWT`);
/// the latter passes agentgateway's token checks and is refused by the companion service's token
/// type check. A token signed with HS256 using Keycloak's published public key as the shared
/// secret (the algorithm-confusion attack) names Keycloak's key and is refused. Tokens Keycloak
/// cannot be made to sign (expired, not yet valid, or from another issuer) are signed by the test
/// with its own key and name Keycloak's key, so agentgateway checks them against it and refuses
/// them; the behaviour tests show that each of these is refused for its own reason. A known API
/// key is accepted: it reaches the chat model, the example Cedar rule refuses it the KServe model
/// with 403, and its checks are recorded under its team.
async fn sign_in_takes_an_access_token_or_an_api_key(
    stack: &Stack,
    gateway: &str,
    keycloak: &str,
    api_key: &str,
) {
    use jsonwebtoken::{Algorithm, EncodingKey, Header};
    use rsa::pkcs1::EncodeRsaPrivateKey;

    let alice = token(keycloak, "alice").await;
    let header = jsonwebtoken::decode_header(&alice).expect("a JWT");
    assert_eq!(header.typ.as_deref(), Some("at+jwt"));
    let keycloak_key = header.kid.expect("Keycloak names its signing key");
    let claims: Value = jsonwebtoken::dangerous::insecure_decode_claims(&alice).expect("claims");

    // A key pair of the test's own, which Keycloak does not publish.
    let private = rsa::PrivateKey::new(&mut getrandom::SysRng, 2048).expect("an RSA key");
    let own_key = EncodingKey::from_rsa_der(
        private
            .to_pkcs1_der()
            .expect("the key in DER form")
            .as_bytes(),
    );
    let with = |changes: Value| {
        let mut changed = claims.clone();
        for (name, value) in changes.as_object().expect("claim changes") {
            changed[name] = value.clone();
        }
        let mut header = Header::new(Algorithm::RS256);
        header.typ = Some("at+jwt".to_owned());
        header.kid = Some(keycloak_key.clone());
        jsonwebtoken::encode(&header, &changed, &own_key).expect("a signed token")
    };
    let now = now();
    let other_key = with(json!({}));
    let expired = with(json!({"iat": now - 3900, "exp": now - 3600}));
    let not_yet_valid = with(json!({"nbf": now + 300, "exp": now + 900}));
    let other_issuer = with(json!({"iss": "http://keycloak:8080/realms/another-realm"}));
    // HS256 with Keycloak's published signing key as the shared secret.
    let published = keycloak_public_key(keycloak, &keycloak_key).await;
    let public_key_as_secret = mint_with_public_key_as_secret(&published, "at+jwt", &claims)
        .expect("a token signed with the public key as a shared secret");

    // Signed by Keycloak, for another audience.
    let other_audience = exchanged_token(keycloak, &alice, "kserve-fraud-primary").await;
    let exchanged: Value =
        jsonwebtoken::dangerous::insecure_decode_claims(&other_audience).expect("claims");
    assert!(
        !audiences(&exchanged).contains(&GATEWAY_AUDIENCE.to_owned()),
        "the exchanged token is not for the gateway: {:?}",
        audiences(&exchanged)
    );

    // Signed by Keycloak, for the gateway, but not an access token.
    let untyped_client = "agw-plus-test-untyped-tokens";
    add_untyped_token_client(keycloak, untyped_client).await;
    let untyped = token_from(keycloak, untyped_client, "alice").await;
    let header = jsonwebtoken::decode_header(&untyped).expect("a JWT");
    assert_eq!(header.typ.as_deref(), Some("JWT"));
    let untyped_claims: Value =
        jsonwebtoken::dangerous::insecure_decode_claims(&untyped).expect("claims");
    assert_eq!(untyped_claims["iss"], ISSUER);
    assert!(
        audiences(&untyped_claims).contains(&GATEWAY_AUDIENCE.to_owned()),
        "the token is for the gateway: {:?}",
        audiences(&untyped_claims)
    );

    let cutoff = stack.sql("SELECT coalesce(max(id), 0) FROM audit_log");
    let cutoff = cutoff.trim();
    let (_, made_up_key) = made_up_api_key();
    // (what, credential); the first two reach the companion service's check.
    let refused: [(&str, Option<&str>); 9] = [
        ("no credential", None),
        ("a token that is not an access token", Some(&untyped)),
        ("a token signed by another key", Some(&other_key)),
        (
            "a token signed with the public key as a shared secret",
            Some(&public_key_as_secret),
        ),
        ("an expired token", Some(&expired)),
        ("a token that is not yet valid", Some(&not_yet_valid)),
        ("a token from another issuer", Some(&other_issuer)),
        ("a token for another audience", Some(&other_audience)),
        ("an unknown API key", Some(&made_up_key)),
    ];
    let chat = json!({"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]});
    let infer = json!({"inputs": [{
        "name": "input-0", "shape": [3], "datatype": "FP32", "data": [1.5, 2.0, -0.25],
    }]});
    let paths = [
        ("/v1/chat/completions", chat.clone()),
        ("/v2/models/fraud-detector/infer", infer),
    ];
    for (path, body) in &paths {
        for (what, credential) in refused {
            let (status, answer) = post_with(gateway, path, credential, body.clone()).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "{what} on {path}: {answer}"
            );
        }
    }

    // The API key is signed in: it reaches the chat model, and the gateway check refuses it the
    // KServe model with 403 from the example Cedar rule, which allows that model only to
    // researchers, not to an API key's team.
    let (status, body) = post_with(gateway, "/v1/chat/completions", Some(api_key), chat).await;
    assert_eq!(status, StatusCode::OK, "the API key chats: {body}");
    let (kserve_path, kserve_body) = &paths[1];
    let (status, body) = post_with(gateway, kserve_path, Some(api_key), kserve_body.clone()).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the API key may not run the KServe model: {body}"
    );
    let refusal: Value = serde_json::from_str(&body).expect("a JSON refusal");
    assert_eq!(refusal["error"]["type"], "forbidden", "{body}");

    // Only the refusals the companion service made are in the audit log, then the API key's
    // gateway and server checks for its chat and the gateway check that refused its KServe
    // request, all under its team.
    let query = format!(
        "SELECT point, coalesce(caller_kind, '-'), coalesce(team_id, '-'), coalesce(model, '-'), \
                allowed, status \
         FROM audit_log WHERE id > {cutoff} ORDER BY id"
    );
    // Sign-in is decided before the model is read, so its refusals record no model.
    let expected = [
        "gateway|-|-|-|f|401",
        "gateway|-|-|-|f|401",
        "gateway|-|-|-|f|401",
        "gateway|-|-|-|f|401",
        "gateway|api_key|support|general-chat|t|200",
        "server|api_key|support|general-chat|t|200",
        "gateway|api_key|support|fraud-detector|f|403",
    ];
    let mut records = Vec::new();
    for _ in 0..60 {
        records = stack
            .sql(&query)
            .lines()
            .map(|line| line.trim().to_owned())
            .collect();
        if records.len() >= expected.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(
        records, expected,
        "the audit log after the sign-in requests"
    );
}

/// Token exchange through the running stack. The premium chat server and the KServe server each
/// receive a token Keycloak issued for their own group, naming the caller as its subject, and not
/// the caller's token: the audience is the group's, not the gateway's, and the authorized party
/// is the gateway's client, not the demo client alice signed in with. The servers report the
/// claims without verifying the token (the mock chat server in its log, the KServe server in its
/// reply). The general group has no token exchange and receives no token at all, because sign-in
/// at the gateway removes the caller's.
async fn model_servers_receive_tokens_issued_for_them(
    stack: &Stack,
    gateway: &str,
    keycloak: &str,
) {
    // alice's chat used up her team's budget earlier; a test-only raise lets her requests reach
    // the servers again.
    let raised = stack.sql(
        "WITH changed AS (UPDATE budgets SET limit_nanos = limit_nanos + 1000000000000 \
         WHERE owner_kind = 'team' AND owner_id = 'ml-platform' RETURNING owner_id) \
         SELECT owner_id FROM changed",
    );
    assert_eq!(raised.trim(), "ml-platform", "the team budget is raised");

    let alice = token(keycloak, "alice").await;
    let caller: Value = jsonwebtoken::dangerous::insecure_decode_claims(&alice).expect("claims");
    let caller_subject = caller["sub"].as_str().expect("a subject");
    // The claims below tell an exchanged token from the caller's own.
    assert_eq!(audiences(&caller), [GATEWAY_AUDIENCE]);
    assert_eq!(caller["azp"], "agw-plus-demo-cli");

    let chat = json!({"model": "frontier-large", "messages": [{"role": "user", "content": "Hi"}]});
    let (status, body) = post(gateway, "/v1/chat/completions", &alice, chat).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "alice chats with the premium model: {body}"
    );
    // The mock server writes its log line before it answers; Docker may show it a moment later.
    let mut logs = String::new();
    for _ in 0..20 {
        logs = stack.compose_ok(&["logs", "--no-color", "mock-model"]);
        if logs.contains("model=\"frontier-large\"") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let premium: Vec<&str> = logs
        .lines()
        .filter(|line| line.contains("model=\"frontier-large\""))
        .collect();
    assert_eq!(premium.len(), 1, "one premium request: {logs}");
    for claim in [
        "token_present=true".to_owned(),
        format!("iss={ISSUER:?}"),
        "aud=\"premium\"".to_owned(),
        format!("sub={caller_subject:?}"),
        "azp=\"agw-plus-gateway\"".to_owned(),
    ] {
        assert!(
            premium[0].contains(&claim),
            "the premium server's token has {claim}: {}",
            premium[0]
        );
    }
    let general: Vec<&str> = logs
        .lines()
        .filter(|line| line.contains("model=\"general-"))
        .collect();
    assert!(!general.is_empty(), "the general group was used: {logs}");
    assert!(
        general
            .iter()
            .all(|line| line.contains("token_present=false")),
        "the general group, without token exchange, receives no token: {logs}"
    );

    let infer = json!({"inputs": [{
        "name": "input-0", "shape": [3], "datatype": "FP32", "data": [1.5, 2.0, -0.25],
    }]});
    let (status, body) = post(gateway, "/v2/models/fraud-detector/infer", &alice, infer).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "alice runs the KServe model: {body}"
    );
    let answer: Value = serde_json::from_str(&body).expect("a JSON answer");
    let reported = &answer["parameters"];
    assert_eq!(reported["token_present"], true, "{body}");
    assert_eq!(reported["token_iss"], ISSUER, "{body}");
    assert_eq!(reported["token_aud"], "kserve-fraud-primary", "{body}");
    assert_eq!(reported["token_sub"], caller_subject, "{body}");
    assert_eq!(reported["token_azp"], "agw-plus-gateway", "{body}");
}

/// The model list through the running stack, then a search for secrets. alice (team
/// ml-platform, researcher) sees every model, and dave and the API key (both team support, no
/// role) only the general ones: the example Cedar rules decide, and chat and KServe models are
/// filtered alike. Each list leaves a
/// gateway record and a list record with the same request id.
///
/// Then no credential the test used (`credentials`: access tokens and the API key) appears,
/// whole or as its signature, in any service's log or anywhere in the companion service's
/// database, audit log included. The messages never show a credential.
async fn model_lists_are_filtered_and_no_token_is_recorded(
    stack: &Stack,
    gateway: &str,
    credentials: &[&str],
) {
    let [alice, dave, api_key] = credentials else {
        panic!("alice's token, dave's token, and the API key");
    };
    for (who, credential, expected) in [
        (
            "alice",
            alice,
            &[
                "fraud-detector",
                "frontier-large",
                "general-chat",
                "general-embed",
            ][..],
        ),
        ("dave", dave, &["general-chat", "general-embed"][..]),
        (
            "the API key",
            api_key,
            &["general-chat", "general-embed"][..],
        ),
    ] {
        for path in ["/v1/models", "/models"] {
            let response = client()
                .get(format!("http://{gateway}{path}"))
                .bearer_auth(credential)
                .send()
                .await
                .expect("the gateway answers");
            let status = response.status();
            let body = response.text().await.expect("body");
            assert_eq!(status, StatusCode::OK, "{who} lists {path}: {body}");
            let list: Value = serde_json::from_str(&body).expect("a JSON list");
            let models: Vec<&str> = list["data"]
                .as_array()
                .expect("a list")
                .iter()
                .map(|model| model["id"].as_str().expect("an id"))
                .collect();
            assert_eq!(models, expected, "{who} lists {path}");
        }
    }
    let lists = stack.sql(
        "SELECT count(*), count(DISTINCT gateway.request_id) FROM audit_log gateway \
         JOIN audit_log list ON list.request_id = gateway.request_id \
         WHERE gateway.point = 'gateway' AND gateway.action = 'list_models' AND gateway.allowed \
           AND list.point = 'list' AND list.action = 'list' AND list.allowed \
           AND list.policy_version IS NOT NULL AND list.decision_id <> gateway.decision_id",
    );
    assert_eq!(lists.trim(), "6|6", "each list has its two records");

    let logs = stack.compose(&["logs", "--no-color"]);
    assert!(logs.status.success(), "docker compose logs runs");
    let logs = format!(
        "{}{}",
        String::from_utf8_lossy(&logs.stdout),
        String::from_utf8_lossy(&logs.stderr)
    );
    let database = stack.compose_ok(&[
        "exec",
        "-T",
        "postgres",
        "pg_dump",
        "--data-only",
        "--username",
        "companion",
        "--dbname",
        "companion",
    ]);
    assert!(
        database.contains("COPY public.audit_log"),
        "the dump holds the audit log"
    );
    for (index, credential) in credentials.iter().enumerate() {
        // A token's signature is its last part; an API key has no parts, so it is searched whole.
        let signature = credential.rsplit('.').next().unwrap_or(credential);
        assert!(
            signature.len() >= 20,
            "credential {index} is long enough to search for"
        );
        for (place, text) in [("a service's log", &logs), ("the database", &database)] {
            assert!(
                !text.contains(*credential) && !text.contains(signature),
                "credential {index} appears in {place}"
            );
        }
    }
}

/// The public key Keycloak publishes under `kid` in the demo realm's key set.
async fn keycloak_public_key(keycloak: &str, kid: &str) -> jsonwebtoken::jwk::Jwk {
    let keys: jsonwebtoken::jwk::JwkSet = client()
        .get(format!(
            "http://{keycloak}/realms/agw-plus/protocol/openid-connect/certs"
        ))
        .send()
        .await
        .expect("Keycloak answers")
        .json()
        .await
        .expect("a key set");
    keys.find(kid)
        .cloned()
        .unwrap_or_else(|| panic!("Keycloak publishes the key {kid}"))
}

/// The `aud` claim as a list: Keycloak writes a single audience as a string.
fn audiences(claims: &Value) -> Vec<String> {
    match &claims["aud"] {
        Value::String(audience) => vec![audience.clone()],
        Value::Array(list) => list
            .iter()
            .filter_map(|audience| audience.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}
