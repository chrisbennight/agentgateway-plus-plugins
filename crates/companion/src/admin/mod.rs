//! The admin interface: an HTTP JSON API for budgets, users, teams, organizations, the model
//! registry, the price catalog, and a small web page
//! built on it, served on a port of its own (`admin.listen`).
//!
//! The API is described in OpenAPI (`openapi.json`, served at [`OPENAPI_PATH`]). [`OPERATIONS`]
//! lists every operation with its name, method, path, the permission it needs (see
//! [`operations`]) and its handler; the router is built from it. Every API request needs an
//! access token (see [`auth`]) whose role holds the operation's permission: the viewer role holds
//! only the permission to read, and the admin role every permission. A request without a valid
//! token is refused with 401, and one whose token grants too little with 403, before anything in
//! it is read. The web page, its script and style, and the OpenAPI document hold no data and are
//! served without a token.
//!
//! Every change is recorded with who made it, what kind of actor they are, through which
//! interface, when, and the target before and after, in the same transaction as the change (see
//! [`store`]). Every change accepts an `Idempotency-Key`, so a retried request does not apply
//! twice (see [`idempotency`]). Changes to budgets and blocks apply from the next
//! check that starts after the API answers, at every instance. The model
//! registry and the price catalog are held in memory by each instance and read again when their data revision moves (see
//! [`crate::revisions`]), so they apply at every instance within about a second. No change needs
//! a restart.

pub mod agents;
pub mod auth;
pub mod health;
pub mod idempotency;
pub mod mcp;
pub mod operations;
pub mod roles;
pub mod session;
pub mod store;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, RawQuery, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodFilter, MethodRouter, get, on};
use deadpool_postgres::Pool;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio_postgres::Transaction;

use crate::config::{AdminRole, BudgetEntry, ReviewMode};
use crate::http::Readiness;
use crate::ledger::OwnerKind;
use crate::period::Zone;
use auth::{Admin, Credential, Refused, Verifier};
use idempotency::{Claim, RequestKey};
use mcp::Delegated;
use operations::{Permission, Scope};
use store::{Actor, Caller, Interface, LimitChange, Records, StoreError};

/// Where the API is.
pub const API: &str = "/api/v1";

/// Where the OpenAPI document is served.
pub const OPENAPI_PATH: &str = "/api/v1/openapi.json";

/// The OpenAPI document describing the API.
pub const OPENAPI: &str = include_str!("openapi.json");

const PAGE: &str = include_str!("ui/index.html");
const SCRIPT: &str = include_str!("ui/app.js");
const STYLE: &str = include_str!("ui/app.css");

/// Turns a `Result` of early answers into the answer.
macro_rules! answer {
    ($result:expr) => {
        match $result {
            Ok(value) => value,
            Err(response) => return response,
        }
    };
}

pub mod keys;
pub mod prices;
pub mod proposals;
pub mod registry;
pub mod sources;
pub mod spending;
pub mod tool_access;

/// One API operation: its name (the OpenAPI document's `operationId`), its method, its path below
/// [`API`] in OpenAPI's form, the permission it needs, and its handler.
pub struct Operation {
    pub name: &'static str,
    pub method: &'static str,
    pub path: &'static str,
    pub permission: Permission,
    /// Whether the handler applies a team scope: a permission held over a team lead's teams
    /// reaches only these operations, which read only within the scope and refuse with 403 a
    /// request naming anything outside it (see [`operations::Scope`]).
    pub team_scoped: bool,
    /// The handler, answering requests of the given method.
    handler: fn(MethodFilter) -> MethodRouter<AdminState>,
}

