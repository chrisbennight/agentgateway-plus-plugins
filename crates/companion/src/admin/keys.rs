//! API keys and teams through the admin API: creating, changing, revoking and listing keys, and
//! creating a team before anyone uses it (what a key is: [`crate::keys`]).
//!
//! - A key's id is `key:<name>`. Its record is a user record, so budgets, blocking (with
//!   `block_user`), the change history, charges and the audit log name it like a person. A record
//!   is never removed, so a name is never used again.
//! - The secret is answered once, when the key is created or the secret replaced. It is not
//!   stored, not even with the answer kept for a repeated request (see [`super::idempotency`]).
//! - A key may hold a dashboard role or limited admin permissions. Only a full admin, a caller
//!   with the admin role, may create such a key or change one in any way, so that managing keys
//!   never gives anyone more access than they have. For the same reason a new key's own budgets
//!   need the permission to manage budgets.
//! - The command [`create_admin_key`] makes a key with the admin role without anyone signed in,
//!   for whoever can run the service against its database.
//! - A change that takes dashboard access from a key, also for a while, ends the browser sessions
//!   the key started (see [`super::session`]), so no later change brings them back.
//!
//! Every change runs in one transaction, is recorded in `admin_changes` with the target `user`,
//! and is made only at the version the admin read. It locks the key's record first, so two
//! changes to one key take turns and the second is decided on what the first left. It also raises
//! the `keys` data revision (see [`crate::revisions`]).

use std::collections::BTreeSet;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::response::Response;
use deadpool_postgres::Pool;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use tokio_postgres::Transaction;

use super::auth::Admin;
use super::operations::Permission;
use super::session;
use super::store::{self, Actor, Interface, MAX_PAGE, StoreError};
use super::{AdminState, Answer, Once, agents, body, change, failed, now, number, ok, query};
use crate::budgets::{ADD_BUDGET_UNLESS_SAME_PERIODS, budget_parameters};
use crate::check::identity::{MAX_IDENTITY_BYTES, MAX_ROLES};
use crate::config::{AdminRole, BudgetEntry, Config};
use crate::keys::{KEY_PREFIX, hash, hint, key_id, valid_name};
use crate::ledger::OwnerKind;
use crate::period::Zone;
use crate::revisions::{Area, bump};

type Result<T> = std::result::Result<T, StoreError>;

/// The refusal of a change to a key with admin access by someone who is not a full admin.
const NEEDS_FULL_ADMIN: &str = "Only a full admin can create or change a key that has a dashboard \
                                role or admin permissions.";

/// The refusal of a new key's own budgets by someone who may not manage budgets.
const NEEDS_MANAGE_BUDGETS: &str = "Setting a key's budgets needs the permission manage_budgets; \
                                    leave budgets out to give the key the default budgets.";

/// A budget of a new key's own, written as other budgets are, without an owner.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyBudget {
    pub period: String,
    pub limit: String,
    pub length: Option<String>,
    pub start: Option<String>,
}

fn yes() -> bool {
    true
}

/// A new key as the API takes it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewKey {
    pub name: String,
    pub team: Option<String>,
    pub organization: Option<String>,
    #[serde(default)]
    pub roles: Vec<String>,
    pub expires_at: Option<String>,
    #[serde(default = "yes")]
    pub model_access: bool,
    #[serde(default)]
    pub tool_access: bool,
    pub dashboard_role: Option<String>,
    #[serde(default)]
    pub permission_sets: Vec<String>,
    /// The key's own budgets; without any it receives the default budgets of a new user.
    #[serde(default)]
    pub budgets: Vec<KeyBudget>,
}

/// Tells a field given as null, which clears it, from a field left out, which stays.
fn given<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(deserializer).map(Some)
}

/// Reads a field that cannot be empty, so that null is refused and not taken as left out.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

/// A change to a key: each field given replaces the key's, and each left out stays.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyChange {
    pub version: i64,
    #[serde(default, deserialize_with = "given")]
    pub team: Option<Option<String>>,
    #[serde(default, deserialize_with = "given")]
    pub organization: Option<Option<String>>,
    #[serde(default, deserialize_with = "given")]
    pub roles: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "given")]
    pub expires_at: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    pub model_access: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    pub tool_access: Option<bool>,
    #[serde(default, deserialize_with = "given")]
    pub dashboard_role: Option<Option<String>>,
    #[serde(default, deserialize_with = "given")]
    pub permission_sets: Option<Option<Vec<String>>>,
}

