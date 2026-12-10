//! Tests of the Compose stack in `compose.yaml`, run with Docker Compose exactly as a person
//! would: from the repository root, with the example environment file `.env.example` as the
//! only setting. A test that changes the stack (another agentgateway configuration, policy files
//! of its own, an extra service) says so, and does it the way a person would: through the
//! variables `compose.yaml` reads, or a second Compose file.
//!
//! The tests that start containers build every image of the stack and take several minutes, so
//! they are ignored in the normal behaviour test run and have a CI job of their own:
//!
//! ```sh
//! cargo test -p behaviour-tests --locked --test compose -- --include-ignored --test-threads=1 \
//!     --skip rotation::keycloak_key_rotation_is_picked_up_without_a_restart
//! ```
//!
//! The key rotation test (`rotation.rs`) waits up to half an hour for the gateway to fetch
//! Keycloak's keys again, so that job skips it and a weekly workflow runs it instead.
//!
//! These are the project's end-to-end tests: real sign-ins at Keycloak, real requests through
//! agentgateway, and checks of what the callers receive, what reaches the model servers, and what
//! the companion service writes to the audit log and the spend ledger.
//!
//! Each test uses its own Compose project name, publishes its ports on free ports of 127.0.0.1
//! (so a stack a person is running is left alone), and removes its containers, networks, and
//! volumes when it ends, also when it fails. A failing test prints the last lines of every
//! service's log first.
//!
//! `AGW_PLUS_TEST_COMPOSE_FILE` names a Compose file every test reads right after `compose.yaml`.
//! The release workflow sets it to `deploy/compose/published-images.yaml`, so the tests run the
//! exact images it is about to publish instead of images built from this checkout.

mod admin;
mod budgets;
mod kserve;
mod prices;
mod rotation;

use std::path::PathBuf;
use std::process::Output;
use std::time::Duration;

use behaviour_tests::issuer::mint_with_public_key_as_secret;
use reqwest::StatusCode;
use serde_json::{Value, json};
use yaml_rust2::YamlLoader;

mod skip_paths;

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
const CLEARED_VARIABLES: [&str; 10] = [
    "POSTGRES_PASSWORD",
    "KEYCLOAK_ADMIN_PASSWORD",
    "KEYCLOAK_GATEWAY_CLIENT_SECRET",
    "AGW_PLUS_GATEWAY_CONFIG",
    "AGW_PLUS_PRICES",
    "COMPOSE_FILE",
    "COMPOSE_PROJECT_NAME",
    "COMPOSE_PROFILES",
    "COMPOSE_ENV_FILES",
    "COMPOSE_PATH_SEPARATOR",
];

/// The variable naming a Compose file every test reads after `compose.yaml`, if set (see the top
/// of this file).
const TEST_COMPOSE_FILE: &str = "AGW_PLUS_TEST_COMPOSE_FILE";

/// The forbidden settings the configuration check must refuse, each made by one edit of the
/// example agentgateway configuration: (description, text replaced, replacement, occurrence of
/// the replaced text counted from 0, the setting the refusal must name).
const FORBIDDEN: [(&str, &str, &str, usize, &str); 10] = [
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
    (
        "a price that differs from the price list",
        "rates: {input: \"0.15\"",
        "rates: {input: \"0.16\"",
        0,
        "config.modelCatalog[0].inline.providers.custom.models.general-chat.rates.input",
    ),
];

/// A test-only setting of the end-to-end scenario: the example price of the chat model,
/// and the price that replaces it, in the agentgateway configuration and in the price list. The
/// mock model server reports 11 input and 7 output tokens for every chat, so at the replacement
/// price one chat costs $1.100007, more than the example's one-dollar team budget, and a single
/// charged chat uses the budget up.
const EXAMPLE_CHAT_PRICE: &str =
    "general-chat:\n              rates: {input: \"0.15\", output: \"0.60\"}";
const TEST_CHAT_PRICE: &str =
    "general-chat:\n              rates: {input: \"100000\", output: \"1\"}";
const EXAMPLE_LISTED_CHAT_PRICE: &str =
    "[tokens.custom.general-chat]\ninput = \"0.15\"\noutput = \"0.60\"";
const TEST_LISTED_CHAT_PRICE: &str =
    "[tokens.custom.general-chat]\ninput = \"100000\"\noutput = \"1\"";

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
    write_file(project, &format!("{name}.yaml"), text)
}

/// Writes the file `file_name` in the test's directory under `target/` (see [`write_config`]).
/// Writing again replaces the contents of the same file, which a container that mounts it sees.
fn write_file(project: &str, file_name: &str, text: &str) -> PathBuf {
    let directory = repository()
        .join("target/behaviour-tests/compose")
        .join(project);
    std::fs::create_dir_all(&directory).expect("configuration directory");
    let path = directory.join(file_name);
    std::fs::write(&path, text).expect("configuration file");
    path
}

/// The example price list with `from` replaced by `to`.
fn edited_prices(from: &str, to: &str) -> String {
    let example = std::fs::read_to_string(repository().join("examples/companion/prices.toml"))
        .expect("the example price list");
    assert!(
        example.contains(from),
        "the example price list has {from:?}"
    );
    example.replacen(from, to, 1)
}

/// Stops and removes every container, network, and volume of a project, including those of
/// services that start only on request (a Compose profile).
const DOWN: [&str; 5] = ["--profile", "*", "down", "--volumes", "--remove-orphans"];

