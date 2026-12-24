//! Environment variables as the second source of the settings in [`crate::config`].
//!
//! A setting's variable is its path in the settings file, in capitals, with `_` for each `.` and
//! `COMPANION_` in front: `database.url` is `COMPANION_DATABASE_URL`. [`SETTINGS`] lists the
//! settings that have one. Lists whose entries have several parts, and tables with names of the
//! operator's choosing, are read from the settings file only.
//!
//! Errors name the variable, never its value.

use std::ffi::OsString;

use toml::{Table, Value};

use crate::Error;
use crate::config::{Config, DATABASE_PASSWORD_ENV, SIGN_IN_CLIENT_SECRET_ENV};

const PREFIX: &str = "COMPANION_";

/// The variable naming the settings file, which the command line reads.
const SETTINGS_FILE_ENV: &str = "COMPANION_CONFIG";

/// How a variable's text is read.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Form {
    Text,
    /// A whole number, zero or more.
    Number,
    /// `true` or `false`.
    Switch,
    /// Texts separated by commas.
    List,
}

/// Every setting an environment variable can give.
pub(crate) const SETTINGS: &[(&str, Form)] = &[
    ("listen.checks", Form::Text),
    ("listen.cost_reports", Form::Text),
    ("listen.http", Form::Text),
    ("database.url", Form::Text),
    ("database.pool_size", Form::Number),
    ("database.audit_writers", Form::Number),
    ("database.startup_wait_seconds", Form::Number),
    ("database.charge_pool_size", Form::Number),
    ("sign_in.model_resource", Form::Text),
    ("sign_in.mcp_resource", Form::Text),
    ("sign_in.claims.user", Form::Text),
    ("sign_in.claims.team", Form::Text),
    ("sign_in.claims.organization", Form::Text),
    ("sign_in.claims.roles", Form::Text),
    ("policy.kind", Form::Text),
    ("policy.url", Form::Text),
    ("policy.timeout_ms", Form::Number),
    ("policy.tool_call_timeout_ms", Form::Number),
    ("policy.tool_list_timeout_ms", Form::Number),
    ("budgets.time_zone", Form::Text),
    ("mcp.max_tools_per_list", Form::Number),
    ("mcp.max_message_bytes", Form::Number),
    ("mcp.tool_reviews.mode", Form::Text),
    ("live_voice.model", Form::Text),
    ("live_voice.endpoint", Form::Text),
    ("live_voice.max_seconds", Form::Number),
    ("reconciliation.gateways", Form::List),
    ("reconciliation.interval_seconds", Form::Number),
    ("reconciliation.settle_seconds", Form::Number),
    ("reconciliation.horizon_seconds", Form::Number),
    ("reconciliation.tolerance_reports", Form::Number),
    ("reconciliation.tolerance_tokens", Form::Number),
    ("retention.detail_days", Form::Number),
    ("retention.daily_months", Form::Number),
    ("retention.weekly_months", Form::Number),
    ("retention.monthly_months", Form::Number),
    ("admin.resource", Form::Text),
    ("admin.listen", Form::Text),
    ("admin.mcp_agents_only", Form::Switch),
    ("admin.browser_sign_in.public_url", Form::Text),
    ("admin.browser_sign_in.issuer", Form::Text),
    ("admin.browser_sign_in.client_id", Form::Text),
    ("admin.browser_sign_in.display_name", Form::Text),
    ("admin.browser_sign_in.additional_scopes", Form::List),
    ("admin.browser_sign_in.idle_minutes", Form::Number),
    ("admin.browser_sign_in.max_hours", Form::Number),
    ("log.level", Form::Text),
];

/// The environment variable of the setting `path`.
pub(crate) fn variable(path: &str) -> String {
    format!("{PREFIX}{}", path.replace('.', "_").to_ascii_uppercase())
}

