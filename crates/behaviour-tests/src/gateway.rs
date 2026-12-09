//! Runs the pinned agentgateway release image in Docker for one test.
//!
//! Each [`Gateway`] is its own container with its own configuration directory and its own
//! published ports, so tests can run in parallel. The container is always removed when the
//! [`Gateway`] is dropped, including when a test panics; on a panic its logs are printed first so
//! the failure can be diagnosed.
//!
//! Docker is driven through the `docker` command with argument lists, never through a shell.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::wait::poll_until;
use crate::{HOST_FROM_GATEWAY, Result};

/// The port the gateway's HTTP listener uses inside the container. Configurations passed to
/// [`Gateway::start`] should listen on this port.
pub const LISTENER_PORT: u16 = 3000;

/// The port of the readiness endpoint inside the container.
const READINESS_PORT: u16 = 15021;

/// The port of the Prometheus metrics endpoint inside the container. The harness makes the
/// gateway listen on it on all interfaces unless the configuration sets `config.statsAddr`.
pub const STATS_PORT: u16 = 15020;

/// The port of the admin API inside the container. The gateway only serves it to the test when
/// the configuration sets `config.adminAddr` to `0.0.0.0:15000`; the default listens on the
/// container's own loopback interface.
pub const ADMIN_PORT: u16 = 15000;

/// Where the configuration directory is mounted inside the container.
const CONFIG_DIR_IN_CONTAINER: &str = "/etc/agentgateway";

const CONFIG_FILE_NAME: &str = "config.yaml";

/// How long to wait for a container to become ready. Starting takes about a second locally; the
/// rest is headroom for slow CI machines.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

/// The longest any single `docker` command may run. `docker run` may have to pull the image first,
/// so this is generous; it only stops a hung command from stalling a test forever.
const DOCKER_COMMAND_TIMEOUT: Duration = Duration::from_secs(300);

/// How long a single request from the test to the gateway may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Label put on every container the harness starts, so leftovers from an interrupted run can be
/// found with `docker ps --filter label=...`.
pub const CONTAINER_LABEL: &str = "agentgateway-plus-plugins.behaviour-tests=true";

/// The agentgateway image reference: the release tag, which records the version, and the digest,
/// which Docker uses.
///
/// It is read from `deploy/agentgateway.image`, the only place the reference is written down, so
/// the tests always run the image the deployment will use.
pub fn image() -> &'static str {
    include_str!("../../../deploy/agentgateway.image").trim()
}

/// Returns an HTTP client for talking to the gateway and the fakes.
///
/// Proxy settings from the environment are ignored, because every request goes to a local port.
pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("an HTTP client with no TLS and no proxy always builds")
}

/// A configuration to start a gateway with.
enum Configuration {
    /// JSON to which the harness adds `config.readinessAddr`.
    Json(Value),
    /// A configuration file written out exactly as given.
    Text(String),
}

/// A running agentgateway container. It is removed when dropped.
pub struct Gateway {
    name: String,
    /// The directory mounted into the container as its configuration directory.
    config_dir: PathBuf,
    /// Where replacement configurations are prepared before being copied in.
    staging_dir: PathBuf,
    listener_port: u16,
    stats_port: u16,
    admin_port: u16,
    client: reqwest::Client,
}

impl Gateway {
    /// Writes `config` to a fresh configuration directory, starts a container that reads it, and
    /// waits until the gateway reports ready.
    ///
    /// `config` is an agentgateway configuration as JSON (JSON is valid YAML). The harness adds
    /// `config.readinessAddr` so it can tell when the gateway is ready, and `config.statsAddr`
    /// (unless set) so tests can read metrics; HTTP listeners should use [`LISTENER_PORT`].
    pub async fn start(config: Value) -> Result<Self> {
        Self::launch(Configuration::Json(config), &[]).await
    }

    /// Starts a container that reads `config`, an agentgateway configuration file written out
    /// exactly as given, and waits until the gateway reports ready.
    ///
    /// Unlike [`Gateway::start`], nothing is added, so the configuration must itself set
    /// `config.readinessAddr` to `0.0.0.0:15021`. Each of `files` is written into the
    /// configuration directory, at a path relative to `/etc/agentgateway` inside the container,
    /// for settings that read files, such as secrets.
    pub async fn start_with_text(config: &str, files: &[(&str, &[u8])]) -> Result<Self> {
        Self::launch(Configuration::Text(config.to_owned()), files).await
    }