/// Every API operation. The router is built from this table, and a test checks that the OpenAPI
/// document describes exactly these operations with these names and permissions.
pub const OPERATIONS: &[Operation] = &[
    Operation {
        name: "show_me",
        method: "GET",
        path: "/me",
        permission: Permission::ReadIdentity,
        team_scoped: false,
        handler: |method| on(method, me),
    },
    Operation {
        name: "show_overview",
        method: "GET",
        path: "/overview",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, overview),
    },
    Operation {
        name: "list_users",
        method: "GET",
        path: "/users",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, list_users),
    },
    Operation {
        name: "show_user",
        method: "GET",
        path: "/users/{id}",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, show_user),
    },
    Operation {
        name: "block_user",
        method: "POST",
        path: "/users/{id}/block",
        permission: Permission::BlockCallers,
        team_scoped: false,
        handler: |method| on(method, block_user),
    },
    Operation {
        name: "unblock_user",
        method: "POST",
        path: "/users/{id}/unblock",
        permission: Permission::BlockCallers,
        team_scoped: false,
        handler: |method| on(method, unblock_user),
    },
    Operation {
        name: "list_keys",
        method: "GET",
        path: "/keys",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, keys::list_keys),
    },
    Operation {
        name: "create_key",
        method: "POST",
        path: "/keys",
        permission: Permission::ManageKeys,
        team_scoped: false,
        handler: |method| on(method, keys::create_key),
    },
    Operation {
        name: "show_key",
        method: "GET",
        path: "/keys/{name}",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, keys::show_key),
    },
    Operation {
        name: "change_key",
        method: "PATCH",
        path: "/keys/{name}",
        permission: Permission::ManageKeys,
        team_scoped: false,
        handler: |method| on(method, keys::change_key_handler),
    },
    Operation {
        name: "replace_key_secret",
        method: "POST",
        path: "/keys/{name}/secret",
        permission: Permission::ManageKeys,
        team_scoped: false,
        handler: |method| on(method, keys::replace_key_secret),
    },
    Operation {
        name: "revoke_key",
        method: "POST",
        path: "/keys/{name}/revoke",
        permission: Permission::ManageKeys,
        team_scoped: false,
        handler: |method| on(method, keys::revoke_key),
    },
    Operation {
        name: "create_team",
        method: "POST",
        path: "/teams",
        permission: Permission::ManageKeys,
        team_scoped: false,
        handler: |method| on(method, keys::create_team_handler),
    },
    Operation {
        name: "list_teams",
        method: "GET",
        path: "/teams",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, list_teams),
    },
    Operation {
        name: "show_team",
        method: "GET",
        path: "/teams/{id}",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, show_team),
    },
    Operation {
        name: "block_team",
        method: "POST",
        path: "/teams/{id}/block",
        permission: Permission::BlockCallers,
        team_scoped: false,
        handler: |method| on(method, block_team),
    },
    Operation {
        name: "unblock_team",
        method: "POST",
        path: "/teams/{id}/unblock",
        permission: Permission::BlockCallers,
        team_scoped: false,
        handler: |method| on(method, unblock_team),
    },
    Operation {
        name: "list_organizations",
        method: "GET",
        path: "/organizations",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, list_organizations),
    },
    Operation {
        name: "show_organization",
        method: "GET",
        path: "/organizations/{id}",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, show_organization),
    },
    Operation {
        name: "list_budgets",
        method: "GET",
        path: "/budgets",
        permission: Permission::Read,
        team_scoped: true,
        handler: |method| on(method, list_budgets),
    },
    Operation {
        name: "create_budget",
        method: "POST",
        path: "/budgets",
        permission: Permission::ManageBudgets,
        team_scoped: false,
        handler: |method| on(method, create_budget),
    },
    Operation {
        name: "show_budget",
        method: "GET",
        path: "/budgets/{id}",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, show_budget),
    },
    Operation {
        name: "change_budget",
        method: "PATCH",
        path: "/budgets/{id}",
        permission: Permission::ManageBudgets,
        team_scoped: false,
        handler: |method| on(method, change_budget),
    },
    Operation {
        name: "remove_budget",
        method: "DELETE",
        path: "/budgets/{id}",
        permission: Permission::RemoveBudgets,
        team_scoped: false,
        handler: |method| on(method, remove_budget),
    },
    Operation {
        name: "list_default_budgets",
        method: "GET",
        path: "/default-budgets",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, list_defaults),
    },
    Operation {
        name: "create_default_budget",
        method: "POST",
        path: "/default-budgets",
        permission: Permission::ManageBudgets,
        team_scoped: false,
        handler: |method| on(method, create_default),
    },
    Operation {
        name: "change_default_budget",
        method: "PATCH",
        path: "/default-budgets/{id}",
        permission: Permission::ManageBudgets,
        team_scoped: false,
        handler: |method| on(method, change_default),
    },
    Operation {
        name: "remove_default_budget",
        method: "DELETE",
        path: "/default-budgets/{id}",
        permission: Permission::RemoveBudgets,
        team_scoped: false,
        handler: |method| on(method, remove_default),
    },
    Operation {
        name: "list_requests",
        method: "GET",
        path: "/requests",
        permission: Permission::Read,
        team_scoped: true,
        handler: |method| on(method, requests),
    },
    Operation {
        name: "list_decisions",
        method: "GET",
        path: "/decisions",
        permission: Permission::Read,
        team_scoped: true,
        handler: |method| on(method, decisions),
    },
    Operation {
        name: "explain_tool_access",
        method: "GET",
        path: "/tool-access",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, tool_access),
    },
    Operation {
        name: "list_tool_reviews",
        method: "GET",
        path: "/tool-reviews",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, tool_reviews),
    },
    Operation {
        name: "show_tool_review",
        method: "GET",
        path: "/tool-reviews/{id}",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, tool_review),
    },
    Operation {
        name: "approve_tool_review",
        method: "POST",
        path: "/tool-reviews/{id}/approve",
        permission: Permission::ReviewToolDefinitions,
        team_scoped: false,
        handler: |method| on(method, approve_tool),
    },
    Operation {
        name: "reject_tool_review",
        method: "POST",
        path: "/tool-reviews/{id}/reject",
        permission: Permission::ReviewToolDefinitions,
        team_scoped: false,
        handler: |method| on(method, reject_tool),
    },
    Operation {
        name: "approve_pending_tool_reviews",
        method: "POST",
        path: "/tool-reviews/approve-pending",
        permission: Permission::ReviewToolDefinitions,
        team_scoped: false,
        handler: |method| on(method, approve_pending_tools),
    },
    Operation {
        name: "show_tool_review_modes",
        method: "GET",
        path: "/tool-review-modes",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, review_modes),
    },
    Operation {
        name: "change_tool_review_mode",
        method: "PATCH",
        path: "/tool-review-modes",
        permission: Permission::ManageToolReviewModes,
        team_scoped: false,
        handler: |method| on(method, change_review_mode),
    },
    Operation {
        name: "list_model_groups",
        method: "GET",
        path: "/model-groups",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, registry::list_groups),
    },
    Operation {
        name: "create_model_group",
        method: "POST",
        path: "/model-groups",
        permission: Permission::ManageModels,
        team_scoped: false,
        handler: |method| on(method, registry::create_group_handler),
    },
    Operation {
        name: "change_model_group",
        method: "PATCH",
        path: "/model-groups/{name}",
        permission: Permission::ManageModels,
        team_scoped: false,
        handler: |method| on(method, registry::change_group_handler),
    },
    Operation {
        name: "remove_model_group",
        method: "DELETE",
        path: "/model-groups/{name}",
        permission: Permission::RemoveModels,
        team_scoped: false,
        handler: |method| on(method, registry::remove_group_handler),
    },
    Operation {
        name: "list_models",
        method: "GET",
        path: "/models",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, registry::list_models),
    },
    Operation {
        name: "propose_model",
        method: "POST",
        path: "/models",
        permission: Permission::ManageModels,
        team_scoped: false,
        handler: |method| on(method, registry::propose_model_handler),
    },
    Operation {
        name: "show_model",
        method: "GET",
        path: "/models/{name}",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, registry::show_model),
    },
    Operation {
        name: "change_model",
        method: "PATCH",
        path: "/models/{name}",
        permission: Permission::ManageModels,
        team_scoped: false,
        handler: |method| on(method, registry::change_model_handler),
    },
    Operation {
        name: "approve_model",
        method: "POST",
        path: "/models/{name}/approve",
        permission: Permission::ApproveModels,
        team_scoped: false,
        handler: |method| on(method, registry::approve_model),
    },
    Operation {
        name: "disable_model",
        method: "POST",
        path: "/models/{name}/disable",
        permission: Permission::ApproveModels,
        team_scoped: false,
        handler: |method| on(method, registry::disable_model),
    },
    Operation {
        name: "add_provider_route",
        method: "POST",
        path: "/models/{name}/routes",
        permission: Permission::ManageModels,
        team_scoped: false,
        handler: |method| on(method, registry::add_route_handler),
    },
    Operation {
        name: "remove_provider_route",
        method: "DELETE",
        path: "/provider-routes/{id}",
        permission: Permission::RemoveModels,
        team_scoped: false,
        handler: |method| on(method, registry::remove_route_handler),
    },
    Operation {
        name: "list_unregistered_models",
        method: "GET",
        path: "/unregistered-models",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, registry::list_unregistered),
    },
    Operation {
        name: "list_unrouted_labels",
        method: "GET",
        path: "/unrouted-labels",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, registry::list_unrouted),
    },
    Operation {
        name: "list_rate_kinds",
        method: "GET",
        path: "/rate-kinds",
        permission: Permission::ReadPrices,
        team_scoped: false,
        handler: |method| on(method, prices::list_rate_kinds),
    },
    Operation {
        name: "list_prices",
        method: "GET",
        path: "/prices",
        permission: Permission::ReadPrices,
        team_scoped: false,
        handler: |method| on(method, prices::list_prices),
    },
    Operation {
        name: "list_scheduled_prices",
        method: "GET",
        path: "/scheduled-prices",
        permission: Permission::ReadPrices,
        team_scoped: false,
        handler: |method| on(method, prices::list_scheduled_prices),
    },
    Operation {
        name: "show_route_prices",
        method: "GET",
        path: "/provider-routes/{id}/prices",
        permission: Permission::ReadPrices,
        team_scoped: false,
        handler: |method| on(method, prices::show_route_prices),
    },
    Operation {
        name: "save_route_price",
        method: "POST",
        path: "/provider-routes/{id}/prices",
        permission: Permission::SetPrices,
        team_scoped: false,
        handler: |method| on(method, prices::save_price_handler),
    },
    Operation {
        name: "list_price_proposals",
        method: "GET",
        path: "/price-proposals",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, proposals::list_proposals),
    },
    Operation {
        name: "propose_price",
        method: "POST",
        path: "/price-proposals",
        permission: Permission::ProposePrices,
        team_scoped: false,
        handler: |method| on(method, proposals::propose_handler),
    },
    Operation {
        name: "show_price_proposal",
        method: "GET",
        path: "/price-proposals/{id}",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, proposals::show_proposal),
    },
    Operation {
        name: "approve_price_proposal",
        method: "POST",
        path: "/price-proposals/{id}/approve",
        permission: Permission::ApprovePrices,
        team_scoped: false,
        handler: |method| on(method, proposals::approve_handler),
    },
    Operation {
        name: "reject_price_proposal",
        method: "POST",
        path: "/price-proposals/{id}/reject",
        permission: Permission::ApprovePrices,
        team_scoped: false,
        handler: |method| on(method, proposals::reject_handler),
    },
    Operation {
        name: "approve_price_proposals",
        method: "POST",
        path: "/price-proposal-approvals",
        permission: Permission::ApprovePrices,
        team_scoped: false,
        handler: |method| on(method, proposals::approve_all_handler),
    },
    Operation {
        name: "list_price_sources",
        method: "GET",
        path: "/price-sources",
        permission: Permission::ReadPrices,
        team_scoped: false,
        handler: |method| on(method, sources::list_sources),
    },
    Operation {
        name: "list_price_source_runs",
        method: "GET",
        path: "/price-source-runs",
        permission: Permission::ReadPrices,
        team_scoped: false,
        handler: |method| on(method, sources::list_runs),
    },
    Operation {
        name: "import_price_proposals",
        method: "POST",
        path: "/price-proposal-imports",
        permission: Permission::ProposePrices,
        team_scoped: false,
        handler: |method| on(method, proposals::import_handler),
    },
    Operation {
        name: "list_role_mappings",
        method: "GET",
        path: "/role-mappings",
        permission: Permission::ReadAccess,
        team_scoped: false,
        handler: |method| on(method, list_role_mappings),
    },
    Operation {
        name: "create_role_mapping",
        method: "POST",
        path: "/role-mappings",
        permission: Permission::ManageRoleMappings,
        team_scoped: false,
        handler: |method| on(method, create_role_mapping),
    },
    Operation {
        name: "remove_role_mapping",
        method: "DELETE",
        path: "/role-mappings/{id}",
        permission: Permission::ManageRoleMappings,
        team_scoped: false,
        handler: |method| on(method, remove_role_mapping),
    },
    Operation {
        name: "list_agents",
        method: "GET",
        path: "/agents",
        permission: Permission::ReadAccess,
        team_scoped: false,
        handler: |method| on(method, list_agents),
    },
    Operation {
        name: "change_agent",
        method: "PATCH",
        path: "/agents/{id}",
        permission: Permission::ManageAgents,
        team_scoped: false,
        handler: |method| on(method, change_agent),
    },
    Operation {
        name: "list_unpriced_usage",
        method: "GET",
        path: "/unpriced-usage",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, health::list_unpriced),
    },
    Operation {
        name: "show_system_health",
        method: "GET",
        path: "/health",
        permission: Permission::ReadHealth,
        team_scoped: false,
        handler: |method| on(method, health::show_health),
    },
    Operation {
        name: "list_changes",
        method: "GET",
        path: "/changes",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, changes),
    },
    Operation {
        name: "export_budgets",
        method: "GET",
        path: "/export",
        permission: Permission::Read,
        team_scoped: false,
        handler: |method| on(method, export),
    },
    Operation {
        name: "import_budgets",
        method: "POST",
        path: "/import",
        permission: Permission::RemoveBudgets,
        team_scoped: false,
        handler: |method| on(method, import),
    },
    Operation {
        name: "show_spending",
        method: "GET",
        path: "/spending",
        permission: Permission::ReadSpending,
        team_scoped: true,
        handler: |method| on(method, spending::spending),
    },
    Operation {
        name: "export_spending",
        method: "GET",
        path: "/spending/export",
        permission: Permission::ReadSpending,
        team_scoped: true,
        handler: |method| on(method, spending::export_spending),
    },
    Operation {
        name: "list_spending_requests",
        method: "GET",
        path: "/spending/requests",
        permission: Permission::ReadSpending,
        team_scoped: true,
        handler: |method| on(method, spending::spending_requests),
    },
    Operation {
        name: "show_my_spending",
        method: "GET",
        path: "/my/spending",
        permission: Permission::ReadOwnUsage,
        team_scoped: false,
        handler: |method| on(method, spending::my_spending),
    },
    Operation {
        name: "export_my_spending",
        method: "GET",
        path: "/my/spending/export",
        permission: Permission::ReadOwnUsage,
        team_scoped: false,
        handler: |method| on(method, spending::export_my_spending),
    },
    Operation {
        name: "list_my_spending_requests",
        method: "GET",
        path: "/my/spending/requests",
        permission: Permission::ReadOwnUsage,
        team_scoped: false,
        handler: |method| on(method, spending::my_spending_requests),
    },
    Operation {
        name: "list_my_requests",
        method: "GET",
        path: "/my/requests",
        permission: Permission::ReadOwnUsage,
        team_scoped: false,
        handler: |method| on(method, my_requests),
    },
    Operation {
        name: "list_team_members",
        method: "GET",
        path: "/team-members",
        permission: Permission::Read,
        team_scoped: true,
        handler: |method| on(method, team_members),
    },
    Operation {
        name: "list_my_models",
        method: "GET",
        path: "/my/models",
        permission: Permission::ReadOwnUsage,
        team_scoped: false,
        handler: |method| on(method, my_models),
    },
    Operation {
        name: "list_spending_months",
        method: "GET",
        path: "/spending/months",
        permission: Permission::ReadSpending,
        team_scoped: true,
        handler: |method| on(method, spending_months),
    },
    Operation {
        name: "list_my_budgets",
        method: "GET",
        path: "/my/budgets",
        permission: Permission::ReadOwnUsage,
        team_scoped: false,
        handler: |method| on(method, my_budgets),
    },
];

