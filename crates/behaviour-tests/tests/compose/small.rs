//! The small deployment of `deploy/small`: one companion, one agentgateway for models and tools,
//! API keys and no identity provider. The test copies what a newcomer uses into a directory of
//! its own and follows the guide there: every command of `deploy/small/README.md` is taken from
//! the guide and run with bash, and every file change it shows is made from the guide's own text.
//! Only what the test must change is changed: published ports, the addresses of the model, KServe
//! and tool servers, and the live voice provider, which all point at the project's test servers.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use yaml_rust2::{Yaml, YamlLoader};

use crate::admin::browser::Browser;
use crate::admin::{api, encoded, send};
use crate::sign_in::{PUBLIC, browser, sign_in_with_key};
use crate::{CLEARED_VARIABLES, client, provider, repository, shown};

/// The guide whose commands the test runs.
const GUIDE: &str = "deploy/small/README.md";

/// The files a newcomer's checkout needs to run the small deployment.
const FILES: [&str; 6] = [
    "deploy/small/compose.yaml",
    "deploy/small/gateway.yaml",
    "deploy/small/.env.example",
    "deploy/small/certs/.gitignore",
    "deploy/small/cedar/policies/keys.cedar",
    "deploy/compose/otel-collector.yaml",
];

/// The schema of the access rules, which the deployment shares with the examples.
const SCHEMA: &str = "examples/cedar/schema.cedarschema";

/// The host name the guide gives the deployment when it serves HTTPS.
const HOST: &str = "gateway.example.com";

/// The fenced blocks of the guide, each named by the comment above it.
struct Guide {
    blocks: BTreeMap<String, (String, String)>,
    used: BTreeSet<String>,
}

impl Guide {
    /// Reads the guide. A fenced block without a name fails, so that none goes untested.
    fn read() -> Self {
        let text = std::fs::read_to_string(repository().join(GUIDE)).expect("the guide");
        let mut blocks = BTreeMap::new();
        let mut name = None;
        let mut lines = text.lines();
        while let Some(line) = lines.next() {
            let trimmed = line.trim_start();
            if let Some(found) = trimmed
                .strip_prefix("<!-- test: ")
                .and_then(|rest| rest.strip_suffix(" -->"))
            {
                name = Some(found.to_owned());
                continue;
            }
            let Some(language) = trimmed.strip_prefix("```") else {
                if !trimmed.is_empty() {
                    name = None;
                }
                continue;
            };
            let indent = line.len() - trimmed.len();
            let name = name
                .take()
                .unwrap_or_else(|| panic!("a block of the guide has no test name: {line}"));
            let mut body = String::new();
            loop {
                let line = lines.next().expect("the block is closed");
                if line.trim_start() == "```" {
                    break;
                }
                body.push_str(line.get(indent..).unwrap_or_default());
                body.push('\n');
            }
            let block = (language.to_owned(), body);
            assert!(
                blocks.insert(name.clone(), block).is_none(),
                "two blocks named {name}"
            );
        }
        Self {
            blocks,
            used: BTreeSet::new(),
        }
    }

    /// The text of the block `name`, written in `language`.
    fn block(&mut self, name: &str, language: &str) -> String {
        let (found, body) = self
            .blocks
            .get(name)
            .unwrap_or_else(|| panic!("the guide has no block named {name}"));
        assert_eq!(found, language, "the language of {name}");
        self.used.insert(name.to_owned());
        body.clone()
    }

    fn assert_all_used(&self) {
        let unused: Vec<&String> = self
            .blocks
            .keys()
            .filter(|name| !self.used.contains(*name))
            .collect();
        assert!(unused.is_empty(), "blocks the test never used: {unused:?}");
    }
}

/// The copy of the deployment the test runs, and the Compose project it starts.
struct Deployment {
    project: String,
    tree: PathBuf,
    guide: Guide,
    /// The addresses in the guide's commands, and the ones the test publishes instead.
    addresses: Vec<(String, String)>,
}

impl Deployment {
    fn new() -> Self {
        let project = format!("agw-plus-test-small-{}", std::process::id());
        let tree = repository()
            .join("target/behaviour-tests/compose")
            .join(&project)
            .join("tree");
        if tree.exists() {
            std::fs::remove_dir_all(&tree).expect("an earlier copy is removed");
        }
        for file in FILES.iter().chain(&[SCHEMA]) {
            let to = tree.join(file);
            std::fs::create_dir_all(to.parent().expect("a directory")).expect("a directory");
            std::fs::copy(repository().join(file), to).expect("a file of the checkout");
        }
        Self {
            project,
            tree,
            guide: Guide::read(),
            addresses: Vec::new(),
        }
    }