    async fn launch(config: Configuration, files: &[(&str, &[u8])]) -> Result<Self> {
        let name = unique_name();
        let root = work_root()?;
        let config_dir = root.join(&name);
        let staging_dir = root.join(format!("{name}-staging"));
        fs::create_dir_all(&config_dir)?;
        fs::create_dir_all(&staging_dir)?;
        // From here on, dropping `gateway` removes the directories and any container created.
        let mut gateway = Self {
            name,
            config_dir: fs::canonicalize(&config_dir)?,
            staging_dir: fs::canonicalize(&staging_dir)?,
            listener_port: 0,
            stats_port: 0,
            admin_port: 0,
            client: http_client(),
        };
        match config {
            Configuration::Json(config) => write_config(&gateway.config_dir, config)?,
            Configuration::Text(text) => write_file(&gateway.config_dir, CONFIG_FILE_NAME, &text)?,
        };
        for (relative, contents) in files {
            // Only plain names, so a path cannot leave the directory with `..` or a root.
            let inside = Path::new(relative)
                .components()
                .all(|part| matches!(part, Component::Normal(_)));
            if !inside {
                return Err(format!("{relative} is not inside the configuration directory").into());
            }
            let path = gateway.config_dir.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&path, contents)?;
        }

        let volume = format!(
            "{}:{CONFIG_DIR_IN_CONTAINER}:ro",
            path_text(&gateway.config_dir)?
        );
        let add_host = format!("{HOST_FROM_GATEWAY}:host-gateway");
        let listener = format!("127.0.0.1::{LISTENER_PORT}");
        let readiness = format!("127.0.0.1::{READINESS_PORT}");
        let stats = format!("127.0.0.1::{STATS_PORT}");
        let admin = format!("127.0.0.1::{ADMIN_PORT}");
        let config_file = format!("{CONFIG_DIR_IN_CONTAINER}/{CONFIG_FILE_NAME}");
        let args: Vec<String> = [
            "run",
            "--detach",
            "--name",
            &gateway.name,
            "--label",
            CONTAINER_LABEL,
            "--add-host",
            &add_host,
            "--volume",
            &volume,
            "--publish",
            &listener,
            "--publish",
            &readiness,
            "--publish",
            &stats,
            "--publish",
            &admin,
            image(),
            "--file",
            &config_file,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        run_docker(args).await?;

        // A container that is never started, mounting the same directory with write access, used
        // by `replace_config` to write through Docker.
        run_docker(vec![
            "create".to_owned(),
            "--name".to_owned(),
            gateway.writer_name(),
            "--label".to_owned(),
            CONTAINER_LABEL.to_owned(),
            "--volume".to_owned(),
            format!(
                "{}:{CONFIG_DIR_IN_CONTAINER}",
                path_text(&gateway.config_dir)?
            ),
            image().to_owned(),
        ])
        .await?;

        // Docker reports no ports for a container that has already exited, for example on a bad
        // configuration, so a failure here is reported with the gateway's own explanation.
        let ports = async {
            gateway.listener_port = published_port(&gateway.name, LISTENER_PORT).await?;
            gateway.stats_port = published_port(&gateway.name, STATS_PORT).await?;
            gateway.admin_port = published_port(&gateway.name, ADMIN_PORT).await?;
            published_port(&gateway.name, READINESS_PORT).await
        }
        .await;
        let readiness_port = match ports {
            Ok(port) => port,
            Err(error) => {
                return Err(format!(
                    "could not find the gateway's ports: {error}\n--- agentgateway logs ---\n{}",
                    gateway.logs_now().await
                )
                .into());
            }
        };
        if let Err(error) = gateway.wait_until_ready(readiness_port).await {
            return Err(format!(
                "agentgateway did not become ready: {error}\n--- agentgateway logs ---\n{}",
                gateway.logs_now().await
            )
            .into());
        }
        Ok(gateway)
    }

