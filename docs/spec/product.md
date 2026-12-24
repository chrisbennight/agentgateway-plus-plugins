# Product specification, version 1

**Status: requirements approved by the owner on 2026-12-20.** The owner's answers to the review
questions are in [Decisions](#8-decisions). This document states what agentgateway-plus-plugins
must do for the people and agents who use it. The visual design follows the chosen brand
direction ([Design direction](#design-direction-intaglio)) and is reviewed separately before the
dashboard is built. "Today" and "current" mean that date, before this version was built.

Terms used throughout:

- **The gateway** is [agentgateway](https://github.com/agentgateway/agentgateway), run unmodified.
- **The companion** is this project's service that checks, charges and records every request.
  Two copies (instances) run at once so one can restart while the other serves.
- **The dashboard** is the companion's web interface for people.
- **The admin API** is the companion's HTTP interface for programs.
- **The MCP interface** is the companion's interface for AI agents. MCP (Model Context Protocol)
  is the standard way agents discover and call tools.
- **A deployment** is one installation of the product by one team, in one environment.
- **Identity provider** is the deployment's sign-in service (Keycloak, Entra ID, Okta, Authentik,
  and others) that speaks **OpenID Connect**, the standard sign-in protocol built on OAuth 2.0.
- **A provider route** is one way a model is served: an upstream provider (OpenAI, Anthropic,
  OpenRouter, a self-hosted server) and the model name at that provider. The same model can be
  served by several routes at different prices.

## Contents

1. [Who uses it](#1-who-uses-it)
2. [User tasks](#2-user-tasks)
3. [Functional requirements](#3-functional-requirements)
4. [The dashboard](#4-the-dashboard)
5. [Non-functional requirements](#5-non-functional-requirements)
6. [Out of scope for version 1](#6-out-of-scope-for-version-1)
7. [Acceptance and closing work](#7-acceptance-and-closing-work)
8. [Decisions](#8-decisions)

### What changes from earlier decisions

- **The companion owns prices and computes every charge.** Prices are data in the companion,
  viewable and changeable while the system runs, with history and the source of every value. The
  companion charges from the usage counts in each report, at its own prices. The gateway's cost
  figure and its price list are no longer used for charging. This reverses the decision in
  [#152](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/152) that the
  gateway's configuration file is the only price list, and the line in
  [#24](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/24) that kept prices out
  of the admin interface.
- **A missing price never refuses a request.** Today a model the gateway cannot price is refused
  after its first uncharged report. That rule is removed: missing prices are recorded as events,
  shown in the dashboard and available for alerts.
- **The dashboard replaces the current admin page.** Today's page
  (`crates/companion/src/admin/ui/`) asks admins to paste a raw access token. It can edit budgets,
  users and teams, and look up one caller. It has no overall spending view, no spending by user,
  team or model over time, no list of all budgets, no screen for unpriced usage or MCP tool
  reviews, no audit search with filters, no admin-change history and no view of prices.
- **Agents are first-class users** through the MCP interface, not only through the HTTP API.
- **The product is general-purpose.** Nothing in it may depend on one deployment's host names,
  networks, file paths or identity provider.

## 1. Who uses it

| Role | Who they are | What they want |
|---|---|---|
| **Platform admin** | Runs the deployment. | Keep models available, prices correct and spending inside budgets, and answer "who did what" quickly. |
| **Team lead** | Leads one or more teams that use models. | See what their team spends and on which models, and spot a member near a limit. Read-only in version 1. |
| **Finance viewer** | Tracks cost; changes nothing. | Monthly spending by team and model, trusted prices with their sources, and an export for their own tools. |
| **Developer (caller)** | Sends model and tool requests. | Know which models they may use, what each costs, how much budget is left, and why a request was refused. |
| **Automation agent** | A program or AI agent acting with its own identity. | Read prices, spending and audit records, propose changes, and carry out routine admin work within the permissions it was given, with every action recorded. |

Roles come from the identity provider (for example, group membership), mapped to product roles
in the companion's data. One person may hold several roles.

## 2. User tasks

Each task is testable on a running deployment and has an automated test (see
[Acceptance](#7-acceptance-and-closing-work)). "Clicks" count from the dashboard's first screen
after sign-in.

### Platform admin

- **PA-1** Sign in to the dashboard with one click when already signed in to the identity
  provider, and with the identity provider's normal page otherwise; no token is pasted. Without
  an identity provider, sign in by pasting an API key that has a dashboard role.
- **PA-2** See this month's spending by team and by model in under three clicks.
- **PA-3** See every budget in the deployment, sorted by how close it is to its limit, in one
  click; open any budget and change its limit.
- **PA-4** See every model, its provider routes, group, status (approved, pending approval,
  disabled) and each route's current price for every kind of usage, in one click.
- **PA-5** See usage that could not be priced (a model route without a price, or a usage kind
  without a rate), add the missing rates, and see later requests charged, without a deploy,
  restart or file edit.
- **PA-6** Review a proposed price change from a person, an agent or an untrusted source: see the
  old and new values, the source and its evidence, the effective date, and approve or reject it.
- **PA-7** Schedule a price change to start at a future date and time, and see it listed as
  scheduled until then.
- **PA-8** See price changes that trusted upstream sources applied automatically, and sources
  that failed to update.
- **PA-9** Review a new or changed MCP tool definition against the last approved one and approve
  or reject it, approve everything pending for a server at once, and choose how strictly review
  applies.
- **PA-10** Search the audit log by caller, team, model, outcome, refusal reason and time range,
  and open one request's full decision trail.
- **PA-11** See who changed what (budgets, prices, models, blocks, reviews, roles, permissions)
  and when, with the values before and after, filtered by person or agent.
- **PA-12** Block a user or team and see their next request refused.
- **PA-13** Approve a newly seen model so it can be served.
- **PA-14** See the system's health: both companion instances, usage-report delay, and whether
  usage reports were lost or counted twice.

### Team lead

- **TL-1** See their team's spending this month by member and by model in under three clicks.
- **TL-2** See their team's budgets and which members are near a limit.
- **TL-3** See why a team member's request was refused.
- **TL-4** Cannot see other teams' details (they see a refusal, not empty data), and has no
  control that changes anything.

### Finance viewer

- **FV-1** See spending by team, organization and model for any month kept, and export it as a
  file (CSV, comma-separated values) that matches the screen totals exactly.
- **FV-2** See the price of every provider route, its source, who or what set it and since when.
- **FV-3** See what a route's price was on a past date.
- **FV-4** Has no control that changes anything.

### Developer (caller)

- **DV-1** See the models they may use, with each model's current price, in the dashboard and
  through the API.
- **DV-2** See their own spending, how much of each budget that applies to them is left, and when
  it resets.
- **DV-3** When refused, receive a message that names the reason (policy, budget used up with its
  reset time, model not approved, tool not reviewed, blocked) and see the same refusal in their
  own history.

### Automation agent

- **AG-1** Connect to the MCP interface with its own client credentials (an OAuth grant for
  programs), list the tools it is allowed, and read prices, spending and audit records.
- **AG-2** Submit a price-change proposal with a source and evidence; it appears for review and is
  not in effect until approved.
- **AG-3** Apply a change it is permitted to make (for example, a budget limit), and have it
  recorded under the agent's own identity.
- **AG-4** Be refused, with a clear reason, any action outside its granted permissions, and never
  see tools for actions it may not take.

## 3. Functional requirements

Requirement identifiers (such as PRC-3) are for review comments and tests. "Within about a
second" means every companion instance applies the change within two seconds, without a restart.

### 3.1 Sign-in and roles

- **SGN-1** The dashboard signs people in with the deployment's identity provider using OpenID
  Connect's authorization code flow with PKCE (a protection against stolen sign-in codes). The
  companion completes the sign-in on the server and gives the browser only a session cookie that
  scripts cannot read. Access and refresh tokens never reach the browser. API keys are the only
  other sign-in (SGN-8).
- **SGN-2** A person already signed in to the identity provider reaches the dashboard without
  typing anything (single sign-on). Signing out ends the dashboard session everywhere and offers
  the identity provider's sign-out.
- **SGN-3** Sessions are stored in PostgreSQL, shared by both companion instances, so a session
  works on either instance and survives the restart of one. A session expires after a
  configurable idle time and a maximum lifetime.
- **SGN-4** Roles: platform admin, team lead (scoped to named teams, read-only), finance viewer,
  developer, and agent permission sets (see [3.10](#310-mcp-interface-for-agents)). Role mappings
  from identity-provider claims are kept in the companion's data, seeded from the settings file
  at first start, and viewed and changed in the dashboard; changes apply within about a second
  and are recorded.
- **SGN-5** Programs and agents use bearer tokens from the identity provider, with an audience
  reserved for the admin API and MCP interface, or an API key with admin access (KEY-6). A
  request with both is refused.
- **SGN-6** Every page, API call and MCP tool call checks permissions on the server. Hiding a
  control is never the only protection.
- **SGN-7** The current token-pasting page is removed when the dashboard ships.
- **SGN-8** A deployment can be administered without an identity provider. A key with a dashboard
  role, pasted into the sign-in page, starts the same kind of session as SGN-1, and the browser
  keeps only the session cookie. A key without one gets the same answer as an unknown key, and a
  sign-in from another site is refused. The sessions of a key end within about a second when the
  key is revoked, blocked or expires, the secret used stops working, or its dashboard role is
  changed or removed, and a session never lasts past an expiry its key has had since it began. The
  sign-in page asks for a key only over https or from the computer itself. A command makes a new
  admin key each time it runs, prints its secret once and records it; there is no default key and
  no unprotected setup page.

### 3.2 Models and model groups

- **MDL-1** The companion keeps a **model registry**: each model's name as callers use it, its
  provider routes, its model group, its status (approved, pending approval, disabled) and the
  usage kinds it is expected to report.
- **MDL-2** Model groups (which server group serves which models) are data edited in the
  dashboard, the API and the MCP interface, applied within about a second. A settings file may
  seed them at first start only, as it may budgets. A deployment does not need to: it then starts
  with no groups and no models, and an admin creates them.
- **MDL-3** A model must be approved before it is served. A request for a model that is not in the
  registry, is pending approval, or is disabled is refused at the gateway check with a reason the
  caller can read. A missing price is never a reason to refuse (see PRC-9).
- **MDL-4** A new deployment imports the models in its settings file's groups, if any, once, as
  proposals an admin approves. An upgrade from 1.x keeps the database, with its models and their
  approvals (NFR-6).
- **MDL-5** The gateway's own routes stay in its configuration file. The dashboard shows models
  the gateway was asked for that the registry lacks, so the two cannot silently drift apart.

### 3.3 Prices

#### What a price is

- **PRC-1** **The catalog is data in the companion's database.** It is the only price source.
  It is read and changed through the dashboard, the admin API and the MCP interface, never by
  editing files or deploying.
- **PRC-2** **Prices are per provider route.** The same model from two providers has two prices.
  A request is charged at the price of the route that actually answered it, as named in its usage
  report.
- **PRC-3** **Rate kinds.** A price is a set of rates, each for one kind of usage, in US dollars:
  input tokens, output tokens, cached input read, cache write, reasoning tokens, image input and
  output tokens, audio input and output tokens, per image, per request, per character, per second
  of audio, per web search. The list of kinds can grow without a schema change. A rate of zero
  means free and is valid.
- **PRC-4** **Tiers.** A rate may depend on a condition the usage report carries, such as the
  service tier (for example "priority") or the prompt being longer than a threshold.
- **PRC-5** **Effective dates.** Every price version has an effective-from time. A version can be
  scheduled to start in the future; until then it is listed as scheduled. A request is charged at
  the version in effect when its gateway check allowed it, even if the usage report arrives after
  a change. Charges are never recalculated: prices are what they were at the time.
- **PRC-6** **History and provenance.** Versions are never overwritten or deleted. Each records
  who or what set it (person, agent or source), who approved it if it needed approval, the source
  (a provider price list, a pricing page, or a person), the source's address and the time it was
  read, a fingerprint of the evidence, and the effective time. Anyone with read access can see a
  route's full price history.

#### Where prices come from

- **PRC-7** **Trusted upstream price lists apply automatically, for their own routes only.** A
  price list published by an upstream provider (for example, OpenRouter's model listing, which
  gives per-token prices for prompt, completion, cache read and write, reasoning, images and
  requests) is trusted for that provider's routes and nothing else. A scheduled job reads each
  configured list and applies changes as new price versions without waiting for approval,
  recorded with the source as provenance. OpenRouter's prices never set the price of the same
  model served directly by its maker or another vendor.
- **PRC-8** **Other sources go through review.** Prices taken from official pricing pages (read
  by a person or an agent), prices for self-hosted models, and manual corrections to a trusted
  route are submitted as proposals. A proposal shows the change rate by rate against the current
  price and waits for approval by a platform admin or an agent with the "approve prices"
  permission, who may be the one who proposed it. Approval applies now or at a scheduled time;
  bulk approval is supported.
- **PRC-9** **A missing price never refuses a request.** When a request's usage includes a route
  with no price, or a usage kind with no rate, the companion charges what it can price, records
  an **unpriced-usage event** (route, usage kind, quantity, request), logs it, counts it in a
  metric that alerting can use, and shows it in the dashboard. Unpriced usage is not charged
  later when a price is added.
- **PRC-10** **Completeness warnings.** The dashboard warns, before any traffic, about approved
  models whose routes lack a price or a rate for a usage kind they are expected to report. This is
  a warning, never a block.
- **PRC-11** **Source health.** A trusted list that cannot be read, or that drops a route the
  deployment serves, is flagged with when it last succeeded. The route keeps its last price.
- **PRC-12** **No deploy to change a price.** A price version applies at its effective time on
  every instance within about a second, with no restart, deploy or file edit anywhere.
- **PRC-13** **Seeding.** A new deployment can import the gateway's built-in price list as
  proposals for approval, as a starting point. After that the gateway's prices play no part.

#### How charging works

The companion computes every charge itself: usage counts from the request's report multiplied by
the price version in effect when the request was allowed. The gateway's reported cost is not read
and not compared, because the gateway cannot price some traffic (live voice, for example) and a
comparison would only produce differences to explain.

- **CHG-1** Each charge records the route, the price version and the counts it used, so any total
  can be explained rate by rate.
- **CHG-2** **Usage counts must be complete.** A build task, before charging is changed: verify
  with a test against the pinned gateway which usage kinds it exports in its reports (cache read
  and write, reasoning, image and audio tokens, and others), since today only input and output
  tokens are read. Where the gateway does not provide a count the companion needs, the companion
  must obtain it another way (for example, counting requests at its own checks for per-request
  prices, or reading usage from the response where it relays the call), or record the usage as
  unpriced under PRC-9.
- **CHG-3** **Lost or duplicated reports are still detected.** Reconciliation compares the
  gateway's request and token counters with the counts the companion recorded, not dollars. A
  shortfall means lost reports; an excess means a report counted twice. The dollar comparison
  against the gateway's cost counter is removed.
- **CHG-4** Calls the gateway passes through without reading usage (KServe inference) are
  charged where the companion has a count (for example, per request) and otherwise recorded as
  unpriced usage.
- **CHG-6** **Live voice works and every response is charged.** The gateway reports only a
  session's last response, so the companion must see every response's usage itself; built as its
  own milestone in
  [#156](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/156).
- **CHG-5** The existing refusal of models without a price (`model_not_priced`, the
  `unpriced_models` table and its lift endpoint) is removed.

### 3.4 Budgets

Existing behaviour is kept: budgets for users, teams and organizations, several periods at once,
defaults for new owners, approximate enforcement (a caller can go over by the cost of requests
still in flight), version checks on edits, export and import.

- **BUD-1** List every budget in one view with owner, period, limit, spent, remaining, percentage
  used and reset time; sort and filter by owner kind, percentage used and period.
- **BUD-2** Warn at configurable thresholds (for example 80% and 100%) in the dashboard and as
  metrics an alerting system can read.
- **BUD-3** Team leads see their teams' budgets, and which members are near a limit, read-only.
  A member's own budget also covers spending outside the lead's team, so its amounts are not shown.

### 3.5 Spending and reporting

- **SPD-1** Spending by individual (a person or an API key), team, organization, model, route and model group, over any time
  range kept, grouped by hour (within the detail window), day, week or month, in the dashboard,
  the admin API and the MCP interface.
- **SPD-2** Totals match the ledger exactly, and each figure within the detail window can be
  opened to the requests behind it.
- **SPD-3** Export of any report view as CSV with the same totals as the screen.
- **SPD-4** Report views read from roll-ups (precomputed totals), so they stay fast with years of
  data and do not slow down request checks.
- **SPD-5** **Retention by roll-up level.** Spending and usage data is kept at decreasing detail:

  | Level | What it holds | Kept for (default) |
  |---|---|---|
  | Request detail | Every charge with its counts, route and price version | 7 days |
  | Daily roll-up | Totals per day by user, team, organization, model and route | 14 months |
  | Weekly roll-up | Totals per week (Monday start, as budgets use) by the same keys | 27 months |
  | Monthly roll-up | Totals per calendar month by the same keys | 38 months |

  Each duration is a setting. The defaults follow established practice:
  [AWS Cost Explorer](https://docs.aws.amazon.com/cost-management/latest/userguide/ce-configuring-data.html)
  keeps the finest detail for 14 days, daily data for 14 months so a month can be compared with
  the same month a year earlier, and monthly data for up to 38 months
  ([announcement](https://aws.amazon.com/about-aws/whats-new/2023/11/aws-cost-explorer-provides-historical-granular-data/));
  the weekly level sits between, covering two years of week-on-week comparison.
- **SPD-6** **Roll-up rules**, taken from how metrics systems downsample safely:
  - Each roll-up is computed from the charges before they expire, and the
    detail window must stay longer than the longest usage-report delay. Thanos refuses retention
    settings shorter than its next downsampling step for the same reason
    ([Thanos compactor](https://github.com/thanos-io/thanos/blob/main/docs/components/compact.md)).
    The companion refuses a detail window under 2 days.
  - Deleting expired detail never changes a roll-up already computed; TimescaleDB documents how
    refreshing an aggregate over deleted raw data erases it
    ([retention with continuous aggregates](https://github.com/timescale/docs/blob/latest/use-timescale/data-retention/data-retention-with-continuous-aggregates.md)).
  - Months are never built from weeks, because weeks do not divide months
    ([hierarchical continuous aggregates](https://www.tigerdata.com/docs/learn/continuous-aggregates/hierarchical-continuous-aggregates)).
  - Roll-ups store sums and counts (dollars, tokens per kind, requests, unpriced quantities), so
    any coarser total is exact.
- **SPD-7** The audit log keeps its own guarantee (below), independent of spending roll-ups.

### 3.6 Audit and refusals

The audit log keeps its current guarantees: every decision recorded before the caller is
answered, and records that cannot be edited or deleted for six months. A request without a verified
token whose credential signs nobody in writes no record, so that strangers cannot fill the log: an
unknown key, two keys, or a key that could not be looked up. It is the same for model and MCP
requests. Two other kinds of MCP request write none either: one without a credential, and one that
only connects and is accepted. The companion's metrics count the refused ones. A token that is
expired or not genuine is refused by the gateway itself, without a record or a count in the
companion.

- **AUD-1** Search decisions by caller, team, model, MCP server or tool, outcome, refusal reason
  and time range, with paging. When an MCP request refused for its credential is
  recorded, the record has no server and tool, so a search by server or tool does not find it.
- **AUD-2** Open one request and see every decision for it in order, with policy version and
  budgets read, and, within the detail window, its charge and price version.
- **AUD-3** A refusals view groups refusals by reason (policy, budget, model not approved,
  unreviewed tool, blocked) and shows counts over time.
- **AUD-4** An unpriced-usage view lists unpriced-usage events by route and usage kind, with
  counts over time and a link to add the missing price.
- **AUD-5** A tool list is one record, with the numbers of tools shown and hidden for each server.
  A page and the API explain why a caller does or does not see a certain tool.

### 3.7 MCP tool reviews

New and changed tool definitions are recorded for review. A review mode, for the whole deployment
and for each server, says what happens meanwhile. The default keeps them usable, so that adding a
server or a routine server release stops nobody's work; in exchange, a changed description can
reach agents before a person sees it. Policy still decides who may use a tool: review never
grants access.

- **MCP-1** A queue of pending reviews with server, tool name and when it was first seen.
- **MCP-2** A side-by-side comparison of the new definition and the last approved one, shown as
  untrusted text (never run or rendered as markup).
- **MCP-3** Approve or reject from the comparison; a decision on a review that changed meanwhile
  is refused with the current state shown. A decision can be reversed.
- **MCP-4** Three review modes. `off`: definitions are not recorded. `record` (the default):
  definitions are recorded and stay usable. `require`: a new tool, or a change to a tool's schemas
  or stated behaviour, needs approval first; a change to descriptive text alone does not stop
  calls, and callers see the last approved text until it is reviewed; whitespace in text, key
  order and icons need no review.
- **MCP-5** A rejected tool stays unusable in every mode except `off`, also when its server changes
  the definition, until an admin approves it. Rejected tools are listed.
- **MCP-6** One action approves everything pending for a server, refused if the pending set changed
  since it was shown.
- **MCP-7** Changing a mode takes effect without a restart, loses no earlier decision, and is
  recorded with who made it.

### 3.8 Administration history

- **HIS-1** Every change made by a person, an agent or a trusted source (budgets, prices and
  proposals, models and groups, role mappings, permissions, blocks, tool reviews, imports) is
  recorded in the same database transaction as the change, with who, when, through which
  interface (dashboard, API, MCP, source job), and the values before and after.
- **HIS-2** The history is searchable by actor, kind of change, target and time range, and each
  entry links to the thing it changed.

### 3.9 Admin API

- **API-1** Every dashboard action is available in the admin API, described in OpenAPI (a
  machine-readable interface description). The dashboard uses no private endpoints.
- **API-2** Every change request is safe to repeat: the API accepts a client-supplied key so a
  retried request does not apply twice, and edits state the version they read so a stale edit is
  refused.
- **API-3** The API reports clear, stable refusal reasons a program can act on.

### 3.10 MCP interface for agents

The companion serves an MCP interface so AI agents can do what the dashboard and admin API can
do, with the same permissions, refusals and history.

- **AGT-1** The MCP interface covers prices and proposals, models and groups, budgets, spending
  queries, audit search, unpriced usage, tool reviews and change history. Each tool maps to an
  admin API operation, so both interfaces always behave the same.
- **AGT-2** Agents sign in with OAuth client credentials from the identity provider, following
  the MCP authorization rules, or with an API key holding limited admin permissions (KEY-6).
  Each agent identity has permission sets granted by a platform admin.
- **AGT-3** An agent sees only the tools its permissions allow (AG-4), and every call is checked
  on the server and recorded in the history under the agent's identity.
- **AGT-4** **Default permission sets.** The product is opinionated about what agents may do:

  | Permission set | Tools | Granted by default to a new agent |
  |---|---|---|
  | Read | Prices, models, groups, budgets, spending, audit search, unpriced usage, change history | Yes |
  | Propose prices | Submit price proposals with evidence | Yes |
  | Manage budgets | Create and change budgets and defaults | No |
  | Manage models | Propose models, change groups | No |
  | Approve prices | Approve or reject price proposals, its own included | No |
  | Block callers | Block and unblock users and teams | No |
  | Manage keys | Create and change API keys without admin access, replace their secrets and revoke them; create teams ([3.11](#311-identities-and-api-keys)). Setting a new key's own budgets also needs Manage budgets | No |
  | Any other permission (approve models, set prices directly, approve MCP tool definitions, change review modes, ...) | As for people | No |
  | Never available to agents | Change role mappings or agent permissions | — |

  A platform admin may grant an agent any permission but those two, so work an agent is trusted
  with needs no human approval; changing access stays with people, so an agent can never widen
  its own access. An agent with "set prices" edits prices directly; one without it proposes them.
- **AGT-5** Changes are safe to repeat and state the version they read, as in API-2.

### 3.11 Identities and API keys

An identity is a person or an API key. The companion stores both as users, so budgets, blocks,
spending, the audit log and the change history name them the same way.

- **KEY-1** An identity's id is permanent, is never used again and does not contain its team:
  `issuer#subject` for a person and `key:<name>` for a key. An identity is in at most one team
  and may be in none. "Personal" is only what an identity without a team is called, on screen and
  in the CSV exports of spending. It is never stored and no team of that name is made for it, and
  the dashboard refuses it, in any case, where someone types a team's name. A team that is really
  called "Personal", as an identity provider may name one, is written with " (team)" after its
  name there, so the two stay apart.
- **KEY-2** An admin creates a key with a name and, optionally, a team, an organization, roles
  for access policies and an expiry, and says what it may reach: models (yes unless turned off)
  and tools (no unless turned on). A team can be created before anyone uses it.
- **KEY-3** A key's secret starts with `agwp_` and holds 256 random bits from the operating
  system. It is shown once, when the key is created or its secret replaced. Only its SHA-256
  digest and its last four characters are stored.
- **KEY-4** A key's secret can be replaced while the key keeps its id, budgets and history; the
  old secret stops at once or at a chosen time. A key can move to another team or to none, be
  blocked, and be revoked for good.
- **KEY-5** A key's budgets can be set in the request that creates it, by someone who may also
  manage budgets. Without any, it gets the default budgets of a new user.
- **KEY-6** A key can hold a dashboard role or limited admin permissions. Only a full admin can
  create or change such a key. It signs in with its dashboard role, or works on the admin API and
  MCP interface with its permissions, which mean what an agent's do; a key with neither is refused
  there. The roles a key carries for access policies grant no admin access. A key with the
  `team_lead` role reads its own team only, and no team if it has none. A full admin needs nobody
  else: it can approve its own proposals and create further admin keys.
- **KEY-7** Every change to a key or team is recorded with who made it. No secret appears in the
  history, in logs, in errors or in what is kept to answer a repeated request.
- **KEY-8** The dashboard manages keys and teams. An admin creates them, and on a key's page
  moves it, limits it, changes its access, replaces its secret, blocks and revokes it. A new
  secret is shown once, in a dialog that nothing else opens over, replaces or closes: it stays
  until the person closes it or leaves the dashboard. A key's page and the lists of keys, team
  members, budgets and spending by individual say whether a key is active, blocked, expired or
  revoked, to those who may read it. A person's team and role come from
  the identity provider and cannot be changed in the dashboard.

A key that may use models works for model requests, and one that may use tools for MCP requests.

## 4. The dashboard

Screens and the tasks each serves.

| Screen | Purpose | Tasks |
|---|---|---|
| **Sign-in** | With an identity provider, straight to it. Without one, and after signing out, a page with a field for an API key, and the provider's button if there is one. | PA-1 |
| **Overview** | For an admin, until a new deployment is set up, what is left to do: approve a model, give approved models prices, and create a key that may use models or tools, with a note that unpriced use never counts against a budget. The list is read from the records and goes away when all three are done. This period's spending, top teams and models, and items needing attention: unpriced usage, completeness warnings, pending price proposals, failing sources, models pending approval, pending tool reviews, budgets over a threshold, lost-report alerts. | PA-2, PA-5, TL-1 |
| **Spending** | Spending by user, team, organization, model, route and group over time, with drill-down and CSV export. | PA-2, TL-1, FV-1 |
| **Budgets** | Every budget with use and reset time; create, change and remove; defaults for new owners; export and import. | PA-3, TL-2 |
| **People and teams** | People, API keys, teams and organizations; each with budgets, spending, recent requests and block control. A person's or key's page shows its team's budgets beside its own. New teams and keys, and every change to a key, start here. | PA-12, TL-2, TL-3, KEY-8 |
| **Models** | Registry, routes and groups, approval status, completeness warnings, models requested but not registered. | PA-4, PA-13 |
| **Prices** | Prices per route in effect now, scheduled changes, and per route its rates, tiers, history and source; a date picker shows prices on a past date. | PA-4, PA-7, FV-2, FV-3, DV-1 |
| **Price proposals** | Pending proposals with rate-by-rate differences, source and evidence; approve, schedule or reject, also one's own proposals; bulk approval. | PA-6, AG-2 |
| **Price sources** | Each trusted list, the routes it covers, when it last ran, what it changed, and failures. | PA-8 |
| **Unpriced usage** | Unpriced-usage events by route and usage kind, with a link to add the price. | PA-5 |
| **Audit log** | Search decisions with filters; one request's full trail; refusals grouped by reason. | PA-10, TL-3, DV-3 |
| **Tool access** | Why a caller sees or does not see one MCP tool. | AUD-5 |
| **Tool reviews** | Review modes; pending and rejected MCP tools; the comparison view; bulk approval. | PA-9 |
| **Change history** | Every change by people, agents and sources, with before and after values. | PA-11, AG-3 |
| **Access** | Role mappings from identity-provider claims, and agent permission sets. | SGN-4, AGT-4 |
| **My usage** | For the signed-in person: allowed models with prices, own spending, budgets left, own recent requests and refusals. | DV-1, DV-2, DV-3 |
| **System health** | Companion instances, usage-report delay, reconciliation of report counts, source job status. | PA-14 |

Each screen shows only what the signed-in role may see, and every list has empty, loading and
error states that say what to do next.

### Design direction: Intaglio

The owner chose the **Intaglio** direction: the visual language of banknote engraving, with
deep indigo ink on cool paper, large money figures in a serif typeface with aligned figures,
budget meters filled with fine engraved hatching, and a guilloche band (the fine looping
linework printed on banknotes) marking the page as official. Its colours, type, spacing, icons
and chart rules are in the brand directions document, section C (kept outside this repository
with the design artwork). The design review must fix two known weaknesses before building:

- **Scheduled changes and refusals must be clearly different.** The direction's copper (for
  scheduled changes) and crimson (for refusals and critical states) are close in hue. Separate
  them clearly in colour, and give each its own icon so colour is never the only signal.
- **Decoration must not compete with numbers.** The engraving, hatching and guilloche stay out
  of the way of figures, tables and charts: no linework behind numbers, and plain fills
  available wherever hatching would make a value harder to read.

## 5. Non-functional requirements

### Portability

- **NFR-1** No environment-specific values in the product: no host names, networks, paths,
  identity-provider names or demo users outside the clearly marked example deployment.
- **NFR-2** All settings come from environment variables and an optional settings file,
  documented in one place; the dashboard's public address and the identity provider's address are
  settings. Where both give a setting, the variable wins and startup says so. A deployment without
  an identity provider needs no file: the database, the public addresses and sign-in with a key are
  enough, and everything else has a safe default, with access rules decided by the policy service
  unless the deployment says otherwise. Lists whose entries have several parts, such as identity
  providers, are given in the file. A missing or wrong setting stops startup with a message that
  names the setting and its variable, never its value; a value of the wrong type in the file is
  named by its line and column.
- **NFR-3** Any OpenID Connect provider that issues standard tokens works. Tests run only in the
  project's own continuous integration, with Keycloak inside the test stack; no test uses an outside
  service or account.
- **NFR-4** Docker Compose is the supported way to run it in version 1. Nothing in the product may
  rule out other ways later (for example, Kubernetes): no reliance on shared files between
  services for live data, and all live data in PostgreSQL.
- **NFR-5** Release images are published for x86-64 and ARM64.

### Uptime

- **NFR-6** Two companion instances serve checks, the admin API, the MCP interface and the
  dashboard. Restarting or upgrading one at a time refuses no requests (as today). The only
  exception is the upgrade from 1.x to the next major version: requests to model and MCP servers,
  also those of people who sign in, may be refused until both the companion and the gateway file
  are changed. The small deployment without an identity provider ([deploy/small](../../deploy/small/README.md))
  starts with one instance and refuses requests while it is down, unless a second one is added; two
  instances remain the recommendation for production.
- **NFR-7** Data changes (prices, models, groups, budgets, roles, permissions) need no restart and
  apply on every instance within about a second.
- **NFR-8** A failing price source, roll-up job or charging problem never affects request checks.

### Security

- **NFR-9** No secrets or tokens in the browser, page, URL, logs or exports. The dashboard uses an
  HTTP-only, secure, same-site session cookie, protection against cross-site request forgery, and
  a strict content security policy (no outside scripts or styles). A key pasted to sign in is
  sent once, in the sign-in form, and kept nowhere.
- **NFR-10** Least privilege: viewer, finance and team lead roles have no change permission;
  agents get only the permission sets granted (AGT-4).
- **NFR-11** Content from outside sources (price lists, pricing pages, tool definitions, model
  names) is shown as text, never run, and never treated as instructions by the product.
- **NFR-12** Price source credentials, if any, are stored as secrets of the deployment, never in
  the catalog or its evidence.

### Accessibility

- **NFR-13** The dashboard meets WCAG 2.2 level AA (the common web accessibility standard): full
  keyboard use, screen-reader labels, sufficient contrast, and no information carried by color
  alone. It works at 200% zoom and on a tablet-width screen.

### Performance

- **NFR-14** Request checks keep the current target: both checks together add at most 10 ms at the
  median and 50 ms for the slowest 1% at 64 concurrent requests. Price lookups are in memory.
- **NFR-15** Dashboard screens show data within 2 seconds for a deployment with 10 million
  requests a week and 10,000 users.
- **NFR-16** A charge appears in spending views within 10 seconds of the request finishing, under
  normal load.

## 6. Out of scope for version 1

- Running on Kubernetes or Helm (kept possible by NFR-4).
- Currencies other than US dollars, invoices, and charging back to cost centers beyond CSV export.
- Forecasting or anomaly detection on spending.
- Recalculating past charges, or showing what past usage would have cost at other prices.
- Editing Cedar access policies or the gateway's routes from the dashboard (viewing which policy
  version decided a request is in scope).
- Changes by team leads (read-only in version 1).
- Directory sync of users and teams (SCIM); users and teams still come from sign-in claims.
- Recording prompt or response content.
- Using another gateway project's price file as a source.

## 7. Acceptance and closing work

Acceptance is the automated tests the team builds. The owner does not run checks or report back.

- **Every user task in [section 2](#2-user-tasks) and every requirement has an automated test**
  that runs in continuous integration against the real services (the pinned gateway, both
  companion instances, PostgreSQL).
- **Browser tests drive the dashboard** in a real browser: one-click sign-in through Keycloak in the
  test stack, every task per role, the role refusals, and keyboard-only use. The
  tests capture screenshots of each finished task and keep them with the test results.
- **Agent tests drive the MCP interface** with agent credentials: AG-1 to AG-4 and the default
  permission sets.
- **Charging tests** cover every rate kind, tiers, scheduled changes taking effect, the price
  used when a change lands mid-request, unpriced-usage events without refusals, and
  reconciliation finding a lost and a duplicated report.
- **Portability tests** start the same release with a different identity provider and settings
  only.
- **Accessibility** is checked by an automated WCAG 2.2 AA check on every screen, with no failures.

Work is closed when the builder has verified it with these tests and believes it is done. The
builder then presents the result to the owner. Anything the owner finds wrong becomes a follow-up
issue; it does not reopen the closed work.

## 8. Decisions

The owner's answers to the review questions, 2026-12-20.

1. **Charging.** Everything moves to the companion: it owns prices and computes every charge from
   usage counts. There is no cross-check against the gateway's cost, because the gateway cannot
   handle some traffic (such as live voice) and a cross-check would only produce exceptions
   explaining why the two differ. Verifying which usage kinds the gateway exports is a build task
   (CHG-2), not an open question.
2. **Who approves prices.** Platform admins and agents with the "approve prices" permission,
   including on proposals they made. Changed on 2026-12-23
   ([#248](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/248)): the answer
   of 2026-12-20 also said that nobody approves their own proposal. The owner has since decided
   that no rule needs a second person.
3. **Trusted sources.** A price list tied to an upstream is trusted for that upstream's routes only
   and applies automatically. OpenRouter's listing is trusted for OpenRouter routes only; the same
   model from other vendors has its own price.
4. **Which price applies.** The version in effect when the gateway check allowed the request.
5. **Corrections.** No recalculation and no "what it would have cost" view. Prices are what they
   were at the time.
6. **Missing prices.** A request is never refused because a price or rate is missing. It is a
   logged event, visible in the dashboard and available for alerts.
7. **Team leads.** Read-only in version 1.
8. **Developer view.** "My usage" is in version 1.
9. **Role mappings.** In the companion's data, editable in the dashboard, seeded from settings at
   first start.
10. **Sessions.** In PostgreSQL, shared by both instances.
11. **MCP interface.** First-class in version 1, for everything the gateway's administration
    covers, not only prices, with opinionated default permissions for agents (AGT-4).
12. **Retention.** Request detail for a week, then daily, weekly and monthly roll-ups with
    retention per level, based on established practice (SPD-5, SPD-6).
13. **Price granularity.** Per provider route, charged by the route that answered.
14. **Unregistered models.** Refused; a model must be approved before it is served. A new
    deployment imports its settings file's models as proposals; an upgrade from 1.x keeps the
    database (NFR-6).
15. **Image platforms.** x86-64 and ARM64.
16. **Acceptance.** Automated tests in the project's own continuous integration only, including
    real browser sign-in against Keycloak in the test stack and dashboard tests that capture
    screenshots. No outside services or accounts in tests. No human acceptance step.
17. **Closing work.** Work closes when the builder has verified it and believes it is done; the
    result is presented to the owner, and problems become follow-up issues.

Design direction: **Intaglio**, with the two fixes in
[Design direction](#design-direction-intaglio).
