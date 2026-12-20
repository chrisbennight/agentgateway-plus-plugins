//! The admin interface: an HTTP JSON API for budgets, users, teams, organizations, model groups,
//! and models refused for having no price, and a small web page built on it, served on a port of
//! its own (`admin.listen`).
//!
//! The API is described in OpenAPI (`openapi.json`, served at [`OPENAPI_PATH`]); [`ROUTES`] lists
//! every operation and the role it needs. Every API request needs an access token (see
//! [`auth`]): reading needs the viewer or admin role, and every change needs the admin role.
//! A request without a valid token is refused with 401, and one whose token grants too little
//! with 403, before anything in it is read. The web page, its script and style, and the OpenAPI
//! document hold no data and are served without a token.
//!
//! Every change is recorded with who made it, when, and the target before and after, in the same
//! transaction as the change (see [`store`]). Changes to budgets and blocks apply from the next
//! check that starts after the API answers, at every instance. Model groups and lifted refusals
//! are held in memory by each instance and read again every second (see [`crate::groups`] and
//! [`crate::unpriced`]), so they apply at every instance within about a second. No change needs
//! a restart.

pub mod auth;
pub mod store;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use deadpool_postgres::Pool;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::config::{AdminRole, BudgetEntry};
use crate::http::Readiness;
use crate::period::Zone;
use auth::{Admin, Refused, Verifier};
use store::{Caller, LimitChange, Records, StoreError};

/// Where the API is.
pub const API: &str = "/api/v1";

/// Where the OpenAPI document is served.
pub const OPENAPI_PATH: &str = "/api/v1/openapi.json";

/// The OpenAPI document describing the API.
pub const OPENAPI: &str = include_str!("openapi.json");

const PAGE: &str = include_str!("ui/index.html");
const SCRIPT: &str = include_str!("ui/app.js");
const STYLE: &str = include_str!("ui/app.css");

/// Every API operation: its method, its path below [`API`] in OpenAPI's form, and the role it
/// needs. Reading needs the viewer role; every change needs the admin role.
pub const ROUTES: &[(&str, &str, AdminRole)] = &[
    ("GET", "/me", AdminRole::Viewer),
    ("GET", "/overview", AdminRole::Viewer),
    ("GET", "/users", AdminRole::Viewer),
    ("GET", "/users/{id}", AdminRole::Viewer),
    ("POST", "/users/{id}/block", AdminRole::Admin),
    ("POST", "/users/{id}/unblock", AdminRole::Admin),
    ("GET", "/teams", AdminRole::Viewer),
    ("GET", "/teams/{id}", AdminRole::Viewer),
    ("POST", "/teams/{id}/block", AdminRole::Admin),
    ("POST", "/teams/{id}/unblock", AdminRole::Admin),
    ("GET", "/organizations", AdminRole::Viewer),
    ("GET", "/organizations/{id}", AdminRole::Viewer),
    ("GET", "/budgets", AdminRole::Viewer),
    ("POST", "/budgets", AdminRole::Admin),
    ("GET", "/budgets/{id}", AdminRole::Viewer),
    ("PATCH", "/budgets/{id}", AdminRole::Admin),
    ("DELETE", "/budgets/{id}", AdminRole::Admin),
    ("GET", "/default-budgets", AdminRole::Viewer),
    ("POST", "/default-budgets", AdminRole::Admin),
    ("PATCH", "/default-budgets/{id}", AdminRole::Admin),
    ("DELETE", "/default-budgets/{id}", AdminRole::Admin),
    ("GET", "/requests", AdminRole::Viewer),
    ("GET", "/decisions", AdminRole::Viewer),
    ("GET", "/tool-reviews", AdminRole::Viewer),
    ("GET", "/tool-reviews/{id}", AdminRole::Viewer),
    ("POST", "/tool-reviews/{id}/approve", AdminRole::Admin),
    ("POST", "/tool-reviews/{id}/reject", AdminRole::Admin),
    ("GET", "/model-groups", AdminRole::Viewer),
    ("PUT", "/model-groups/{name}", AdminRole::Admin),
    ("DELETE", "/model-groups/{name}", AdminRole::Admin),
    ("GET", "/unpriced-models", AdminRole::Viewer),
    ("POST", "/unpriced-models/{model}/lift", AdminRole::Admin),
    ("GET", "/changes", AdminRole::Viewer),
    ("GET", "/export", AdminRole::Viewer),
    ("POST", "/import", AdminRole::Admin),
];

