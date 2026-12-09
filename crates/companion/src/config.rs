//! Settings, read from a TOML file, with secrets from environment variables.
//!
//! The file holds nothing secret. The database password, if Postgres needs one, comes from the
//! environment variable [`DATABASE_PASSWORD_ENV`]; a database URL in the file that contains a
//! password is refused, so a password cannot end up in a file by mistake.
//!
//! Unknown settings are refused rather than ignored, so a misspelt setting cannot silently fall
//! back to a default. Error messages name the setting that is wrong, never a secret value.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::Path;

use serde::Deserialize;

use crate::Error;

/// The environment variable holding the database password, if Postgres needs one.
pub const DATABASE_PASSWORD_ENV: &str = "COMPANION_DATABASE_PASSWORD";

/// The token types accepted from an issuer that is not configured otherwise: access tokens
/// (RFC 9068).
pub const DEFAULT_TOKEN_TYPES: [&str; 2] = ["at+jwt", "application/at+jwt"];

/// The longest model or group name accepted, in bytes.
pub const MAX_NAME_BYTES: usize = 256;

/// Every setting.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub listen: Listen,
    pub database: Database,
    #[serde(default)]
    pub sign_in: SignIn,
    /// Each server group and the models it serves: `group = ["model", ...]`. A model belongs to
    /// at most one group.
    pub model_groups: BTreeMap<String, Vec<String>>,
    pub policy: Policy,
    #[serde(default)]
    pub log: Log,
}

/// Where each server listens.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Listen {
    /// The `ext_authz` gRPC service agentgateway calls for both checks.
    #[serde(default = "default_checks")]
    pub checks: SocketAddr,
    /// The OpenTelemetry (OTLP) log receiver for cost reports, over gRPC.
    #[serde(default = "default_cost_reports")]
    pub cost_reports: SocketAddr,
    /// HTTP: health, readiness, metrics, and the model list, budget, and admin routes.
    #[serde(default = "default_http")]
    pub http: SocketAddr,
}

// The defaults listen on this machine only: the service has no authentication of its own on
// these ports, so listening more widely must be a choice, made in the file.
fn default_checks() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 9000))
}

fn default_cost_reports() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 4317))
}

fn default_http() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 9100))
}

impl Default for Listen {
    fn default() -> Self {
        Self {
            checks: default_checks(),
            cost_reports: default_cost_reports(),
            http: default_http(),
        }
    }
}

/// The Postgres database.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Database {
    /// A `postgres://user@host:port/database` URL without a password.
    pub url: String,
    /// The most connections open at once.
    #[serde(default = "default_pool_size")]
    pub pool_size: usize,
    /// How many audit batches are written at the same time.
    #[serde(default = "default_audit_writers")]
    pub audit_writers: usize,
    /// How long to wait at startup for Postgres to accept connections, in seconds.
    #[serde(default = "default_startup_wait")]
    pub startup_wait_seconds: u64,
}

fn default_pool_size() -> usize {
    48
}

fn default_audit_writers() -> usize {
    4
}

fn default_startup_wait() -> u64 {
    60
}

/// Which signed-in callers the gateway check accepts.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignIn {
    /// Issuers whose tokens are accepted with other types than [`DEFAULT_TOKEN_TYPES`]. agentgateway
    /// has already verified the token's issuer, signature, audience, and expiry; this only decides
    /// which token types count as access tokens.
    #[serde(default)]
    pub issuers: Vec<Issuer>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Issuer {
    /// The issuer, exactly as in the token's `iss` claim.
    pub issuer: String,
    /// The token types (`typ` header) accepted from this issuer.
    #[serde(default = "default_token_types")]
    pub token_types: Vec<String>,
    /// Accept tokens without a `typ` header from this issuer.
    #[serde(default)]
    pub accept_untyped: bool,
}

fn default_token_types() -> Vec<String> {
    DEFAULT_TOKEN_TYPES.map(str::to_owned).to_vec()
}