/// One Compose project of the stack. Dropping it removes everything it started.
struct Stack {
    project: String,
    /// The agentgateway configuration to use instead of the example, if any.
    gateway_config: Option<PathBuf>,
    /// A Compose file read after `compose.yaml`, changing or adding services for a test, if any.
    override_file: Option<PathBuf>,
    /// The price list to use instead of the example's, if any.
    prices: Option<PathBuf>,
}

impl Stack {
    fn new(name: &str) -> Self {
        let stack = Self {
            project: format!("agw-plus-test-{name}-{}", std::process::id()),
            gateway_config: None,
            override_file: None,
            prices: None,
        };
        // Start from a clean state, whatever an earlier interrupted run left.
        stack.compose(&["down", "--volumes", "--remove-orphans"]);
        stack
    }

    /// Runs `docker compose` for this project with the example environment file, and returns
    /// its output. The arguments are passed as a list, never through a shell.
    fn compose(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("docker compose runs")
    }

    /// Like [`Stack::compose`], with `input` on the command's standard input, so a value such as
    /// a token reaches a command inside a container without appearing in any argument list.
    fn compose_with_input(&self, args: &[&str], input: &[u8]) -> Output {
        use std::io::Write;
        let mut child = self
            .command(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("docker compose runs");
        child
            .stdin
            .take()
            .expect("standard input")
            .write_all(input)
            .expect("input written");
        child.wait_with_output().expect("docker compose finishes")
    }

    /// The `docker compose` command for this project with `args`.
    fn command(&self, args: &[&str]) -> std::process::Command {
        let root = repository();
        let mut command = std::process::Command::new("docker");
        command
            .current_dir(&root)
            .args(["compose", "--project-name", &self.project])
            .args(["--file", "compose.yaml"]);
        if let Some(file) = std::env::var_os(TEST_COMPOSE_FILE) {
            command.arg("--file").arg(file);
        }
        if let Some(file) = &self.override_file {
            command.arg("--file").arg(file);
        }
        command
            .args(["--env-file", ".env.example"])
            .args(args)
            // Free ports on 127.0.0.1, so a stack a person is running is not in the way.
            .env("AGW_PLUS_GATEWAY_PORT", "0")
            .env("AGW_PLUS_KEYCLOAK_PORT", "0")
            .env("AGW_PLUS_ADMIN_PORT", "0");
        for variable in CLEARED_VARIABLES {
            command.env_remove(variable);
        }
        if let Some(config) = &self.gateway_config {
            command.env("AGW_PLUS_GATEWAY_CONFIG", config);
        }
        if let Some(prices) = &self.prices {
            command.env("AGW_PLUS_PRICES", prices);
        }
        command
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

    /// The image a service of the stack runs, as Compose reads it, so a test that needs one of
    /// the stack's images uses exactly the pin in `compose.yaml`.
    fn service_image(&self, service: &str) -> String {
        let config: Value = serde_json::from_str(&self.compose_ok(&["config", "--format", "json"]))
            .expect("Compose prints its configuration as JSON");
        config["services"][service]["image"]
            .as_str()
            .unwrap_or_else(|| panic!("the service {service} names an image"))
            .to_owned()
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
        self.compose(&DOWN);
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
/// own one-shot service on the host file the stack is given, and passes the example. Only a file
/// it passes leaves the copy agentgateway would load: the example's, byte for byte, which the
/// first refusal removes.
#[test]
#[ignore = "builds the configuration check image; run with the compose CI job"]
fn the_configuration_check_refuses_each_forbidden_setting_by_name() {
    let mut stack = Stack::new("check");
    stack.compose_ok(&["build", "gateway-config-check"]);
    stack.compose_ok(&["pull", "volume-setup"]);
    // With its dependency, the service that gives the approved copy's volume to the check.
    let run = ["run", "--rm", "gateway-config-check"];

    let output = stack.compose(&run);
    assert!(
        output.status.success(),
        "the example configuration passes: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let example = std::fs::read_to_string(repository().join("examples/agentgateway/config.yaml"))
        .expect("the example configuration");
    assert_eq!(
        approved_copy(&stack).as_deref(),
        Some(example.as_str()),
        "the approved copy is the example"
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
        assert_eq!(
            approved_copy(&stack),
            None,
            "{what}: no approved copy is left"
        );
    }
}

/// Where agentgateway's container reads the copy the configuration check approved.
const APPROVED_COPY: &str = "/etc/agentgateway/approved/config.yaml";

/// The approved copy in the stack's volume, read through the volume setup service (whose image
/// has a shell), or `None` if there is none.
fn approved_copy(stack: &Stack) -> Option<String> {
    let output = stack.compose(&[
        "run",
        "--rm",
        "--no-deps",
        "-T",
        "volume-setup",
        "sh",
        "-c",
        "if [ -e /approved/config.yaml ]; then cat /approved/config.yaml; else echo none >&2; fi",
    ]);
    assert!(
        output.status.success(),
        "reading the copy: {}",
        shown(&output)
    );
    let errors = String::from_utf8_lossy(&output.stderr);
    if errors.lines().any(|line| line == "none") {
        return None;
    }
    Some(String::from_utf8(output.stdout).expect("the copy is UTF-8"))
}

/// The whole stack from a clean state, with the example environment file as the only setting:
/// it starts healthy; a forbidden setting keeps agentgateway from starting at all; the first
/// slice works end to end through the gateway (a signed-in caller reaches one chat model and one
/// KServe model, a Cedar rule allows one caller and refuses another, the one-dollar budget
/// refuses a request once a charge has used it up, and every request leaves its audit records);
/// sign-in refuses every request without a valid access token or a known API key with 401, and
/// accepts an API key; a forbidden edit of agentgateway's configuration made while the stack runs
/// never reaches agentgateway, which is not started again once the check refuses it; and
/// `docker compose down -v` leaves nothing.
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

    // The example configuration, with the chat model's test-only price (in the configuration and
    // the price list, which the configuration check compares) and a made-up API key: every
    // service becomes healthy (or, for the one-shot services, finishes successfully).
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
    stack.prices = Some(write_file(
        &stack.project,
        "prices.toml",
        &edited_prices(EXAMPLE_LISTED_CHAT_PRICE, TEST_LISTED_CHAT_PRICE),
    ));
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
    // fail here), her KServe inference call (at the example price per request, $0.000001, from
    // the price list), and her chat (more than the whole budget).
    let query = "SELECT count(*), \
                        count(*) FILTER (WHERE cost_nanos > 0), \
                        count(*) FILTER (WHERE cost_nanos > 1000000000), \
                        count(*) FILTER (WHERE cost_nanos = 1000 AND price_source = 'price_list') \
                 FROM charges";
    let mut charged = String::new();
    for _ in 0..60 {
        charged = stack.sql(query);
        if charged.trim() == "3|3|1|1" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(
        charged.trim(),
        "3|3|1|1",
        "the embedding, the inference call, and the chat are charged, the chat above one dollar"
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

    // Each charge is for the request it priced: the embedding (record 0) and the inference call
    // (record 2) at a positive cost below the budget, and the first chat (record 5) above it.
    let mut charges: Vec<String> = stack
        .sql("SELECT request_id, cost_nanos > 1000000000 FROM charges")
        .lines()
        .map(|line| line.trim().to_owned())
        .collect();
    charges.sort_unstable();
    let mut expected = vec![
        format!("{}|f", records[0][0]),
        format!("{}|f", records[2][0]),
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
    skip_paths::paths_around_the_checks_are_closed(&stack, &gateway, &keycloak).await;
    model_lists_are_filtered_and_no_token_is_recorded(&stack, &gateway, &[&alice, &dave, &api_key])
        .await;
    edits_reach_agentgateway_only_through_the_check(&stack, &configured).await;

    // `down -v` removes every container, network, and volume of the project.
    stack.compose_ok(&["down", "--volumes", "--remove-orphans"]);
    for kind in ["ps", "network", "volume"] {
        assert_eq!(stack.leftovers(kind), "", "no {kind} left");
    }
}

/// agentgateway's container: its state and when it last started, whether or not it runs.
fn gateway_started(stack: &Stack) -> String {
    let id = stack.compose_ok(&["ps", "--all", "--quiet", "agentgateway"]);
    let output = std::process::Command::new("docker")
        .args([
            "inspect",
            "--format",
            "{{.State.Status}} {{.State.StartedAt}}",
            id.trim(),
        ])
        .output()
        .expect("docker runs");
    assert!(
        output.status.success(),
        "docker inspect: {}",
        shown(&output)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// The running stack loads only a configuration the check approved. `approved` is the host file
/// the stack started with. A forbidden edit of the host file while the stack runs (a gateway
/// check that lets requests through when it fails) changes nothing: agentgateway's file stays the
/// approved copy, byte for byte, and agentgateway reloads nothing, also across
/// `docker compose restart agentgateway`, which does not run the check. Once the stack is stopped
/// and started again, the check refuses the edit and agentgateway is not started; the check has
/// removed the earlier copy, so a restart cannot bring agentgateway back with it either.
async fn edits_reach_agentgateway_only_through_the_check(stack: &Stack, approved: &str) {
    let loaded = || {
        stack.compose_ok(&[
            "exec",
            "-T",
            "agentgateway",
            "/probe/busybox",
            "cat",
            APPROVED_COPY,
        ])
    };
    let reloads = || {
        stack
            .compose_ok(&["logs", "--no-color", "agentgateway"])
            .matches("loaded config from")
            .count()
    };
    assert_eq!(loaded(), approved, "agentgateway loads the approved copy");
    let reloads_before = reloads();

    let (_, from, to, occurrence, setting) = FORBIDDEN[0];
    assert_eq!(occurrence, 0, "the first occurrence is edited");
    assert!(approved.contains(from), "the configuration has {from:?}");
    let host_file = stack
        .gateway_config
        .as_ref()
        .expect("the stack runs the test's own configuration");
    // Rewritten in place, as an editor that keeps the file does, so a mount of it sees the edit.
    std::fs::write(host_file, approved.replacen(from, to, 1)).expect("the edit is written");
    // agentgateway notices a change to the file it loads within about 3 seconds.
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(loaded(), approved, "the edit does not reach agentgateway");
    assert_eq!(reloads(), reloads_before, "agentgateway reloaded nothing");

    stack.compose_ok(&["restart", "agentgateway"]);
    let mut state = String::new();
    for _ in 0..60 {
        state = stack.compose_ok(&["ps", "--format", "{{.Health}}", "agentgateway"]);
        if state.trim() == "healthy" {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert_eq!(state.trim(), "healthy", "agentgateway restarts");
    assert_eq!(loaded(), approved, "a restart loads the approved copy");

    // Stopped and started again: the check refuses the edit, and agentgateway is not started.
    stack.compose_ok(&["stop"]);
    let stopped = gateway_started(stack);
    let output = stack.compose(&["up", "--wait", "--wait-timeout", "600"]);
    let up_output = shown(&output);
    assert!(!output.status.success(), "up refuses the edit: {up_output}");
    let check_logs = stack.compose_ok(&["logs", "--no-color", "gateway-config-check"]);
    assert!(
        check_logs.contains(setting),
        "the refusal names {setting}: {check_logs}\nup: {up_output}"
    );
    assert_eq!(
        gateway_started(stack),
        stopped,
        "agentgateway was not started: {up_output}"
    );
    assert_eq!(approved_copy(stack), None, "no approved copy is left");

    // A restart, which skips the check, finds no copy to load, and agentgateway exits.
    stack.compose_ok(&["restart", "agentgateway"]);
    let mut state = String::new();
    for _ in 0..60 {
        state = gateway_started(stack);
        if state.starts_with("exited ") && state != stopped {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(
        state.starts_with("exited ") && state != stopped,
        "agentgateway started again and stopped without an approved copy: {state}"
    );
    let gateway_logs = stack.compose_ok(&["logs", "--no-color", "agentgateway"]);
    assert!(
        gateway_logs.contains(&format!("failed to open file `{APPROVED_COPY}`")),
        "agentgateway found no configuration: {gateway_logs}"
    );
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
/// gateway record and one list record per model, shown or hidden, with the same request id.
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
        "SELECT count(*), count(DISTINCT gateway.request_id), \
                count(*) FILTER (WHERE NOT list.allowed) \
         FROM audit_log gateway \
         JOIN audit_log list ON list.request_id = gateway.request_id \
         WHERE gateway.point = 'gateway' AND gateway.action = 'list_models' AND gateway.allowed \
           AND list.point = 'list' AND list.action = 'list' AND list.model IS NOT NULL \
           AND list.policy_version IS NOT NULL AND list.policy_reason IS NOT NULL \
           AND list.decision_id <> gateway.decision_id",
    );
    // Six lists of the four models; dave and the API key each had two hidden, on both paths.
    assert_eq!(
        lists.trim(),
        "24|6|8",
        "each list has its gateway record and one record per model"
    );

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

/// Test policies, added next to the example ones. The first set takes the KServe model away
/// from no one but gives it to the support team, and takes the chat model from that team.
const SUPPORT_SWAP: &str = r#"
@id("test-support-may-not-chat")
forbid (principal in Team::"support", action == Action::"chat", resource == Model::"general-chat");

@id("test-support-may-run-fraud-detector")
permit (principal in Team::"support", action == Action::"infer", resource == Model::"fraud-detector");
"#;

/// The second set decides by server: the support team may not embed on the general group's
/// primary server, the ml-platform team may not use its fallback server, and only researchers
/// may chat with the general chat model.
const BY_SERVER: &str = r#"
@id("test-support-not-on-general-primary-for-embeddings")
forbid (principal in Team::"support", action == Action::"embeddings", resource)
when { resource has server && resource.server == "general-primary" };

@id("test-ml-platform-not-on-general-fallback")
forbid (principal in Team::"ml-platform", action, resource)
when { resource has server && resource.server == "general-fallback" };

@id("test-only-researchers-chat")
forbid (principal, action == Action::"chat", resource == Model::"general-chat")
unless { principal.roles.contains("researcher") };
"#;

/// A policy that fails validation: it reads an optional attribute without testing for it.
const INVALID: &str = r#"
@id("test-invalid")
permit (principal, action, resource) when { resource.server == "general-primary" };
"#;

/// Writes `text` as the policy file `name`, or removes the file if `text` is `None`. A new file
/// is written under another name and renamed into place, so the policy service never reads half
/// of it.
fn set_policy(directory: &std::path::Path, name: &str, text: Option<&str>) {
    let path = directory.join(name);
    match text {
        Some(text) => {
            let partial = directory.join(format!(".{name}.partial"));
            std::fs::write(&partial, text).expect("policy file");
            std::fs::rename(&partial, &path).expect("policy file in place");
        }
        None => std::fs::remove_file(&path).expect("policy file removed"),
    }
}

/// The audit records written after record `cutoff`, one line per record:
/// `request_id|point|server|team|model|allowed|status|policy_reason|policy_version`.
fn audit_since(stack: &Stack, cutoff: i64) -> Vec<Vec<String>> {
    stack
        .sql(&format!(
            "SELECT request_id, point, coalesce(server_label, '-'), coalesce(team_id, '-'), \
                    coalesce(model, '-'), allowed, status, coalesce(policy_reason, '-'), \
                    coalesce(policy_version, '-') \
             FROM audit_log WHERE id > {cutoff} ORDER BY id"
        ))
        .lines()
        .map(|line| line.split('|').map(str::to_owned).collect())
        .collect()
}

/// The id of the newest audit record, or 0.
fn last_audit_id(stack: &Stack) -> i64 {
    stack
        .sql("SELECT coalesce(max(id), 0) FROM audit_log")
        .trim()
        .parse()
        .expect("a record id")
}

/// agentgateway's container: its id, when it was created and last started, how often Docker
/// restarted it, and whether it is running. Any restart or new container changes it.
fn gateway_container_state(stack: &Stack) -> String {
    let id = stack.compose_ok(&["ps", "--quiet", "agentgateway"]);
    let output = std::process::Command::new("docker")
        .args([
            "inspect",
            "--format",
            "{{.Id}} {{.Created}} {{.State.StartedAt}} {{.RestartCount}} {{.State.Status}}",
            id.trim(),
        ])
        .output()
        .expect("docker runs");
    assert!(
        output.status.success(),
        "docker inspect: {}",
        shown(&output)
    );
    let state = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    assert!(state.ends_with(" 0 running"), "agentgateway runs: {state}");
    state
}

/// The companion service's log lines saying why the policy stage failed, one for each audit
/// record written after record `cutoff`, found by the record's request id.
async fn policy_failures(stack: &Stack, cutoff: i64) -> Vec<String> {
    let ids: Vec<String> = audit_since(stack, cutoff)
        .into_iter()
        .map(|record| record[0].clone())
        .collect();
    let mut found = Vec::new();
    for _ in 0..20 {
        let logs = stack.compose_ok(&["logs", "--no-color", "companion"]);
        found = ids
            .iter()
            .filter_map(|id| {
                logs.lines()
                    .find(|line| {
                        line.contains("a check stage failed") && line.contains(id.as_str())
                    })
                    .map(str::to_owned)
            })
            .collect();
        if found.len() == ids.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(
        found.len(),
        ids.len(),
        "a logged failure for each check: {found:?}"
    );
    found
}

/// The records of `records` without their request id and policy version, joined by spaces.
fn summary(records: &[Vec<String>]) -> Vec<String> {
    records
        .iter()
        .map(|record| record[1..8].join(" "))
        .collect()
}

/// Cedar decides who may use which model and which server, through the running stack, with the
/// example agentgateway configuration unchanged throughout:
///
/// - with the example policies, every decision they make: dave (support) may chat and embed but
///   is refused the KServe model with 403 at the gateway check, before any server; bob
///   (ml-platform) may use the premium model and carol (support, a researcher) is refused it;
///   alice and carol, researchers, may run the KServe model and bob, who is not one, is refused;
///   the model list shows carol the KServe model and not the premium one, and dave neither;
/// - a changed policy file, put in use with SIGHUP to the policy service, swaps that: dave is now
///   refused the chat model with 403 before any server and may run the KServe model; an invalid
///   policy file is refused and the previous set kept;
/// - policies that name servers: carol (support) is refused embeddings on the primary server at
///   its server check, the request never moves on to the fallback server, and the refusals do not
///   take the primary out of rotation for bob, whose next request still goes to it;
/// - with the primary chat server failing: carol's chat fails over to the fallback; alice, whose
///   team may not use the fallback, never gets an answer from it (its server check refuses her);
///   and bob, refused the chat model, is refused at the gateway check without any server check;
/// - when the policy service is slow (paused), down (stopped), or answers unclearly, every
///   request is refused with 503 at the gateway check, before any server.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds and starts the whole Compose stack; run with the compose CI job"]
async fn cedar_policies_decide_who_uses_which_model_and_server() {
    assert_compose_runs_the_pinned_agentgateway_image();
    let mut stack = Stack::new("cedar");

    // The example policies, copied where the test can change them, mounted in place of the
    // example directory; and a policy service that answers unclearly, started only on request.
    let directory = repository()
        .join("target/behaviour-tests/compose")
        .join(&stack.project);
    let policies = directory.join("policies");
    std::fs::create_dir_all(&policies).expect("policy directory");
    for entry in std::fs::read_dir(repository().join("examples/cedar/policies")).expect("examples")
    {
        let path = entry.expect("an example").path();
        std::fs::copy(&path, policies.join(path.file_name().expect("a file name")))
            .expect("copy an example policy");
    }
    // The BusyBox image the stack already pins (for its volume setup), run as a policy service
    // that answers every question unclearly.
    let busybox = stack.service_image("volume-setup");
    assert!(
        busybox.contains("busybox") && busybox.contains("@sha256:"),
        "the stack pins BusyBox by digest: {busybox}"
    );
    let unclear = "HTTP/1.1 200 OK\\r\\nContent-Type: application/json\\r\\n\
                   Content-Length: 20\\r\\nConnection: close\\r\\n\\r\\n{\\\"decision\\\":\\\"maybe\\\"}";
    let override_text = format!(
        "services:\n\
         \x20 mock-model:\n\
         \x20   environment:\n\
         \x20     MOCK_MODEL_SERVER_FAIL_FILE: /tmp/fail\n\
         \x20 cedar-pdp:\n\
         \x20   environment:\n\
         \x20     CEDAR_PDP_POLICIES: /etc/cedar-pdp/test-policies\n\
         \x20   volumes:\n\
         \x20     - type: bind\n\
         \x20       source: {policies}\n\
         \x20       target: /etc/cedar-pdp/test-policies\n\
         \x20       read_only: true\n\
         \x20 unclear-policy-service:\n\
         \x20   image: {busybox}\n\
         \x20   profiles: [unclear-policy-service]\n\
         \x20   command: [\"nc\", \"-lk\", \"-p\", \"8180\", \"-e\", \"printf\", \"{unclear}\"]\n\
         \x20   networks:\n\
         \x20     companion-private:\n\
         \x20       aliases: [cedar-pdp]\n",
        policies = policies.display(),
    );
    stack.override_file = Some(write_config(&stack.project, "override", &override_text));
    stack.build_and_pull();
    stack.compose_ok(&["up", "--wait", "--wait-timeout", "600"]);

    let gateway = stack.published("agentgateway", "3000");
    let keycloak = stack.published("keycloak", "8080");
    let gateway_config = std::fs::read(repository().join("examples/agentgateway/config.yaml"))
        .expect("the example configuration");
    let gateway_started = gateway_container_state(&stack);
    // alice and bob: team ml-platform; carol and dave: team support. alice and carol are
    // researchers.
    let alice = token(&keycloak, "alice").await;
    let bob = token(&keycloak, "bob").await;
    let carol = token(&keycloak, "carol").await;
    let dave = token(&keycloak, "dave").await;
    let chat = json!({"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]});
    let embed = json!({"model": "general-embed", "input": "Hi"});
    let premium =
        json!({"model": "frontier-large", "messages": [{"role": "user", "content": "Hi"}]});
    let infer = json!({"inputs": [{
        "name": "input-0", "shape": [3], "datatype": "FP32", "data": [1.5, 2.0, -0.25],
    }]});
    let chat_path = "/v1/chat/completions";
    let embed_path = "/v1/embeddings";
    let infer_path = "/v2/models/fraud-detector/infer";

    // The example policies, each decision of examples/cedar/README.md: everyone may use the
    // general models; only the ml-platform team may use the premium model, whatever the roles;
    // only researchers may run the KServe model, whatever the team.
    let cutoff = last_audit_id(&stack);
    for (who, token, path, body, expected) in [
        ("alice", &alice, chat_path, &chat, StatusCode::OK),
        ("alice", &alice, infer_path, &infer, StatusCode::OK),
        ("dave", &dave, chat_path, &chat, StatusCode::OK),
        ("dave", &dave, embed_path, &embed, StatusCode::OK),
        ("dave", &dave, infer_path, &infer, StatusCode::FORBIDDEN),
        ("bob", &bob, chat_path, &premium, StatusCode::OK),
        ("carol", &carol, chat_path, &premium, StatusCode::FORBIDDEN),
        ("carol", &carol, infer_path, &infer, StatusCode::OK),
        ("bob", &bob, infer_path, &infer, StatusCode::FORBIDDEN),
    ] {
        let (status, answer) = post(&gateway, path, token, body.clone()).await;
        assert_eq!(status, expected, "{who} on {path}: {answer}");
    }
    let records = audit_since(&stack, cutoff);
    assert_eq!(
        summary(&records),
        [
            "gateway - ml-platform general-chat t 200 permitted",
            "server general-primary ml-platform general-chat t 200 permitted",
            "gateway - ml-platform fraud-detector t 200 permitted",
            "server kserve-fraud-primary ml-platform fraud-detector t 200 permitted",
            "gateway - support general-chat t 200 permitted",
            "server general-primary support general-chat t 200 permitted",
            "gateway - support general-embed t 200 permitted",
            "server general-primary support general-embed t 200 permitted",
            "gateway - support fraud-detector f 403 no_permitting_policy",
            "gateway - ml-platform frontier-large t 200 permitted",
            "server premium ml-platform frontier-large t 200 permitted",
            "gateway - support frontier-large f 403 no_permitting_policy",
            "gateway - support fraud-detector t 200 permitted",
            "server kserve-fraud-primary support fraud-detector t 200 permitted",
            "gateway - ml-platform fraud-detector f 403 no_permitting_policy",
        ],
        "the example policies: {records:?}"
    );
    let example_version = records[0][8].clone();

    // The model list follows the same rules: carol, a researcher in the support team, sees the
    // KServe model but not the premium one, and dave, in the same team without the role, sees
    // neither.
    for (who, token, expected) in [
        (
            "carol",
            &carol,
            &["fraud-detector", "general-chat", "general-embed"][..],
        ),
        ("dave", &dave, &["general-chat", "general-embed"][..]),
    ] {
        let response = client()
            .get(format!("http://{gateway}/v1/models"))
            .bearer_auth(token)
            .send()
            .await
            .expect("the gateway answers");
        let status = response.status();
        let body = response.text().await.expect("body");
        assert_eq!(status, StatusCode::OK, "{who} lists the models: {body}");
        let list: Value = serde_json::from_str(&body).expect("a JSON list");
        let models: Vec<&str> = list["data"]
            .as_array()
            .expect("a list")
            .iter()
            .map(|model| model["id"].as_str().expect("an id"))
            .collect();
        assert_eq!(models, expected, "{who} lists the models");
    }

    // A changed policy file, put in use without touching agentgateway. The reload takes effect
    // once the policy service has handled the signal, so the test waits for dave's chat to be
    // refused.
    set_policy(&policies, "test.cedar", Some(SUPPORT_SWAP));
    stack.compose_ok(&["kill", "--signal", "SIGHUP", "cedar-pdp"]);
    let mut status = StatusCode::OK;
    for _ in 0..40 {
        (status, _) = post(&gateway, chat_path, &dave, chat.clone()).await;
        if status != StatusCode::OK {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the changed policies are in use"
    );
    let cutoff = last_audit_id(&stack);
    for (who, token, path, body, expected) in [
        ("dave", &dave, chat_path, &chat, StatusCode::FORBIDDEN),
        ("dave", &dave, infer_path, &infer, StatusCode::OK),
        ("alice", &alice, chat_path, &chat, StatusCode::OK),
        ("alice", &alice, infer_path, &infer, StatusCode::OK),
    ] {
        let (status, answer) = post(&gateway, path, token, body.clone()).await;
        assert_eq!(status, expected, "{who} on {path}: {answer}");
        if status == StatusCode::FORBIDDEN {
            let refusal: Value = serde_json::from_str(&answer).expect("a JSON refusal");
            assert_eq!(refusal["error"]["type"], "forbidden", "{answer}");
        }
    }
    let records = audit_since(&stack, cutoff);
    assert_eq!(
        summary(&records),
        [
            "gateway - support general-chat f 403 forbidden",
            "gateway - support fraud-detector t 200 permitted",
            "server kserve-fraud-primary support fraud-detector t 200 permitted",
            "gateway - ml-platform general-chat t 200 permitted",
            "server general-primary ml-platform general-chat t 200 permitted",
            "gateway - ml-platform fraud-detector t 200 permitted",
            "server kserve-fraud-primary ml-platform fraud-detector t 200 permitted",
        ],
        "the changed policies: {records:?}"
    );
    let changed_version = records[0][8].clone();
    assert_ne!(
        changed_version, example_version,
        "the policy version changed"
    );

    // An invalid policy file is refused, and the previous policies stay in use.
    set_policy(&policies, "test-invalid.cedar", Some(INVALID));
    stack.compose_ok(&["kill", "--signal", "SIGHUP", "cedar-pdp"]);
    let mut logs = String::new();
    for _ in 0..40 {
        logs = stack.compose_ok(&["logs", "--no-color", "cedar-pdp"]);
        if logs.contains("cannot reload the Cedar schema and policies") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        logs.contains("cannot reload the Cedar schema and policies")
            && logs.contains("test-invalid.cedar"),
        "the policy service refused the invalid file: {logs}"
    );
    let cutoff = last_audit_id(&stack);
    let (status, answer) = post(&gateway, chat_path, &dave, chat.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "still refused: {answer}");
    let (status, answer) = post(&gateway, infer_path, &dave, infer.clone()).await;
    assert_eq!(status, StatusCode::OK, "still allowed: {answer}");
    let records = audit_since(&stack, cutoff);
    assert!(
        records.iter().all(|record| record[8] == changed_version),
        "the previous policies answered: {records:?}"
    );
    set_policy(&policies, "test-invalid.cedar", None);

    // Policies that name servers.
    set_policy(&policies, "test.cedar", Some(BY_SERVER));
    stack.compose_ok(&["kill", "--signal", "SIGHUP", "cedar-pdp"]);
    let mut status = StatusCode::OK;
    for _ in 0..40 {
        (status, _) = post(&gateway, embed_path, &carol, embed.clone()).await;
        if status != StatusCode::OK {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the server policies are in use"
    );

    // carol is refused at the primary's server check, again and again; the request does not
    // move on to the fallback, and the refusals do not take the primary out of rotation: bob's
    // embedding, sent just after, is answered by the primary. Had the primary been taken out of
    // rotation, bob's request would have gone to the fallback, which his team may not use.
    let cutoff = last_audit_id(&stack);
    for _ in 0..5 {
        let (status, answer) = post(&gateway, embed_path, &carol, embed.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "carol embeds: {answer}");
        let refusal: Value = serde_json::from_str(&answer).expect("a JSON refusal");
        assert_eq!(refusal["error"]["type"], "forbidden", "{answer}");
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (status, answer) = post(&gateway, embed_path, &bob, embed.clone()).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "bob embeds on the primary: {answer}"
    );
    let records = audit_since(&stack, cutoff);
    let mut expected = [
        "gateway - support general-embed t 200 permitted",
        "server general-primary support general-embed f 403 forbidden",
    ]
    .repeat(5);
    expected.extend([
        "gateway - ml-platform general-embed t 200 permitted",
        "server general-primary ml-platform general-embed t 200 permitted",
    ]);
    assert_eq!(
        summary(&records),
        expected,
        "server refusals stay on their server: {records:?}"
    );

    // The primary chat server fails: it answers 503 while the file the test copies into it
    // exists. carol's chat fails over to the fallback; the first requests after the failure may
    // still be answered by the primary, until agentgateway has taken it out of rotation.
    let fail = directory.join("fail");
    std::fs::write(&fail, "").expect("fail file");
    let fail_source = fail.to_str().expect("a UTF-8 path");
    stack.compose_ok(&["cp", fail_source, "mock-model:/tmp/fail"]);
    let cutoff = last_audit_id(&stack);
    let mut status = StatusCode::SERVICE_UNAVAILABLE;
    for _ in 0..10 {
        (status, _) = post(&gateway, chat_path, &carol, chat.clone()).await;
        if status == StatusCode::OK {
            break;
        }
    }
    assert_eq!(status, StatusCode::OK, "carol's chat fails over");
    let records = audit_since(&stack, cutoff);
    assert_eq!(
        summary(&records).last().map(String::as_str),
        Some("server general-fallback support general-chat t 200 permitted"),
        "the fallback answered carol: {records:?}"
    );

    // alice may chat, but her team may not use the fallback: while the primary fails she gets
    // no answer, and every attempt on the fallback is refused at its server check. The fallback
    // server itself logs every request it receives, and receives none of hers.
    let fallback_requests = |stack: &Stack| {
        stack
            .compose_ok(&["logs", "--no-color", "mock-model-fallback"])
            .lines()
            .filter(|line| line.contains("model=\"general-chat\""))
            .count()
    };
    let fallback_before = fallback_requests(&stack);
    assert!(
        fallback_before > 0,
        "the fallback server logs the requests it answers, such as carol's"
    );
    let cutoff = last_audit_id(&stack);
    let mut statuses = Vec::new();
    for _ in 0..5 {
        let (status, answer) = post(&gateway, chat_path, &alice, chat.clone()).await;
        assert_ne!(
            status,
            StatusCode::OK,
            "alice never reaches the fallback: {answer}"
        );
        statuses.push(status);
    }
    let records = audit_since(&stack, cutoff);
    let fallback: Vec<String> = summary(&records)
        .into_iter()
        .filter(|record| record.starts_with("server general-fallback"))
        .collect();
    assert!(
        !fallback.is_empty()
            && fallback.iter().all(|record| {
                record == "server general-fallback ml-platform general-chat f 403 forbidden"
            }),
        "the fallback's server check refused alice: {records:?}"
    );
    assert!(
        statuses.contains(&StatusCode::FORBIDDEN),
        "alice is refused by the fallback's server check: {statuses:?}"
    );
    assert_eq!(
        fallback_requests(&stack),
        fallback_before,
        "the fallback server received none of alice's requests"
    );

    // bob may not use the chat model at all: refused at the gateway check, no server tried.
    let cutoff = last_audit_id(&stack);
    let (status, answer) = post(&gateway, chat_path, &bob, chat.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "bob may not chat: {answer}");
    let records = audit_since(&stack, cutoff);
    assert_eq!(
        summary(&records),
        ["gateway - ml-platform general-chat f 403 forbidden"],
        "bob is refused before any server: {records:?}"
    );

    // The policy service is slow (paused), down (stopped), or answers unclearly: every request
    // is refused with 503 at the gateway check, on the chat path and the KServe path, and no
    // server is tried.
    let refused_without_policy = |stack: &Stack, gateway: String, alice: String| {
        let (chat, infer) = (chat.clone(), infer.clone());
        let cutoff = last_audit_id(stack);
        async move {
            for (path, body) in [(chat_path, chat), (infer_path, infer)] {
                let (status, answer) = post(&gateway, path, &alice, body).await;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {answer}");
                let refusal: Value = serde_json::from_str(&answer).expect("a JSON refusal");
                assert_eq!(refusal["error"]["type"], "check_unavailable", "{answer}");
            }
            cutoff
        }
    };
    let expect_refused = |stack: &Stack, cutoff: i64, what: &str| {
        let records = audit_since(stack, cutoff);
        assert_eq!(
            summary(&records),
            [
                "gateway - ml-platform general-chat f 503 -",
                "gateway - ml-platform fraud-detector f 503 -",
            ],
            "{what}: {records:?}"
        );
    };
    // The companion service logs why each check failed, with the request id, so the test can
    // tell an unclear answer from no answer.
    const UNCLEAR: &str = "the policy service's answer is not a clear decision";
    stack.compose_ok(&["pause", "cedar-pdp"]);
    let cutoff = refused_without_policy(&stack, gateway.clone(), alice.clone()).await;
    expect_refused(&stack, cutoff, "a slow policy service");
    for failure in policy_failures(&stack, cutoff).await {
        assert!(!failure.contains(UNCLEAR), "no answer at all: {failure}");
    }
    stack.compose_ok(&["unpause", "cedar-pdp"]);

    stack.compose_ok(&["stop", "cedar-pdp"]);
    let cutoff = refused_without_policy(&stack, gateway.clone(), alice.clone()).await;
    expect_refused(&stack, cutoff, "a stopped policy service");
    for failure in policy_failures(&stack, cutoff).await {
        assert!(!failure.contains(UNCLEAR), "no answer at all: {failure}");
    }

    // The stand-in that answers unclearly. It keeps listening between connections (`nc -lk`
    // forks the answer for each one), so once it answers it answers every check. Until it
    // listens, checks fail as above, so the test waits until a check has been refused for its
    // answer: the companion service logged a failure, and every failure logged was the unclear
    // answer (no logged failure yet proves nothing).
    stack.compose_ok(&[
        "--profile",
        "unclear-policy-service",
        "up",
        "--detach",
        "--no-deps",
        "unclear-policy-service",
    ]);
    let mut answered = false;
    for _ in 0..40 {
        let cutoff = last_audit_id(&stack);
        post(&gateway, chat_path, &alice, chat.clone()).await;
        let failures = policy_failures(&stack, cutoff).await;
        if !failures.is_empty() && failures.iter().all(|failure| failure.contains(UNCLEAR)) {
            answered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(answered, "the stand-in policy service answers");
    let cutoff = refused_without_policy(&stack, gateway.clone(), alice.clone()).await;
    expect_refused(&stack, cutoff, "an unclear answer");
    for failure in policy_failures(&stack, cutoff).await {
        assert!(failure.contains(UNCLEAR), "an unclear answer: {failure}");
    }

    // agentgateway ran from start to end on the unchanged example configuration.
    assert_eq!(
        std::fs::read(repository().join("examples/agentgateway/config.yaml"))
            .expect("the example configuration"),
        gateway_config
    );
    assert_eq!(
        gateway_container_state(&stack),
        gateway_started,
        "agentgateway was not restarted or recreated"
    );

    stack.compose_ok(&DOWN);
    for kind in ["ps", "network", "volume"] {
        assert_eq!(stack.leftovers(kind), "", "no {kind} left");
    }
}
