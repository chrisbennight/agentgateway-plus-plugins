//! Runs the built binary to check that SIGHUP reloads the policies, also when it arrives as soon
//! as the service listens, and that a policy set that fails its checks is refused while the
//! service keeps answering with the set it had.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// The running service. Dropping it stops the process.
struct Service {
    child: Child,
    address: SocketAddr,
    log: PathBuf,
}

impl Drop for Service {
    fn drop(&mut self) {
        // The process may already have exited; either way it is gone afterwards.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Service {
    fn start(schema: &Path, policies: &Path, log: PathBuf) -> Self {
        // A port that was free a moment ago.
        let address = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("a free port");
        let child = Command::new(env!("CARGO_BIN_EXE_cedar-pdp"))
            .arg("--schema")
            .arg(schema)
            .arg("--policies")
            .arg(policies)
            .arg("--listen")
            .arg(address.to_string())
            .args(["--pdp-url", "https://pdp.example.com"])
            .env_remove("CEDAR_PDP_LOG_LEVEL")
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).expect("log file"))
            .spawn()
            .expect("binary runs");
        let service = Self {
            child,
            address,
            log,
        };
        // Only until the port accepts connections, so a test can send SIGHUP as early as a
        // caller could.
        let started = Instant::now();
        while TcpStream::connect_timeout(&service.address, Duration::from_millis(100)).is_err() {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "timed out waiting for the service to listen"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        service
    }

