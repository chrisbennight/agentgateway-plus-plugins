//! Permissions, and what each role and agent holds.
//!
//! Every admin API operation declares one [`Permission`] (see [`super::OPERATIONS`]). A role is a
//! set of permissions, each held either over everything or over the teams of a team lead (see
//! [`Scope`]). A person may hold several roles and holds every permission any of them grants, at
//! the widest scope any grants it:
//!
//! | Role | Permissions |
//! |---|---|
//! | Admin | Every permission |
//! | Viewer | Read, read access, read health, read spending, read prices, read own usage |
//! | Finance viewer | Read spending and prices |
//! | Team lead | Read and read spending over its teams |
//! | Developer | Read own usage |
//!
//! [`Permission::Read`] reads everything, so whoever holds it also holds the narrower reads
//! (spending, prices, own usage) at the same scope. An agent holds the permission sets a
//! platform admin granted it, stored as data (see [`super::agents`]); each set is named after
//! the one permission it grants, over everything.
//!
//! A permission held over teams lets its holder call only the operations marked as team scoped
//! in the operation table, which apply the scope in their queries and refuse a request naming
//! anything outside it with 403. Every other operation refuses such a holder.
//!
//! A platform admin may grant an agent any permission except two, which are never available to
//! agents whatever the data grants (see [`Permission::reserved_for_people`]): changing role
//! mappings and changing agents' permissions. So an agent can never widen its own access, or
//! another agent's.

use std::collections::BTreeSet;

use crate::config::AdminRole;

/// Where a permission applies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// To everything.
    All,
    /// To the data of these teams and their members only.
    Teams(BTreeSet<String>),
}

impl Scope {
    /// The wider of two scopes: everything, or the teams of both.
    pub fn widest(self, other: Self) -> Self {
        match (self, other) {
            (Self::All, _) | (_, Self::All) => Self::All,
            (Self::Teams(mut some), Self::Teams(more)) => {
                some.extend(more);
                Self::Teams(some)
            }
        }
    }

    /// Whether `team` is within this scope.
    pub fn covers(&self, team: &str) -> bool {
        match self {
            Self::All => true,
            Self::Teams(teams) => teams.contains(team),
        }
    }
}

/// How far a role grants a permission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grant {
    /// Over everything.
    All,
    /// Over the teams of the person's team lead mappings.
    Teams,
}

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
    /// Approve or reject price proposals.
    ApprovePrices,
    /// Block and unblock users and teams.
    BlockCallers,
    /// Create, change and revoke API keys, replace their secrets, and create teams. A key with a
    /// dashboard role or admin permissions also needs the admin role.
    ManageKeys,
    /// Approve or reject MCP tool definitions.
    ReviewToolDefinitions,
    /// Change the review modes of MCP tool definitions. Apart from the decisions about single
    /// tools, because a mode can switch review off for every server.
    ManageToolReviewModes,
    /// Add and remove role mappings: which identity-provider claims grant which role.
    ManageRoleMappings,
    /// Change the permission sets granted to agents.
    ManageAgents,
    /// Save a provider route's price as a new version directly, without a proposal.
    SetPrices,
    /// Read spending: totals by user, team, organization, model, route and model group over
    /// time, the requests behind them, and their CSV export.
    ReadSpending,
    /// Read the price catalog: rate kinds, prices in effect, scheduled prices and each route's
    /// price history.
    ReadPrices,
    /// Read one's own usage: spending, requests and budgets of the signed-in person.
    ReadOwnUsage,
    /// Read the identity and roles of the signed-in caller.
    ReadIdentity,
}

impl Permission {
    /// Every permission.
    pub const ALL: [Self; 21] = [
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
        Self::ManageKeys,
        Self::ReviewToolDefinitions,
        Self::ManageToolReviewModes,
        Self::ManageRoleMappings,
        Self::ManageAgents,
        Self::SetPrices,
        Self::ReadSpending,
        Self::ReadPrices,
        Self::ReadOwnUsage,
        Self::ReadIdentity,
    ];