/// The largest request body accepted, in bytes: a budget file of the most entries an export
/// writes (see [`store::MAX_FILE_BYTES`]).
const MAX_BODY_BYTES: usize = store::MAX_FILE_BYTES;

/// What the admin routes need.
#[derive(Clone)]
pub struct AdminState {
    /// Whether the MCP endpoint accepts only agents.
    pub mcp_agents_only: bool,
    /// Connections of the admin interface's own, so it never takes those the checks need.
    pub pool: Pool,
    pub verifier: Arc<Verifier>,
    pub zone: Zone,
    pub retention: crate::rollups::RetentionSettings,
    pub readiness: Arc<Readiness>,
    /// Browser sessions, and the identity provider people sign in with, if any (see [`session`]).
    pub sign_in: Arc<session::SignIn>,
    /// The admin API's public URL (`admin.resource`): the audience its tokens carry, and the
    /// resource the MCP interface's protected resource metadata names.
    pub resource: String,
    /// The price catalog as this instance holds it (see [`crate::prices`]).
    pub prices: Arc<crate::prices::PriceCatalog>,
    pub models: Arc<std::sync::OnceLock<crate::models::ModelList>>,
    /// The review modes of MCP tool definitions in the settings file.
    pub tool_reviews: crate::config::ToolReviewSettings,
    /// The policy service the checks ask.
    pub policy: crate::check::policy::ConfiguredPolicy,
}

/// The pool the admin interface uses: a few connections of its own, with a time limit on every
/// statement, so a slow admin request cannot hold up checks.
pub fn pool(config: tokio_postgres::Config) -> Result<Pool, crate::Error> {
    crate::db::pool_with_settings(config, 4, &["statement_timeout=10000"])
}

/// Every admin route.
pub fn router(state: AdminState) -> Router {
    // Each operation checks its own permission before anything in the request is read.
    let mut by_path: BTreeMap<&str, MethodRouter<AdminState>> = BTreeMap::new();
    for operation in OPERATIONS {
        let method = Method::from_bytes(operation.method.as_bytes())
            .ok()
            .and_then(|method| MethodFilter::try_from(method).ok())
            .expect("every operation names a method axum routes");
        let route = (operation.handler)(method).route_layer(middleware::from_fn_with_state(
            (state.clone(), operation),
            authorize,
        ));
        let merged = match by_path.remove(operation.path) {
            Some(earlier) => earlier.merge(route),
            None => route,
        };
        by_path.insert(operation.path, merged);
    }
    let api: Router = by_path
        .into_iter()
        .fold(Router::new(), |api, (path, route)| {
            api.route(&format!("{API}{path}"), route)
        })
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state.clone());
    // The MCP interface runs each tool call through the API's own routes.
    let mcp = Router::new()
        .route(
            mcp::PATH,
            axum::routing::post(mcp::serve)
                .get(mcp::not_allowed)
                .delete(mcp::not_allowed),
        )
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(mcp::McpState {
            admin: state.clone(),
            api: api.clone(),
        });
    let mut router = Router::new()
        .route("/", get(page))
        .route("/ui/app.js", get(script))
        .route("/ui/app.css", get(style))
        .route("/ui/{*name}", get(asset))
        .route(OPENAPI_PATH, get(openapi))
        .route(
            mcp::METADATA_PATH,
            get(mcp::metadata).with_state(state.clone()),
        )
        .merge(api)
        .merge(mcp);
    let mut sessions = Router::new()
        .route(session::HOME_PATH, get(session::home))
        .route(session::SIGN_IN_PATH, get(session::sign_in))
        .route(
            session::KEY_PATH,
            axum::routing::post(session::sign_in_with_key),
        )
        .route(session::LOGOUT_PATH, axum::routing::post(session::logout))
        .route(session::SIGNED_OUT_PATH, get(session::signed_out));
    if state.sign_in.has_provider() {
        sessions = sessions
            .route(session::LOGIN_PATH, get(session::login))
            .route(session::CALLBACK_PATH, get(session::callback));
    }
    router = router.merge(sessions.with_state(state));
    router
        .fallback(not_found)
        .layer(middleware::from_fn(common_headers))
}

/// Headers on every answer: nothing is cached, nothing is sniffed, and the page cannot be framed
/// or load anything from elsewhere. The sign-in pages set policies of their own, which let their
/// forms reach the identity provider and name their origin (see [`session`]).
async fn common_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers
        .entry(header::REFERRER_POLICY)
        .or_insert(HeaderValue::from_static("no-referrer"));
    headers
        .entry(header::CONTENT_SECURITY_POLICY)
        .or_insert(HeaderValue::from_static(
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
             img-src 'self'; font-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ));
    response
}