/// A replacement of a key's secret.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretReplacement {
    pub version: i64,
    /// When the old secret stops working; at once when not given.
    pub old_secret_ends_at: Option<String>,
}

/// A new team.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewTeam {
    pub id: String,
}

/// What a key is set to, checked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Settings {
    team: Option<String>,
    org: Option<String>,
    roles: Vec<String>,
    model_access: bool,
    tool_access: bool,
    dashboard_role: Option<String>,
    permission_sets: Vec<String>,
    /// In seconds since 1970.
    expires_at: Option<i64>,
}

impl Settings {
    fn admin_access(&self) -> bool {
        self.dashboard_role.is_some() || !self.permission_sets.is_empty()
    }
}

fn invalid(message: impl Into<String>) -> StoreError {
    StoreError::Invalid(message.into())
}

fn owner_id(id: Option<String>) -> Result<Option<String>> {
    id.map(|id| store::checked_id(&id).map(str::to_owned))
        .transpose()
}

fn checked_roles(roles: Vec<String>) -> Result<Vec<String>> {
    if roles.len() > MAX_ROLES
        || roles
            .iter()
            .any(|role| role.is_empty() || role.len() > MAX_IDENTITY_BYTES || role.contains('\0'))
    {
        return Err(invalid(format!(
            "roles must be at most {MAX_ROLES} names of 1 to {MAX_IDENTITY_BYTES} bytes without \
             NUL characters"
        )));
    }
    Ok(roles)
}

fn checked_dashboard_role(role: Option<String>) -> Result<Option<String>> {
    match role {
        None => Ok(None),
        Some(name) => match AdminRole::named(&name) {
            Some(AdminRole::Agent) | None => Err(invalid(
                "dashboard_role must be admin, viewer, finance_viewer, team_lead or developer; \
                 give limited permissions as permission_sets",
            )),
            Some(_) => Ok(Some(name)),
        },
    }
}

fn checked_sets(sets: &[String]) -> Result<Vec<String>> {
    Ok(agents::checked_sets(sets)?
        .into_iter()
        .map(str::to_owned)
        .collect())
}

fn one_kind_of_access(settings: &Settings) -> Result<()> {
    if settings.dashboard_role.is_some() && !settings.permission_sets.is_empty() {
        return Err(invalid(
            "a key has a dashboard_role or permission_sets, not both",
        ));
    }
    Ok(())
}

/// A time given in a request, such as `2027-01-01T00:00:00Z`, in seconds since 1970.
fn time(field: &str, text: &str) -> Result<i64> {
    text.parse::<jiff::Timestamp>()
        .map(jiff::Timestamp::as_second)
        .map_err(|_| {
            invalid(format!(
                "{field} must be a date and time with its offset from UTC, such as \
                 2027-01-01T00:00:00Z"
            ))
        })
}

fn expiry(text: Option<String>) -> Result<Option<i64>> {
    let Some(text) = text else {
        return Ok(None);
    };
    let at = time("expires_at", &text)?;
    if at <= now() {
        return Err(invalid("expires_at must be in the future"));
    }
    Ok(Some(at))
}