/// The largest request body accepted, in bytes: a budget file of the most entries an export
/// writes (see [`store::MAX_FILE_BYTES`]).
const MAX_BODY_BYTES: usize = store::MAX_FILE_BYTES;

/// What the admin routes need.
#[derive(Clone)]
pub struct AdminState {
    /// Connections of the admin interface's own, so it never takes those the checks need.
    pub pool: Pool,
    pub verifier: Arc<Verifier>,
    pub zone: Zone,
    pub readiness: Arc<Readiness>,
}

/// The pool the admin interface uses: a few connections of its own, with a time limit on every
/// statement, so a slow admin request cannot hold up checks.
pub fn pool(config: tokio_postgres::Config) -> Result<Pool, crate::Error> {
    crate::db::pool_with_settings(config, 4, &["statement_timeout=10000"])
}

/// The role a request needs: reading needs the viewer role, anything else the admin role.
fn needed(method: &Method) -> AdminRole {
    if method == Method::GET || method == Method::HEAD {
        AdminRole::Viewer
    } else {
        AdminRole::Admin
    }
}

/// Every admin route.
pub fn router(state: AdminState) -> Router {
    let path = |rest: &str| format!("{API}{rest}");
    let api = Router::new()
        .route(&path("/me"), get(me))
        .route(&path("/overview"), get(overview))
        .route(&path("/users"), get(list_users))
        .route(&path("/users/{id}"), get(show_user))
        .route(&path("/users/{id}/block"), post(block_user))
        .route(&path("/users/{id}/unblock"), post(unblock_user))
        .route(&path("/teams"), get(list_teams))
        .route(&path("/teams/{id}"), get(show_team))
        .route(&path("/teams/{id}/block"), post(block_team))
        .route(&path("/teams/{id}/unblock"), post(unblock_team))
        .route(&path("/organizations"), get(list_organizations))
        .route(&path("/organizations/{id}"), get(show_organization))
        .route(&path("/budgets"), get(list_budgets).post(create_budget))
        .route(
            &path("/budgets/{id}"),
            get(show_budget).patch(change_budget).delete(remove_budget),
        )
        .route(
            &path("/default-budgets"),
            get(list_defaults).post(create_default),
        )
        .route(
            &path("/default-budgets/{id}"),
            axum::routing::patch(change_default).delete(remove_default),
        )
        .route(&path("/requests"), get(requests))
        .route(&path("/decisions"), get(decisions))
        .route(&path("/tool-reviews"), get(pending_tools))
        .route(&path("/tool-reviews/{id}"), get(tool_review))
        .route(&path("/tool-reviews/{id}/approve"), post(approve_tool))
        .route(&path("/tool-reviews/{id}/reject"), post(reject_tool))
        .route(&path("/model-groups"), get(list_model_groups))
        .route(
            &path("/model-groups/{name}"),
            axum::routing::put(set_model_group).delete(remove_model_group),
        )
        .route(&path("/unpriced-models"), get(list_unpriced))
        .route(&path("/unpriced-models/{model}/lift"), post(lift_unpriced))
        .route(&path("/changes"), get(changes))
        .route(&path("/export"), get(export))
        .route(&path("/import"), post(import))
        // Runs before anything in the request is read, and only for the routes above.
        .route_layer(middleware::from_fn_with_state(state.clone(), authorize))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state);
    Router::new()
        .route("/", get(page))
        .route("/ui/app.js", get(script))
        .route("/ui/app.css", get(style))
        .route(OPENAPI_PATH, get(openapi))
        .merge(api)
        .fallback(not_found)
        .layer(middleware::from_fn(common_headers))
}

/// Headers on every answer: nothing is cached, nothing is sniffed, and the page cannot be framed
/// or load anything from elsewhere.
async fn common_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
             img-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
    );
    response
}

/// Signs the admin in, with the role the request needs, before anything else is read.
async fn authorize(State(state): State<AdminState>, mut request: Request, next: Next) -> Response {
    let authorization = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    let admin = match state
        .verifier
        .admin(authorization, needed(request.method()))
        .await
    {
        Ok(admin) => admin,
        Err(refused) => return refusal(refused),
    };
    if !state.readiness.is_migrated() {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "The service is starting. Try again shortly.",
        );
    }
    request.extensions_mut().insert(admin);
    next.run(request).await
}