/// Signs the admin or agent in, holding the operation's permission, before anything else is
/// read: with the access token or API key the request carries, or, without either, with the
/// browser session its cookie names. A request an MCP tool call makes carries its caller, already
/// signed in (see [`mcp::Delegated`]), and is checked the same way. A change made with a session
/// must also come from a page of the admin interface (see [`session::change_allowed`]). For a
/// change, reads its `Idempotency-Key`, if any, and the fingerprint of the request.
async fn authorize(
    State((state, operation)): State<(AdminState, &'static Operation)>,
    mut request: Request,
    next: Next,
) -> Response {
    let delegated = request.extensions_mut().remove::<Delegated>();
    let headers = request.headers();
    let browser = !headers.contains_key(header::AUTHORIZATION)
        && !headers.contains_key(auth::KEY_HEADER)
        && session::cookie_value(headers).is_some();
    let (admin, interface, call) = if let Some(Delegated { admin, call }) = delegated {
        (admin, Interface::Mcp, Some(call))
    } else if browser {
        let sign_in = &state.sign_in;
        if !state.readiness.is_migrated() {
            return starting();
        }
        let session = match session::find(&state.pool, sign_in, request.headers()).await {
            Ok(Some(session)) => session,
            Ok(None) => return refusal(Refused::Unauthenticated("no valid session")),
            Err(cause) => return failed(StoreError::Database(cause)),
        };
        if operation.method != "GET"
            && !session::change_allowed(sign_in, &session, request.headers())
        {
            return error(
                StatusCode::FORBIDDEN,
                "csrf",
                "A change made with a browser session must come from a page of the admin \
                 interface, with the session's CSRF token.",
            );
        }
        match session.admin(&state.verifier) {
            Ok(admin) => (admin, Interface::Dashboard, None),
            Err(refused) => return refusal(refused),
        }
    } else {
        match signed_in(&state, request.headers()).await {
            Ok(admin) => (admin, Interface::Api, None),
            Err(response) => return response,
        }
    };
    let Some(scope) = admin.scope_for(operation) else {
        return forbidden(&admin, operation);
    };
    if !state.readiness.is_migrated() {
        return starting();
    }
    let key = if operation.method == "GET" {
        None
    } else {
        let (key, read) = answer!(request_key(request).await);
        request = read;
        key
    };
    request.extensions_mut().insert(Actor {
        key,
        interface,
        kind: admin.kind(),
        call,
        ..Actor::person(admin.id.clone())
    });
    request.extensions_mut().insert(admin);
    request.extensions_mut().insert(scope);
    next.run(request).await
}

/// The admin or agent the access token or API key of a request signs in, whatever they may do.
/// An agent with a token is recorded on its first request and its permission sets are read (see
/// [`agents::sign_in`]). A token without a valid signature, and a key that may not be used, are
/// refused with 401; a token no role mapping matches, and a key without admin access, with 403.
async fn signed_in(state: &AdminState, headers: &HeaderMap) -> Result<Admin, Response> {
    let authorization = match Credential::of(headers).map_err(refusal)? {
        Credential::Key(secret) => return signed_in_with_key(state, secret).await,
        Credential::Token(authorization) => authorization,
    };
    let verified = state
        .verifier
        .bearer(authorization)
        .await
        .map_err(refusal)?;
    let access = state
        .verifier
        .access_of(&verified.claims)
        .map_err(refusal)?
        .ok_or_else(|| refusal(Refused::Forbidden))?;
    if !access.roles.contains(&AdminRole::Agent) {
        return Ok(state
            .verifier
            .as_person(verified.id, access, &verified.claims));
    }
    if !state.readiness.is_migrated() {
        return Err(starting());
    }
    agents::sign_in(&state.pool, verified, state.verifier.user_claim())
        .await
        .map_err(failed)
}

/// The admin or agent the API key `secret` signs in (see [`Admin::key`]).
async fn signed_in_with_key(state: &AdminState, secret: &str) -> Result<Admin, Response> {
    if !state.readiness.is_migrated() {
        return Err(starting());
    }
    let key = crate::keys::find(&state.pool, secret)
        .await
        .map_err(|cause| failed(StoreError::Database(cause)))?
        .filter(crate::keys::Found::usable)
        .ok_or_else(|| refusal(Refused::Unauthenticated("no usable API key")))?;
    let id = key.id.clone();
    Admin::key(key).ok_or_else(|| {
        tracing::debug!(key = %id, "admin interface: refused a key without admin access");
        error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "This API key has no admin access: it has neither a dashboard role nor admin \
             permissions.",
        )
    })
}

/// The refusal of `operation` to `admin`, who does not hold its permission, or holds it only over
/// teams and the operation is not team scoped.
fn forbidden(admin: &Admin, operation: &Operation) -> Response {
    let permission = operation.permission;
    let agent = admin.is_agent();
    let message = match () {
        () if agent && permission.reserved_for_people() => format!(
            "This needs the permission {}, which is never available to agents: changing role \
             mappings and changing agents' permissions stay with people, so no agent can widen \
             its own access.",
            permission.name()
        ),
        () if agent && Permission::AGENT_SETS.contains(&permission) => format!(
            "This needs the permission {}, which this agent's permission sets do not include. A \
             platform admin can grant it.",
            permission.name()
        ),
        () if !agent && admin.scope(permission).is_some() => format!(
            "Your roles grant the permission {} only for your teams, and this operation is not \
             limited to teams.",
            permission.name()
        ),
        () => return refusal(Refused::Forbidden),
    };
    error(StatusCode::FORBIDDEN, "forbidden", &message)
}

fn starting() -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "The service is starting. Try again shortly.",
    )
}

/// A change request's `Idempotency-Key` with the request's fingerprint, if it has a key, and the
/// request with its body read.
async fn request_key(request: Request) -> Result<(Option<RequestKey>, Request), Response> {
    let mut keys = request.headers().get_all(idempotency::HEADER).iter();
    let Some(key) = keys.next() else {
        return Ok((None, request));
    };
    let key = match key.to_str() {
        Ok(key) if keys.next().is_none() && idempotency::valid_key(key) => key.to_owned(),
        _ => {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "invalid",
                &format!(
                    "send one Idempotency-Key of 1 to {} printable ASCII characters without \
                     spaces, and not a key's secret",
                    idempotency::MAX_KEY_BYTES
                ),
            ));
        }
    };
    let (parts, body) = request.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, MAX_BODY_BYTES).await else {
        return Err(error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid",
            "the request body is too large",
        ));
    };
    let path = parts
        .uri
        .path_and_query()
        .map_or_else(|| parts.uri.path(), |path| path.as_str());
    let fingerprint = idempotency::fingerprint(parts.method.as_str(), path, &bytes);
    Ok((
        Some(RequestKey { key, fingerprint }),
        Request::from_parts(parts, Body::from(bytes)),
    ))
}

/// What a change answers: its status and, unless there is nothing to say, a JSON body.
struct Answer {
    status: StatusCode,
    body: Option<Value>,
    /// A secret made by the change, answered this once.
    once: Option<Once>,
}

/// A secret a change answers in its `secret` field. It is never stored: a repeat of the request
/// gets the same answer with `secret_note` in its place, saying how to get a new one.
struct Once {
    secret: String,
    repeated: String,
}

impl Answer {
    fn ok(body: Value) -> Self {
        Self::with(StatusCode::OK, body)
    }

    fn with(status: StatusCode, body: Value) -> Self {
        Self {
            status,
            body: Some(body),
            once: None,
        }
    }

    fn no_content() -> Self {
        Self {
            status: StatusCode::NO_CONTENT,
            body: None,
            once: None,
        }
    }

    /// The body kept for a repeat of the request: the answer without any secret.
    fn stored(&self) -> Option<Value> {
        let mut body = self.body.clone();
        if let (Some(once), Some(body)) = (&self.once, &mut body) {
            body["secret_note"] = once.repeated.as_str().into();
        }
        body
    }

    fn into_response(self) -> Response {
        match self.body {
            Some(mut body) => {
                if let Some(once) = self.once {
                    body["secret"] = once.secret.into();
                }
                json_answer(self.status, &body)
            }
            None => self.status.into_response(),
        }
    }
}

/// Makes a change with `work` in one transaction that also claims the request's
/// `Idempotency-Key` and stores the answer (see [`idempotency`]). A change that fails is rolled
/// back, with its key.
async fn change(
    state: &AdminState,
    actor: &Actor,
    work: impl AsyncFnOnce(&Transaction<'_>) -> Result<Answer, StoreError>,
) -> Response {
    let mut client = match state.pool.get().await {
        Ok(client) => client,
        Err(cause) => return failed(cause.into()),
    };
    let transaction = match client.transaction().await {
        Ok(transaction) => transaction,
        Err(cause) => return failed(cause.into()),
    };
    if let Some(key) = &actor.key {
        match idempotency::claim(&transaction, &actor.id, key).await {
            Ok(Claim::New) => {}
            Ok(Claim::Answered { status, body }) => {
                return Answer {
                    status: StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
                    body,
                    once: None,
                }
                .into_response();
            }
            Ok(Claim::Reused) => {
                return error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "idempotency_key_reused",
                    "This Idempotency-Key was used for a different request. Use a new key for \
                     a new change.",
                );
            }
            Err(cause) => return failed(cause),
        }
    }
    let answer = match work(&transaction).await {
        Ok(answer) => answer,
        Err(cause) => return failed(cause),
    };
    // A change an MCP tool call made is recorded with the call in the same transaction, so the
    // call's record and the change's link to it are committed together.
    if let Some(call) = &actor.call
        && let Err(cause) = mcp::record_in(
            &transaction,
            call,
            &actor.id,
            actor.kind.name(),
            answer.status,
            None,
        )
        .await
    {
        return failed(StoreError::Database(cause));
    }
    if let Some(key) = &actor.key
        && let Err(cause) = idempotency::store(
            &transaction,
            &actor.id,
            key,
            answer.status.as_u16(),
            answer.stored().as_ref(),
        )
        .await
    {
        return failed(cause);
    }
    if let Err(cause) = transaction.commit().await {
        return failed(cause.into());
    }
    answer.into_response()
}

