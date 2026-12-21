//! Permissions, and what each role holds.
//!
//! Every admin API operation declares one [`Permission`] (see [`super::OPERATIONS`]). A role is a
//! set of permissions: the viewer role holds only [`Permission::Read`], and the admin role holds
//! every permission. A request is allowed when the role its token grants holds the operation's
//! permission.

use crate::config::AdminRole;

/// What an operation needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Permission {
    /// Read budgets, callers, requests, decisions, tool reviews, refusals, the model registry, the
    /// price catalog and the change history.
    Read,
    /// Create, change, remove and import budgets and default budgets.
    ManageBudgets,
    /// Block and unblock users and teams.
    BlockCallers,
    /// Lift the refusal of a model that agentgateway had no price for.
    LiftPriceRefusals,
    /// Approve or reject MCP tool definitions.
    ReviewToolDefinitions,
    /// Propose models, change them and their provider routes, and add, change and remove model
    /// groups.
    ManageModels,
    /// Approve models so they are served, and disable them.
    ApproveModels,
    /// Add and remove role mappings: which identity-provider claims grant which role.
    ManageRoleMappings,
    /// Save a provider route's price as a new version directly, without a proposal.
    SetPrices,
}

impl Permission {
    /// Every permission.
    pub const ALL: [Self; 9] = [
        Self::Read,
        Self::ManageBudgets,
        Self::BlockCallers,
        Self::LiftPriceRefusals,
        Self::ReviewToolDefinitions,
        Self::ManageModels,
        Self::ApproveModels,
        Self::ManageRoleMappings,
        Self::SetPrices,
    ];

    /// The permission's name, as the OpenAPI document gives it in `x-permission`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::ManageBudgets => "manage_budgets",
            Self::BlockCallers => "block_callers",
            Self::LiftPriceRefusals => "lift_price_refusals",
            Self::ReviewToolDefinitions => "review_tool_definitions",
            Self::ManageModels => "manage_models",
            Self::ApproveModels => "approve_models",
            Self::ManageRoleMappings => "manage_role_mappings",
            Self::SetPrices => "set_prices",
        }
    }
}

impl AdminRole {
    /// Whether this role holds `permission`.
    pub fn permits(self, permission: Permission) -> bool {
        match self {
            Self::Admin => true,
            Self::Viewer => permission == Permission::Read,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewers_only_read_and_admins_hold_every_permission() {
        for permission in Permission::ALL {
            assert!(AdminRole::Admin.permits(permission), "{permission:?}");
            assert_eq!(
                AdminRole::Viewer.permits(permission),
                permission == Permission::Read,
                "{permission:?}"
            );
        }
    }
}