fn refusal(refused: Refused) -> Response {
    match refused {
        Refused::Unauthenticated(reason) => {
            tracing::debug!(
                reason,
                "admin interface: refused a request without a valid token"
            );
            let mut response = error(
                StatusCode::UNAUTHORIZED,
                "unauthenticated",
                "Sign in with a valid access token.",
            );
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            response
        }
        Refused::Forbidden => error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Your access token does not grant the role this needs.",
        ),
        Refused::Unavailable => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "The identity provider's signing keys cannot be fetched, so the token cannot be checked.",
        ),
    }
}

/// A JSON error answer.
fn error(status: StatusCode, kind: &str, message: &str) -> Response {
    json_answer(
        status,
        &json!({"error": {"type": kind, "message": message}}),
    )
}

fn json_answer(status: StatusCode, body: &Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

fn ok(body: Value) -> Response {
    json_answer(StatusCode::OK, &body)
}

/// A failed read or change as an answer. Database errors are logged without their details and
/// answered with 503.
fn failed(failure: StoreError) -> Response {
    match failure {
        StoreError::NotFound(message) => error_with(StatusCode::NOT_FOUND, "not_found", message),
        StoreError::Conflict(message, current) => {
            let mut body = json!({"error": {"type": "conflict", "message": message}});
            if !current.is_null() {
                body["error"]["current"] = current;
            }
            json_answer(StatusCode::CONFLICT, &body)
        }
        StoreError::Invalid(message) => error(StatusCode::BAD_REQUEST, "invalid", &message),
        StoreError::TooLarge(message) => {
            error(StatusCode::UNPROCESSABLE_ENTITY, "too_large", &message)
        }
        StoreError::Database(cause) => {
            let described = match cause.downcast_ref::<tokio_postgres::Error>() {
                Some(database) => crate::db::describe(database),
                None => cause.to_string(),
            };
            tracing::warn!(error = %described, "admin interface: a database request failed");
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "The database did not complete the request. Try again.",
            )
        }
    }
}

fn error_with(status: StatusCode, kind: &str, message: &str) -> Response {
    error(status, kind, message)
}

async fn not_found() -> Response {
    error(StatusCode::NOT_FOUND, "not_found", "There is nothing here.")
}

async fn page() -> Response {
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], PAGE).into_response()
}

async fn script() -> Response {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        SCRIPT,
    )
        .into_response()
}

async fn style() -> Response {
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], STYLE).into_response()
}

async fn openapi() -> Response {
    ([(header::CONTENT_TYPE, "application/json")], OPENAPI).into_response()
}

/// The seconds since 1970 now.
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

/// The query string's parameters, refusing any not in `allowed` and any given twice.
fn query(raw: Option<String>, allowed: &[&str]) -> Result<HashMap<String, String>, Response> {
    let mut parameters = HashMap::new();
    for (name, value) in form_urlencoded::parse(raw.unwrap_or_default().as_bytes()) {
        if !allowed.contains(&name.as_ref()) {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "invalid",
                &format!(
                    "unknown query parameter; this path takes: {}",
                    allowed.join(", ")
                ),
            ));
        }
        if parameters
            .insert(name.into_owned(), value.into_owned())
            .is_some()
        {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "invalid",
                "a query parameter is given twice",
            ));
        }
    }
    Ok(parameters)
}

/// A whole-number query parameter, if given.
fn number(parameters: &HashMap<String, String>, name: &str) -> Result<Option<i64>, Response> {
    parameters
        .get(name)
        .map(|text| {
            text.parse().map_err(|_| {
                error(
                    StatusCode::BAD_REQUEST,
                    "invalid",
                    &format!("{name} must be a whole number"),
                )
            })
        })
        .transpose()
}

