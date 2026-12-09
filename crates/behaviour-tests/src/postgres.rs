//! Runs the official Postgres image in Docker for a test that needs a database: agentgateway's,
//! or the companion service's.
//!
//! By default the container is not published on any host port: the gateway container reaches it
//! at its address on Docker's default bridge network. [`Postgres::start_for_host`] also publishes
//! it on a port of the test machine's loopback interface, for code running in the test process.
//! Because only the test machine can connect to it and it holds only test data, it accepts
//! connections without a password, which keeps any credential out of the configuration and the
//! Docker command line.

use std::process::Command;
use std::time::Duration;

use crate::Result;
use crate::gateway::{CONTAINER_LABEL, run_docker, unique_name};
use crate::wait::poll_until;

/// The official Postgres image, pinned by digest so every run uses the same database server.
///
/// It is read from `deploy/postgres-test.image`, the only place the reference is written down, so
/// CI can pull the same image before the tests start.
pub fn image() -> &'static str {
    include_str!("../../../deploy/postgres-test.image").trim()
}

/// The database and user agentgateway connects as.
const DATABASE: &str = "agentgateway";

/// How long to wait for Postgres to accept connections. It usually takes a few seconds; the rest
/// is headroom for slow machines and the first image pull.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(120);

/// A running Postgres container. It is removed when dropped.
pub struct Postgres {
    name: String,
    address: String,
    /// The `host:port` the test process reaches the database at, when published.
    host_address: Option<String>,
}

impl Postgres {
    /// Starts a Postgres container and waits until it accepts connections over TCP.
    pub async fn start() -> Result<Self> {
        Self::start_with(false).await
    }

    /// Like [`Postgres::start`], and also publishes the database on a free port of the test
    /// machine's loopback interface, so code in the test process can connect to
    /// [`Postgres::url_from_host`].
    pub async fn start_for_host() -> Result<Self> {
        Self::start_with(true).await
    }

    async fn start_with(publish: bool) -> Result<Self> {
        let mut postgres = Self {
            name: format!("{}-postgres", unique_name()),
            address: String::new(),
            host_address: None,
        };
        let mut arguments = [
            "run",
            "--detach",
            "--name",
            &postgres.name,
            "--label",
            CONTAINER_LABEL,
            "--env",
            "POSTGRES_HOST_AUTH_METHOD=trust",
            "--env",
            &format!("POSTGRES_USER={DATABASE}"),
            "--env",
            &format!("POSTGRES_DB={DATABASE}"),
        ]
        .map(str::to_owned)
        .to_vec();
        if publish {
            // A port chosen by Docker, on the loopback interface only.
            arguments.extend(["--publish".to_owned(), "127.0.0.1::5432".to_owned()]);
        }
        arguments.push(image().to_owned());
        run_docker(arguments).await?;
        postgres.address = run_docker(vec![
            "inspect".to_owned(),
            "--format".to_owned(),
            "{{with index .NetworkSettings.Networks \"bridge\"}}{{.IPAddress}}{{end}}".to_owned(),
            postgres.name.clone(),
        ])
        .await?
        .trim()
        .to_owned();
        if postgres.address.is_empty() {
            return Err(
                "the Postgres container has no address on the default bridge network".into(),
            );
        }
        // While the image initialises the database it listens only on a local socket, so a
        // successful check over TCP means the final server is up.
        let name = postgres.name.clone();
        let ready = poll_until(STARTUP_TIMEOUT, Duration::from_millis(250), || {
            let name = name.clone();
            async move {
                run_docker(
                    [
                        "exec",
                        &name,
                        "pg_isready",
                        "--host",
                        "127.0.0.1",
                        "--username",
                        DATABASE,
                        "--dbname",
                        DATABASE,
                    ]
                    .map(str::to_owned)
                    .to_vec(),
                )
                .await
                .ok()
            }
        })
        .await;
        if ready.is_none() {
            return Err(format!(
                "Postgres did not accept connections within {STARTUP_TIMEOUT:?}\n{}",
                postgres.logs()
            )
            .into());
        }
        if publish {
            let published = run_docker(vec![
                "port".to_owned(),
                postgres.name.clone(),
                "5432/tcp".to_owned(),
            ])
            .await?;
            let address = published
                .lines()
                .find(|line| line.starts_with("127.0.0.1:"))
                .ok_or_else(|| {
                    format!("Postgres was not published on the loopback interface: {published}")
                })?;
            postgres.host_address = Some(address.trim().to_owned());
        }
        Ok(postgres)
    }

    /// The connection URL the test process uses, for a container started with
    /// [`Postgres::start_for_host`].
    pub fn url_from_host(&self) -> Result<String> {
        let address = self
            .host_address
            .as_deref()
            .ok_or("this Postgres container was not published to the test machine")?;
        Ok(format!("postgres://{DATABASE}@{address}/{DATABASE}"))
    }

    /// The connection URL agentgateway uses to reach this database from its container.
    pub fn url_from_gateway(&self) -> String {
        format!("postgres://{DATABASE}@{}:5432/{DATABASE}", self.address)
    }

    /// Runs an SQL query with `psql` inside the container and returns its unaligned output.
    pub async fn query(&self, sql: &str) -> Result<String> {
        run_docker(
            [
                "exec",
                &self.name,
                "psql",
                "--username",
                DATABASE,
                "--dbname",
                DATABASE,
                "--no-align",
                "--tuples-only",
                "--command",
                sql,
            ]
            .map(str::to_owned)
            .to_vec(),
        )
        .await
    }

    fn logs(&self) -> String {
        match Command::new("docker").args(["logs", &self.name]).output() {
            Ok(output) => format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
            Err(error) => format!("(could not read the Postgres logs: {error})"),
        }
    }
}

impl Drop for Postgres {
    fn drop(&mut self) {
        // Removal failures cannot be reported from a destructor; a leftover container carries
        // CONTAINER_LABEL so it can be found and removed by hand.
        let _ = Command::new("docker")
            .args(["rm", "--force", "--volumes", &self.name])
            .output();
    }
}