    fn folder(&self) -> PathBuf {
        self.tree.join("deploy/small")
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.folder().join(file)).expect("a file of the deployment")
    }

    fn write(&self, file: &str, text: &str) {
        std::fs::write(self.folder().join(file), text).expect("a file of the deployment");
    }

    /// Changes `from`, which the file must hold exactly once, to `to`.
    fn change(&self, file: &str, from: &str, to: &str) {
        let text = self.read(file);
        assert_eq!(text.matches(from).count(), 1, "{from:?} in {file}");
        self.write(file, &text.replace(from, to));
    }

    /// Sets `name` in the environment file, as a person editing it does.
    fn set(&self, name: &str, value: &str) {
        let mut found = false;
        let mut text: String = self
            .read(".env")
            .lines()
            .map(|line| {
                if line.split_once('=').is_some_and(|(key, _)| key == name) {
                    found = true;
                    format!("{name}={value}\n")
                } else {
                    format!("{line}\n")
                }
            })
            .collect();
        if !found {
            text.push_str(&format!("{name}={value}\n"));
        }
        self.write(".env", &text);
    }

    /// Adds the `NAME=value` lines of an environment block to the environment file.
    fn add_settings(&self, lines: &str) {
        for line in lines.lines() {
            let (name, value) = line.split_once('=').expect("NAME=value");
            self.set(name, value);
        }
    }

    /// `command`, seeing no setting of whoever runs the test: only the deployment's files.
    fn isolate(&self, command: &mut Command) {
        for (name, _) in std::env::vars_os() {
            let text = name.to_string_lossy();
            if text.starts_with("AGW_PLUS_")
                || text.starts_with("COMPANION_")
                || text.ends_with("_API_KEY")
            {
                command.env_remove(&name);
            }
        }
        for name in CLEARED_VARIABLES {
            command.env_remove(name);
        }
        command.env("COMPOSE_PROJECT_NAME", &self.project).env(
            "COMPOSE_FILE",
            format!(
                "{}:{}",
                self.folder().join("compose.yaml").display(),
                self.tree.join("test-servers.yaml").display()
            ),
        );
    }

    fn output(&self, mut command: Command, input: &str) -> Output {
        self.isolate(&mut command);
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the command starts");
        // A command that reads nothing may end before the input is written.
        let _ = child
            .stdin
            .take()
            .expect("standard input")
            .write_all(input.as_bytes());
        child.wait_with_output().expect("the command ends")
    }

    /// Runs `docker compose` in the deployment's folder, for what the test itself asks.
    fn compose(&self, args: &[&str]) -> Output {
        let mut command = Command::new("docker");
        command.current_dir(self.folder()).arg("compose").args(args);
        self.output(command, "")
    }

    fn compose_ok(&self, args: &[&str]) -> String {
        let output = self.compose(args);
        assert!(
            output.status.success(),
            "docker compose {args:?} failed: {}",
            shown(&output)
        );
        String::from_utf8(output.stdout).expect("text")
    }

    /// The script of the guide's command `name`, with the test's published addresses.
    fn script(&mut self, name: &str) -> String {
        let mut script = self.guide.block(name, "sh");
        for (written, published) in &self.addresses {
            script = script.replace(written, published);
        }
        script
    }

    /// Runs `script` in `directory` with bash. The script is the guide's own text; `input` is
    /// what a person types.
    fn bash(&self, directory: &Path, script: &str, input: &str) -> Output {
        let mut command = Command::new("bash");
        command
            .current_dir(directory)
            .args(["-euo", "pipefail", "-c", script]);
        self.output(command, input)
    }

    /// Runs the guide's command `name`, which has to succeed, and returns what it printed. No
    /// failure shows the output of a command that prints a key.
    fn run(&mut self, name: &str) -> String {
        let script = self.script(name);
        let directory = self.folder();
        let output = self.bash(&directory, &script, "");
        let secret = name == "admin-key";
        assert!(
            output.status.success(),
            "the guide's command {name} failed: {}",
            if secret {
                String::from_utf8_lossy(&output.stderr).into_owned()
            } else {
                shown(&output)
            }
        );
        String::from_utf8(output.stdout).expect("text")
    }

    /// Runs the guide's command `name` as a person who pastes it does: in a shell that goes on
    /// after a failure, so the command itself has to stop.
    fn paste(&mut self, name: &str) -> Output {
        let script = self.script(name);
        let mut command = Command::new("bash");
        command
            .current_dir(self.folder())
            .args(["--noprofile", "--norc"]);
        self.output(command, &script)
    }

    /// When the container of `service`, which has to be running, was last started.
    fn started(&self, service: &str) -> String {
        let id = self.compose_ok(&["ps", "--quiet", service]);
        let output = Command::new("docker")
            .args(["inspect", "--format", "{{.State.StartedAt}}", id.trim()])
            .output()
            .expect("docker inspect runs");
        assert!(output.status.success(), "{}", shown(&output));
        String::from_utf8(output.stdout).expect("text")
    }

    /// Runs the guide's command `name` after the one that reads a key, typing `key`.
    fn try_with_key(&mut self, name: &str, key: &str) -> Output {
        let script = format!("{}{}", self.script("read-key"), self.script(name));
        let directory = self.folder();
        self.bash(&directory, &script, &format!("{key}\n"))
    }

    fn with_key(&mut self, name: &str, key: &str) -> String {
        let output = self.try_with_key(name, key);
        assert!(
            output.status.success(),
            "the guide's command {name} failed: {}",
            shown(&output)
        );
        String::from_utf8(output.stdout).expect("text")
    }

    /// The address on this computer of a port of a service.
    fn published(&self, service: &str, port: &str) -> String {
        self.compose_ok(&["port", service, port]).trim().to_owned()
    }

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

    /// Runs `query` until it answers `expected`, for up to 30 seconds.
    async fn sql_until(&self, query: &str, expected: &str) {
        let mut answer = String::new();
        for _ in 0..60 {
            answer = self.sql(query);
            if answer.trim() == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        panic!("{query}: expected {expected}, got {answer}");
    }
}