/// The columns [`key_json`] reads, of `users u` joined with `agents a`.
const KEY_COLUMNS: &str = "u.id, u.team_id, u.org_id, u.roles, u.model_access, u.tool_access,
    u.dashboard_role, coalesce(a.permission_sets, '{}'),
    to_char(u.expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
    to_char(u.revoked_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
    u.blocked, u.block_version, u.version,
    to_char(u.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
    (SELECT s.hint FROM key_secrets s WHERE s.key_id = u.id AND s.ends_at IS NULL),
    (SELECT coalesce(jsonb_agg(jsonb_build_object('hint', s.hint, 'ends_at',
                to_char(s.ends_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'))
                ORDER BY s.ends_at, s.hint), '[]')::text
       FROM key_secrets s
      WHERE s.key_id = u.id AND s.ends_at > now() AND u.revoked_at IS NULL)";

const KEY_TABLES: &str = "users u LEFT JOIN agents a ON a.key_id = u.id";

/// A key as the API and the change records show it. It holds no secret.
fn key_json(row: &tokio_postgres::Row) -> Result<Value> {
    let id: String = row.try_get(0)?;
    let name = id.split_once(':').map_or("", |(_, name)| name).to_owned();
    Ok(json!({
        "id": id,
        "name": name,
        "team": row.try_get::<_, Option<String>>(1)?,
        "organization": row.try_get::<_, Option<String>>(2)?,
        "roles": row.try_get::<_, Vec<String>>(3)?,
        "model_access": row.try_get::<_, bool>(4)?,
        "tool_access": row.try_get::<_, bool>(5)?,
        "dashboard_role": row.try_get::<_, Option<String>>(6)?,
        "permission_sets": row.try_get::<_, Vec<String>>(7)?,
        "expires_at": row.try_get::<_, Option<String>>(8)?,
        "revoked_at": row.try_get::<_, Option<String>>(9)?,
        "blocked": row.try_get::<_, bool>(10)?,
        "block_version": row.try_get::<_, i64>(11)?,
        "version": row.try_get::<_, i64>(12)?,
        "created_at": row.try_get::<_, String>(13)?,
        "hint": row.try_get::<_, Option<String>>(14)?,
        "replaced_secrets": store::json_column(row, 15)?,
    }))
}

async fn key_in(transaction: &Transaction<'_>, id: &str) -> Result<Value> {
    let row = transaction
        .query_one(
            &format!("SELECT {KEY_COLUMNS} FROM {KEY_TABLES} WHERE u.id = $1"),
            &[&id],
        )
        .await?;
    key_json(&row)
}

/// A key locked for the rest of a change's transaction.
struct Locked {
    id: String,
    settings: Settings,
    revoked: bool,
    /// The key as it was before the change.
    shown: Value,
}

/// Locks the key called `name`, for a change at `version`. The row is locked first and read
/// after, so what is read includes whatever a change that held the lock before committed. A
/// key with admin access is refused to anyone but a full admin before anything of it is answered.
async fn locked(
    transaction: &Transaction<'_>,
    name: &str,
    version: i64,
    full_admin: bool,
) -> Result<Locked> {
    let missing = StoreError::NotFound("no key has this name");
    if !valid_name(name) {
        return Err(missing);
    }
    let id = key_id(name);
    let found = transaction
        .query_opt(
            "SELECT 1 FROM users WHERE id = $1 AND kind = 'key' FOR UPDATE",
            &[&id],
        )
        .await?;
    if found.is_none() {
        return Err(missing);
    }
    let row = transaction
        .query_one(
            "SELECT u.team_id, u.org_id, u.roles, u.model_access, u.tool_access,
                    u.dashboard_role, coalesce(a.permission_sets, '{}'),
                    floor(extract(epoch FROM u.expires_at))::bigint, u.revoked_at IS NOT NULL
             FROM users u LEFT JOIN agents a ON a.key_id = u.id WHERE u.id = $1",
            &[&id],
        )
        .await?;
    let settings = Settings {
        team: row.try_get(0)?,
        org: row.try_get(1)?,
        roles: row.try_get(2)?,
        model_access: row.try_get(3)?,
        tool_access: row.try_get(4)?,
        dashboard_role: row.try_get(5)?,
        permission_sets: row.try_get(6)?,
        expires_at: row.try_get(7)?,
    };
    require(full_admin, settings.admin_access())?;
    let shown = key_in(transaction, &id).await?;
    if shown["version"] != version {
        return Err(StoreError::Conflict(
            "the key has changed since it was read; read it again",
            shown,
        ));
    }
    Ok(Locked {
        id,
        settings,
        revoked: row.try_get(8)?,
        shown,
    })
}

fn require(full_admin: bool, admin_access: bool) -> Result<()> {
    if admin_access && !full_admin {
        return Err(StoreError::Forbidden(NEEDS_FULL_ADMIN));
    }
    Ok(())
}

/// Locks the user `id` to be blocked or unblocked, and refuses a key with admin access to anyone
/// but a full admin. Returns whether it is a key. A user with no record is refused here, so that
/// none can appear between this check and the change.
pub(super) async fn before_blocking(
    transaction: &Transaction<'_>,
    id: &str,
    full_admin: bool,
) -> Result<bool> {
    let row = transaction
        .query_opt(
            "SELECT kind = 'key' FROM users WHERE id = $1 FOR UPDATE",
            &[&id],
        )
        .await?
        .ok_or(StoreError::NotFound("no record has this id"))?;
    if !row.try_get::<_, bool>(0)? {
        return Ok(false);
    }
    // Read once the lock is held, so that it includes what an earlier change committed.
    let row = transaction
        .query_one(
            "SELECT u.dashboard_role IS NOT NULL
                    OR EXISTS (SELECT 1 FROM agents a WHERE a.key_id = u.id)
             FROM users u WHERE u.id = $1",
            &[&id],
        )
        .await?;
    require(full_admin, row.try_get(0)?)?;
    Ok(true)
}

/// Ends the key's sessions and raises the keys' data revision after the key `id` was blocked or
/// unblocked.
pub(super) async fn after_blocking(transaction: &Transaction<'_>, id: &str) -> Result<()> {
    session::end_for_key(transaction, id).await?;
    bump(transaction, Area::Keys).await?;
    Ok(())
}

/// Creates the team and organization a key names, as when first seen in a request, unless they
/// exist. The organization comes first, the order in which requests create records, so the two
/// cannot wait for each other.
async fn create_named(
    transaction: &Transaction<'_>,
    zone: &Zone,
    actor: &Actor,
    settings: &Settings,
) -> Result<()> {
    if let Some(org) = &settings.org {
        store::create_owner_seen_first(transaction, actor, OwnerKind::Org, org, zone).await?;
    }
    if let Some(team) = &settings.team {
        store::create_owner_seen_first(transaction, actor, OwnerKind::Team, team, zone).await?;
    }
    Ok(())
}

/// Writes the settings of the key `id`, called `name`.
async fn write_settings(
    transaction: &Transaction<'_>,
    id: &str,
    name: &str,
    settings: &Settings,
) -> Result<()> {
    transaction
        .execute(
            "UPDATE users SET kind = 'key', team_id = $2, org_id = $3, roles = $4,
                    model_access = $5, tool_access = $6, dashboard_role = $7,
                    expires_at = to_timestamp($8::bigint)
             WHERE id = $1",
            &[
                &id,
                &settings.team,
                &settings.org,
                &settings.roles,
                &settings.model_access,
                &settings.tool_access,
                &settings.dashboard_role,
                &settings.expires_at,
            ],
        )
        .await?;
    if settings.permission_sets.is_empty() {
        transaction
            .execute("DELETE FROM agents WHERE key_id = $1", &[&id])
            .await?;
    } else {
        transaction
            .execute(
                "INSERT INTO agents (key_id, display_name, permission_sets) VALUES ($1, $2, $3)
                 ON CONFLICT (key_id) DO UPDATE
                 SET permission_sets = EXCLUDED.permission_sets, version = agents.version + 1",
                &[&id, &name, &settings.permission_sets],
            )
            .await?;
    }
    Ok(())
}

/// A new secret: [`KEY_PREFIX`] and 256 random bits.
fn new_secret() -> Result<String> {
    Ok(format!("{KEY_PREFIX}{}", super::session::random()?))
}

async fn add_secret(transaction: &Transaction<'_>, id: &str, secret: &str) -> Result<()> {
    transaction
        .execute(
            "INSERT INTO key_secrets (hash, key_id, hint) VALUES ($1, $2, $3)",
            &[&hash(secret), &id, &hint(secret)],
        )
        .await?;
    Ok(())
}

/// A key with the secret just made for it, which is answered this once.
pub struct Issued {
    shown: Value,
    secret: String,
}

impl Issued {
    fn answer(self, status: StatusCode) -> Answer {
        let name = self.shown["name"].as_str().unwrap_or_default();
        let repeated = format!(
            "The secret was answered once and is not stored. To get a new one, replace it with \
             replace_key_secret (POST /api/v1/keys/{name}/secret)."
        );
        Answer {
            once: Some(Once {
                secret: self.secret,
                repeated,
            }),
            ..Answer::with(status, self.shown)
        }
    }
}

/// What a new key's name must be. It does not repeat the name, which may hold a secret.
fn name_rule() -> String {
    format!(
        "name must be 1 to {} ASCII letters, digits, '.', '_' or '-'",
        crate::keys::MAX_NAME_BYTES
    )
}

/// Creates a key with its secret and budgets.
pub async fn create(
    transaction: &Transaction<'_>,
    zone: &Zone,
    actor: &Actor,
    new: NewKey,
    admin: &Admin,
) -> Result<Issued> {
    if !valid_name(&new.name) {
        return Err(invalid(name_rule()));
    }
    let settings = Settings {
        team: owner_id(new.team)?,
        org: owner_id(new.organization)?,
        roles: checked_roles(new.roles)?,
        model_access: new.model_access,
        tool_access: new.tool_access,
        dashboard_role: checked_dashboard_role(new.dashboard_role)?,
        permission_sets: checked_sets(&new.permission_sets)?,
        expires_at: expiry(new.expires_at)?,
    };
    one_kind_of_access(&settings)?;
    require(admin.is_full_admin(), settings.admin_access())?;
    if !new.budgets.is_empty() && !admin.permits(Permission::ManageBudgets) {
        return Err(StoreError::Forbidden(NEEDS_MANAGE_BUDGETS));
    }
    // Reading a key shows at most one page of budgets, which also bounds the work of one request.
    if new.budgets.len() > MAX_PAGE as usize {
        return Err(invalid(format!("budgets must be at most {MAX_PAGE}")));
    }
    let entries: Vec<BudgetEntry> = new
        .budgets
        .into_iter()
        .map(|budget| BudgetEntry {
            owner: "user".to_owned(),
            id: None,
            period: budget.period,
            limit: budget.limit,
            length: budget.length,
            start: budget.start,
        })
        .collect();
    let budgets = crate::budgets::parse_all(&entries, zone, "budgets", false)
        .map_err(|error| invalid(error.to_string()))?;
    let id = key_id(&new.name);

    store::lock_budgets(transaction).await?;
    create_named(transaction, zone, actor, &settings).await?;
    // A key with budgets of its own has exactly those; one without receives the defaults, as a
    // new person does.
    let created = if budgets.is_empty() {
        crate::callers::create_record(transaction, OwnerKind::User, &id)
            .await?
            .is_some()
    } else {
        crate::budgets::create_owner(transaction, OwnerKind::User, &id).await?
    };
    if !created {
        return Err(taken(transaction, &id).await?);
    }
    for budget in &budgets {
        transaction
            .execute(
                ADD_BUDGET_UNLESS_SAME_PERIODS,
                &budget_parameters(budget, &id).as_params(),
            )
            .await?;
    }
    write_settings(transaction, &id, &new.name, &settings).await?;
    let secret = new_secret()?;
    add_secret(transaction, &id, &secret).await?;
    bump(transaction, Area::Keys).await?;
    let mut shown = key_in(transaction, &id).await?;
    shown["budgets"] = store::owner_budgets(transaction, OwnerKind::User, &id, zone)
        .await?
        .into();
    store::record_change(
        transaction,
        actor,
        "key.create",
        ("user", &id),
        None,
        Some(&shown),
    )
    .await?;
    Ok(Issued { shown, secret })
}

/// Who the change history names as the maker of a key the command made.
const COMMAND_ACTOR: &str = "command-line";

/// Creates a key with the admin role, as `companion --create-admin-key` does: the first way into
/// a deployment without an identity provider, and back into one whose keys are lost. It works
/// against the configured database whether or not the service is running, first bringing the
/// schema and the settings' budgets up to date as a starting instance does. The key has no model
/// or tool access. Without a `name` it gets a new one, so each run makes another key. Returns the
/// key's id and its secret, which is kept nowhere.
pub async fn create_admin_key(
    config: &Config,
    name: Option<String>,
) -> std::result::Result<(String, String), crate::Error> {
    let name = match name {
        Some(name) => name,
        None => format!("admin-{}", &session::random()?[..8]),
    };
    // Checked before the database is touched: a refused command writes nothing.
    if !valid_name(&name) {
        return Err(name_rule().into());
    }
    let budgets = crate::budgets::Budgets::from_settings(&config.budgets)?;
    let pool = crate::db::pool(config.database_connection()?, 1)?;
    let wait = Duration::from_secs(config.database.startup_wait_seconds);
    crate::db::wait_until_reachable(&pool, wait).await?;
    let mut client = pool.get().await?;
    crate::migrations::apply(&mut client, crate::migrations::MIGRATIONS).await?;
    crate::budgets::apply(&mut client, &budgets).await?;

    let id = key_id(&name);
    let new = NewKey {
        name,
        team: None,
        organization: None,
        roles: Vec::new(),
        expires_at: None,
        model_access: false,
        tool_access: false,
        dashboard_role: Some(AdminRole::Admin.name().to_owned()),
        permission_sets: Vec::new(),
        budgets: Vec::new(),
    };
    let actor = Actor {
        interface: Interface::Settings,
        ..Actor::person(COMMAND_ACTOR)
    };
    let admin = Admin::person(actor.id.clone(), vec![AdminRole::Admin], BTreeSet::new());
    let transaction = client.transaction().await?;
    let issued = create(&transaction, &budgets.zone, &actor, new, &admin)
        .await
        .map_err(|error| match error {
            StoreError::NotFound(message)
            | StoreError::Forbidden(message)
            | StoreError::Conflict(message, _) => message.into(),
            StoreError::Invalid(message) | StoreError::TooLarge(message) => message.into(),
            StoreError::Policy(error) | StoreError::Database(error) => error,
        })?;
    transaction.commit().await?;
    Ok((id, issued.secret))
}

/// Why a key cannot be created with the id `id`, which has a record already.
async fn taken(transaction: &Transaction<'_>, id: &str) -> Result<StoreError> {
    let row = transaction
        .query_one(
            "SELECT kind = 'key', revoked_at IS NOT NULL FROM users WHERE id = $1",
            &[&id],
        )
        .await?;
    let (key, revoked): (bool, bool) = (row.try_get(0)?, row.try_get(1)?);
    let message = match (key, revoked) {
        (true, false) => {
            "a key with this name exists, and its secret is not answered again; to get a new \
             one, replace it with replace_key_secret (POST /api/v1/keys/{name}/secret)"
        }
        (true, true) => {
            "a revoked key had this name, and a name is never used again; choose another"
        }
        (false, _) => "this name is taken; choose another",
    };
    Ok(StoreError::Conflict(message, Value::Null))
}

/// Changes a key's settings. Returns the key as it is now, and whether anything changed.
pub async fn change_key(
    transaction: &Transaction<'_>,
    zone: &Zone,
    actor: &Actor,
    name: &str,
    change: KeyChange,
    full_admin: bool,
) -> Result<(Value, bool)> {
    store::lock_budgets(transaction).await?;
    let key = locked(transaction, name, change.version, full_admin).await?;
    if key.revoked {
        return Err(StoreError::Conflict(
            "the key is revoked, so it cannot be changed",
            key.shown,
        ));
    }
    let mut settings = key.settings.clone();
    if let Some(team) = change.team {
        settings.team = owner_id(team)?;
    }
    if let Some(org) = change.organization {
        settings.org = owner_id(org)?;
    }
    if let Some(roles) = change.roles {
        settings.roles = checked_roles(roles.unwrap_or_default())?;
    }
    if let Some(expires_at) = change.expires_at {
        settings.expires_at = expiry(expires_at)?;
    }
    settings.model_access = change.model_access.unwrap_or(settings.model_access);
    settings.tool_access = change.tool_access.unwrap_or(settings.tool_access);
    if let Some(role) = change.dashboard_role {
        settings.dashboard_role = checked_dashboard_role(role)?;
    }
    if let Some(sets) = change.permission_sets {
        settings.permission_sets = checked_sets(&sets.unwrap_or_default())?;
    }
    one_kind_of_access(&settings)?;
    require(full_admin, settings.admin_access())?;
    if settings == key.settings {
        return Ok((key.shown, false));
    }
    create_named(transaction, zone, actor, &settings).await?;
    if settings.dashboard_role != key.settings.dashboard_role {
        session::end_for_key(transaction, &key.id).await?;
    }
    write_settings(transaction, &key.id, name, &settings).await?;
    session::bound_to_key(transaction, &key.id).await?;
    let after = finish(transaction, actor, "key.change", &key).await?;
    Ok((after, true))
}

/// Counts a change to the locked key, raises the data revision and records the change. Returns the
/// key as written.
async fn finish(
    transaction: &Transaction<'_>,
    actor: &Actor,
    action: &str,
    key: &Locked,
) -> Result<Value> {
    transaction
        .execute(
            "UPDATE users SET version = version + 1 WHERE id = $1",
            &[&key.id],
        )
        .await?;
    bump(transaction, Area::Keys).await?;
    let after = key_in(transaction, &key.id).await?;
    store::record_change(
        transaction,
        actor,
        action,
        ("user", &key.id),
        Some(&key.shown),
        Some(&after),
    )
    .await?;
    Ok(after)
}

/// Gives a key a new secret. Every earlier secret stops at the time given, or at once, and none
/// works longer than it would have before.
pub async fn replace_secret(
    transaction: &Transaction<'_>,
    actor: &Actor,
    name: &str,
    replacement: &SecretReplacement,
    full_admin: bool,
) -> Result<Issued> {
    let ends_at = replacement
        .old_secret_ends_at
        .as_deref()
        .map(|text| time("old_secret_ends_at", text))
        .transpose()?;
    let key = locked(transaction, name, replacement.version, full_admin).await?;
    if key.revoked {
        return Err(StoreError::Conflict(
            "the key is revoked, so it gets no new secret",
            key.shown,
        ));
    }
    // LEAST ignores the empty end of the current secret, and keeps an earlier end of an older one.
    transaction
        .execute(
            "UPDATE key_secrets SET ends_at = LEAST(ends_at, coalesce(to_timestamp($2::bigint), now()))
             WHERE key_id = $1 AND (ends_at IS NULL OR ends_at > now())",
            &[&key.id, &ends_at],
        )
        .await?;
    let secret = new_secret()?;
    add_secret(transaction, &key.id, &secret).await?;
    let shown = finish(transaction, actor, "key.secret_replace", &key).await?;
    Ok(Issued { shown, secret })
}

/// Revokes a key for good. Returns the key as it is now, and whether anything changed.
pub async fn revoke(
    transaction: &Transaction<'_>,
    actor: &Actor,
    name: &str,
    version: i64,
    full_admin: bool,
) -> Result<(Value, bool)> {
    let key = locked(transaction, name, version, full_admin).await?;
    if key.revoked {
        return Ok((key.shown, false));
    }
    transaction
        .execute(
            "UPDATE users SET revoked_at = now() WHERE id = $1",
            &[&key.id],
        )
        .await?;
    let after = finish(transaction, actor, "key.revoke", &key).await?;
    Ok((after, true))
}

/// Creates a team nobody has used yet, with the default budgets of a new team.
pub async fn create_team(
    transaction: &Transaction<'_>,
    zone: &Zone,
    actor: &Actor,
    id: &str,
) -> Result<Value> {
    let id = store::checked_id(id)?;
    store::lock_budgets(transaction).await?;
    if store::create_owner_seen_first(transaction, actor, OwnerKind::Team, id, zone)
        .await?
        .is_none()
    {
        return Err(StoreError::Conflict("this team exists", Value::Null));
    }
    let row = transaction
        .query_one(
            "SELECT to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
                    blocked, block_version
             FROM teams WHERE id = $1",
            &[&id],
        )
        .await?;
    Ok(json!({
        "id": id,
        "created_at": row.try_get::<_, String>(0)?,
        "blocked": row.try_get::<_, bool>(1)?,
        "version": row.try_get::<_, i64>(2)?,
        "budgets": store::owner_budgets(transaction, OwnerKind::Team, id, zone).await?,
    }))
}

/// Keys whose id contains `search` (ignoring case) when given, with id after `after`, by id.
async fn list(
    pool: &Pool,
    search: Option<&str>,
    after: Option<&str>,
    limit: i64,
) -> Result<Vec<Value>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            &format!(
                "SELECT {KEY_COLUMNS} FROM {KEY_TABLES}
                 WHERE u.kind = 'key'
                   AND ($1::text IS NULL OR strpos(lower(u.id), lower($1::text)) > 0)
                   AND ($2::text IS NULL OR u.id > $2::text)
                 ORDER BY u.id
                 LIMIT $3"
            ),
            &[&search, &after, &limit],
        )
        .await?;
    rows.iter().map(key_json).collect()
}

/// One key, with its budgets and their spending.
async fn show(pool: &Pool, zone: &Zone, name: &str) -> Result<Value> {
    let missing = StoreError::NotFound("no key has this name");
    if !valid_name(name) {
        return Err(missing);
    }
    let id = key_id(name);
    let row = {
        let client = pool.get().await?;
        client
            .query_opt(
                &format!(
                    "SELECT {KEY_COLUMNS} FROM {KEY_TABLES} WHERE u.id = $1 AND u.kind = 'key'"
                ),
                &[&id],
            )
            .await?
    };
    let mut value = key_json(&row.ok_or(missing)?)?;
    value["budgets"] = store::budgets(
        pool,
        zone,
        now(),
        Some(OwnerKind::User),
        Some(&id),
        None,
        0,
        MAX_PAGE,
    )
    .await?
    .into();
    Ok(value)
}

pub(super) async fn list_keys(
    State(state): State<AdminState>,
    RawQuery(raw): RawQuery,
) -> Response {
    let parameters = answer!(query(raw, &["search", "after", "limit"]));
    let limit = answer!(store::page_size(answer!(number(&parameters, "limit"))).map_err(failed));
    let text = |name: &str| {
        parameters
            .get(name)
            .map(|value| store::checked_id(value).map_err(failed))
            .transpose()
    };
    let search = answer!(text("search"));
    let after = answer!(text("after"));
    match list(&state.pool, search, after, limit).await {
        Ok(items) => {
            let next = (items.len() as i64 == limit)
                .then(|| items.last().map(|item| item["id"].clone()))
                .flatten();
            ok(json!({"items": items, "next_after": next}))
        }
        Err(error) => failed(error),
    }
}

pub(super) async fn show_key(
    State(state): State<AdminState>,
    Path(name): Path<String>,
) -> Response {
    match show(&state.pool, &state.zone, &name).await {
        Ok(value) => ok(value),
        Err(error) => failed(error),
    }
}

pub(super) async fn create_key(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    axum::Extension(admin): axum::Extension<Admin>,
    bytes: Bytes,
) -> Response {
    let new: NewKey = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        let issued = create(transaction, &state.zone, &actor, new, &admin).await?;
        Ok(issued.answer(StatusCode::CREATED))
    })
    .await
}

pub(super) async fn change_key_handler(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    axum::Extension(admin): axum::Extension<Admin>,
    Path(name): Path<String>,
    bytes: Bytes,
) -> Response {
    let read: KeyChange = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        let full_admin = admin.is_full_admin();
        let (mut written, changed) =
            change_key(transaction, &state.zone, &actor, &name, read, full_admin).await?;
        written["changed"] = changed.into();
        Ok(Answer::ok(written))
    })
    .await
}

pub(super) async fn replace_key_secret(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    axum::Extension(admin): axum::Extension<Admin>,
    Path(name): Path<String>,
    bytes: Bytes,
) -> Response {
    let replacement: SecretReplacement = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        let full_admin = admin.is_full_admin();
        let issued = replace_secret(transaction, &actor, &name, &replacement, full_admin).await?;
        Ok(issued.answer(StatusCode::OK))
    })
    .await
}

pub(super) async fn revoke_key(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    axum::Extension(admin): axum::Extension<Admin>,
    Path(name): Path<String>,
    bytes: Bytes,
) -> Response {
    let read: super::registry::Version = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        let full_admin = admin.is_full_admin();
        let (mut written, changed) =
            revoke(transaction, &actor, &name, read.version, full_admin).await?;
        written["changed"] = changed.into();
        Ok(Answer::ok(written))
    })
    .await
}

pub(super) async fn create_team_handler(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    bytes: Bytes,
) -> Response {
    let new: NewTeam = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        let written = create_team(transaction, &state.zone, &actor, &new.id).await?;
        Ok(Answer::with(StatusCode::CREATED, written))
    })
    .await
}