/// A JSON request body of type `T`.
fn body<T: DeserializeOwned>(bytes: &Bytes) -> Result<T, Response> {
    if bytes.len() > MAX_BODY_BYTES {
        return Err(error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid",
            "the request body is too large",
        ));
    }
    serde_json::from_slice(bytes).map_err(|error| {
        // The parser's message can quote the body; only its category and place are shown.
        let category = match error.classify() {
            serde_json::error::Category::Data => {
                "a field is missing, unknown, or of the wrong type"
            }
            _ => "the body is not valid JSON",
        };
        self::error(
            StatusCode::BAD_REQUEST,
            "invalid",
            &format!(
                "{category} (line {}, column {})",
                error.line(),
                error.column()
            ),
        )
    })
}

/// A budget or default budget id from the path.
fn id_of(text: &str) -> Result<i64, Response> {
    text.parse()
        .map_err(|_| error(StatusCode::NOT_FOUND, "not_found", "no budget has this id"))
}

/// Turns a `Result` of early answers into the answer.
macro_rules! answer {
    ($result:expr) => {
        match $result {
            Ok(value) => value,
            Err(response) => return response,
        }
    };
}

async fn me(axum::Extension(admin): axum::Extension<Admin>) -> Response {
    ok(json!({
        "admin": admin.id,
        "role": match admin.role {
            AdminRole::Admin => "admin",
            AdminRole::Viewer => "viewer",
        },
    }))
}

async fn overview(State(state): State<AdminState>) -> Response {
    match store::overview(&state.pool).await {
        Ok(counts) => ok(json!({"counts": counts, "time_zone": state.zone.name()})),
        Err(error) => failed(error),
    }
}

async fn list_records(state: &AdminState, records: Records, raw: Option<String>) -> Response {
    let parameters = answer!(query(raw, &["search", "after", "limit"]));
    let limit = answer!(store::page_size(answer!(number(&parameters, "limit"))).map_err(failed));
    let text = |name: &str| -> Result<Option<&str>, Response> {
        parameters
            .get(name)
            .map(|value| store::checked_id(value).map_err(failed))
            .transpose()
    };
    let search = answer!(text("search"));
    let after = answer!(text("after"));
    let found = store::records(&state.pool, records, search, after, limit).await;
    match found {
        Ok(items) => {
            let next = (items.len() as i64 == limit)
                .then(|| items.last().map(|item| item["id"].clone()))
                .flatten();
            ok(json!({"items": items, "next_after": next}))
        }
        Err(error) => failed(error),
    }
}

async fn show_record(state: &AdminState, records: Records, id: &str) -> Response {
    let id = answer!(store::checked_id(id).map_err(failed));
    match store::record(&state.pool, &state.zone, now(), records, id).await {
        Ok(value) => ok(value),
        Err(error) => failed(error),
    }
}

async fn set_blocked(
    state: &AdminState,
    admin: &Admin,
    records: Records,
    id: &str,
    blocked: bool,
) -> Response {
    let id = answer!(store::checked_id(id).map_err(failed));
    match store::set_blocked(&state.pool, &admin.id, records, id, blocked).await {
        Ok(changed) => ok(json!({"id": id, "blocked": blocked, "changed": changed})),
        Err(error) => failed(error),
    }
}

async fn list_users(State(state): State<AdminState>, RawQuery(raw): RawQuery) -> Response {
    list_records(&state, Records::Users, raw).await
}

async fn show_user(State(state): State<AdminState>, Path(id): Path<String>) -> Response {
    show_record(&state, Records::Users, &id).await
}

async fn block_user(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    Path(id): Path<String>,
) -> Response {
    set_blocked(&state, &admin, Records::Users, &id, true).await
}

async fn unblock_user(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    Path(id): Path<String>,
) -> Response {
    set_blocked(&state, &admin, Records::Users, &id, false).await
}

async fn list_teams(State(state): State<AdminState>, RawQuery(raw): RawQuery) -> Response {
    list_records(&state, Records::Teams, raw).await
}

async fn show_team(State(state): State<AdminState>, Path(id): Path<String>) -> Response {
    show_record(&state, Records::Teams, &id).await
}

async fn block_team(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    Path(id): Path<String>,
) -> Response {
    set_blocked(&state, &admin, Records::Teams, &id, true).await
}

async fn unblock_team(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    Path(id): Path<String>,
) -> Response {
    set_blocked(&state, &admin, Records::Teams, &id, false).await
}

async fn list_organizations(State(state): State<AdminState>, RawQuery(raw): RawQuery) -> Response {
    list_records(&state, Records::Organizations, raw).await
}