fn refusal(refused: Refused) -> Response {
    match refused {
        Refused::Unauthenticated(reason) => {
            tracing::debug!(
                reason,
                "admin interface: refused a request without a valid token or key"
            );
            unauthenticated("Sign in with a valid access token or API key.")
        }
        Refused::Ambiguous => {
            tracing::debug!("admin interface: refused a key sent beside another credential");
            unauthenticated("Send an access token or an API key, not both.")
        }
        Refused::Forbidden => error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "You do not hold the role or permission this needs.",
        ),
        Refused::Unavailable => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "The identity provider's signing keys cannot be fetched, so the token cannot be checked.",
        ),
    }
}

/// The 401 answer saying `message`.
fn unauthenticated(message: &str) -> Response {
    let mut response = error(StatusCode::UNAUTHORIZED, "unauthenticated", message);
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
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
        StoreError::Forbidden(message) => error(StatusCode::FORBIDDEN, "forbidden", message),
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
        StoreError::Policy(cause) => {
            tracing::warn!(
                error = %crate::db::describe_any(&cause),
                "admin interface: the policy service did not answer"
            );
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "The policy service did not answer. Try again.",
            )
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

/// Only the files built into the binary are public.
async fn asset(Path(name): Path<String>) -> Response {
    let (kind, bytes): (&str, &[u8]) = match name.as_str() {
        "favicon.svg" => ("image/svg+xml", include_bytes!("ui/favicon.svg")),
        "fonts/ibm-plex-sans-latin-400-normal.woff2" => (
            "font/woff2",
            include_bytes!("ui/fonts/ibm-plex-sans-latin-400-normal.woff2"),
        ),
        "fonts/ibm-plex-sans-latin-500-normal.woff2" => (
            "font/woff2",
            include_bytes!("ui/fonts/ibm-plex-sans-latin-500-normal.woff2"),
        ),
        "fonts/ibm-plex-sans-latin-600-normal.woff2" => (
            "font/woff2",
            include_bytes!("ui/fonts/ibm-plex-sans-latin-600-normal.woff2"),
        ),
        "fonts/source-serif-4-latin-opsz-normal.woff2" => (
            "font/woff2",
            include_bytes!("ui/fonts/source-serif-4-latin-opsz-normal.woff2"),
        ),
        "guilloche-band-dark.svg" => (
            "image/svg+xml",
            include_bytes!("ui/guilloche-band-dark.svg"),
        ),
        "guilloche-band.svg" => ("image/svg+xml", include_bytes!("ui/guilloche-band.svg")),
        "icons.js" => ("text/javascript", include_bytes!("ui/icons.js")),
        "seal-dark.svg" => ("image/svg+xml", include_bytes!("ui/seal-dark.svg")),
        "seal.svg" => ("image/svg+xml", include_bytes!("ui/seal.svg")),
        "operations.js" => ("text/javascript", include_bytes!("ui/operations.js")),
        "keys.js" => ("text/javascript", include_bytes!("ui/keys.js")),
        "accounts.js" => ("text/javascript", include_bytes!("ui/accounts.js")),
        "catalog.js" => ("text/javascript", include_bytes!("ui/catalog.js")),
        _ => return not_found().await,
    };
    ([(header::CONTENT_TYPE, kind)], bytes).into_response()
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

/// Whether a string or a field name in `value` holds an API key's secret.
fn holds_key_secret(value: &Value) -> bool {
    use crate::keys::holds_secret;
    match value {
        Value::String(text) => holds_secret(text),
        Value::Array(items) => items.iter().any(holds_key_secret),
        Value::Object(fields) => fields
            .iter()
            .any(|(name, value)| holds_secret(name) || holds_key_secret(value)),
        _ => false,
    }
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
    // What a change names is kept for good, in its record and in the change history, so no field
    // of any body may hold a key's secret. The text is read as it will be kept, with its escapes
    // decoded. The refusal does not repeat it. A body that is not JSON is refused below.
    if serde_json::from_slice::<Value>(bytes).is_ok_and(|body| holds_key_secret(&body)) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "invalid",
            "the request body must not hold an API key's secret",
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

async fn me(axum::Extension(admin): axum::Extension<Admin>) -> Response {
    let roles: Vec<&str> = admin.roles.iter().map(|role| role.name()).collect();
    let mut body = json!({
        "admin": admin.id,
        "role": admin.main_role().map(AdminRole::name),
        "roles": roles,
    });
    if admin.roles.contains(&AdminRole::TeamLead) {
        body["teams"] = json!(admin.teams);
    }
    if admin.is_agent() {
        let held: Vec<&str> = Permission::ALL
            .into_iter()
            .filter(|permission| admin.permits(*permission))
            .map(Permission::name)
            .collect();
        body["permissions"] = held.into();
    }
    ok(body)
}

async fn list_agents(State(state): State<AdminState>) -> Response {
    match agents::list(&state.pool).await {
        Ok(items) => ok(json!({"items": items})),
        Err(error) => failed(error),
    }
}

async fn change_agent(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Response {
    let Ok(id) = id.parse::<i64>() else {
        return error(StatusCode::NOT_FOUND, "not_found", "no agent has this id");
    };
    let sets: agents::SetsChange = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        let (mut written, changed) = agents::change(transaction, &actor, id, &sets).await?;
        written["changed"] = changed.into();
        Ok(Answer::ok(written))
    })
    .await
}

async fn list_role_mappings(State(state): State<AdminState>) -> Response {
    match roles::list(&state.pool).await {
        Ok(items) => ok(json!({"items": items})),
        Err(error) => failed(error),
    }
}

async fn create_role_mapping(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    bytes: Bytes,
) -> Response {
    let new: roles::NewMapping = answer!(body(&bytes));
    // As for the settings' mappings: one for an issuer the admin interface does not accept
    // could never match, and replacing a working mapping with it would lock people out.
    if !state.verifier.accepts_issuer(&new.issuer) {
        return failed(StoreError::Invalid(
            "issuer is not one of admin.issuers, so its tokens are not accepted".to_owned(),
        ));
    }
    change(&state, &actor, async |transaction| {
        Ok(Answer::with(
            StatusCode::CREATED,
            roles::create(transaction, &actor, new).await?,
        ))
    })
    .await
}

async fn remove_role_mapping(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(id): Path<String>,
) -> Response {
    let Ok(id) = id.parse::<i64>() else {
        return error(
            StatusCode::NOT_FOUND,
            "not_found",
            "no role mapping has this id",
        );
    };
    change(&state, &actor, async |transaction| {
        roles::remove(transaction, &actor, id).await?;
        Ok(Answer::no_content())
    })
    .await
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
    actor: &Actor,
    full_admin: bool,
    records: Records,
    id: &str,
    blocked: bool,
    bytes: Bytes,
) -> Response {
    let read: registry::Version = answer!(body(&bytes));
    let id = answer!(store::checked_id(id).map_err(failed));
    change(state, actor, async |transaction| {
        // Before the version is compared, which answers the record as it is.
        let key = records == Records::Users
            && keys::before_blocking(transaction, id, full_admin).await?;
        let changed =
            store::set_blocked(transaction, actor, records, id, blocked, read.version).await?;
        if key && changed {
            keys::after_blocking(transaction, id).await?;
        }
        Ok(Answer::ok(
            json!({"id": id, "blocked": blocked, "changed": changed, "version": read.version + i64::from(changed)}),
        ))
    })
    .await
}

async fn list_users(State(state): State<AdminState>, RawQuery(raw): RawQuery) -> Response {
    list_records(&state, Records::Users, raw).await
}

async fn show_user(State(state): State<AdminState>, Path(id): Path<String>) -> Response {
    show_record(&state, Records::Users, &id).await
}

async fn block_user(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    axum::Extension(admin): axum::Extension<Admin>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Response {
    let full_admin = admin.is_full_admin();
    set_blocked(&state, &actor, full_admin, Records::Users, &id, true, bytes).await
}

async fn unblock_user(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    axum::Extension(admin): axum::Extension<Admin>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Response {
    let full_admin = admin.is_full_admin();
    set_blocked(
        &state,
        &actor,
        full_admin,
        Records::Users,
        &id,
        false,
        bytes,
    )
    .await
}

async fn list_teams(State(state): State<AdminState>, RawQuery(raw): RawQuery) -> Response {
    list_records(&state, Records::Teams, raw).await
}

async fn show_team(State(state): State<AdminState>, Path(id): Path<String>) -> Response {
    show_record(&state, Records::Teams, &id).await
}

async fn block_team(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    axum::Extension(admin): axum::Extension<Admin>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Response {
    let full_admin = admin.is_full_admin();
    set_blocked(&state, &actor, full_admin, Records::Teams, &id, true, bytes).await
}

async fn unblock_team(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    axum::Extension(admin): axum::Extension<Admin>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Response {
    let full_admin = admin.is_full_admin();
    set_blocked(
        &state,
        &actor,
        full_admin,
        Records::Teams,
        &id,
        false,
        bytes,
    )
    .await
}

async fn list_organizations(State(state): State<AdminState>, RawQuery(raw): RawQuery) -> Response {
    list_records(&state, Records::Organizations, raw).await
}

async fn show_organization(State(state): State<AdminState>, Path(id): Path<String>) -> Response {
    show_record(&state, Records::Organizations, &id).await
}

/// The refusal of a request naming something outside a team lead's teams (TL-4: a refusal, not
/// empty data).
fn outside_teams() -> Response {
    error(
        StatusCode::FORBIDDEN,
        "forbidden",
        "This names something outside the teams your roles let you read.",
    )
}

/// The teams a team scoped list is limited to: none for a scope over everything, and the
/// scope's teams otherwise.
fn scope_teams(scope: &Scope) -> Option<Vec<String>> {
    match scope {
        Scope::All => None,
        Scope::Teams(teams) => Some(teams.iter().cloned().collect()),
    }
}

async fn list_budgets(
    State(state): State<AdminState>,
    axum::Extension(scope): axum::Extension<Scope>,
    RawQuery(raw): RawQuery,
) -> Response {
    let parameters = answer!(query(raw, &["owner", "owner_id", "after", "limit"]));
    let kind = match parameters.get("owner") {
        None => None,
        Some(kind) => Some(answer!(store::owner_kind(kind).map_err(failed))),
    };
    let owner = match parameters.get("owner_id") {
        None => None,
        Some(id) => Some(answer!(store::checked_id(id).map_err(failed))),
    };
    // A team lead reads the budgets of its teams: naming another kind of owner or another team
    // is refused.
    let teams = scope_teams(&scope);
    if teams.is_some()
        && (kind.is_some_and(|kind| kind != OwnerKind::Team)
            || owner.is_some_and(|owner| !scope.covers(owner)))
    {
        return outside_teams();
    }
    let limit = answer!(store::page_size(answer!(number(&parameters, "limit"))).map_err(failed));
    let after = answer!(number(&parameters, "after")).unwrap_or(0);
    match store::budgets(
        &state.pool,
        &state.zone,
        now(),
        kind,
        owner,
        teams.as_deref(),
        after,
        limit,
    )
    .await
    {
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
    axum::Extension(actor): axum::Extension<Actor>,
    bytes: Bytes,
) -> Response {
    let entry: BudgetEntry = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        let written = store::create_budget(transaction, &state.zone, &actor, &entry).await?;
        Ok(Answer::with(StatusCode::CREATED, written))
    })
    .await
}

async fn change_budget(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Response {
    let id = answer!(id_of(&id));
    let limit: LimitChange = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        let (mut written, changed) =
            store::change_budget(transaction, &state.zone, &actor, id, &limit).await?;
        written["changed"] = changed.into();
        Ok(Answer::ok(written))
    })
    .await
}

async fn remove_budget(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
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
    change(&state, &actor, async |transaction| {
        store::remove_budget(transaction, &state.zone, &actor, id, version).await?;
        Ok(Answer::no_content())
    })
    .await
}

async fn list_defaults(State(state): State<AdminState>) -> Response {
    match store::default_budgets(&state.pool, &state.zone).await {
        Ok(items) => ok(json!({"items": items})),
        Err(error) => failed(error),
    }
}

async fn create_default(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    bytes: Bytes,
) -> Response {
    let entry: BudgetEntry = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        let written = store::create_default(transaction, &state.zone, &actor, &entry).await?;
        Ok(Answer::with(StatusCode::CREATED, written))
    })
    .await
}

async fn change_default(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Response {
    let id = answer!(id_of(&id));
    let limit: LimitChange = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        let (mut written, changed) =
            store::change_default(transaction, &state.zone, &actor, id, &limit).await?;
        written["changed"] = changed.into();
        Ok(Answer::ok(written))
    })
    .await
}

async fn remove_default(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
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
    change(&state, &actor, async |transaction| {
        store::remove_default(transaction, &state.zone, &actor, id, version).await?;
        Ok(Answer::no_content())
    })
    .await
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

/// A team lead may name a user only if a kept request or spending total links
/// that user to a team the lead can read, or the user is a key that is in one. The data query
/// still filters every row.
async fn check_user(state: &AdminState, scope: &Scope, user: Option<&str>) -> Result<(), Response> {
    let (Scope::Teams(teams), Some(user)) = (scope, user) else {
        return Ok(());
    };
    let teams: Vec<_> = teams.iter().cloned().collect();
    let member = async {
        let client = state.pool.get().await?;
        let row = client.query_one(
            "SELECT EXISTS (SELECT FROM audit_log WHERE point IN ('gateway', 'mcp', 'mcp_list') AND user_id = $1 AND team_id = ANY($2))
             OR EXISTS (SELECT FROM spend_rollups WHERE level IN ('hour','day','week','month') AND user_id = $1 AND team_id = ANY($2))
             OR EXISTS (SELECT FROM users WHERE id = $1 AND kind = 'key' AND team_id = ANY($2))",
            &[&user, &teams]).await?;
        Ok::<bool,StoreError>(row.try_get(0)?)
    }.await.map_err(failed)?;
    if member { Ok(()) } else { Err(outside_teams()) }
}

/// The teams a list of a caller's requests or decisions is limited to, within `scope`: a team
/// lead names one of its teams, or a user whose requests are listed only within its teams.
fn caller_teams(scope: &Scope, caller: &Caller) -> Result<Option<Vec<String>>, Response> {
    match caller {
        Caller::Team(team) if !scope.covers(team) => Err(outside_teams()),
        _ => Ok(scope_teams(scope)),
    }
}

async fn requests(
    State(state): State<AdminState>,
    axum::Extension(scope): axum::Extension<Scope>,
    RawQuery(raw): RawQuery,
) -> Response {
    let parameters = answer!(query(raw, &["user", "team", "before", "limit"]));
    let caller = answer!(caller_of(&parameters));
    answer!(check_user(&state, &scope, parameters.get("user").map(String::as_str)).await);
    let teams = answer!(caller_teams(&scope, &caller));
    let limit = answer!(store::page_size(answer!(number(&parameters, "limit"))).map_err(failed));
    let before = answer!(number(&parameters, "before")).unwrap_or(i64::MAX);
    answer_requests(&state, &caller, teams.as_deref(), before, limit, false).await
}

async fn answer_requests(
    state: &AdminState,
    caller: &Caller,
    teams: Option<&[String]>,
    before: i64,
    limit: i64,
    own: bool,
) -> Response {
    match store::requests_of_caller(&state.pool, caller, teams, before, limit).await {
        Ok(mut items) => {
            if own {
                items.iter_mut().for_each(without_hidden_tools);
            }
            let next = (items.len() as i64 == limit)
                .then(|| items.last().map(|item| item["id"].clone()))
                .flatten();
            ok(json!({"items": items, "next_before": next}))
        }
        Err(error) => failed(error),
    }
}

/// What a person's own history says of a tool call that the policy or review refused.
const REFUSED_CALL: &str = "This request is not allowed.";

/// Leaves the caller with less than they were told: that a tool call was refused, or that tools were
/// listed. A decision recorded after the policies were asked can say that a tool they may not use
/// exists, and which arguments it takes. An earlier refusal, for example because the caller is
/// blocked, is about no tool and stays, and so does a check that failed (503). Which policies were
/// skipped for a permitted call is for the operator, not for the caller.
fn without_hidden_tools(request: &mut Value) {
    let last = &mut request["last_decision"];
    if last["point"] == crate::mcp::MCP_POINT && !last["policy_version"].is_null() {
        if last["allowed"] == true {
            last["reason"] = json!("allowed");
        } else if last["status"] == 403 {
            last["reason"] = json!(REFUSED_CALL);
        }
    }
    // One of the decisions about the list, each on one tool. Which one says nothing of the list.
    if last["point"] == crate::mcp::MCP_LIST_POINT && last["status"] == 200 {
        last["allowed"] = json!(true);
        last["reason"] = json!(crate::mcp::LISTED);
        for about_the_tool in ["server", "tool", "policy_version"] {
            last[about_the_tool] = Value::Null;
        }
    }
}

/// `GET /my/requests`: the signed-in person's own latest requests, with their decisions and
/// cost.
async fn my_requests(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    RawQuery(raw): RawQuery,
) -> Response {
    let parameters = answer!(query(raw, &["before", "limit"]));
    let limit = answer!(store::page_size(answer!(number(&parameters, "limit"))).map_err(failed));
    let before = answer!(number(&parameters, "before")).unwrap_or(i64::MAX);
    answer_requests(&state, &Caller::User(admin.id), None, before, limit, true).await
}

async fn my_models(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
) -> Response {
    let Some(models) = state.models.get() else {
        return starting();
    };
    if !admin.models {
        return ok(crate::models::list_body(std::iter::empty(), |_| {
            Value::Null
        }));
    }
    let Some(caller) = admin.caller else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid",
            "Model listing needs a valid personal identity.",
        );
    };
    match models.for_person(&caller).await {
        Ok(list) => ok(list),
        Err(_) => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "The model list is unavailable.",
        ),
    }
}