    /// The URL of `path` on the gateway's HTTP listener, as seen from the test.
    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.listener_port)
    }

    /// The URL of `path` on the gateway's metrics endpoint, as seen from the test.
    pub fn stats_url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.stats_port)
    }

    /// The URL of `path` on the gateway's admin API, as seen from the test. See [`ADMIN_PORT`].
    pub fn admin_url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.admin_port)
    }

    /// Whether the gateway currently has the provider named `provider`, in any `ai` backend, out
    /// of rotation after failures. Read from the admin API's configuration dump, which lists each
    /// priority group's providers as `active` or `rejected`; the configuration must set
    /// `config.adminAddr` (see [`ADMIN_PORT`]).
    pub async fn provider_out_of_rotation(&self, provider: &str) -> Result<bool> {
        let dump: Value = self
            .client
            .get(self.admin_url("/config_dump"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let backends = dump["backends"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        Ok(backends.iter().any(|backend| {
            let groups = backend["backend"]["ai"]["target"]["providers"].as_array();
            groups
                .into_iter()
                .flatten()
                .any(|group| group["rejected"].get(provider).is_some())
        }))
    }

    /// An HTTP client for requests to the gateway.
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    /// The container's name, for running Docker commands by hand while debugging.
    pub fn container_name(&self) -> &str {
        &self.name
    }

    /// Rewrites the configuration file in the mounted directory while the gateway runs.
    ///
    /// The gateway notices changes through file-change notifications. On macOS, Docker runs
    /// containers in a virtual machine, and some setups (Colima's default `mountInotify: false`)
    /// do not pass notifications for host-side writes into it. So the new file is prepared on the
    /// host and then copied in with `docker cp` through a helper container that mounts the same
    /// directory. The write then happens where the gateway can see it, on every platform, and the
    /// file in the mounted directory ends up with the new contents just as if it had been edited
    /// on the host.
    pub async fn replace_config(&self, config: Value) -> Result<()> {
        let staged = write_config(&self.staging_dir, config)?;
        run_docker(vec![
            "cp".to_owned(),
            path_text(&staged)?.to_owned(),
            format!(
                "{}:{CONFIG_DIR_IN_CONTAINER}/{CONFIG_FILE_NAME}",
                self.writer_name()
            ),
        ])
        .await?;
        Ok(())
    }

    /// The container's output so far (standard output and standard error).
    ///
    /// This waits for `docker logs` on the calling thread, so it suits synchronous code such as
    /// a destructor; async code in the harness reads logs without blocking.
    pub fn logs(&self) -> String {
        let output = Command::new("docker")
            .args(["logs", "--timestamps", &self.name])
            .output();
        match output {
            Ok(output) => format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
            Err(error) => format!("(could not read the container logs: {error})"),
        }
    }

    /// Like [`Gateway::logs`], but without blocking the async runtime, and giving up (with a note
    /// in place of the logs) if `docker logs` does not finish in time.
    pub async fn logs_now(&self) -> String {
        let args = ["logs", "--timestamps", &self.name].map(str::to_owned);
        match docker_output(&args).await {
            Ok(output) => format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
            Err(error) => format!("(could not read the container logs: {error})"),
        }
    }

    fn writer_name(&self) -> String {
        format!("{}-writer", self.name)
    }

    async fn wait_until_ready(&self, readiness_port: u16) -> Result<()> {
        let url = format!("http://127.0.0.1:{readiness_port}/healthz/ready");
        let client = &self.client;
        let name = self.name.clone();
        let outcome = poll_until(STARTUP_TIMEOUT, Duration::from_millis(200), || {
            let url = url.clone();
            let name = name.clone();
            async move {
                if let Ok(response) = client.get(&url).send().await
                    && response.status().is_success()
                {
                    return Some(Ok(()));
                }
                // Stop waiting early if the container has exited, for example on a bad config.
                match run_docker(vec![
                    "inspect".to_owned(),
                    "--format".to_owned(),
                    "{{.State.Running}}".to_owned(),
                    name,
                ])
                .await
                {
                    Ok(running) if running.trim() == "true" => None,
                    Ok(_) => Some(Err("the container exited".to_owned())),
                    Err(error) => Some(Err(error.to_string())),
                }
            }
        })
        .await;
        match outcome {
            Some(Ok(())) => Ok(()),
            Some(Err(reason)) => Err(reason.into()),
            None => Err(format!("timed out after {STARTUP_TIMEOUT:?}").into()),
        }
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // Shown with the failing test's output, to explain what the gateway did.
            eprintln!(
                "--- agentgateway logs for {} ---\n{}--- end of agentgateway logs ---",
                self.name,
                self.logs()
            );
        }
        // Removal failures cannot be reported from a destructor; a leftover container carries
        // CONTAINER_LABEL so it can be found and removed by hand.
        let _ = Command::new("docker")
            .args([
                "rm",
                "--force",
                "--volumes",
                &self.name,
                &self.writer_name(),
            ])
            .output();
        // A leftover directory is harmless: it lives under the build output directory.
        let _ = fs::remove_dir_all(&self.config_dir);
        let _ = fs::remove_dir_all(&self.staging_dir);
    }
}

/// Writes `config` as `config.yaml` in `dir`, adding the settings the harness relies on, and
/// returns the file's path.
fn write_config(dir: &Path, mut config: Value) -> Result<PathBuf> {
    let settings = config
        .as_object_mut()
        .ok_or("the agentgateway configuration must be a JSON object")?
        .entry("config")
        .or_insert_with(|| Value::Object(serde_json::Map::new()))
        .as_object_mut()
        .ok_or("the `config` section must be a JSON object")?;
    settings.insert(
        "readinessAddr".to_owned(),
        Value::String(format!("0.0.0.0:{READINESS_PORT}")),
    );
    settings
        .entry("statsAddr")
        .or_insert_with(|| Value::String(format!("0.0.0.0:{STATS_PORT}")));
    let text = serde_json::to_string_pretty(&config)?;
    write_file(dir, CONFIG_FILE_NAME, &text)
}

/// Writes `text` as `file_name` in `dir` and returns the file's path.
///
/// The file is written under another name and then renamed, so a reader never sees half of it.
fn write_file(dir: &Path, file_name: &str, text: &str) -> Result<PathBuf> {
    let staging = dir.join(format!("{file_name}.new"));
    let path = dir.join(file_name);
    fs::write(&staging, text)?;
    fs::rename(&staging, &path)?;
    Ok(path)
}

/// The directory holding each container's configuration directory.
///
/// It is under the workspace's `target` directory rather than the system temporary directory
/// because Docker on macOS (Docker Desktop or Colima) runs in a virtual machine that can only
/// mount some host directories, and the project checkout is one of them.
fn work_root() -> Result<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/behaviour-tests");
    fs::create_dir_all(&root)?;
    Ok(fs::canonicalize(root)?)
}