async fn show_organization(State(state): State<AdminState>, Path(id): Path<String>) -> Response {
    show_record(&state, Records::Organizations, &id).await
}

async fn list_budgets(State(state): State<AdminState>, RawQuery(raw): RawQuery) -> Response {
    let parameters = answer!(query(raw, &["owner", "owner_id", "after", "limit"]));
    let kind = match parameters.get("owner") {
        None => None,
        Some(kind) => Some(answer!(store::owner_kind(kind).map_err(failed))),
    };
    let owner = match parameters.get("owner_id") {
        None => None,
        Some(id) => Some(answer!(store::checked_id(id).map_err(failed))),
    };
    let limit = answer!(store::page_size(answer!(number(&parameters, "limit"))).map_err(failed));
    let after = answer!(number(&parameters, "after")).unwrap_or(0);
    match store::budgets(&state.pool, &state.zone, now(), kind, owner, after, limit).await {
        Ok(items) => {
            let next = (items.len() as i64 == limit)
                .then(|| items.last().map(|item| item["id"].clone()))
                .flatten();
            ok(json!({"items": items, "next_after": next}))
        }
        Err(error) => failed(error),
    }
}

async fn show_budget(State(state): State<AdminState>, Path(id): Path<String>) -> Response {
    let id = answer!(id_of(&id));
    match store::budget(&state.pool, &state.zone, now(), id).await {
        Ok(value) => ok(value),
        Err(error) => failed(error),
    }
}

async fn create_budget(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    bytes: Bytes,
) -> Response {
    let entry: BudgetEntry = answer!(body(&bytes));
    match store::create_budget(&state.pool, &state.zone, &admin.id, &entry).await {
        Ok(written) => json_answer(StatusCode::CREATED, &written),
        Err(error) => failed(error),
    }
}

async fn change_budget(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Response {
    let id = answer!(id_of(&id));
    let change: LimitChange = answer!(body(&bytes));
    match store::change_budget(&state.pool, &state.zone, &admin.id, id, &change).await {
        Ok((mut written, changed)) => {
            written["changed"] = changed.into();
            ok(written)
        }
        Err(error) => failed(error),
    }
}

async fn remove_budget(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Response {
    let id = answer!(id_of(&id));
    let parameters = answer!(query(raw, &["version"]));
    let Some(version) = answer!(number(&parameters, "version")) else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid",
            "version is needed: the version of the budget as read",
        );
    };
    match store::remove_budget(&state.pool, &state.zone, &admin.id, id, version).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => failed(error),
    }
}

async fn list_defaults(State(state): State<AdminState>) -> Response {
    match store::default_budgets(&state.pool, &state.zone).await {
        Ok(items) => ok(json!({"items": items})),
        Err(error) => failed(error),
    }
}

async fn create_default(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    bytes: Bytes,
) -> Response {
    let entry: BudgetEntry = answer!(body(&bytes));
    match store::create_default(&state.pool, &state.zone, &admin.id, &entry).await {
        Ok(written) => json_answer(StatusCode::CREATED, &written),
        Err(error) => failed(error),
    }
}

async fn change_default(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Response {
    let id = answer!(id_of(&id));
    let change: LimitChange = answer!(body(&bytes));
    match store::change_default(&state.pool, &state.zone, &admin.id, id, &change).await {
        Ok((mut written, changed)) => {
            written["changed"] = changed.into();
            ok(written)
        }
        Err(error) => failed(error),
    }
}

async fn remove_default(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Response {
    let id = answer!(id_of(&id));
    let parameters = answer!(query(raw, &["version"]));
    let Some(version) = answer!(number(&parameters, "version")) else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid",
            "version is needed: the version of the default budget as read",
        );
    };
    match store::remove_default(&state.pool, &state.zone, &admin.id, id, version).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => failed(error),
    }
}

async fn list_model_groups(State(state): State<AdminState>) -> Response {
    match store::model_groups(&state.pool).await {
        Ok(items) => ok(json!({"items": items})),
        Err(error) => failed(error),
    }
}