    /// The permission sets a platform admin may grant an agent, each named after the permission
    /// it grants: every permission but those [reserved for people](Self::reserved_for_people).
    pub const AGENT_SETS: [Self; 19] = [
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
        Self::ManageKeys,
        Self::ReviewToolDefinitions,
        Self::ManageToolReviewModes,
        Self::SetPrices,
        Self::ReadSpending,
        Self::ReadPrices,
        Self::ReadOwnUsage,
        Self::ReadIdentity,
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
            Self::ManageKeys => "manage_keys",
            Self::ReviewToolDefinitions => "review_tool_definitions",
            Self::ManageToolReviewModes => "manage_tool_review_modes",
            Self::ManageRoleMappings => "manage_role_mappings",
            Self::ManageAgents => "manage_agents",
            Self::SetPrices => "set_prices",
            Self::ReadSpending => "read_spending",
            Self::ReadPrices => "read_prices",
            Self::ReadOwnUsage => "read_own_usage",
            Self::ReadIdentity => "read_identity",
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

    /// Whether this permission only reads, changing nothing.
    pub fn reads_only(self) -> bool {
        matches!(
            self,
            Self::Read
                | Self::ReadAccess
                | Self::ReadHealth
                | Self::ReadSpending
                | Self::ReadPrices
                | Self::ReadOwnUsage
                | Self::ReadIdentity
        )
    }

    /// Whether [`Permission::Read`], which reads everything, includes this narrower read.
    pub fn included_in_read(self) -> bool {
        matches!(
            self,
            Self::ReadSpending | Self::ReadPrices | Self::ReadOwnUsage | Self::ReadIdentity
        )
    }
}

impl AdminRole {
    /// How far this role grants `permission` by itself, without [`Permission::Read`]'s narrower
    /// reads (see [`AdminRole::grants`]). The agent role grants nothing by itself: an agent's
    /// permissions are its granted sets (see [`super::auth::Admin::scope`]).
    fn grants_directly(self, permission: Permission) -> Option<Grant> {
        use Permission::{
            Read, ReadAccess, ReadHealth, ReadIdentity, ReadOwnUsage, ReadPrices, ReadSpending,
        };
        match (self, permission) {
            (Self::Admin, _)
            | (
                Self::Viewer,
                ReadIdentity | Read | ReadAccess | ReadHealth | ReadSpending | ReadPrices
                | ReadOwnUsage,
            )
            | (Self::FinanceViewer, ReadSpending | ReadPrices | ReadIdentity)
            | (Self::TeamLead, ReadIdentity)
            | (Self::Developer, ReadIdentity | ReadOwnUsage) => Some(Grant::All),
            (Self::TeamLead, Read | ReadSpending) => Some(Grant::Teams),
            _ => None,
        }
    }

    /// How far this role grants `permission`: directly, or as a narrower read included in
    /// [`Permission::Read`], at the wider of the two.
    pub fn grants(self, permission: Permission) -> Option<Grant> {
        let direct = self.grants_directly(permission);
        let through_read = permission
            .included_in_read()
            .then(|| self.grants_directly(Permission::Read))
            .flatten();
        match (direct, through_read) {
            (Some(Grant::All), _) | (_, Some(Grant::All)) => Some(Grant::All),
            (Some(Grant::Teams), _) | (_, Some(Grant::Teams)) => Some(Grant::Teams),
            (None, None) => None,
        }
    }

    /// Whether this role holds `permission` over everything.
    pub fn permits(self, permission: Permission) -> bool {
        self.grants(permission) == Some(Grant::All)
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
                permission.reads_only(),
                "{permission:?}"
            );
            assert!(!AdminRole::Agent.permits(permission), "{permission:?}");
            assert_eq!(Permission::named(permission.name()), Some(permission));
        }
        assert_eq!(Permission::named("everything"), None);
    }

    #[test]
    fn the_scoped_roles_only_read_within_their_scope() {
        use Permission::{Read, ReadIdentity, ReadOwnUsage, ReadPrices, ReadSpending};
        let granted = |role: AdminRole| -> Vec<(Permission, Grant)> {
            Permission::ALL
                .into_iter()
                .filter_map(|permission| role.grants(permission).map(|grant| (permission, grant)))
                .collect()
        };
        assert_eq!(
            granted(AdminRole::FinanceViewer),
            [
                (ReadSpending, Grant::All),
                (ReadPrices, Grant::All),
                (ReadIdentity, Grant::All)
            ]
        );
        // Reading prices is not team scoped, so a team lead's read over its teams reaches no
        // price operation (none is marked as team scoped).
        assert_eq!(
            granted(AdminRole::TeamLead),
            [
                (Read, Grant::Teams),
                (ReadSpending, Grant::Teams),
                (ReadPrices, Grant::Teams),
                (ReadOwnUsage, Grant::Teams),
                (ReadIdentity, Grant::All)
            ]
        );
        assert_eq!(
            granted(AdminRole::Developer),
            [(ReadOwnUsage, Grant::All), (ReadIdentity, Grant::All)]
        );
        for role in AdminRole::ALL {
            for permission in Permission::ALL {
                if role != AdminRole::Admin && role.grants(permission).is_some() {
                    assert!(permission.reads_only(), "{role:?} {permission:?}");
                }
            }
        }
    }

    #[test]
    fn scopes_widen_to_everything_or_to_both_sets_of_teams() {
        let teams =
            |names: &[&str]| Scope::Teams(names.iter().map(|name| (*name).to_owned()).collect());
        assert_eq!(teams(&["a"]).widest(teams(&["b"])), teams(&["a", "b"]));
        assert_eq!(teams(&["a"]).widest(Scope::All), Scope::All);
        assert!(teams(&["a"]).covers("a"));
        assert!(!teams(&["a"]).covers("b"));
        assert!(Scope::All.covers("b"));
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