pub(crate) fn unique_name() -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or_default();
    format!(
        "agw-behaviour-{}-{started}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| format!("path is not valid text: {}", path.display()).into())
}

/// Runs `docker` with `args` without blocking the async runtime, and returns its standard output.
pub(crate) async fn run_docker(args: Vec<String>) -> Result<String> {
    let output = docker_output(&args).await?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(format!(
            "`docker {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into())
    }
}

/// Runs `docker` with `args` and returns its output, whatever its exit status.
///
/// The command runs as an async child process that is killed if the caller stops waiting (for
/// example when a bounded wait times out), and it is given at most `DOCKER_COMMAND_TIMEOUT`.
async fn docker_output(args: &[String]) -> Result<std::process::Output> {
    let child = tokio::process::Command::new("docker")
        .args(args)
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(DOCKER_COMMAND_TIMEOUT, child).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(error)) => {
            Err(format!("could not run docker (is it installed and on PATH?): {error}").into())
        }
        Err(_) => Err(format!(
            "`docker {}` did not finish within {DOCKER_COMMAND_TIMEOUT:?}",
            args.join(" ")
        )
        .into()),
    }
}

/// Returns the host port Docker published for `container_port`.
async fn published_port(name: &str, container_port: u16) -> Result<u16> {
    let output = run_docker(vec![
        "port".to_owned(),
        name.to_owned(),
        format!("{container_port}/tcp"),
    ])
    .await?;
    // Each line looks like `127.0.0.1:32768`.
    output
        .lines()
        .find_map(|line| line.rsplit_once(':')?.1.trim().parse().ok())
        .ok_or_else(|| format!("docker published no port for {container_port}: {output}").into())
}
