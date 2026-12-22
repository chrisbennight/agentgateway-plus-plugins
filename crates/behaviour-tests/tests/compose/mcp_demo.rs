//! The MCP demo of `examples/mcp/README.md`, as a newcomer runs it: the stack with the `mcp`
//! profile, its three public MCP servers, Keycloak, and the official Python client library in both
//! generations. People sign in with the library's own code, starting from the gateway's refusal of
//! their first request. Only the browser is replaced, by `mcp-demo/sign_in.py`.
//!
//! The one difference from the shipped files is the two published ports, which must be free here.
//! The gateway's file and the policies are copies, so that the test can add a server to them.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde_json::{Value, json};
use yaml_rust2::{Yaml, YamlLoader};

use crate::provider::{IdentityProvider, use_navikt};
use crate::{Stack, client, companion_settings_override, copy_policies, repository, write_file};

/// The published key in `examples/mcp/gateway.yaml`.
const DEMO_KEY: &str = "agw-plus-demo-tools-key";

/// The MCP servers by the prefix of their tools.
const SERVERS: [&str; 3] = ["demo-memory", "demo-mongodb", "demo-terraform"];

/// A tool of Terraform's server that takes the texts `namespace` and `name`.
const TERRAFORM_TOOL: &str = "demo-terraform_get_latest_provider_version";

/// The same after `a_server_is_added`.
const SERVERS_AFTER_ADDING: [&str; 4] = ["demo-memory", "demo-mongodb", "demo-terraform", "learn"];

/// The library's generation, the mode it is used in, and the protocol version it settles on.
/// Terraform's server has no 2026-07-28 discovery, so clients that may fall back do.
const CLIENTS: [(u8, &str, &str); 3] = [
    (2, "auto", "2025-11-25"),
    (2, "2026-07-28", "2026-07-28"),
    (1, "auto", "2025-11-25"),
];