impl Drop for Deployment {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let logs = self.compose(&["logs", "--no-color", "--tail", "200"]);
            eprintln!(
                "logs of {}:\n{}",
                self.project,
                String::from_utf8_lossy(&logs.stdout)
            );
        }
        self.compose(&["--profile", "*", "down", "--volumes", "--remove-orphans"]);
        // Only test files live there; a failure to remove them leaves clutter, nothing else.
        if let Some(directory) = self.tree.parent() {
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

/// A free port of this computer, for a port the deployment publishes: outside the ranges that
/// connections and Docker take their ports from, so it stays free while a container is made again.
fn free_port() -> u16 {
    for _ in 0..100 {
        let mut bytes = [0u8; 2];
        getrandom::fill(&mut bytes).expect("random bytes");
        let port = 20_000 + u16::from_le_bytes(bytes) % 10_000;
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    panic!("no free port");
}

/// The test's Compose file, read after the deployment's: the model, KServe and tool servers the
/// guide's placeholders are pointed at, and a browser in the gateway's network.
fn test_servers() -> String {
    let root = serde_json::to_string(&repository()).expect("a path");
    let server = |service: &str, image: &str, dockerfile: &str| {
        format!(
            "  {service}:\n\
             \x20   image: {image}:local\n\
             \x20   pull_policy: never\n\
             \x20   build: {{context: {root}, dockerfile: {dockerfile}}}\n\
             \x20   networks: [servers]\n"
        )
    };
    format!(
        "services:\n{}{}{}\
         \x20 browser:\n\
         \x20   image: {browser}\n\
         \x20   profiles: [browser]\n\
         \x20   shm_size: 2gb\n\
         \x20   environment: {{SE_START_VNC: \"false\", SE_OFFLINE: \"true\", VIDEO_READY_PORT: \"9099\"}}\n\
         \x20   network_mode: \"service:agentgateway\"\n\
         \x20 agentgateway:\n\
         \x20   networks: {{servers: {{}}}}\n\
         \x20   ports: [\"127.0.0.1:0:4444\"]\n\
         \x20   extra_hosts: [\"{HOST}:127.0.0.1\"]\n\
         networks:\n\
         \x20 servers: {{internal: true}}\n",
        server(
            "mock-model",
            "agw-plus-mock-model-server",
            "examples/mock-model-server/Dockerfile"
        ),
        server(
            "kserve-model",
            "agw-plus-kserve-model",
            "examples/kserve-model/Dockerfile"
        ),
        server(
            "memory-mcp",
            "agw-plus-memory-server",
            "examples/mcp/memory-server/Dockerfile"
        ),
        browser = include_str!("../../../../deploy/browser-test.image").trim(),
    )
}

/// The images of the companion service and the access rule service: those CI and the publish
/// workflow name, or ones built from this checkout.
fn service_images() -> (String, String) {
    let named = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    if let (Some(companion), Some(cedar)) = (
        named("AGW_PLUS_COMPANION_IMAGE"),
        named("AGW_PLUS_CEDAR_PDP_IMAGE"),
    ) {
        return (companion, cedar);
    }
    let output = Command::new("docker")
        .current_dir(repository())
        .args(["compose", "--env-file", ".env.example", "build"])
        .args(["companion-1", "cedar-pdp"])
        .output()
        .expect("docker compose runs");
    assert!(output.status.success(), "{}", shown(&output));
    (
        "agw-plus-companion:local".to_owned(),
        "agw-plus-cedar-pdp:local".to_owned(),
    )
}

/// Who may read and write the file at `path`.
fn mode(path: &Path) -> u32 {
    let file = std::fs::metadata(path).expect("the file");
    file.permissions().mode() & 0o777
}

/// Copies the settings file as the guide says and fills it in. Nothing starts while a required
/// value is missing, and the message names it; the example has no value to fall back on.
fn settings(deployment: &mut Deployment) {
    let script = deployment.script("copy-settings");
    let tree = deployment.tree.clone();
    let output = deployment.bash(&tree, &script, "");
    assert!(output.status.success(), "{}", shown(&output));
    // The settings file is private when it is made, and one that was not is made so.
    let env = deployment.folder().join(".env");
    assert_eq!(mode(&env), 0o600);
    std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o644)).expect("a mode");
    let again = deployment.bash(&tree, &script, "");
    assert!(again.status.success(), "{}", shown(&again));
    assert_eq!(mode(&env), 0o600);
    std::fs::write(tree.join("test-servers.yaml"), test_servers()).expect("the test's file");

    let (companion, cedar) = service_images();
    let password = deployment.run("password").trim().to_owned();
    assert!(password.len() == 64 && password.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let required = [
        ("POSTGRES_PASSWORD", password.as_str()),
        ("AGW_PLUS_COMPANION_IMAGE", companion.as_str()),
        ("AGW_PLUS_CEDAR_PDP_IMAGE", cedar.as_str()),
    ];
    for (missing, _) in required {
        let example = deployment.read(".env.example");
        assert!(
            example.lines().any(|line| line == format!("{missing}=")),
            "{missing} has no default"
        );
        for (name, value) in required {
            deployment.set(name, if name == missing { "" } else { value });
        }
        let refused = deployment.compose(&["up", "--wait"]);
        let message = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert!(
            !refused.status.success() && message.contains(missing),
            "without {missing}: {message}"
        );
    }
    for (name, value) in required {
        deployment.set(name, value);
    }

    for (name, written) in [
        ("AGW_PLUS_GATEWAY_PORT", "3000"),
        ("AGW_PLUS_MCP_PORT", "3100"),
        ("AGW_PLUS_ADMIN_PORT", "9200"),
    ] {
        let port = free_port().to_string();
        deployment.set(name, &port);
        for host in ["127.0.0.1", HOST] {
            deployment
                .addresses
                .push((format!("{host}:{written}"), format!("{host}:{port}")));
        }
    }
    deployment.set("AGW_PLUS_VOICE_PREFIX", "10.213.79");
}

/// Adds the model server, the KServe server and the MCP server to the gateway file from the
/// guide's text, gives the MCP server a stored key from the environment file, points their
/// addresses and live voice at the test servers, and applies the changes as the guide says.
fn add_servers(deployment: &mut Deployment) {
    let local = deployment.guide.block("local-provider", "yaml");
    let kserve = deployment.guide.block("kserve-provider", "yaml");
    let tools = deployment.guide.block("mcp-server", "yaml");
    let replaced = |text: &str, from: &str, to: &str| {
        assert_eq!(text.matches(from).count(), 1, "{from} in the guide");
        text.replace(from, to)
    };
    let local = replaced(&local, "my-model-server.example:8000", "mock-model:8000");
    let kserve = replaced(
        &kserve,
        "my-kserve-server.example:8080",
        "kserve-model:8080",
    );
    let tools = replaced(&tools, "my-mcp-server.example:3001", "memory-mcp:3001");

    // The test's tool server is on a private network and speaks plain HTTP, so it can show only
    // that the key in the environment file reaches the gateway, which does not start without it.
    deployment.set("MY_SERVER_KEY", "a-key-for-the-test-server");
    let tools = format!("{tools}        policies: {{backendAuth: {{key: \"$MY_SERVER_KEY\"}}}}\n");

    deployment.change("gateway.yaml", "      targets: []\n", &tools);
    let gateway = deployment.read("gateway.yaml");
    deployment.write("gateway.yaml", &format!("{gateway}\n{local}\n{kserve}"));
    // The test's realtime provider is the mock model server, over plain HTTP.
    deployment.change(
        "gateway.yaml",
        "    urlRewrite:\n      authority: {full: api.openai.com}\n    backendAuth: {key: \"$OPENAI_API_KEY\"}\n    backendTLS: {}\n  backends:\n  - host: api.openai.com:443\n",
        "    backendAuth: {key: \"$OPENAI_API_KEY\"}\n  backends:\n  - host: mock-model:8000\n",
    );
    deployment.run("apply-gateway");
}

/// The status of a chat with `key`, and the answer.
async fn chat(gateway: &str, key: &str) -> (StatusCode, String) {
    let response = client()
        .post(format!("http://{gateway}/v1/chat/completions"))
        .bearer_auth(key)
        .json(&json!({"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]}))
        .send()
        .await
        .expect("the gateway answers");
    let status = response.status();
    (status, response.text().await.expect("a body"))
}

/// The status of a KServe inference with `key`.
async fn infer(gateway: &str, key: &str) -> StatusCode {
    client()
        .post(format!("http://{gateway}/v2/models/fraud-detector/infer"))
        .bearer_auth(key)
        .json(&json!({"inputs": [{
            "name": "input-0", "shape": [3], "datatype": "FP32", "data": [1.5, 2.0, -0.25],
        }]}))
        .send()
        .await
        .expect("the gateway answers")
        .status()
}

/// An MCP request with `key`: the answer's JSON, from a plain or an event stream body.
async fn mcp(tools: &str, key: &str, method: &str, params: Value) -> Value {
    let response = client()
        .post(format!("http://{tools}/mcp"))
        .bearer_auth(key)
        .header("accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .send()
        .await
        .expect("the gateway answers");
    assert_eq!(response.status(), StatusCode::OK, "{method}");
    let body = response.text().await.expect("a body");
    let data = body
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .unwrap_or(&body);
    serde_json::from_str(data).unwrap_or_else(|_| panic!("{method} answered {body}"))
}

/// The names of the tools `key` is shown.
async fn tool_names(tools: &str, key: &str) -> Vec<String> {
    let answer = mcp(tools, key, "tools/list", json!({})).await;
    answer["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("tools: {answer}"))
        .iter()
        .map(|tool| tool["name"].as_str().expect("a name").to_owned())
        .collect()
}

/// One live voice session with `key`: opened, one response asked for and received, and closed.
async fn live_voice(gateway: &str, key: &str) {
    let mut request = format!("ws://{gateway}/v1/realtime?model=general-chat")
        .into_client_request()
        .expect("a request");
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {key}").parse().expect("a header"),
    );
    let (mut socket, _) = tokio_tungstenite::connect_async(request)
        .await
        .expect("the live voice session opens");
    socket
        .send(Message::text(r#"{"type":"response.create"}"#))
        .await
        .expect("a message is sent");
    tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(message) = socket.next().await {
            let message = message.expect("a message");
            if message
                .to_text()
                .is_ok_and(|text| text.contains("response.done"))
            {
                return;
            }
        }
        panic!("the session ended without a response");
    })
    .await
    .expect("a response in time");
    socket.close(None).await.expect("the session closes");
}

/// Registers the models, routes and prices with the admin key, leaving the approval to the
/// dashboard.
async fn register_models(admin: &str, key: &str) {
    for group in ["local", "kserve"] {
        api(
            admin,
            key,
            "POST",
            "/model-groups",
            Some(json!({"name": group})),
            StatusCode::CREATED,
        )
        .await;
    }
    for (model, group, kinds) in [
        ("general-chat", "local", json!(["input_text", "output"])),
        ("fraud-detector", "kserve", json!(["requests"])),
    ] {
        api(
            admin,
            key,
            "POST",
            "/models",
            Some(json!({"name": model, "group": group, "usage_kinds": kinds})),
            StatusCode::CREATED,
        )
        .await;
    }
    let tokens = json!([{"kind": "input_text", "rate": "1"}, {"kind": "output", "rate": "1"}]);
    for (model, label, rates) in [
        ("general-chat", "local", tokens.clone()),
        ("general-chat", "realtime", tokens),
        (
            "fraud-detector",
            "kserve",
            json!([{"kind": "requests", "rate": "0.1"}]),
        ),
    ] {
        api(
            admin,
            key,
            "POST",
            &format!("/models/{model}/routes"),
            Some(json!({"server_label": label, "upstream_provider": "custom"})),
            StatusCode::CREATED,
        )
        .await;
        let routes = api(
            admin,
            key,
            "GET",
            &format!("/models/{model}"),
            None,
            StatusCode::OK,
        )
        .await;
        let route = routes["routes"]
            .as_array()
            .expect("routes")
            .iter()
            .find(|route| route["server_label"] == label)
            .expect("the route")["id"]
            .as_i64()
            .expect("an id");
        api(
            admin,
            key,
            "POST",
            &format!("/provider-routes/{route}/prices"),
            Some(json!({"rates": rates})),
            StatusCode::CREATED,
        )
        .await;
    }
    // A price takes effect two seconds after it is saved.
    tokio::time::sleep(Duration::from_secs(3)).await;
}

/// How many steps of the dashboard's first-run list are still to do.
async fn to_do(page: &Browser) -> Value {
    page.script(
        "return [...document.querySelectorAll('main section[aria-label=\"Get started\"] li')] \
         .filter(step => step.innerText.includes('To do')).length;",
        json!([]),
    )
    .await
}

/// Signs in with the admin key, approves the models and creates a key with a budget and no team
/// that may use models and tools, all in the dashboard. Returns the key's secret. The first-run
/// list shows what is left and goes when it is done.
async fn first_key(deployment: &Deployment, page: &Browser, admin: &str, key: &str) -> String {
    page.go(&format!("{PUBLIC}/dashboard")).await;
    sign_in_with_key(page, key).await;
    page.post("/window/rect", json!({"width": 1440, "height": 1080}))
        .await;
    page.screen("small-overview-new", "overview", "Overview")
        .await;
    page.contains("Get started").await;
    assert_eq!(to_do(page).await, 3);

    register_models(admin, key).await;
    page.screen("small-models", "models", "Models").await;
    for model in ["general-chat", "fraud-detector"] {
        // The page loads again after a change.
        page.contains("Registry").await;
        page.click(&format!(
            "//tr[contains(.,'{model}')]//button[text()='Approve']"
        ))
        .await;
        page.save("Model approved.").await;
    }
    deployment
        .sql_until("SELECT count(*) FROM models WHERE status = 'approved'", "2")
        .await;
    page.screen("small-overview-priced", "overview", "Overview")
        .await;
    page.contains("Get started").await;
    assert_eq!(to_do(page).await, 1);

    page.screen("small-people", "people", "People and teams")
        .await;
    page.click("//button[@id='new-key']").await;
    page.dialog("New API key").await;
    page.type_into("//dialog//input[@name='name']", "app").await;
    page.click("//dialog//select[@name='period']/option[@value='day']")
        .await;
    page.type_into("//dialog//input[@name='limit']", "0.25")
        .await;
    page.click("//dialog//input[@name='tool_access']").await;
    page.click("//dialog//button[@type='submit']").await;
    page.dialog("shown once").await;
    let secret = page
        .script(
            "return document.querySelector('#secret-dialog input.secret').value;",
            json!([]),
        )
        .await;
    let secret = secret.as_str().expect("a secret").to_owned();
    page.click("//dialog[@id='secret-dialog']//button[@data-done]")
        .await;
    page.heading("key:app").await;

    let made = api(admin, key, "GET", "/keys/app", None, StatusCode::OK).await;
    assert_eq!(made["team"], Value::Null, "the key has no team");
    assert_eq!(made["model_access"], true);
    assert_eq!(made["tool_access"], true);
    let budgets = api(
        admin,
        key,
        "GET",
        &format!("/budgets?owner=user&owner_id={}", encoded("key:app")),
        None,
        StatusCode::OK,
    )
    .await;
    assert_eq!(budgets["items"][0]["period"], "day", "{budgets}");

    page.screen("small-overview-done", "overview", "Overview")
        .await;
    page.contains("Needs attention").await;
    assert_eq!(
        page.script(
            "return document.querySelector('main section[aria-label=\"Get started\"]') === null;",
            json!([])
        )
        .await,
        true,
        "the list goes when everything is done"
    );

    // A blocked key does not work, so the list asks for a key again until it is unblocked.
    for (change, steps) in [("block", 1), ("unblock", 0)] {
        let made = api(admin, key, "GET", "/keys/app", None, StatusCode::OK).await;
        api(
            admin,
            key,
            "POST",
            &format!("/users/{}/{change}", encoded("key:app")),
            Some(json!({"version": made["block_version"]})),
            StatusCode::OK,
        )
        .await;
        page.screen("small-people-again", "people", "People and teams")
            .await;
        page.screen("small-overview-again", "overview", "Overview")
            .await;
        page.contains("Needs attention").await;
        assert_eq!(to_do(page).await, steps, "after {change}");
    }
    secret
}

/// An approved model whose route has no price is flagged, saying that its use counts against no
/// budget, and the first-run list asks for the price again.
async fn flag_unpriced(page: &Browser, admin: &str, key: &str) {
    api(
        admin,
        key,
        "POST",
        "/models",
        Some(json!({"name": "unpriced-model", "group": "local"})),
        StatusCode::CREATED,
    )
    .await;
    api(
        admin,
        key,
        "POST",
        "/models/unpriced-model/routes",
        Some(json!({"server_label": "local", "upstream_provider": "custom"})),
        StatusCode::CREATED,
    )
    .await;
    let model = api(
        admin,
        key,
        "GET",
        "/models/unpriced-model",
        None,
        StatusCode::OK,
    )
    .await;
    api(
        admin,
        key,
        "POST",
        "/models/unpriced-model/approve",
        Some(json!({"version": model["version"]})),
        StatusCode::OK,
    )
    .await;
    // Each instance reads the change within a second.
    tokio::time::sleep(Duration::from_secs(2)).await;
    page.screen("small-models-unpriced", "models", "Models")
        .await;
    page.contains("no price").await;
    page.contains("never counts against a budget").await;
    page.screen("small-overview-unpriced", "overview", "Overview")
        .await;
    page.contains("unpriced use never counts against a budget")
        .await;
    assert_eq!(to_do(page).await, 1);
}

/// Uses the key for chat, KServe, live voice and a tool, with the guide's commands where it has
/// them.
async fn use_key(deployment: &mut Deployment, gateway: &str, tools: &str, secret: &str) {
    let answer = deployment.with_key("chat", secret);
    assert!(answer.contains("\"choices\""), "{answer}");
    let answer = deployment.with_key("infer", secret);
    assert!(answer.contains("fraud-score"), "{answer}");
    live_voice(gateway, secret).await;
    let answer = deployment.with_key("list-tools", secret);
    assert!(answer.contains("notes_read_graph"), "{answer}");
    let answer = mcp(
        tools,
        secret,
        "tools/call",
        json!({"name": "notes_read_graph", "arguments": {}}),
    )
    .await;
    assert!(
        answer["result"].is_object() && answer["result"]["isError"] != true,
        "{answer}"
    );
    // The chat, the inference and the live voice response are charged to the key, which has no
    // team.
    deployment
        .sql_until(
            "SELECT count(*), count(*) FILTER (WHERE cost_nanos > 0) FROM charges \
             WHERE user_id = 'key:app'",
            "3|3",
        )
        .await;
}

/// Uses up the key's budget, moves it into a team and revokes it, the last two in the dashboard.
async fn end_key(deployment: &Deployment, page: &Browser, gateway: &str, secret: &str) {
    let mut status = StatusCode::OK;
    for _ in 0..20 {
        status = infer(gateway, secret).await;
        if status != StatusCode::OK {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "the budget is used up"
    );
    let (status, body) = chat(gateway, secret).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(body.contains("budget_exceeded"), "{body}");

    page.screen("small-teams", "people", "People and teams")
        .await;
    page.click("//button[@id='new-team']").await;
    page.type_into("//dialog//input[@name='id']", "research")
        .await;
    page.save("Created the team research.").await;
    page.screen("small-key", "people/key/app", "key:app").await;
    page.click("//button[@data-key='move']").await;
    page.click("//dialog//select[@name='team']/option[@value='research']")
        .await;
    page.save("Moved key:app to research.").await;
    // The key keeps its own budget, so it is still used up, and its requests now count toward
    // the team.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let (status, body) = chat(gateway, secret).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    deployment
        .sql_until(
            "SELECT team_id FROM audit_log WHERE user_id = 'key:app' ORDER BY id DESC LIMIT 1",
            "research",
        )
        .await;

    page.click("//button[@data-key='revoke']").await;
    page.save("Revoked key:app.").await;
    let mut status = StatusCode::OK;
    for _ in 0..20 {
        status = chat(gateway, secret).await.0;
        if status == StatusCode::UNAUTHORIZED {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the revoked key");
}

/// A key for models and tools made with the admin key, for what follows the first one.
async fn spare_key(admin: &str, key: &str) -> String {
    let made = api(
        admin,
        key,
        "POST",
        "/keys",
        Some(json!({"name": "spare", "tool_access": true})),
        StatusCode::CREATED,
    )
    .await;
    made["secret"].as_str().expect("a secret").to_owned()
}

/// A rule of the guide's narrows what every key may do, once the service has read it.
async fn narrow_the_rules(deployment: &mut Deployment, tools: &str, secret: &str) {
    let before = tool_names(tools, secret).await;
    assert!(
        before.iter().any(|name| name == "notes_delete_entities"),
        "{before:?}"
    );
    let rule = deployment.guide.block("forbid-rule", "cedar");
    deployment.write("cedar/policies/mine.cedar", &rule);
    deployment.run("reload-rules");
    let mut names = before;
    for _ in 0..40 {
        names = tool_names(tools, secret).await;
        if !names.iter().any(|name| name == "notes_delete_entities") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        !names.iter().any(|name| name == "notes_delete_entities"),
        "{names:?}"
    );
    assert!(names.iter().any(|name| name == "notes_read_graph"));
}

/// The second companion starts from the guide's setting, and serves while the first is stopped.
async fn second_companion(deployment: &mut Deployment, gateway: &str, secret: &str) {
    let settings = deployment.guide.block("second-companion-setting", "ini");
    deployment.add_settings(&settings);
    deployment.run("add-second-companion");
    let running = deployment.compose_ok(&["ps", "--services", "--status", "running"]);
    assert!(
        running.lines().any(|line| line == "companion-2"),
        "{running}"
    );
    deployment.compose_ok(&["stop", "companion-1"]);
    for _ in 0..5 {
        let (status, body) = chat(gateway, secret).await;
        assert_eq!(status, StatusCode::OK, "with one instance stopped: {body}");
    }
    deployment.compose_ok(&["start", "companion-1"]);
    deployment.compose_ok(&["up", "--wait"]);
}

/// A backup restores what was there when it was taken. A missing or broken backup changes
/// nothing: the database in use and the service stay as they were.
async fn backup_and_restore(
    deployment: &mut Deployment,
    admin: &str,
    key: &str,
    gateway: &str,
    secret: &str,
    revoked: &str,
) {
    deployment.run("backup");
    let file = deployment.folder().join("backup.dump");
    let backup = std::fs::read(&file).expect("the backup");
    assert!(!backup.is_empty());
    assert_eq!(mode(&file), 0o600, "it holds the audit records");
    api(
        admin,
        key,
        "POST",
        "/teams",
        Some(json!({"id": "after-backup"})),
        StatusCode::CREATED,
    )
    .await;
    let after_backup = format!("{}/teams/after-backup", companion::admin::API);
    let started = deployment.started("companion-1");
    for broken in [None, Some(&backup[..backup.len() / 2])] {
        match broken {
            None => std::fs::remove_file(&file).expect("no backup"),
            Some(half) => std::fs::write(&file, half).expect("half a backup"),
        }
        let refused = deployment.paste("restore");
        assert!(!refused.status.success(), "{}", shown(&refused));
        assert_eq!(deployment.started("companion-1"), started, "it ran on");
        let (status, answer) = send(admin, "GET", &after_backup, Some(key), None).await;
        assert_eq!(status, StatusCode::OK, "the database in use: {answer}");
        assert_eq!(chat(gateway, secret).await.0, StatusCode::OK);
    }

    std::fs::write(&file, &backup).expect("the backup again");
    let restored = deployment.paste("restore");
    assert!(restored.status.success(), "{}", shown(&restored));
    let (status, answer) = send(admin, "GET", &after_backup, Some(key), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
    assert_eq!(chat(gateway, secret).await.0, StatusCode::OK);
    assert_eq!(chat(gateway, revoked).await.0, StatusCode::UNAUTHORIZED);

    // The replaced database is kept, and another restore stops before anything until a person
    // drops it.
    let started = deployment.started("companion-1");
    assert!(!deployment.paste("restore").status.success());
    assert_eq!(deployment.started("companion-1"), started, "it ran on");
    deployment.run("drop-old-database");
    assert_eq!(
        deployment
            .sql("SELECT count(*) FROM pg_database WHERE datname LIKE 'companion%'")
            .trim(),
        "1"
    );
}

/// Runs `script` in the page until it returns something other than null or false, for up to 30
/// seconds, and returns that. A page that is still loading counts as not there yet.
async fn shown_in(page: &Browser, script: &str) -> Value {
    for _ in 0..150 {
        if let Some(value) = page.try_script(script).await
            && !(value.is_null() || value == false)
        {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("the page never showed: {script}");
}

/// HTTPS as the guide sets it up: the addresses answer over TLS only, and a browser signs in
/// with a key at the deployment's name.
async fn use_https(deployment: &mut Deployment, key: &str, secret: &str) {
    deployment.run("make-certificate");
    let line = deployment.guide.block("tls-line", "yaml");
    for (name, port) in [("admin", 9200), ("tools", 3100), ("default", 3000)] {
        let gateway = format!("  {name}:\n    port: {port}\n");
        deployment.change("gateway.yaml", &gateway, &format!("{gateway}{line}"));
    }
    let settings = deployment.guide.block("https-settings", "ini");
    deployment.add_settings(&settings);
    deployment.run("apply-https");
    let models = deployment.with_key("check-https", secret);
    assert!(models.contains("general-chat"), "{models}");
    for (service, port) in [("agentgateway", "3000"), ("agentgateway", "9200")] {
        let address = deployment.published(service, port);
        let address = address.replace("0.0.0.0", "127.0.0.1");
        let plain = client().get(format!("http://{address}/")).send().await;
        assert!(
            plain.is_err() || !plain.expect("an answer").status().is_success(),
            "plain HTTP on {port}"
        );
    }

    deployment.compose_ok(&["up", "--detach", "--force-recreate", "browser"]);
    let driver = deployment.published("agentgateway", "4444");
    let page = Browser::start_secure(&driver, HOST).await;
    page.go(&format!("https://{HOST}:9200/dashboard")).await;
    shown_in(&page, "return !!document.getElementById('key');").await;
    page.type_into("//input[@id='key']", key).await;
    page.click("//button[@id='sign-in-key']").await;
    let who = shown_in(
        &page,
        "return document.getElementById('who')?.textContent || null;",
    )
    .await;
    assert!(
        who.as_str().is_some_and(|who| who.contains("(admin)")),
        "signed in over HTTPS: {who}"
    );
    page.close().await;
}

/// The guide, from a copy of the checkout to a working API key with its own budget, with no
/// identity provider and no file edited by hand except the environment file and the gateway file.
/// The first admin key signs in to the dashboard, which approves the models and creates a key
/// with a budget and no team. The key is used for chat, KServe, live voice and an MCP tool, uses
/// up its budget, moves into a team and is revoked. Then the rest of the guide: a narrower access
/// rule, a second companion, backup and restore, HTTPS, an upgrade, and removal.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds and starts the whole Compose stack; run with the compose CI job"]
async fn a_small_deployment_goes_from_checkout_to_a_working_key_without_an_identity_provider() {
    if provider::use_navikt() {
        eprintln!("the small deployment has no identity provider; tested once");
        return;
    }
    let mut deployment = Deployment::new();
    settings(&mut deployment);
    deployment.compose_ok(&["build", "mock-model", "kserve-model", "memory-mcp"]);
    deployment.run("start");
    for port in ["3000", "3100", "9200"] {
        let address = deployment.published("agentgateway", port);
        assert!(address.starts_with("127.0.0.1:"), "{address}");
    }
    let key = deployment.run("admin-key").trim().to_owned();
    assert!(
        key.strip_prefix("agwp_")
            .is_some_and(|random| random.len() == 64),
        "the command prints a key and nothing else"
    );

    add_servers(&mut deployment);
    let voice = deployment.guide.block("live-voice-setting", "ini");
    assert_eq!(voice, "AGW_PLUS_LIVE_VOICE_MODEL=gpt-realtime\n");
    deployment.add_settings(&voice.replace("gpt-realtime", "general-chat"));
    deployment.run("apply-live-voice");

    let gateway = deployment.published("agentgateway", "3000");
    let tools = deployment.published("agentgateway", "3100");
    let admin = deployment.published("agentgateway", "9200");
    deployment.compose_ok(&["up", "--detach", "browser"]);
    let driver = deployment.published("agentgateway", "4444");
    let page = browser(&driver).await;
    let secret = first_key(&deployment, &page, &admin, &key).await;
    flag_unpriced(&page, &admin, &key).await;
    use_key(&mut deployment, &gateway, &tools, &secret).await;
    end_key(&deployment, &page, &gateway, &secret).await;
    page.close().await;

    let spare = spare_key(&admin, &key).await;
    narrow_the_rules(&mut deployment, &tools, &spare).await;
    second_companion(&mut deployment, &gateway, &spare).await;
    backup_and_restore(&mut deployment, &admin, &key, &gateway, &spare, &secret).await;
    deployment.run("upgrade");
    use_https(&mut deployment, &key, &spare).await;

    // The browser shares the gateway's network, so it goes first.
    deployment.compose_ok(&["rm", "--stop", "--force", "browser"]);
    deployment.run("stop");
    assert_ne!(volumes(&deployment.project), "", "the data stays");
    deployment.run("remove");
    assert_eq!(volumes(&deployment.project), "", "the data is deleted");
    deployment.guide.assert_all_used();
}

/// The volumes Docker holds for a project.
fn volumes(project: &str) -> String {
    let output = Command::new("docker")
        .args(["volume", "ls", "--quiet", "--filter"])
        .arg(format!("label=com.docker.compose.project={project}"))
        .output()
        .expect("docker runs");
    assert!(output.status.success(), "{}", shown(&output));
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// The first document of a YAML file of the checkout.
fn yaml(file: &str) -> Yaml {
    let text = std::fs::read_to_string(repository().join(file)).expect("a file of the checkout");
    YamlLoader::load_from_str(&text)
        .unwrap_or_else(|error| panic!("{file}: {error}"))
        .remove(0)
}

/// The route `name` of a gateway file.
fn route(file: &Yaml, name: &str) -> Yaml {
    file["routes"]
        .as_vec()
        .expect("routes")
        .iter()
        .find(|route| route["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("the route {name}"))
        .clone()
}

/// `value` without the entry at `path`.
fn without(value: &Yaml, path: &[&str]) -> Yaml {
    match value {
        Yaml::Hash(entries) => Yaml::Hash(
            entries
                .iter()
                .filter(|(key, _)| !(path.len() == 1 && key.as_str() == Some(path[0])))
                .map(|(key, entry)| {
                    let entry = if path.len() > 1 && key.as_str() == Some(path[0]) {
                        without(entry, &path[1..])
                    } else {
                        entry.clone()
                    };
                    (key.clone(), entry)
                })
                .collect(),
        ),
        Yaml::Array(items) => Yaml::Array(items.iter().map(|item| without(item, path)).collect()),
        other => other.clone(),
    }
}

/// `value` without what only a verified token fills in, wherever it is, and without the
/// `metadata` that then has nothing left in it.
fn without_token_entries(value: &Yaml) -> Yaml {
    match value {
        Yaml::Hash(entries) => Yaml::Hash(
            entries
                .iter()
                .filter(|(key, _)| {
                    !matches!(key.as_str(), Some("agw-plus-token" | "agw-plus-token-type"))
                })
                .map(|(key, entry)| (key.clone(), without_token_entries(entry)))
                .filter(|(key, entry)| {
                    !(key.as_str() == Some("metadata")
                        && entry.as_hash().is_some_and(|left| left.is_empty()))
                })
                .collect(),
        ),
        Yaml::Array(items) => Yaml::Array(items.iter().map(without_token_entries).collect()),
        other => other.clone(),
    }
}

/// The small deployment's gateway file is the examples' configuration without sign-in by an
/// identity provider: a change to a shared part has to reach both.
#[test]
fn the_small_gateway_keeps_the_examples_checks_and_routes() {
    let small = yaml("deploy/small/gateway.yaml");
    let models = yaml("examples/agentgateway/config.yaml");
    let tools = yaml("examples/agentgateway/mcp.yaml");
    // Without the parts that read a token, and the price list the demo keeps for the gateway's own
    // cost figures, which the companion service does not use.
    let mut config = models["config"].clone();
    for part in ["standardAttributes", "modelCatalog"] {
        config = without(&config, &[part]);
    }
    assert_eq!(small["config"], config, "config");
    for name in ["check-relay", "companion-admin", "companion-paths"] {
        assert_eq!(
            without(&route(&small, name), &["gateways"]),
            without(&route(&models, name), &["gateways"]),
            "the route {name}"
        );
    }
    let check = |file: &Yaml, gateway: &str| file["gateways"][gateway]["extAuthz"].clone();
    assert_eq!(
        check(&small, "default"),
        without_token_entries(&check(&models, "default")),
        "the gateway check"
    );
    for name in ["tools", "tool-calls"] {
        let shared = |file: &Yaml| {
            let mut route = route(file, name);
            for path in [
                &["gateways"][..],
                &["matches"],
                &["policies", "mcpAuthentication"],
                &["backends", "mcp", "targets"],
            ] {
                route = without(&route, path);
            }
            without_token_entries(&route)
        };
        assert_eq!(shared(&small), shared(&tools), "the route {name}");
    }
}

/// The small deployment runs the images the other stack pins.
#[test]
fn the_small_deployment_runs_the_pinned_images() {
    let small = yaml("deploy/small/compose.yaml");
    let full = yaml("compose.yaml");
    for service in ["volume-setup", "postgres", "otel-collector", "agentgateway"] {
        let image = small["services"][service]["image"].as_str();
        assert!(image.is_some(), "{service}");
        assert_eq!(
            image,
            full["services"][service]["image"].as_str(),
            "{service}"
        );
    }
}