/// The settings the environment gives.
#[derive(Debug, Default)]
pub(crate) struct Variables {
    set: Vec<(&'static str, Value)>,
    /// Variables with the service's prefix that are not settings.
    pub(crate) unknown: Vec<String>,
}

impl Variables {
    /// Reads the settings among `environment`. A variable that is empty counts as not set, so a
    /// Compose file can pass one on whether or not it has a value. Each value is checked on its
    /// own, so a mistake is reported under the variable that holds it.
    pub(crate) fn read(
        environment: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Result<Self, Error> {
        let mut variables = Self::default();
        for (name, value) in environment {
            let Some(name) = name.to_str().filter(|name| name.starts_with(PREFIX)) else {
                continue;
            };
            let Some(&(path, form)) = SETTINGS.iter().find(|(path, _)| variable(path) == name)
            else {
                if ![
                    DATABASE_PASSWORD_ENV,
                    SIGN_IN_CLIENT_SECRET_ENV,
                    SETTINGS_FILE_ENV,
                ]
                .contains(&name)
                {
                    variables.unknown.push(name.to_owned());
                }
                continue;
            };
            if value.is_empty() {
                continue;
            }
            let value = value
                .to_str()
                .ok_or_else(|| format!("{name} is not valid text"))?;
            let value = read_form(form, value).map_err(|wanted| format!("{name}: {wanted}"))?;
            let mut alone = Table::new();
            insert(&mut alone, path, value.clone());
            if Value::Table(alone).try_into::<Config>().is_err() {
                return Err(format!("{name}: invalid value for {path}").into());
            }
            variables.set.push((path, value));
        }
        // The environment lists variables in no particular order; reports keep one.
        variables.set.sort_by_key(|(path, _)| *path);
        variables.unknown.sort();
        Ok(variables)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    /// The names of the variables given for the settings whose path starts with `section`.
    pub(crate) fn given(&self, section: &str) -> String {
        let names: Vec<String> = self
            .set
            .iter()
            .filter(|(path, _)| path.starts_with(section))
            .map(|(path, _)| variable(path))
            .collect();
        names.join(", ")
    }

    /// Writes the variables over `file`, the settings file's table, and returns the settings
    /// both give. A variable wins over the file.
    pub(crate) fn overlay(&self, file: &mut Table) -> Vec<&'static str> {
        let mut overridden: Vec<&'static str> = self
            .set
            .iter()
            .map(|(path, _)| *path)
            .filter(|path| holds(file, path))
            .collect();
        // The other settings of `[policy]` belong to the Cedar policy. Choosing to allow every
        // signed-in caller in the environment replaces the file's whole section.
        if self
            .set
            .iter()
            .any(|(path, value)| *path == "policy.kind" && value.as_str() != Some("cedar"))
            && file.remove("policy").is_some()
            && !overridden.contains(&"policy.kind")
        {
            overridden.push("policy.kind");
        }
        for (path, value) in &self.set {
            insert(file, path, value.clone());
        }
        overridden
    }
}

fn read_form(form: Form, text: &str) -> Result<Value, &'static str> {
    match form {
        Form::Text => Ok(Value::String(text.to_owned())),
        Form::Number => text
            .parse::<u64>()
            .ok()
            .and_then(|number| i64::try_from(number).ok())
            .map(Value::Integer)
            .ok_or("expected a whole number"),
        Form::Switch => text
            .parse::<bool>()
            .map(Value::Boolean)
            .map_err(|_| "expected true or false"),
        Form::List => Ok(Value::Array(
            text.split(',')
                .map(|entry| Value::String(entry.trim().to_owned()))
                .collect(),
        )),
    }
}

/// Sets the value at the dotted `path` of `table`, adding the tables on the way.
fn insert(table: &mut Table, path: &str, value: Value) {
    match path.split_once('.') {
        None => {
            table.insert(path.to_owned(), value);
        }
        Some((head, rest)) => {
            // The file was read as settings before this, so a section is a table.
            if let Value::Table(inner) = table
                .entry(head)
                .or_insert_with(|| Value::Table(Table::new()))
            {
                insert(inner, rest, value);
            }
        }
    }
}

fn holds(table: &Table, path: &str) -> bool {
    match path.split_once('.') {
        None => table.contains_key(path),
        Some((head, rest)) => table
            .get(head)
            .and_then(Value::as_table)
            .is_some_and(|inner| holds(inner, rest)),
    }
}

/// `message` followed by the variables of the settings it names, so whoever reads it knows what
/// to set.
pub(crate) fn name_variables(message: &str) -> String {
    let in_name = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let bytes = message.as_bytes();
    let mentions = |path: &str| {
        message.match_indices(path).any(|(start, _)| {
            let end = start + path.len();
            let longer_before =
                start > 0 && (in_name(bytes[start - 1]) || bytes[start - 1] == b'.');
            let longer_after = bytes.get(end).is_some_and(|&next| {
                in_name(next)
                    || (next == b'.' && bytes.get(end + 1).is_some_and(|&next| in_name(next)))
            });
            !longer_before && !longer_after
        })
    };
    let named: Vec<String> = SETTINGS
        .iter()
        .filter(|(path, _)| mentions(path))
        .map(|(path, _)| variable(path))
        .filter(|name| !message.contains(name.as_str()))
        .collect();
    if named.is_empty() {
        message.to_owned()
    } else {
        format!("{message} ({})", named.join(", "))
    }
}