    /// Sends one HTTP request and returns the response body, or `None` if the service did not
    /// answer 200.
    fn request(&self, method: &str, path: &str, body: &str) -> Option<String> {
        let mut stream = TcpStream::connect_timeout(&self.address, Duration::from_secs(2)).ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
        let request = format!(
            "{method} {path} HTTP/1.0\r\nHost: localhost\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).ok()?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer).ok()?;
        let (head, body) = answer.split_once("\r\n\r\n")?;
        let ok = head.starts_with("HTTP/1.0 200") || head.starts_with("HTTP/1.1 200");
        ok.then(|| body.to_owned())
    }

    fn version(&self) -> Option<String> {
        let body = self.request("GET", "/healthz", "")?;
        let value: serde_json::Value = serde_json::from_str(&body).ok()?;
        Some(value["policy_version"].as_str()?.to_owned())
    }

    /// Whether a user in the support team may use the expensive model.
    fn support_may_use_frontier_large(&self) -> Option<bool> {
        self.permits(&serde_json::json!({
            "subject": {"type": "user", "id": "dave", "properties": {"team": "support"}},
            "action": {"name": "chat"},
            "resource": {"type": "model", "id": "frontier-large",
                         "properties": {"group": "premium"}},
        }))
    }

    fn permits(&self, body: &serde_json::Value) -> Option<bool> {
        let answer = self.request("POST", "/access/v1/evaluation", &body.to_string())?;
        let value: serde_json::Value = serde_json::from_str(&answer).ok()?;
        value["decision"].as_bool()
    }

    fn hang_up(&self) {
        let status = Command::new("kill")
            .args(["-HUP", &self.child.id().to_string()])
            .status()
            .expect("kill runs");
        assert!(status.success(), "SIGHUP was sent");
    }

    fn wait_for(&self, done: impl Fn(Option<String>) -> bool, what: &str) {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(10) {
            if done(self.version()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out waiting until {what}");
    }

    fn wait_for_log(&self, text: &str) {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(10) {
            if std::fs::read_to_string(&self.log).is_ok_and(|log| log.contains(text)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "timed out waiting for {text:?} in the log:\n{}",
            std::fs::read_to_string(&self.log).unwrap_or_default()
        );
    }

    fn is_running(&mut self) -> bool {
        self.child.try_wait().expect("process status").is_none()
    }
}

#[test]
fn sighup_reloads_the_policies_and_keeps_the_last_good_set_when_new_ones_fail() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("reload-policies");
    if dir.exists() {
        std::fs::remove_dir_all(&dir).expect("clear temporary directory");
    }
    std::fs::create_dir_all(&dir).expect("temporary directory");
    for name in ["general.cedar", "expensive.cedar", "kserve.cedar"] {
        std::fs::copy(fixtures().join("policies").join(name), dir.join(name)).expect("copy policy");
    }
    let mut service = Service::start(
        &fixtures().join("schema.cedarschema"),
        &dir,
        dir.with_extension("log"),
    );
    // A hang-up as soon as the service listens reloads the unchanged policies; it does not stop
    // the service.
    service.hang_up();
    service.wait_for_log("reload requested; the schema and policies are unchanged");
    assert!(
        service.is_running(),
        "an early hang-up does not stop the service"
    );
    let first = service.version().expect("a version");
    assert_eq!(service.support_may_use_frontier_large(), Some(false));

    // A new file that lets the support team use the expensive model, then SIGHUP: the new set is
    // in use, with a new version, without a restart.
    std::fs::write(
        dir.join("support.cedar"),
        "@id(\"support-frontier-large\")\n\
         permit (principal in Team::\"support\", action == Action::\"chat\", \
         resource == Model::\"frontier-large\");\n",
    )
    .expect("write policy");
    service.hang_up();
    service.wait_for(
        |version| version.is_some_and(|version| version != first),
        "the new policies are in use",
    );
    let second = service.version().expect("a version");
    assert_eq!(service.support_may_use_frontier_large(), Some(true));

    // A file that fails validation, then SIGHUP: the service keeps running and answering with
    // the set it had, and logs why the new one was refused, naming the file.
    let broken = dir.join("broken.cedar");
    std::fs::write(
        &broken,
        "permit (principal, action, resource) when { resource.server == \"a\" };\n",
    )
    .expect("write policy");
    service.hang_up();
    service.wait_for_log("cannot reload the Cedar schema and policies");
    service.wait_for_log(&format!("{}:1:", broken.display()));
    assert!(
        service.is_running(),
        "a refused reload does not stop the service"
    );
    assert_eq!(service.version().as_deref(), Some(second.as_str()));
    assert_eq!(service.support_may_use_frontier_large(), Some(true));

    // Removing the broken file and the new policy and reloading goes back to the first set.
    std::fs::remove_file(&broken).expect("remove broken policy");
    std::fs::remove_file(dir.join("support.cedar")).expect("remove policy");
    service.hang_up();
    service.wait_for(
        |version| version.as_deref() == Some(first.as_str()),
        "the first policies are back in use",
    );
    assert_eq!(service.support_may_use_frontier_large(), Some(false));
}

/// Declaring a tool can make a policy that was right impossible to decide. The service says so and
/// goes on with what it had.
#[test]
fn a_reload_that_gives_an_argument_a_second_type_is_refused_and_changes_nothing() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("reload-two-types");
    if dir.exists() {
        std::fs::remove_dir_all(&dir).expect("clear temporary directory");
    }
    std::fs::create_dir_all(&dir).expect("temporary directory");
    let fixture =
        std::fs::read_to_string(fixtures().join("schema.cedarschema")).expect("read schema");
    let tool = |name: &str, kind: &str| {
        format!(
            "action \"files/{name}\" appliesTo {{ principal: User, resource: McpTool, \
             context: {{ input: {{ path: {kind} }} }} }};\n"
        )
    };
    let one_type = format!(
        "{fixture}\nentity McpServer;\nentity McpTool in [McpServer];\n{}",
        tool("read", "String")
    );
    let schema = dir.join("schema.cedarschema");
    std::fs::write(&schema, &one_type).expect("write schema");
    let policies = dir.join("tools.cedar");
    std::fs::write(
        &policies,
        "permit (principal, action, resource == McpServer::\"files\");\n\
         @id(\"no-secrets\") forbid (principal, action, resource == McpServer::\"files\") \
         when { context.input.path like \"*secret*\" };\n",
    )
    .expect("write policies");
    let mut service = Service::start(&schema, &policies, dir.join("service.log"));
    let first = service.version().expect("a version");
    let may_call = |service: &Service, tool: &str, path: serde_json::Value| {
        service.permits(&serde_json::json!({
            "subject": {"type": "user", "id": "dave", "properties": {"team": "support"}},
            "action": {"name": tool},
            "resource": {"type": "mcp_server", "id": "files"},
            "context": {"input": {"path": path}},
        }))
    };

    std::fs::write(&schema, one_type + &tool("seek", "Long")).expect("write schema");
    service.hang_up();
    service.wait_for_log("cannot reload the Cedar schema and policies");
    service.wait_for_log(
        "policy no-secrets: it reads the argument \"path\", which \"files/read\" declares as \
         String and \"files/seek\" as Long",
    );
    assert!(service.is_running());
    assert_eq!(service.version().as_deref(), Some(first.as_str()));
    assert_eq!(may_call(&service, "seek", 3.into()), Some(true));
    assert_eq!(may_call(&service, "read", "/a".into()), Some(true));
    assert_eq!(may_call(&service, "read", "/secret".into()), Some(false));
}

/// Cedar decides nested conditions by recursion, so the threads of the service need room for it, at
/// startup, on a reload, and when they answer.
#[test]
fn a_deeply_nested_condition_is_loaded_reloaded_and_decided() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("reload-nested");
    if dir.exists() {
        std::fs::remove_dir_all(&dir).expect("clear temporary directory");
    }
    std::fs::create_dir_all(&dir).expect("temporary directory");
    let schema = dir.join("schema.cedarschema");
    let fixture =
        std::fs::read_to_string(fixtures().join("schema.cedarschema")).expect("read schema");
    std::fs::write(&schema, fixture + "\nentity McpServer;\n").expect("write schema");
    let policies = dir.join("tools.cedar");
    let nested = |steps: usize| {
        let steps: String = (0..steps)
            .map(|step| format!("if principal in Team::\"t{step}\" then false else "))
            .collect();
        format!(
            "permit (principal, action, resource == McpServer::\"files\") when {{ {steps}true }};\n"
        )
    };
    std::fs::write(&policies, nested(100)).expect("write policies");
    let service = Service::start(&schema, &policies, dir.join("service.log"));
    let permits = || {
        service.permits(&serde_json::json!({
            "subject": {"type": "user", "id": "dave", "properties": {"team": "support"}},
            "action": {"name": "read"},
            "resource": {"type": "mcp_server", "id": "files"},
        }))
    };
    assert_eq!(permits(), Some(true));
    let first = service.version().expect("a version");
    std::fs::write(&policies, nested(110)).expect("write policies");
    service.hang_up();
    service.wait_for(
        |version| version.is_some_and(|version| version != first),
        "the new policies are in use",
    );
    assert_eq!(permits(), Some(true));
}
