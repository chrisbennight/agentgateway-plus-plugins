//! Permissions, and what each role and agent holds.
//!
//! Every admin API operation declares one [`Permission`] (see [`super::OPERATIONS`]). A role is a
//! set of permissions: the viewer role holds only [`Permission::Read`],
//! [`Permission::ReadAccess`] and [`Permission::ReadHealth`], and the admin role holds
//! every permission. An agent holds the permission sets a platform admin granted it, stored as
//! data (see [`super::agents`]); each set is named after the one permission it grants. A request
//! is allowed when its role or agent holds the operation's permission.
//!
//! A platform admin may grant an agent any permission except two, which are never available to
//! agents whatever the data grants (see [`Permission::reserved_for_people`]): changing role
//! mappings and changing agents' permissions. So an agent can never widen its own access, or
//! another agent's.

use crate::config::AdminRole;

/// What an operation needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Permission {
    /// Read budgets, callers, requests, decisions, tool reviews, refusals, the model registry, the
    /// price catalog and the change history.
    Read,
    /// Read who has access: the role mappings and the agents with their permission sets.
    ReadAccess,
    /// Inspect system health and deployment details.
    ReadHealth,
    /// Submit price proposals, and import agentgateway's price lists as proposals.
    ProposePrices,
    /// Create and change budgets and default budgets.
    ManageBudgets,
    /// Remove budgets and default budgets, and import budgets (an import replaces them).
    RemoveBudgets,
    /// Propose models, change them, add provider routes, and add and change model groups.
    ManageModels,
    /// Remove provider routes and model groups.
    RemoveModels,
    /// Approve models so they are served, and disable them.
    ApproveModels,
    /// Approve or reject others' price proposals (nobody decides their own).
    ApprovePrices,
    /// Block and unblock users and teams.
    BlockCallers,
    /// Approve or reject MCP tool definitions.
    ReviewToolDefinitions,
    /// Add and remove role mappings: which identity-provider claims grant which role.
    ManageRoleMappings,
    /// Change the permission sets granted to agents.
    ManageAgents,
    /// Save a provider route's price as a new version directly, without a proposal.
    SetPrices,
}

impl Permission {
    /// Every permission.
    pub const ALL: [Self; 15] = [
        Self::Read,
        Self::ReadAccess,
        Self::ReadHealth,
        Self::ProposePrices,
        Self::ManageBudgets,
        Self::RemoveBudgets,
        Self::ManageModels,
        Self::RemoveModels,
        Self::ApproveModels,
        Self::ApprovePrices,
        Self::BlockCallers,
        Self::ReviewToolDefinitions,
        Self::ManageRoleMappings,
        Self::ManageAgents,
        Self::SetPrices,
    ];

    /// The permission sets a platform admin may grant an agent, each named after the permission
    /// it grants: every permission but those [reserved for people](Self::reserved_for_people).
    pub const AGENT_SETS: [Self; 13] = [
        Self::Read,
        Self::ReadAccess,
        Self::ReadHealth,
        Self::ProposePrices,
        Self::ManageBudgets,
        Self::RemoveBudgets,
        Self::ManageModels,
        Self::RemoveModels,
        Self::ApproveModels,
        Self::ApprovePrices,
        Self::BlockCallers,
        Self::ReviewToolDefinitions,
        Self::SetPrices,
    ];

    /// The permission sets a new agent is granted.
    pub const AGENT_DEFAULTS: [Self; 2] = [Self::Read, Self::ProposePrices];

    /// The permission's name, as the OpenAPI document gives it in `x-permission`, and the name of
    /// the agent permission set that grants it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::ReadAccess => "read_access",
            Self::ReadHealth => "read_health",
            Self::ProposePrices => "propose_prices",
            Self::ManageBudgets => "manage_budgets",
            Self::RemoveBudgets => "remove_budgets",
            Self::ManageModels => "manage_models",
            Self::RemoveModels => "remove_models",
            Self::ApproveModels => "approve_models",
            Self::ApprovePrices => "approve_prices",
            Self::BlockCallers => "block_callers",
            Self::ReviewToolDefinitions => "review_tool_definitions",
            Self::ManageRoleMappings => "manage_role_mappings",
            Self::ManageAgents => "manage_agents",
            Self::SetPrices => "set_prices",
        }
    }

    /// The permission named `name`, if there is one.
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|permission| permission.name() == name)
    }

    /// Whether agents are refused this permission whatever their data grants: changing role
    /// mappings and changing agents' permissions. This is decided here, in code, so that no
    /// change to data can let an agent widen its own access or any agent's.
    pub fn reserved_for_people(self) -> bool {
        matches!(self, Self::ManageRoleMappings | Self::ManageAgents)
    }
}

impl AdminRole {
    /// Whether this role holds `permission`. The agent role holds nothing by itself: an agent's
    /// permissions are its granted sets (see [`super::auth::Admin::permits`]).
    pub fn permits(self, permission: Permission) -> bool {
        match self {
            Self::Admin => true,
            Self::Viewer => matches!(
                permission,
                Permission::Read | Permission::ReadAccess | Permission::ReadHealth
            ),
            Self::Agent => false,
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
                matches!(
                    permission,
                    Permission::Read | Permission::ReadAccess | Permission::ReadHealth
                ),
                "{permission:?}"
            );
            assert!(!AdminRole::Agent.permits(permission), "{permission:?}");
            assert_eq!(Permission::named(permission.name()), Some(permission));
        }
        assert_eq!(Permission::named("everything"), None);
    }

    #[test]
    fn no_agent_set_grants_an_action_reserved_for_people() {
        for set in Permission::AGENT_SETS {
            assert!(!set.reserved_for_people(), "{set:?}");
        }
        for default in Permission::AGENT_DEFAULTS {
            assert!(Permission::AGENT_SETS.contains(&default), "{default:?}");
        }
        let reserved: Vec<_> = Permission::ALL
            .into_iter()
            .filter(|permission| permission.reserved_for_people())
            .collect();
        assert_eq!(
            reserved,
            [Permission::ManageRoleMappings, Permission::ManageAgents]
        );
        // Every other permission can be granted.
        for permission in Permission::ALL {
            assert_eq!(
                Permission::AGENT_SETS.contains(&permission),
                !permission.reserved_for_people(),
                "{permission:?}"
            );
        }
    }
}