async fn set_model_group(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    Path(name): Path<String>,
    bytes: Bytes,
) -> Response {
    let change: store::GroupChange = answer!(body(&bytes));
    let created = change.version.is_none();
    match store::set_model_group(&state.pool, &admin.id, &name, &change).await {
        Ok((mut written, moved_from, changed)) => {
            written["changed"] = changed.into();
            written["moved_from"] = moved_from.into();
            if created {
                json_answer(StatusCode::CREATED, &written)
            } else {
                ok(written)
            }
        }
        Err(error) => failed(error),
    }
}

async fn remove_model_group(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    Path(name): Path<String>,
    RawQuery(raw): RawQuery,
) -> Response {
    let parameters = answer!(query(raw, &["version"]));
    let Some(version) = answer!(number(&parameters, "version")) else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid",
            "version is needed: the version of the model group as read",
        );
    };
    match store::remove_model_group(&state.pool, &admin.id, &name, version).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => failed(error),
    }
}

async fn list_unpriced(State(state): State<AdminState>) -> Response {
    match store::unpriced_models(&state.pool).await {
        Ok(items) => ok(json!({"items": items})),
        Err(error) => failed(error),
    }
}

async fn lift_unpriced(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    Path(model): Path<String>,
    RawQuery(raw): RawQuery,
) -> Response {
    let parameters = answer!(query(raw, &["request_id"]));
    let Some(request_id) = parameters.get("request_id") else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid",
            "request_id is needed: the request of the refusal as read",
        );
    };
    match store::lift_unpriced(&state.pool, &admin.id, &model, request_id).await {
        Ok(lifted) => ok(lifted),
        Err(error) => failed(error),
    }
}

/// The caller named by `user` or `team`: exactly one of them.
fn caller_of(parameters: &HashMap<String, String>) -> Result<Caller, Response> {
    match (parameters.get("user"), parameters.get("team")) {
        (Some(user), None) => Ok(Caller::User(
            store::checked_id(user).map_err(failed)?.to_owned(),
        )),
        (None, Some(team)) => Ok(Caller::Team(
            store::checked_id(team).map_err(failed)?.to_owned(),
        )),
        _ => Err(error(
            StatusCode::BAD_REQUEST,
            "invalid",
            "name exactly one caller: user or team",
        )),
    }
}

async fn requests(State(state): State<AdminState>, RawQuery(raw): RawQuery) -> Response {
    let parameters = answer!(query(raw, &["user", "team", "before", "limit"]));
    let caller = answer!(caller_of(&parameters));
    let limit = answer!(store::page_size(answer!(number(&parameters, "limit"))).map_err(failed));
    let before = answer!(number(&parameters, "before")).unwrap_or(i64::MAX);
    match store::requests_of_caller(&state.pool, &caller, before, limit).await {
        Ok(items) => {
            let next = (items.len() as i64 == limit)
                .then(|| items.last().map(|item| item["id"].clone()))
                .flatten();
            ok(json!({"items": items, "next_before": next}))
        }
        Err(error) => failed(error),
    }
}

async fn decisions(State(state): State<AdminState>, RawQuery(raw): RawQuery) -> Response {
    let parameters = answer!(query(
        raw,
        &["request_id", "user", "team", "before", "limit"]
    ));
    if let Some(request_id) = parameters.get("request_id") {
        if parameters.len() > 1 {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid",
                "look up decisions by request_id alone, or by user or team",
            );
        }
        if !crate::is_request_id(request_id) {
            return ok(json!({"items": []}));
        }
        return match store::decisions_of_request(&state.pool, request_id).await {
            Ok(items) => ok(json!({"items": items})),
            Err(error) => failed(error),
        };
    }
    let caller = answer!(caller_of(&parameters));
    let limit = answer!(store::page_size(answer!(number(&parameters, "limit"))).map_err(failed));
    let before = answer!(number(&parameters, "before")).unwrap_or(i64::MAX);
    match store::decisions_of_caller(&state.pool, &caller, before, limit).await {
        Ok(items) => ok(json!({"items": items})),
        Err(error) => failed(error),
    }
}

async fn pending_tools(State(state): State<AdminState>, RawQuery(raw): RawQuery) -> Response {
    let parameters = answer!(query(raw, &["before", "limit"]));
    let limit = answer!(store::page_size(answer!(number(&parameters, "limit"))).map_err(failed));
    let before = answer!(number(&parameters, "before")).unwrap_or(i64::MAX);
    match store::pending_tools(&state.pool, before, limit).await {
        Ok(items) => {
            let next = (items.len() as i64 == limit)
                .then(|| items.last().map(|item| item["id"].clone()))
                .flatten();
            ok(json!({"items": items, "next_before": next}))
        }
        Err(error) => failed(error),
    }
}