#[derive(Clone, Copy, Debug)]
enum Caller {
    Person(&'static str),
    Key(&'static str),
}

/// The demo's own part of a [`Stack`].
pub(crate) struct Demo {
    /// The published ports. Both are part of addresses that clients check at sign-in, so they are
    /// chosen before the stack starts.
    pub(crate) keycloak_port: u16,
    pub(crate) mcp_port: u16,
    /// Compose files read last.
    pub(crate) files: Vec<PathBuf>,
}

impl Demo {
    fn on_free_ports() -> Self {
        // Both are held until both are known, so they differ.
        let held = [(); 2].map(|()| TcpListener::bind("127.0.0.1:0").expect("a free port"));
        let [keycloak_port, mcp_port] =
            held.map(|port| port.local_addr().expect("an address").port());
        Self {
            keycloak_port,
            mcp_port,
            files: Vec::new(),
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.mcp_port)
    }
}

fn directory() -> PathBuf {
    repository().join("crates/behaviour-tests/mcp-demo")
}

fn python(generation: u8) -> PathBuf {
    let python = directory().join(format!(".venv-{generation}/bin/python"));
    assert!(
        python.exists(),
        "first run: crates/behaviour-tests/mcp-demo/install.sh"
    );
    python
}

/// One running client program with one connection, which stays open between requests.
struct Session {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    name: String,
}

impl Session {
    fn open(demo: &Demo, generation: u8, mode: &str, caller: Caller) -> (Self, String) {
        let mut command = Command::new(python(generation));
        command
            .arg("-B")
            .arg(directory().join("client.py"))
            .args([&demo.url(), mode])
            .env_remove("DEMO_KEY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        match caller {
            Caller::Person(user) => command.env("DEMO_USER", user),
            Caller::Key(key) => command.env("DEMO_KEY", key),
        };
        let mut child = command.spawn().expect("the client starts");
        let mut session = Self {
            input: child.stdin.take().expect("input"),
            output: BufReader::new(child.stdout.take().expect("output")),
            child,
            name: format!("client {generation}.x ({mode}) as {caller:?}"),
        };
        let protocol = session.read()["protocol"]
            .as_str()
            .expect("a version")
            .to_owned();
        (session, protocol)
    }

    fn read(&mut self) -> Value {
        let mut line = String::new();
        self.output.read_line(&mut line).expect("output");
        serde_json::from_str(&line)
            .unwrap_or_else(|_| panic!("{} stopped; its error is above", self.name))
    }

    fn ask(&mut self, request: Value) -> Value {
        writeln!(self.input, "{request}").expect("the client reads");
        self.read()
    }

    /// The names of the tools the caller can see.
    fn tools(&mut self) -> Vec<String> {
        let answer = self.ask(json!({"list": true}));
        serde_json::from_value(answer["tools"].clone())
            .unwrap_or_else(|_| panic!("{}: {answer}", self.name))
    }

    /// What the caller's client is told that a tool does.
    fn description(&mut self, tool: &str) -> String {
        let answer = self.ask(json!({"describe": tool}));
        let description = answer["description"].as_str();
        description
            .unwrap_or_else(|| panic!("{}: {answer}", self.name))
            .to_owned()
    }

    /// The servers whose tools the caller can see.
    fn servers(&mut self) -> Vec<String> {
        let mut servers: Vec<_> = self
            .tools()
            .iter()
            .map(|tool| tool.split('_').next().expect("a prefix").to_owned())
            .collect();
        servers.dedup();
        servers
    }

    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        self.ask(json!({"call": tool, "arguments": arguments}))
    }

    /// The text of a call that must succeed.
    fn text(&mut self, tool: &str, arguments: Value) -> String {
        let answer = self.call(tool, arguments);
        assert_eq!(answer["failed"], false, "{} {tool}: {answer}", self.name);
        answer["text"].as_str().expect("text").to_owned()
    }

    fn uses_memory(&mut self) {
        let text = self.text("demo-memory_read_graph", json!({}));
        assert!(text.contains("likes tea"), "{}: {text}", self.name);
    }

    /// The filter is an open-ended argument, here with nesting, a decimal, a list of mixed types and
    /// a null. The stool would match if the decimal were rounded, and the shelf only matches the
    /// null.
    fn uses_mongodb(&mut self, connection: Option<&str>) {
        let mut arguments = json!({
            "database": "shop",
            "collection": "orders",
            "filter": {"$and": [
                {"status": "open"},
                {"address.city": {"$in": ["Oslo", null]}},
                {"total": {"$gte": 99.5}},
            ]},
        });
        if let Some(connection) = connection {
            arguments["connectionId"] = json!(connection);
        }
        let text = self.text("demo-mongodb_find", arguments);
        for (item, matches) in [
            ("desk", true),
            ("chair", true),
            ("shelf", true),
            ("stool", false),
            ("lamp", false),
            ("tent", false),
        ] {
            let listed = text.contains(&format!("\"item\":\"{item}\""));
            assert_eq!(listed, matches, "{} {item}: {text}", self.name);
        }
    }

    /// Every tool of Terraform's server asks a public registry. This call leaves out an argument,
    /// so the server answers it alone, in its own words, and needs no network for that.
    fn uses_terraform(&mut self) {
        let answer = self.call(TERRAFORM_TOOL, json!({"namespace": "hashicorp"}));
        assert_eq!(answer["failed"], true, "{}: {answer}", self.name);
        let text = answer["text"].as_str().expect("text");
        assert!(
            text.contains("missing required input: name"),
            "{}: {text}",
            self.name
        );
    }

    /// The same tool with the public registry behind it. An outage there is the server's own error,
    /// which passes. A failure of the gateway, or no answer, does not.
    fn uses_terraform_registry(&mut self) {
        let arguments = json!({"namespace": "hashicorp", "name": "random"});
        let answer = self.call(TERRAFORM_TOOL, arguments);
        let text = answer["text"].as_str().unwrap_or_default();
        if answer["failed"] == true && text.contains("provider not found") {
            eprintln!("the public Terraform registry did not answer: {text}");
            return;
        }
        assert_eq!(answer["failed"], false, "{}: {answer}", self.name);
        assert!(
            text.split('.').count() == 3 && text.starts_with(|first: char| first.is_ascii_digit()),
            "{}: {text}",
            self.name
        );
    }

    fn uses_every_server(&mut self) {
        self.uses_memory();
        self.uses_mongodb(Some("preconfigured"));
        self.uses_terraform();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // It ends by itself once its input closes. Nothing depends on how.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs the guide's own client, `examples/mcp/connect.py`, and returns what it prints.
fn guide_client(demo: &Demo, caller: Caller) -> String {
    let mut command = Command::new(python(2));
    command
        .arg("-B")
        .arg(repository().join("examples/mcp/connect.py"))
        .args(["--url", &demo.url()]);
    match caller {
        Caller::Person(user) => command.env("DEMO_USER", user).env(
            "BROWSER",
            format!("{} %s", directory().join("sign_in.py").display()),
        ),
        Caller::Key(key) => command.args(["--key", key]),
    };
    let output = command.output().expect("the guide's client runs");
    assert!(output.status.success(), "{}", crate::shown(&output));
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Runs `examples/clients/mcp-review.py` as the demo admin.
fn review(stack: &Stack, token: &str, args: &[&str]) -> Value {
    let mut child = Command::new(python(2))
        .arg("-B")
        .arg(repository().join("examples/clients/mcp-review.py"))
        .arg("--url")
        .arg(format!(
            "http://{}",
            stack.published("agentgateway", "9200")
        ))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("the review command starts");
    writeln!(child.stdin.take().expect("input"), "{token}").expect("the token is read");
    let output = child.wait_with_output().expect("the review command ends");
    assert!(output.status.success(), "{args:?}");
    serde_json::from_slice(&output.stdout).expect("JSON")
}

/// The demo's gateway file has its own servers, sign-in addresses and key. The rest is the example
/// for a real deployment, so what the demo shows also holds there.
#[test]
fn the_demo_gateway_works_like_the_example() {
    let read = |path: &str| {
        let text = std::fs::read_to_string(repository().join(path)).expect(path);
        YamlLoader::load_from_str(&text).expect("YAML").remove(0)
    };
    let demo = read("examples/mcp/gateway.yaml");
    let example = read("examples/agentgateway/mcp.yaml");
    for part in ["config", "frontendPolicies", "gateways"] {
        assert!(!example[part].is_badvalue(), "{part}");
        assert_eq!(demo[part], example[part], "{part}");
    }
    let routes = |file: &Yaml| file["routes"].as_vec().expect("routes").clone();
    let (demo, example) = (routes(&demo), routes(&example));
    assert_eq!(demo.len(), example.len());
    for (demo, example) in demo.iter().zip(&example) {
        let name = example["name"].as_str().expect("a name");
        assert_eq!(demo["name"], example["name"]);
        assert_eq!(demo["matches"], example["matches"], "{name}");
        let names = |route: &Yaml| -> Vec<Yaml> {
            let policies = route["policies"].as_hash().expect("policies");
            policies.keys().cloned().collect()
        };
        assert_eq!(names(demo), names(example), "{name}");
        for policy in names(example) {
            let policy = policy.as_str().expect("a name");
            // These hold the addresses and the key.
            if !["mcpAuthentication", "apiKey"].contains(&policy) {
                let (demo, example) = (&demo["policies"][policy], &example["policies"][policy]);
                assert_eq!(demo, example, "{name} {policy}");
            }
        }
        // Everything but the servers themselves.
        let backend = |route: &Yaml| {
            let mut backend = route["backends"][0].as_hash().expect("a backend").clone();
            let mcp = Yaml::String("mcp".to_owned());
            let mut servers = backend.remove(&mcp).and_then(Yaml::into_hash).expect("mcp");
            let targets = servers.remove(&Yaml::String("targets".to_owned()));
            assert!(targets.is_some(), "{name}");
            (backend, servers)
        };
        assert_eq!(backend(demo), backend(example), "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds and starts the Compose stack with three MCP servers"]
async fn real_agents_use_real_servers_through_the_demo() {
    if use_navikt() {
        // The demo signs in with its own Keycloak realm, whichever provider the models use.
        return;
    }
    super::assert_compose_runs_the_pinned_agentgateway_image();
    let mut demo = Demo::on_free_ports();
    let mut stack = Stack::new("mcp-demo");
    let settings = std::fs::read_to_string(repository().join("examples/companion/companion.toml"))
        .expect("the example settings")
        .replace(
            "http://127.0.0.1:8080/",
            &format!("http://127.0.0.1:{}/", demo.keycloak_port),
        )
        .replace(
            "http://127.0.0.1:3100/",
            &format!("http://127.0.0.1:{}/", demo.mcp_port),
        );
    let settings = write_file(&stack.project, "companion.toml", &settings);
    // Copies of the gateway's file and the policies, which the test edits later as the guide says.
    let example = |path: &str| std::fs::read_to_string(repository().join(path)).expect(path);
    let gateway = example("examples/mcp/gateway.yaml");
    let gateway = write_file(&stack.project, "gateway.yaml", &gateway);
    let schema = example("examples/cedar/schema.cedarschema");
    let schema = write_file(&stack.project, "schema.cedarschema", &schema);
    let policies = copy_policies(&stack);
    let settings = write_file(
        &stack.project,
        "copies.yaml",
        &format!(
            "services:\n{}\
             \x20 agentgateway-mcp:\n\
             \x20   volumes: ['{}:/etc/agentgateway/config.yaml:ro']\n\
             \x20 cedar-pdp:\n\
             \x20   volumes: ['{}:/etc/cedar-pdp/cedar:ro']\n",
            companion_settings_override(&settings),
            gateway.display(),
            schema.parent().expect("a directory").display(),
        ),
    );
    demo.files.push(settings);
    stack.mcp_demo = Some(demo);
    stack.build_and_pull();
    let started = Instant::now();
    stack.up();
    eprintln!(
        "the demo started in {} s with its images present",
        started.elapsed().as_secs()
    );
    let demo = stack.mcp_demo.as_ref().expect("the demo");

    // The guide's client, as a person and as a program.
    let shown = guide_client(demo, Caller::Person("dave"));
    for expected in ["likes tea", "desk"] {
        assert!(shown.contains(expected), "{shown}");
    }
    let shown = guide_client(demo, Caller::Key(DEMO_KEY));
    assert!(shown.contains("desk"), "{shown}");

    // Both generations of the library, as a person who signs in and as a program with a key.
    let mut sessions = Vec::new();
    for (generation, mode, protocol) in CLIENTS {
        for caller in [Caller::Person("dave"), Caller::Key(DEMO_KEY)] {
            let (mut session, settled) = Session::open(demo, generation, mode, caller);
            assert_eq!(settled, protocol, "{}", session.name);
            assert_eq!(session.servers(), SERVERS, "{}", session.name);
            session.uses_every_server();
            sessions.push(session);
        }
    }
    // Once with each kind of client, to go easy on the public registry.
    for session in sessions.iter_mut().step_by(2) {
        session.uses_terraform_registry();
    }
    // The database is read-only for agents, whatever the policies say.
    let tools = sessions[0].tools();
    for tool in ["demo-mongodb_insert-many", "demo-mongodb_drop-database"] {
        assert!(!tools.contains(&tool.to_owned()), "{tools:?}");
    }

    // bob's team may not use the database. He is not shown its tools, and a call is refused, also
    // for a tool that does not exist, with the same words. He can use the rest.
    for (generation, mode, _) in CLIENTS {
        let (mut bob, _) = Session::open(demo, generation, mode, Caller::Person("bob"));
        assert_eq!(
            bob.servers(),
            ["demo-memory", "demo-terraform"],
            "{}",
            bob.name
        );
        let find =
            json!({"connectionId": "preconfigured", "database": "shop", "collection": "orders"});
        let refused = bob.call("demo-mongodb_find", find);
        assert_eq!(bob.call("demo-mongodb_no-such-tool", json!({})), refused);
        let refused = refused.to_string();
        assert!(refused.contains("not allowed"), "{}: {refused}", bob.name);
        assert!(!refused.contains("Oslo"), "{refused}");
        bob.uses_memory();
    }
    // Without a credential, or with an unknown key, there is no answer from any server.
    for key in [None, Some("unknown-key")] {
        let mut request = client()
            .post(demo.url())
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}));
        if let Some(key) = key {
            request = request.header("x-api-key", key);
        }
        let answer = request.send().await.expect("answered");
        assert_eq!(answer.status(), StatusCode::UNAUTHORIZED, "{key:?}");
    }

    // One server stops. Open connections carry on with the others, also right after a call that
    // needed the stopped one, and get it back when it starts again.
    stack.compose_ok(&["stop", "terraform-mcp"]);
    for session in &mut sessions {
        let answer = session.call(TERRAFORM_TOOL, json!({"namespace": "hashicorp"}));
        assert_eq!(answer["failed"], true, "{}: {answer}", session.name);
        let text = answer["text"].as_str().expect("text");
        assert!(
            text.contains("The MCP server \"demo-terraform\" is unavailable"),
            "{}: {text}",
            session.name
        );
        assert_eq!(
            session.servers(),
            ["demo-memory", "demo-mongodb"],
            "{}",
            session.name
        );
        session.uses_memory();
        session.uses_mongodb(Some("preconfigured"));
    }
    let (mut new, _) = Session::open(demo, 1, "auto", Caller::Person("dave"));
    new.uses_mongodb(Some("preconfigured"));
    stack.compose_ok(&["up", "--detach", "--no-deps", "--wait", "terraform-mcp"]);
    for session in &mut sessions {
        assert_eq!(session.servers(), SERVERS, "{}", session.name);
        session.uses_every_server();
    }

    a_server_is_added(&stack, &gateway, &policies);
    a_tool_is_forbidden(&stack, &policies, &mut sessions[0]);
    a_server_is_upgraded(&mut stack).await;
    every_call_is_recorded(&stack);
}

/// The code block of the guide that starts with `first`, without its indentation in the list.
fn guide_block(first: &str) -> String {
    let guide =
        std::fs::read_to_string(repository().join("examples/mcp/README.md")).expect("the guide");
    let start = guide.find(first).expect("the guide has the block");
    guide[start..]
        .lines()
        .take_while(|line| line.trim() != "```")
        .map(|line| format!("{}\n", line.strip_prefix("   ").unwrap_or(line)))
        .collect()
}

/// The guide's step "Add a server", with its own text: one entry, one policy, two commands. The
/// address is a server of the demo, because the guide's public one may be out of reach.
fn a_server_is_added(stack: &Stack, gateway: &Path, policies: &Path) {
    let demo = stack.mcp_demo.as_ref().expect("the demo");
    let entry = guide_block("         - name: learn").replace(
        "https://learn.microsoft.com/api/mcp",
        "http://memory-mcp:3001/mcp",
    );
    assert!(entry.contains("memory-mcp"), "{entry}");
    let mut text = std::fs::read_to_string(gateway).expect("the gateway's file");
    let last = "        mcp: {host: http://terraform-mcp:8080/mcp}\n";
    let end = text.find(last).expect("the last server") + last.len();
    text.insert_str(end, &entry);
    std::fs::write(gateway, text).expect("the gateway's file");
    let policy = guide_block("   // Everyone who is signed in may use every tool of this server.");
    std::fs::write(policies.join("my-servers.cedar"), policy).expect("the policy");
    stack.compose_ok(&["kill", "--signal", "SIGHUP", "cedar-pdp"]);
    stack.compose_ok(&["restart", "agentgateway-mcp"]);
    stack.compose_ok(&["up", "--detach", "--no-deps", "--wait", "agentgateway-mcp"]);

    for (generation, mode, _) in CLIENTS {
        let (mut bob, _) = Session::open(demo, generation, mode, Caller::Person("bob"));
        assert_eq!(
            bob.servers(),
            ["demo-memory", "demo-terraform", "learn"],
            "{}",
            bob.name
        );
        let text = bob.text("learn_read_graph", json!({}));
        assert!(text.contains("likes tea"), "{}: {text}", bob.name);
    }
}

/// The guide's policy about a single tool, which no schema declares.
fn a_tool_is_forbidden(stack: &Stack, policies: &Path, dave: &mut Session) {
    const TOOL: &str = "demo-memory_delete_entities";
    // Nothing has this name, so a call that gets through deletes nothing.
    let arguments = json!({"entityNames": ["nobody"]});
    assert!(dave.tools().contains(&TOOL.to_owned()));
    dave.text(TOOL, arguments.clone());
    let policy = guide_block("   // Nobody may delete notes, so nobody is shown the tool.");
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(policies.join("my-servers.cedar"))
        .expect("the guide's policy file");
    file.write_all(policy.as_bytes()).expect("the policy");
    stack.compose_ok(&["kill", "--signal", "SIGHUP", "cedar-pdp"]);
    // Both copies of the policy service read the files again within moments of the signal.
    let end = Instant::now() + Duration::from_secs(30);
    let mut hidden = 0;
    while hidden < 5 {
        assert!(Instant::now() < end, "the tool is still listed");
        let listed = dave.tools().contains(&TOOL.to_owned());
        hidden = if listed { 0 } else { hidden + 1 };
        std::thread::sleep(Duration::from_millis(200));
    }
    let refused = dave.call(TOOL, arguments);
    assert!(refused.to_string().contains("not allowed"), "{refused}");
    dave.uses_memory();
}

/// The MongoDB server goes from an older release to the demo's. The descriptions and arguments of
/// its tools change, nobody has to approve anything, and an admin sees what changed. The older
/// release does not speak 2026-07-28, so the clients are those that can use an older version.
async fn a_server_is_upgraded(stack: &mut Stack) {
    let admin = IdentityProvider::discover(stack)
        .await
        .admin_token("erin")
        .await;
    let start = ["up", "--detach", "--no-deps", "--wait", "mongodb-mcp"];
    let older = repository().join("crates/behaviour-tests/tests/compose/mcp-older-mongodb.yaml");
    stack.mcp_demo.as_mut().expect("the demo").files.push(older);
    stack.compose_ok(&start);
    let demo = stack.mcp_demo.as_ref().expect("the demo");
    // A tool that the two releases describe in different words.
    const CHANGED: &str = "demo-mongodb_explain";
    let mut sessions = [2, 1].map(|generation| {
        let (mut session, _) = Session::open(demo, generation, "auto", Caller::Person("dave"));
        assert_eq!(session.servers(), SERVERS_AFTER_ADDING, "{}", session.name);
        session.uses_mongodb(None);
        let description = session.description(CHANGED);
        (session, description)
    });
    let pending = review(stack, &admin, &["pending", "--server", "demo-mongodb"]);
    let set = pending["pending_set"].as_str().expect("a set").to_owned();
    review(stack, &admin, &["approve-all", "demo-mongodb", &set]);

    stack.mcp_demo.as_mut().expect("the demo").files.pop();
    stack.compose_ok(&start);
    for (session, before) in &mut sessions {
        assert_eq!(session.servers(), SERVERS_AFTER_ADDING, "{}", session.name);
        session.uses_mongodb(Some("preconfigured"));
        assert_ne!(session.description(CHANGED), *before, "{}", session.name);
    }
    let pending = review(stack, &admin, &["pending", "--server", "demo-mongodb"]);
    let compared = |tool: &str| {
        let items = pending["items"].as_array().expect("a list");
        let item = items
            .iter()
            .find(|item| item["tool"] == tool)
            .unwrap_or_else(|| panic!("{tool} is not listed for review: {pending}"));
        let review = review(stack, &admin, &["compare", &item["id"].to_string()]);
        ["last_approved", "definition"].map(|version| review[version].clone())
    };
    let [before, after] = compared("explain").map(|tool| tool["description"].clone());
    let (_, seen) = &sessions[0];
    assert_eq!(before, seen.as_str());
    assert!(after.is_string() && after != before, "{before} {after}");
    let [before, after] = compared("find").map(|tool| tool["inputSchema"]["properties"].clone());
    assert!(before["filter"].is_object() && before["connectionId"].is_null());
    assert!(after["connectionId"].is_object(), "{after}");
}

/// Every call is recorded once, in order, under the person or the key that made it, and so is every
/// refusal. What was asked and answered is not recorded.
fn every_call_is_recorded(stack: &Stack) {
    let demo = stack.mcp_demo.as_ref().expect("the demo");
    let issuer = format!(
        "http://127.0.0.1:{}/realms/agw-plus-tools#",
        demo.keycloak_port
    );
    let mut people = Vec::new();
    for (generation, mode, _) in CLIENTS {
        let open = |caller| Session::open(demo, generation, mode, caller).0;
        let mut dave = open(Caller::Person("dave"));
        let mut bob = open(Caller::Person("bob"));
        let mut program = open(Caller::Key(DEMO_KEY));
        let last = stack.sql("SELECT coalesce(max(id), 0) FROM audit_log");
        dave.uses_every_server();
        bob.uses_memory();
        for tool in ["demo-mongodb_find", "demo-mongodb_no-such-tool"] {
            let refused = bob.call(tool, json!({"database": "shop"}));
            assert!(refused.to_string().contains("not allowed"), "{refused}");
        }
        program.uses_every_server();
        let rows = stack.sql(&format!(
            "SELECT user_id, team_id, server_label, tool, allowed FROM audit_log \
             WHERE id > {} AND point = 'mcp' AND action = 'tools/call' ORDER BY id",
            last.trim()
        ));
        let rows: Vec<(&str, &str)> = rows
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| line.split_once('|').expect("columns"))
            .collect();
        let calls: Vec<&str> = rows.iter().map(|(_, call)| *call).collect();
        let every_server = [
            "support|demo-memory|read_graph|t",
            "support|demo-mongodb|find|t",
            "support|demo-terraform|get_latest_provider_version|t",
        ];
        let bobs = [
            "ml-platform|demo-memory|read_graph|t",
            "ml-platform|demo-mongodb|find|f",
            "ml-platform|demo-mongodb|no-such-tool|f",
        ];
        let expected = [every_server, bobs, every_server].concat();
        assert_eq!(calls, expected, "client {generation}.x ({mode})");
        let callers: Vec<&str> = rows.iter().map(|(caller, _)| *caller).collect();
        let (dave, bob) = (callers[0], callers[3]);
        assert!(dave.starts_with(&issuer) && bob.starts_with(&issuer) && dave != bob);
        let program = "key:support#demo-agent";
        assert_eq!(callers, [[dave; 3], [bob; 3], [program; 3]].concat());
        people.push([dave.to_owned(), bob.to_owned()]);
    }
    assert!(people.iter().all(|ids| *ids == people[0]), "{people:?}");
    let mentions = stack.sql(
        "SELECT count(*) FROM audit_log AS a \
         WHERE a::text LIKE '%Oslo%' OR a::text LIKE '%desk%' OR a::text LIKE '%likes tea%'",
    );
    assert_eq!(
        mentions.trim(),
        "0",
        "arguments and results stay out of the audit log"
    );
}