/// What decides whether a signed-in caller may use a model.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Policy {
    /// Every signed-in caller may use every model in a group. A stand-in until the Cedar policy
    /// service is connected; it must be chosen explicitly, because it allows more than a real
    /// policy would.
    AllowSignedIn,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Log {
    /// `error`, `warn`, `info`, `debug`, or `trace`.
    #[serde(default = "default_log_level")]
    pub level: String,
}

fn default_log_level() -> String {
    "info".to_owned()
}

impl Default for Log {
    fn default() -> Self {
        Self {
            level: default_log_level(),
        }
    }
}

impl Config {
    /// Reads and checks the file at `path`.
    pub fn load(path: &Path) -> Result<Self, Error> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        Self::parse(&text).map_err(|error| format!("{}: {error}", path.display()).into())
    }

    /// Parses and checks settings written in TOML.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let config: Self = toml::from_str(text)?;
        config.check()?;
        Ok(config)
    }

    fn check(&self) -> Result<(), Error> {
        let url = self.database_url()?;
        if url.get_password().is_some() {
            return Err(format!(
                "database.url must not contain a password; set {DATABASE_PASSWORD_ENV} instead"
            )
            .into());
        }
        if self.database.pool_size == 0 || self.database.audit_writers == 0 {
            return Err("database.pool_size and database.audit_writers must be at least 1".into());
        }
        if self.database.audit_writers >= self.database.pool_size {
            return Err(
                "database.audit_writers must be smaller than database.pool_size, so checks and \
                 charges still get connections"
                    .into(),
            );
        }
        self.model_routes()?;
        for issuer in &self.sign_in.issuers {
            if issuer.issuer.is_empty() {
                return Err("sign_in.issuers: an issuer is empty".into());
            }
            if issuer.token_types.is_empty() && !issuer.accept_untyped {
                return Err(format!(
                    "sign_in.issuers: {:?} accepts no token at all",
                    issuer.issuer
                )
                .into());
            }
        }
        if self.log.level.parse::<tracing::Level>().is_err() {
            return Err("log.level must be error, warn, info, debug, or trace".into());
        }
        Ok(())
    }

    /// The database connection settings, without a password.
    pub fn database_url(&self) -> Result<tokio_postgres::Config, Error> {
        self.database
            .url
            .parse::<tokio_postgres::Config>()
            // The parser's message can quote the URL, so it is not passed on.
            .map_err(|_| "database.url is not a valid postgres:// URL".into())
    }

    /// The database connection settings, with the password from [`DATABASE_PASSWORD_ENV`] if it
    /// is set.
    pub fn database_connection(&self) -> Result<tokio_postgres::Config, Error> {
        let mut url = self.database_url()?;
        match std::env::var(DATABASE_PASSWORD_ENV) {
            Ok(password) => {
                url.password(password);
            }
            Err(std::env::VarError::NotPresent) => {}
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(format!("{DATABASE_PASSWORD_ENV} is not valid text").into());
            }
        }
        Ok(url)
    }

    /// Each model's server group, checked: names are non-empty, at most [`MAX_NAME_BYTES`] long,
    /// and printable ASCII without spaces (a group name becomes a header value that routes match
    /// exactly), and no model is in two groups.
    pub fn model_routes(&self) -> Result<HashMap<String, String>, Error> {
        let mut routes = HashMap::new();
        if self.model_groups.is_empty() {
            return Err("model_groups lists no group".into());
        }
        for (group, models) in &self.model_groups {
            if !is_plain_name(group) {
                return Err(format!(
                    "model_groups: group {group:?} must be 1 to {MAX_NAME_BYTES} printable ASCII \
                     characters without spaces"
                )
                .into());
            }
            for model in models {
                if model.is_empty() || model.len() > MAX_NAME_BYTES || model.contains('\0') {
                    return Err(format!(
                        "model_groups.{group}: model names must be 1 to {MAX_NAME_BYTES} bytes \
                         without NUL characters"
                    )
                    .into());
                }
                if let Some(other) = routes.insert(model.clone(), group.clone()) {
                    return Err(format!(
                        "model_groups: model {model:?} is in both {other:?} and {group:?}"
                    )
                    .into());
                }
            }
        }
        Ok(routes)
    }
}

fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name.bytes().all(|byte| byte.is_ascii_graphic())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"
        [database]
        url = "postgres://companion@db:5432/companion"

        [model_groups]
        group-a = ["model-a", "model-b"]
        group-k = ["fraud-detector"]

        [policy]
        kind = "allow-signed-in"
    "#;

    #[test]
    fn a_minimal_file_gets_safe_defaults() {
        let config = Config::parse(MINIMAL).expect("valid");
        assert_eq!(config.listen.checks, "127.0.0.1:9000".parse().unwrap());
        assert_eq!(
            config.listen.cost_reports,
            "127.0.0.1:4317".parse().unwrap()
        );
        assert_eq!(config.listen.http, "127.0.0.1:9100".parse().unwrap());
        assert_eq!(config.database.pool_size, 48);
        assert_eq!(config.policy, Policy::AllowSignedIn);
        let routes = config.model_routes().expect("routes");
        assert_eq!(routes["model-b"], "group-a");
        assert_eq!(routes["fraud-detector"], "group-k");
        assert!(config.sign_in.issuers.is_empty());
    }

    #[test]
    fn the_policy_must_be_chosen_explicitly() {
        let without_policy = MINIMAL.replace("[policy]\n        kind = \"allow-signed-in\"", "");
        assert!(Config::parse(&without_policy).is_err());
        let unknown = MINIMAL.replace("allow-signed-in", "allow-everyone");
        assert!(Config::parse(&unknown).is_err());
    }

    #[test]
    fn a_password_in_the_file_is_refused_without_repeating_it() {
        let with_password = MINIMAL.replace("companion@db", "companion:hunter2@db");
        let error = Config::parse(&with_password)
            .expect_err("refused")
            .to_string();
        assert!(error.contains(DATABASE_PASSWORD_ENV), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
        let broken = MINIMAL.replace("postgres://companion@db:5432/companion", "nonsense:x:y@");
        let error = Config::parse(&broken).expect_err("refused").to_string();
        assert!(!error.contains("nonsense"), "{error}");
    }

    #[test]
    fn unknown_settings_are_refused() {
        let misspelt = format!("{MINIMAL}\n[log]\nlevle = \"debug\"\n");
        assert!(Config::parse(&misspelt).is_err());
    }

    #[test]
    fn a_model_in_two_groups_or_an_unroutable_group_name_is_refused() {
        let twice = MINIMAL.replace("[\"fraud-detector\"]", "[\"fraud-detector\", \"model-a\"]");
        assert!(Config::parse(&twice).is_err());
        let spaced = MINIMAL.replace("group-k =", "\"group k\" =");
        assert!(Config::parse(&spaced).is_err());
        let empty_model = MINIMAL.replace("[\"fraud-detector\"]", "[\"\"]");
        assert!(Config::parse(&empty_model).is_err());
    }

    #[test]
    fn issuers_can_accept_other_token_types() {
        let text = format!(
            "{MINIMAL}\n[[sign_in.issuers]]\nissuer = \"https://legacy\"\naccept_untyped = true\n"
        );
        let config = Config::parse(&text).expect("valid");
        let issuer = &config.sign_in.issuers[0];
        assert_eq!(issuer.token_types, DEFAULT_TOKEN_TYPES.map(str::to_owned));
        assert!(issuer.accept_untyped);
        let none = format!(
            "{MINIMAL}\n[[sign_in.issuers]]\nissuer = \"https://legacy\"\ntoken_types = []\n"
        );
        assert!(Config::parse(&none).is_err());
    }

    #[test]
    fn audit_writers_leave_connections_for_checks() {
        let text = MINIMAL.replace(
            "url = \"postgres://companion@db:5432/companion\"",
            "url = \"postgres://companion@db:5432/companion\"\npool_size = 4\naudit_writers = 4",
        );
        assert!(Config::parse(&text).is_err());
    }
}