type ReviewId = Result<Path<i64>, axum::extract::rejection::PathRejection>;

fn review_id(path: ReviewId) -> Result<i64, Response> {
    path.map(|Path(id)| id).map_err(|_| {
        error(
            StatusCode::BAD_REQUEST,
            "invalid",
            "The review ID must be a whole number.",
        )
    })
}

async fn tool_review(State(state): State<AdminState>, path: ReviewId) -> Response {
    let id = answer!(review_id(path));
    match store::tool_review(&state.pool, id).await {
        Ok(review) => ok(review),
        Err(error) => failed(error),
    }
}

async fn approve_tool(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    path: ReviewId,
) -> Response {
    let id = answer!(review_id(path));
    match store::decide_tool(&state.pool, &admin.id, id, true).await {
        Ok(review) => ok(review),
        Err(error) => failed(error),
    }
}

async fn reject_tool(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    path: ReviewId,
) -> Response {
    let id = answer!(review_id(path));
    match store::decide_tool(&state.pool, &admin.id, id, false).await {
        Ok(review) => ok(review),
        Err(error) => failed(error),
    }
}

async fn changes(State(state): State<AdminState>, RawQuery(raw): RawQuery) -> Response {
    let parameters = answer!(query(
        raw,
        &["admin", "target_kind", "target_id", "before", "limit"]
    ));
    let filter = store::ChangeFilter {
        admin: parameters.get("admin").cloned(),
        target_kind: parameters.get("target_kind").cloned(),
        target_id: parameters.get("target_id").cloned(),
        before: answer!(number(&parameters, "before")),
        limit: answer!(number(&parameters, "limit")),
    };
    match store::changes(&state.pool, &filter).await {
        Ok(items) => {
            let limit = store::page_size(filter.limit).unwrap_or(100);
            let next = (items.len() as i64 == limit)
                .then(|| items.last().map(|item| item["id"].clone()))
                .flatten();
            ok(json!({"items": items, "next_before": next}))
        }
        Err(error) => failed(error),
    }
}

async fn export(State(state): State<AdminState>) -> Response {
    match store::export(&state.pool, &state.zone).await {
        Ok(file) => {
            let mut response = ok(file);
            response.headers_mut().insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment; filename=\"budgets.json\""),
            );
            response
        }
        Err(error) => failed(error),
    }
}

async fn import(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    bytes: Bytes,
) -> Response {
    let file: store::BudgetFile = answer!(body(&bytes));
    match store::import(&state.pool, &state.zone, &admin.id, &file).await {
        Ok(imported) => ok(json!(imported)),
        Err(error) => failed(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The OpenAPI document describes exactly the operations in [`ROUTES`], each with the role
    /// it needs, and nothing else.
    #[test]
    fn the_openapi_document_lists_every_route_and_its_role() {
        let document: Value = serde_json::from_str(OPENAPI).expect("the document is JSON");
        assert_eq!(document["openapi"], "3.1.0");
        let mut described = Vec::new();
        for (path, operations) in document["paths"].as_object().expect("paths") {
            for (method, operation) in operations.as_object().expect("operations") {
                if method == "parameters" {
                    continue;
                }
                let role = operation["x-required-role"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{method} {path} names its role"));
                described.push((method.to_uppercase(), path.clone(), role.to_owned()));
            }
        }
        let mut listed: Vec<(String, String, String)> = ROUTES
            .iter()
            .map(|(method, path, role)| {
                (
                    (*method).to_owned(),
                    format!("{API}{path}"),
                    match role {
                        AdminRole::Admin => "admin",
                        AdminRole::Viewer => "viewer",
                    }
                    .to_owned(),
                )
            })
            .collect();
        described.sort();
        listed.sort();
        assert_eq!(described, listed);
        for (method, _, role) in ROUTES {
            let method = Method::from_bytes(method.as_bytes()).expect("a method");
            assert_eq!(needed(&method), *role, "{method}");
        }
    }
}