async fn team_members(
    State(state): State<AdminState>,
    axum::Extension(scope): axum::Extension<Scope>,
    RawQuery(raw): RawQuery,
) -> Response {
    let parameters = answer!(query(raw, &["team", "after", "limit"]));
    let Some(team) = parameters.get("team") else {
        return error(StatusCode::BAD_REQUEST, "invalid", "Supply a team.");
    };
    if !scope.covers(team) {
        return outside_teams();
    }
    let limit = answer!(store::page_size(answer!(number(&parameters, "limit"))).map_err(failed));
    let after = parameters.get("after").map_or("", String::as_str);
    let items = answer!(
        store::members(&state.pool, &state.zone, now(), team, after, limit)
            .await
            .map_err(failed)
    );
    let next = (items.len() as i64 == limit)
        .then(|| items.last().map(|item| item["id"].clone()))
        .flatten();
    ok(json!({"items":items,"next_after":next}))
}

/// Use the server's calendar to align historical queries, including offset changes.
async fn spending_months(State(state): State<AdminState>) -> Response {
    let zone = &state.zone;
    let time = now();
    let mut items = Vec::new();
    let mut to: Option<String> = None;
    for offset in 0..=state.retention.monthly_months {
        let start = answer!(
            zone.months_ago(time, offset)
                .and_then(|t| crate::period::Period::Month.start(t, zone))
                .map_err(|e| failed(StoreError::Database(e)))
        );
        let from = zone.show(start);
        items.push(json!({"from":from,"to":to}));
        to = Some(from);
    }
    ok(json!({"items":items,"time_zone":zone.name()}))
}

/// `GET /my/budgets`: the budgets of the signed-in person, with their spending.
async fn my_budgets(
    State(state): State<AdminState>,
    axum::Extension(admin): axum::Extension<Admin>,
    RawQuery(raw): RawQuery,
) -> Response {
    let parameters = answer!(query(raw, &["after", "limit"]));
    let limit = answer!(store::page_size(answer!(number(&parameters, "limit"))).map_err(failed));
    let after = answer!(number(&parameters, "after")).unwrap_or(0);
    match store::applicable(&state.pool, &state.zone, now(), &admin, after, limit).await {
        Ok(items) => {
            let next = (items.len() as i64 == limit)
                .then(|| items.last().map(|item| item["id"].clone()))
                .flatten();
            ok(json!({"items": items, "next_after": next}))
        }
        Err(error) => failed(error),
    }
}

async fn decisions(
    State(state): State<AdminState>,
    axum::Extension(scope): axum::Extension<Scope>,
    RawQuery(raw): RawQuery,
) -> Response {
    let parameters = answer!(query(
        raw,
        &[
            "request_id",
            "user",
            "team",
            "before",
            "limit",
            "view",
            "model",
            "server",
            "tool",
            "outcome",
            "reason",
            "from",
            "until"
        ]
    ));
    if let Some(request_id) = parameters.get("request_id") {
        if parameters.len() > 1 {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid",
                "look up decisions by request_id alone, or by user or team",
            );
        }
        if !crate::is_charge_id(request_id) {
            return ok(json!({"items": []}));
        }
        let request_id = request_id
            .split_once(':')
            .map_or(request_id.as_str(), |(session, _)| session);
        return match store::decisions_of_request(&state.pool, request_id).await {
            // A team lead reads a request's trail only when every decision with a team names one
            // of its teams.
            Ok(items)
                if items.iter().any(|item| {
                    item["team"]
                        .as_str()
                        .is_some_and(|team| !scope.covers(team))
                }) || (scope != Scope::All
                    && items.iter().all(|item| item["team"].is_null())
                    && !items.is_empty()) =>
            {
                outside_teams()
            }
            Ok(items) if !items.is_empty() => {
                let charges = answer!(
                    store::request_charges(&state.pool, request_id, scope_teams(&scope))
                        .await
                        .map_err(failed)
                );
                let mut answer = json!({"items":items});
                if !charges.is_empty() {
                    answer["charges"] = charges.into();
                }
                ok(answer)
            }
            Ok(items) => ok(json!({"items": items})),
            Err(error) => failed(error),
        };
    }
    answer!(check_user(&state, &scope, parameters.get("user").map(String::as_str)).await);
    let limit = answer!(store::page_size(answer!(number(&parameters, "limit"))).map_err(failed));
    let before = answer!(number(&parameters, "before")).unwrap_or(i64::MAX);
    if parameters
        .keys()
        .any(|key| !matches!(key.as_str(), "user" | "team" | "before" | "limit"))
    {
        if parameters
            .get("team")
            .is_some_and(|team| !scope.covers(team))
        {
            return outside_teams();
        }
        let from = answer!(number(&parameters, "from"));
        let until = answer!(number(&parameters, "until"));
        return match store::search_decisions(
            &state.pool,
            &parameters,
            scope_teams(&scope),
            from,
            until,
            before,
            limit,
        )
        .await
        {
            Ok(answer) => ok(answer),
            Err(error) => failed(error),
        };
    }
    let caller = answer!(caller_of(&parameters));
    let teams = answer!(caller_teams(&scope, &caller));
    match store::decisions_of_caller(&state.pool, &caller, teams.as_deref(), before, limit).await {
        Ok(items) => ok(json!({"items": items})),
        Err(error) => failed(error),
    }
}

async fn tool_access(State(state): State<AdminState>, RawQuery(raw): RawQuery) -> Response {
    let parameters = answer!(query(raw, &["user", "server", "tool"]));
    let parameter = |name: &str| parameters.get(name);
    let (Some(user), Some(server), Some(tool)) =
        (parameter("user"), parameter("server"), parameter("tool"))
    else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid",
            "name the user, the server, and the tool without the server's name before it",
        );
    };
    let user = answer!(store::checked_id(user).map_err(failed));
    let (pool, settings) = (&state.pool, &state.tool_reviews);
    match tool_access::explain(pool, &state.policy, settings, user, server, tool).await {
        Ok(answer) => ok(answer),
        Err(error) => failed(error),
    }
}

async fn tool_reviews(State(state): State<AdminState>, RawQuery(raw): RawQuery) -> Response {
    let parameters = answer!(query(raw, &["state", "server", "before", "limit"]));
    let shown = match parameters.get("state").map(String::as_str) {
        None => store::ReviewState::default(),
        Some(name) => match store::ReviewState::named(name) {
            Some(shown) => shown,
            None => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "invalid",
                    "state must be pending, approved or rejected",
                );
            }
        },
    };
    let filter = store::ReviewFilter {
        state: shown,
        server: parameters.get("server").cloned(),
        before: answer!(number(&parameters, "before")),
        limit: answer!(number(&parameters, "limit")),
    };
    match store::tool_reviews(&state.pool, &state.tool_reviews, &filter).await {
        Ok(page) => ok(page),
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
    match store::tool_review(&state.pool, &state.tool_reviews, id).await {
        Ok(review) => ok(review),
        Err(error) => failed(error),
    }
}

/// The optional body of a decision about one review: the version the admin saw, which reversing a
/// decision needs.
#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Seen {
    version: Option<i64>,
}

async fn approve_tool(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    path: ReviewId,
    bytes: Bytes,
) -> Response {
    decide_tool(&state, &actor, path, &bytes, true).await
}

async fn reject_tool(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    path: ReviewId,
    bytes: Bytes,
) -> Response {
    decide_tool(&state, &actor, path, &bytes, false).await
}

async fn decide_tool(
    state: &AdminState,
    actor: &Actor,
    path: ReviewId,
    bytes: &Bytes,
    approve: bool,
) -> Response {
    let id = answer!(review_id(path));
    let seen = if bytes.is_empty() {
        Seen::default()
    } else {
        answer!(body(bytes))
    };
    let settings = &state.tool_reviews;
    change(state, actor, async |transaction| {
        Ok(Answer::ok(
            store::decide_tool(transaction, settings, actor, id, approve, seen.version).await?,
        ))
    })
    .await
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovePending {
    server: String,
    pending_set: String,
}

async fn approve_pending_tools(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    bytes: Bytes,
) -> Response {
    let asked: ApprovePending = answer!(body(&bytes));
    let settings = &state.tool_reviews;
    change(&state, &actor, async |transaction| {
        Ok(Answer::ok(
            store::approve_pending(
                transaction,
                settings,
                &actor,
                &asked.server,
                &asked.pending_set,
            )
            .await?,
        ))
    })
    .await
}

async fn review_modes(State(state): State<AdminState>) -> Response {
    match store::review_modes(&state.pool, &state.tool_reviews).await {
        Ok(modes) => ok(modes),
        Err(error) => failed(error),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangeReviewMode {
    server: Option<String>,
    mode: ChosenMode,
    /// The modes the admin saw, to refuse a change made on an old view. Required, but optional
    /// here so that the answer to a request without it can say where to read it.
    version: Option<String>,
}

/// A review mode, or `inherit` for none of its own.
#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum ChosenMode {
    Off,
    Record,
    Require,
    Inherit,
}

async fn change_review_mode(
    State(state): State<AdminState>,
    axum::Extension(actor): axum::Extension<Actor>,
    bytes: Bytes,
) -> Response {
    let asked: ChangeReviewMode = answer!(body(&bytes));
    let mode = match asked.mode {
        ChosenMode::Off => Some(ReviewMode::Off),
        ChosenMode::Record => Some(ReviewMode::Record),
        ChosenMode::Require => Some(ReviewMode::Require),
        ChosenMode::Inherit => None,
    };
    let Some(version) = asked.version else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid",
            "the field `version` is missing: read GET /tool-review-modes \
             (show_tool_review_modes) first, and send the version it shows",
        );
    };
    let settings = &state.tool_reviews;
    let server = asked.server.as_deref();
    change(&state, &actor, async |transaction| {
        Ok(Answer::ok(
            store::set_review_mode(transaction, settings, &actor, server, mode, &version).await?,
        ))
    })
    .await
}

async fn changes(State(state): State<AdminState>, RawQuery(raw): RawQuery) -> Response {
    let parameters = answer!(query(
        raw,
        &[
            "admin",
            "actor_kind",
            "action",
            "from",
            "until",
            "target_kind",
            "target_id",
            "before",
            "limit"
        ]
    ));
    let filter = store::ChangeFilter {
        admin: parameters.get("admin").cloned(),
        actor_kind: parameters.get("actor_kind").cloned(),
        action: parameters.get("action").cloned(),
        from: answer!(number(&parameters, "from")),
        until: answer!(number(&parameters, "until")),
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
    axum::Extension(actor): axum::Extension<Actor>,
    bytes: Bytes,
) -> Response {
    let file: store::BudgetFile = answer!(body(&bytes));
    change(&state, &actor, async |transaction| {
        let imported = store::import(transaction, &state.zone, &actor, &file).await?;
        Ok(Answer::ok(json!(imported)))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callers_do_not_see_what_the_policies_said_of_a_tool_call() {
        let shown = |point: &str, allowed: bool, status: u16, policy_version: Value| {
            let reason = "the policy does not allow the call: policy a cannot be decided";
            let mut request = json!({"last_decision": {
                "point": point, "allowed": allowed, "status": status, "tool": "close",
                "reason": reason, "policy_version": policy_version,
            }});
            without_hidden_tools(&mut request);
            let shown = request["last_decision"]["reason"].take();
            (shown != reason).then_some(shown)
        };
        let refused = Some(json!(REFUSED_CALL));
        assert_eq!(shown("mcp", false, 403, json!("v1")), refused);
        assert_eq!(shown("mcp", true, 200, json!("v1")), Some(json!("allowed")));
        assert_eq!(shown("gateway", false, 403, json!("v1")), None);
        // Refused before any policy was asked, for example because the caller is blocked.
        assert_eq!(shown("mcp", false, 403, Value::Null), None);
        // The policy answered, and then the tool's review could not be looked up.
        assert_eq!(shown("mcp", false, 503, json!("v1")), None);
        // A request without a decision stays as it is.
        let mut request = json!({"last_decision": null});
        without_hidden_tools(&mut request);
        assert_eq!(request, json!({"last_decision": null}));
    }

    #[test]
    fn callers_do_not_see_which_tools_a_list_left_out() {
        let seen = |tool: &str, allowed: bool, reason: &str| {
            let mut request = json!({"last_decision": {
                "point": "mcp_list", "allowed": allowed, "status": 200, "reason": reason,
                "server": "tickets", "tool": tool, "action": "tools/list", "policy_version": "v1",
            }});
            without_hidden_tools(&mut request);
            request["last_decision"].take()
        };
        let hidden = seen("delete", false, "hidden from the tool list");
        assert_eq!(hidden, seen("read", true, "shown in the tool list"));
        assert_eq!(hidden["tool"], Value::Null);
        assert_eq!(hidden["server"], Value::Null);
        // One record for a whole list looks the same, whatever the list left out.
        let mut request = json!({"last_decision": {
            "point": "mcp_list", "allowed": true, "status": 200, "reason": crate::mcp::LISTED,
            "server": null, "tool": null, "action": "tools/list", "policy_version": "v1",
        }});
        without_hidden_tools(&mut request);
        assert_eq!(hidden, request["last_decision"]);
        // A list that failed names no tool.
        let mut request = json!({"last_decision": {
            "point": "mcp_list", "allowed": false, "status": 503, "tool": null,
            "reason": "the policy stage failed",
        }});
        let failed = request.clone();
        without_hidden_tools(&mut request);
        assert_eq!(request, failed);
    }

    /// The permission sets the OpenAPI document lets an admin grant an agent are exactly those
    /// the service grants, so schema-checking clients can grant every one.
    #[test]
    fn the_openapi_document_offers_every_agent_permission_set() {
        let document: Value = serde_json::from_str(OPENAPI).expect("the document is JSON");
        let offered = &document["paths"]["/api/v1/agents/{id}"]["patch"]["requestBody"]["content"]
            ["application/json"]["schema"]["properties"]["permission_sets"]["items"]["enum"];
        let granted: Vec<&str> = operations::Permission::AGENT_SETS
            .iter()
            .map(|permission| permission.name())
            .collect();
        assert_eq!(*offered, json!(granted));
    }

    /// The OpenAPI document describes exactly the operations in [`OPERATIONS`], each with its
    /// name and the permission it needs, and nothing else. Every change takes an
    /// `Idempotency-Key`; reading needs only the permission to read, and every change needs more.
    #[test]
    fn the_openapi_document_lists_every_operation_and_its_permission() {
        let document: Value = serde_json::from_str(OPENAPI).expect("the document is JSON");
        assert_eq!(document["openapi"], "3.1.0");
        let mut described = Vec::new();
        for (path, operations) in document["paths"].as_object().expect("paths") {
            for (method, operation) in operations.as_object().expect("operations") {
                if method == "parameters" {
                    continue;
                }
                let text = |field: &str| {
                    operation[field]
                        .as_str()
                        .unwrap_or_else(|| panic!("{method} {path} has {field}"))
                        .to_owned()
                };
                described.push((
                    text("operationId"),
                    method.to_uppercase(),
                    path.clone(),
                    text("x-permission"),
                ));
                if method != "get" {
                    let takes_key = operation["parameters"].as_array().is_some_and(|all| {
                        all.iter().any(|parameter| {
                            parameter["$ref"] == "#/components/parameters/IdempotencyKey"
                        })
                    });
                    assert!(takes_key, "{method} {path} takes an Idempotency-Key");
                    assert!(
                        operation["responses"]["422"].is_object()
                            && operation["responses"]["400"].is_object(),
                        "{method} {path} describes a reused key and an invalid one"
                    );
                }
            }
        }
        let mut listed: Vec<(String, String, String, String)> = OPERATIONS
            .iter()
            .map(|operation| {
                (
                    operation.name.to_owned(),
                    operation.method.to_owned(),
                    format!("{API}{}", operation.path),
                    operation.permission.name().to_owned(),
                )
            })
            .collect();
        described.sort();
        listed.sort();
        assert_eq!(described, listed);
        let mut names: Vec<&str> = OPERATIONS.iter().map(|operation| operation.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), OPERATIONS.len(), "operation names are unique");
        for operation in OPERATIONS {
            assert_eq!(
                operation.method == "GET",
                operation.permission.reads_only(),
                "{}",
                operation.name
            );
        }
        // The document marks exactly the operations that apply a team scope.
        for operation in OPERATIONS {
            let described = &document["paths"][format!("{API}{}", operation.path)]
                [operation.method.to_lowercase()];
            assert_eq!(
                described["x-team-scoped"] == json!(true),
                operation.team_scoped,
                "{}",
                operation.name
            );
            assert!(
                !operation.team_scoped || operation.method == "GET",
                "only reads are team scoped: {}",
                operation.name
            );
        }
    }
}
