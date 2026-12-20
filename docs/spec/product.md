# Product specification, version 1 (draft for review)

**Status: draft. Not approved.** This document states what agentgateway-plus-plugins must do for
the people who use it. It does not describe how screens look; the visual design is a separate
review. Nothing user-facing described here is built until the owner approves these requirements,
approves a design, and a person has completed the tasks in [Acceptance](#7-acceptance).

Terms used throughout:

- **The gateway** is [agentgateway](https://github.com/agentgateway/agentgateway), run unmodified.
- **The companion** is this project's service that checks, charges and records every request.
  Two copies (instances) run at once so one can restart while the other serves.
- **The dashboard** is the companion's web interface for people.
- **The admin API** is the companion's HTTP interface for programs and agents. The dashboard
  uses only this API.
- **A deployment** is one installation of the product by one team, in one environment.
- **Identity provider** is the deployment's sign-in service (Keycloak, Entra ID, Okta, Authentik,
  and others) that speaks **OpenID Connect**, the standard sign-in protocol built on OAuth 2.0.

## Contents

1. [Who uses it](#1-who-uses-it)
2. [User tasks](#2-user-tasks)
3. [Functional requirements](#3-functional-requirements)
4. [The dashboard](#4-the-dashboard)
5. [Non-functional requirements](#5-non-functional-requirements)
6. [Out of scope for version 1](#6-out-of-scope-for-version-1)
7. [Acceptance](#7-acceptance)
8. [Open questions for the owner](#8-open-questions-for-the-owner)

### What changes from earlier decisions

- **Prices become data the companion manages**, viewable and changeable while the system runs,
  with history and the source of every value. This reverses the decision in
  [#152](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/152) that the gateway's
  configuration file is the only price list, and the line in
  [#24](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/24) that kept prices
  out of the admin interface. How charging stays correct is in [Prices](#33-prices).
- **The dashboard replaces the current admin page.** Today's page
  (`crates/companion/src/admin/ui/`) asks admins to paste a raw access token. It can edit budgets,
  users and teams, and look up one caller. It has no overall spending view, no spending by user,
  team or model over time, no list of all budgets, no screen for refused unpriced models or MCP
  tool reviews, no audit search with filters, no admin-change history and no view of prices.
- **The product is general-purpose.** Nothing in it may depend on one deployment's host names,
  networks, file paths or identity provider.

## 1. Who uses it

| Role | Who they are | What they want |
|---|---|---|
| **Platform admin** | Runs the deployment. | Keep models available, prices correct and spending inside budgets, and answer "who did what" quickly. |
| **Team lead** | Leads one or more teams that use models. | See what their team spends and on which models, and spot a member near a limit. |
| **Finance viewer** | Tracks cost; changes nothing. | Monthly spending by team and model, trusted prices with their sources, and an export for their own tools. |
| **Developer (caller)** | Sends model and tool requests. | Know which models they may use, what each costs, how much budget is left, and why a request was refused. |
| **Automation agent** | A program or AI agent acting with its own identity. | Read prices and spending, propose price updates from sources, and carry out routine admin work within the permissions it was given, with every action recorded. |

Roles come from the identity provider (for example, group membership), mapped to product roles
in the companion's data. One person may hold several roles.

## 2. User tasks

Each task is testable: a person (or, for agents, a script) completes it on a running deployment.
"Clicks" count from the dashboard's first screen after sign-in.

### Platform admin

- **PA-1** Sign in to the dashboard with one click when already signed in to the identity
  provider, and with the identity provider's normal page otherwise. No token is pasted.
- **PA-2** See this month's spending by team and by model in under three clicks.
- **PA-3** See every budget in the deployment, sorted by how close it is to its limit, in one
  click; open any budget and change its limit.
- **PA-4** See every model the gateway serves, with its group, status (served, refused, disabled)
  and its current price for every kind of usage, in one click.
- **PA-5** Find a model that was refused because it has no complete price, add the missing rates,
  and see it served again on the next request, without a deploy, restart or file edit.
- **PA-6** Review a proposed price change (from a person or an agent): see the old and new
  values, the source and its evidence, the effective date, and approve or reject it.
- **PA-7** Schedule a price change to start at a future date and time, and see it listed as
  scheduled until then.
- **PA-8** Learn, without looking for it, that a provider's published price or the gateway's
  built-in price differs from the deployment's price, and act on it.
- **PA-9** Review a new or changed MCP tool definition against the last approved one and approve
  or reject it.
- **PA-10** Search the audit log by caller, team, model, outcome, refusal reason and time range,
  and open one request's full decision trail.
- **PA-11** See who changed what (budgets, prices, models, blocks, reviews, roles) and when, with
  the values before and after, filtered by person or agent.
- **PA-12** Block a user or team and see their next request refused.
- **PA-13** See the system's health: both companion instances, cost-report delay, and whether the
  ledger agrees with the gateway's own counters.

### Team lead

- **TL-1** See their team's spending this month by member and by model in under three clicks.
- **TL-2** See their team's budgets and which members are near a limit.
- **TL-3** See why a team member's request was refused.
- **TL-4** Cannot see other teams' details (they see a refusal, not empty data).

### Finance viewer

- **FV-1** See spending by team, organization and model for any month, and export it as a file
  (CSV, comma-separated values) that matches the screen totals exactly.
- **FV-2** See the price of every model, its source, who approved it and since when.
- **FV-3** See what a model's price was on a past date.
- **FV-4** Has no control that changes anything.

### Developer (caller)

- **DV-1** See the models they may use, with each model's current price, in the dashboard and
  through the API.
- **DV-2** See their own spending and how much of each budget that applies to them is left, and
  when it resets.
- **DV-3** When refused, receive a message that names the reason (policy, budget used up with its
  reset time, model not priced, tool not reviewed) and see the same refusal in their own history.

### Automation agent

- **AG-1** Signed in with its own client credentials (an OAuth grant for programs), read the full
  price catalog and spending through the admin API.
- **AG-2** Submit a price-change proposal with a source and evidence; it appears for review and is
  not in effect until approved.
- **AG-3** Apply a change it is permitted to make (for example, a budget limit), and have it
  recorded under the agent's own identity.
- **AG-4** Be refused, with a clear reason, any action outside its granted permissions.

## 3. Functional requirements

Requirement identifiers (such as PRC-3) are for review comments and tests. "Within about a
second" means every companion instance applies the change within two seconds, without a restart.

### 3.1 Sign-in and roles

- **SGN-1** The dashboard signs people in with the deployment's identity provider using OpenID
  Connect's authorization code flow with PKCE (a protection against stolen sign-in codes). The
  companion completes the sign-in on the server and gives the browser only a session cookie that
  scripts cannot read. Access and refresh tokens never reach the browser.
- **SGN-2** A person already signed in to the identity provider reaches the dashboard without
  typing anything (single sign-on). Signing out ends the dashboard session and offers the
  identity provider's sign-out.
- **SGN-3** Sessions work on either companion instance and survive the restart of one instance.
  A session expires after a configurable idle time and a maximum lifetime.
- **SGN-4** Roles: platform admin, team lead (scoped to named teams), finance viewer, developer,
  and agent permission sets (see [3.9](#39-api-for-automation)). Each comes from identity-provider
  claims through a mapping that admins can view and change in the dashboard; changes apply within
  about a second and are recorded.
- **SGN-5** Programs and agents keep using bearer tokens from the identity provider (as today),
  with an audience reserved for the admin API.
- **SGN-6** Every page and API call checks the role on the server. Hiding a control is never the
  only protection.
- **SGN-7** The current token-pasting page is removed when the dashboard ships.

### 3.2 Models and model groups

- **MDL-1** The companion keeps a **model registry**: each model's name as callers use it, its
  provider route (which upstream provider and model serve it), its model group, its status
  (served, disabled, refused) and the usage kinds it is expected to report.
- **MDL-2** Model groups (which server group serves which models) are data edited in the dashboard
  and API, applied within about a second. The settings file seeds them at first start only, as
  it does for budgets today.
- **MDL-3** A request for a model that is not in the registry, is disabled, or lacks a complete
  price ([PRC-8](#33-prices)) is refused at the gateway check with a reason the caller can read.
- **MDL-4** The registry can be seeded from models the gateway has seen and from price sources,
  as proposals an admin approves, so a new deployment is not empty.
- **MDL-5** The gateway's own routes stay in its configuration file. The dashboard shows models
  the gateway has served but the registry lacks, so the two cannot silently drift apart.

### 3.3 Prices

#### What a price is

- **PRC-1** **The catalog is data in the companion's database.** It is the only price source
  used for charging. It is read and changed through the admin API and the dashboard, never by
  editing files or deploying.
- **PRC-2** **Rate kinds.** A price is a set of rates for one model route, each for one kind of
  usage, in US dollars: input tokens, output tokens, cached input read, cache write, reasoning
  tokens, image input and output tokens, audio input and output tokens, per image, per request,
  per character, per second of audio, per web search. The list of kinds can grow without a
  schema change. A rate of zero means free and is valid.
- **PRC-3** **Tiers.** A rate may depend on a condition the usage report carries, such as the
  service tier (for example "priority") or the prompt being longer than a threshold.
- **PRC-4** **Effective dates.** Every price version has an effective-from time. Admins can
  schedule a version to start in the future; until then it is listed as scheduled. A request is
  charged at the version in effect when the request started (its gateway check), even if the
  cost report arrives after a change.
- **PRC-5** **History and provenance.** Versions are never overwritten or deleted. Each records
  who or what proposed it, who approved it, the source (a provider API, a pricing page, the
  gateway's built-in list, or a person), the source's address and the time it was read, a copy or
  fingerprint of the evidence, and the effective time. Anyone with read access can see a model's
  full price history.

#### Where prices come from

- **PRC-6** **Sources** feed proposals, not live prices:
  - **Provider APIs that publish prices**, for example OpenRouter's model listing, which gives
    per-token prices for prompt, completion, cache read and write, reasoning, images and
    requests. A scheduled job reads each configured source.
  - **Official pricing pages**, for providers without a price API. A person or an agent reads the
    page and submits a proposal with the page address and evidence.
  - **The gateway's built-in price list** for the pinned gateway version, as a baseline to seed
    the catalog and to compare against.
  - **A person typing a price**, for self-hosted models, with a written reason.
- **PRC-7** **Review.** Every proposal shows the change against the current price, rate by rate,
  and waits for approval by someone allowed to approve prices. The proposer cannot approve their
  own proposal. Approval can apply now or at a scheduled time. Bulk approval of many proposals
  from one source run is supported. (Whether a trusted source may ever apply without a person is
  [open question 3](#8-open-questions-for-the-owner).)

#### Completeness and drift

- **PRC-8** **Completeness check.** A model is served only when its price in effect has a rate
  for every usage kind it is expected to report (MDL-1). The check runs when a model is added or
  a price is approved, and blocks the change with a list of missing kinds. It is enforced at the
  gateway check: an incomplete model is refused before any request reaches it, not after the
  first uncharged one, as happens today.
- **PRC-9** **Unexpected usage.** If a cost report carries a usage kind the model's price has no
  rate for (for example image output tokens on a model priced only for text), the companion
  records it, alerts, shows it in the dashboard, and refuses new requests for that model until
  an admin adds the rate or marks the kind as free. This closes today's gap where such usage is
  silently under-charged and reconciliation does not notice.
- **PRC-10** **Source drift.** When a scheduled source read finds a price that differs from the
  catalog, it creates a proposal and the dashboard flags the model. A source that cannot be read
  is flagged too, with when it last succeeded.
- **PRC-11** **Gateway upgrades.** Before and after moving the pinned gateway version, the
  companion compares the new built-in list with the catalog and lists every difference, so a
  gateway upgrade cannot change charges unnoticed.
- **PRC-12** **No deploy to change a price.** An approved price applies at its effective time on
  every instance within about a second, with no restart, deploy or file edit anywhere.

#### How charging stays correct with prices managed as data

The gateway computes a cost for each request from its own catalog (built-in list plus entries in
its configuration file). The companion cannot change the gateway's built-in list, and the gateway
has no interface for receiving prices except its configuration file. Three ways forward:

| Option | How it works | For | Against |
|---|---|---|---|
| **A. Companion feeds the gateway** | The companion writes its catalog into the gateway's configuration file as `modelCatalog` entries; the gateway reloads and keeps computing costs; the companion charges the reported cost. | Reuses the gateway's cost logic and tiers. Little new charging code. | The companion must write another service's configuration file, which depends on how each environment mounts files and delivers file-change notices (already unreliable on Mac virtual machines). Several gateways may reload at different moments, so a charge cannot say which price version produced it. Built-in prices still apply to anything the file leaves out. Works only while the gateway accepts every rate kind we need; it has no per-character, per-image or per-request rate today ([#156](https://github.com/chrisbennight/agentgateway-plus-plugins/issues/156)). |
| **B. Companion charges from usage counts** | The companion reads the usage counts in each report (all token kinds, images, audio, requests) and multiplies them by the catalog version in effect when the request started. The gateway's reported cost is ignored. | Prices are pure data, the same in every environment. Each charge names the exact price version. Covers rate kinds the gateway cannot price, including KServe per request. No configuration-file writes. | The companion must implement tiers and every usage kind. If the gateway does not export a usage kind, the companion cannot charge it; this must be confirmed against the pinned gateway, as the review of #152 noted that today only input and output tokens are read. |
| **C. B, with the gateway's cost as a cross-check** | As B, and the companion also stores the gateway's reported cost beside its own and alerts when they differ beyond a tolerance for the same request. | All of B, plus an independent check that catches a usage kind the companion missed, a tier it handles differently, or a gateway pricing change. | Differences are expected wherever the deployment's price intentionally differs from the gateway's built-in one; the alert must compare per model and allow approved differences. Slightly more storage. |

**Recommendation: C.** It makes prices first-class without writing another service's files,
records exactly which price produced each charge, and keeps the gateway's computation as a
second opinion. Before building it, a test against the pinned gateway must confirm which usage
kinds the gateway exports in its cost reports; a kind it does not export is listed as a known
limit, and models that report it stay refused under PRC-9. Reconciliation then compares the
gateway's token counters with the companion's recorded counts, instead of dollars, so lost or
duplicated reports are still found.

### 3.4 Budgets

Existing behaviour is kept: budgets for users, teams and organizations, several periods at once,
defaults for new owners, approximate enforcement (a caller can go over by the cost of requests
still in flight), version checks on edits, export and import.

- **BUD-1** List every budget in one view with owner, period, limit, spent, remaining, percentage
  used and reset time; sort and filter by owner kind, percentage used and period.
- **BUD-2** Warn at configurable thresholds (for example 80% and 100%) in the dashboard and as
  metrics an alerting system can read.
- **BUD-3** Team leads see their teams' budgets and their members' budgets; whether they can
  change member budgets is [open question 7](#8-open-questions-for-the-owner).

### 3.5 Spending and reporting

- **SPD-1** Spending by user, team, organization, model and model group, over any time range,
  grouped by hour, day or month, in the dashboard and the API.
- **SPD-2** Totals match the ledger exactly (the sum of charges), and each figure can be opened to
  the requests behind it.
- **SPD-3** Export of any report view as CSV with the same totals as the screen.
- **SPD-4** Each charge shows the price version used, so a total can be explained rate by rate.
- **SPD-5** Report views read from summaries kept up to date by the companion, so they stay fast
  with months of data and do not slow down request checks.

### 3.6 Audit and refusals

The audit log keeps its current guarantees: every decision recorded before the caller is
answered, and records that cannot be edited or deleted for six months.

- **AUD-1** Search decisions by caller, team, model, MCP server or tool, outcome, refusal reason
  and time range, with paging.
- **AUD-2** Open one request and see every decision for it in order, with policy version, budgets
  read, price version and charge.
- **AUD-3** A refusals view groups refusals by reason (policy, budget, unpriced or incomplete
  price, unreviewed tool, blocked) and shows counts over time.

### 3.7 MCP tool reviews

The review rules are kept: a new or changed tool definition stays hidden until an admin approves
that exact definition. MCP (Model Context Protocol) is the standard way agents call tools.

- **MCP-1** A queue of pending reviews with server, tool name and when it was first seen.
- **MCP-2** A side-by-side comparison of the new definition and the last approved one, shown as
  untrusted text (never run or rendered as markup).
- **MCP-3** Approve or reject from the comparison; a decision on a review that changed meanwhile
  is refused with the current state shown.

### 3.8 Administration history

- **HIS-1** Every change made by a person or an agent (budgets, prices and proposals, models and
  groups, role mappings, blocks, tool reviews, refusal lifts, imports) is recorded in the same
  database transaction as the change, with who, when, through which interface, and the values
  before and after.
- **HIS-2** The history is searchable by actor, kind of change, target and time range, and each
  entry links to the thing it changed.

### 3.9 API for automation

- **API-1** Every dashboard action is available in the admin API, described in OpenAPI (a
  machine-readable interface description). The dashboard uses no private endpoints.
- **API-2** Agents sign in with client credentials from the identity provider and get permission
  sets narrower than a role, for example "read prices", "propose prices", "approve prices",
  "change budgets", "review tools". Permissions are granted to an agent identity by an admin and
  shown in the dashboard.
- **API-3** Changes that need review (prices, and anything else the owner names) are submitted
  as proposals and take effect only on approval; changes an agent may apply directly are
  recorded under the agent's identity.
- **API-4** Every change request is safe to repeat: the API accepts a client-supplied key so a
  retried request does not apply twice, and edits state the version they read so a stale edit is
  refused.
- **API-5** The API reports clear, stable refusal reasons an agent can act on.

## 4. The dashboard

Screens and the tasks each serves. Layout, visual style and brand are decided in the separate
design review.

| Screen | Purpose | Tasks |
|---|---|---|
| **Sign-in** | Redirect to the identity provider; no form of its own. | PA-1 |
| **Overview** | This period's spending, top teams and models, and items needing attention: incomplete prices, unexpected usage, pending price proposals, source drift, pending tool reviews, budgets over a threshold, reconciliation alerts. | PA-2, PA-8, TL-1 |
| **Spending** | Spending by user, team, organization, model and group over time, with drill-down and CSV export. | PA-2, TL-1, FV-1 |
| **Budgets** | Every budget with use and reset time; create, change and remove; defaults for new owners; export and import. | PA-3, TL-2 |
| **People and teams** | Users, teams and organizations; each with budgets, spending, recent requests and block control. | PA-12, TL-2, TL-3 |
| **Models** | Registry and groups, status, completeness of price, models seen by the gateway but missing here. | PA-4, PA-5 |
| **Prices** | The catalog as in effect now, scheduled changes, and per model its rates, tiers, history and sources; a date picker shows prices on a past date. | PA-4, PA-7, FV-2, FV-3, DV-1 |
| **Price proposals** | Pending proposals with rate-by-rate differences, source and evidence; approve, schedule or reject; bulk approval per source run. | PA-5, PA-6, AG-2 |
| **Price sources** | Each source, when it last ran, what it found, and failures; upgrade comparison against the gateway's built-in list. | PA-8 |
| **Audit log** | Search decisions with filters; one request's full trail; refusals grouped by reason. | PA-10, TL-3, DV-3 |
| **Tool reviews** | Pending MCP tool reviews and the comparison view. | PA-9 |
| **Change history** | Every admin and agent change with before and after values. | PA-11, AG-3 |
| **Access** | Role mappings from identity-provider claims, and agent permission sets. | SGN-4, API-2 |
| **My usage** | For the signed-in person: allowed models with prices, own spending, budgets left, own recent requests and refusals. | DV-1, DV-2, DV-3 |
| **System health** | Companion instances, cost-report delay, reconciliation status, source job status. | PA-13 |

Each screen shows only what the signed-in role may see, and every list has empty, loading and
error states that say what to do next.

## 5. Non-functional requirements

### Portability

- **NFR-1** No environment-specific values in the product: no host names, networks, paths,
  identity-provider names or demo users outside the clearly marked example deployment.
- **NFR-2** All settings come from the settings file and environment variables documented in one
  place; the dashboard's public address and the identity provider's address are settings.
- **NFR-3** Any OpenID Connect provider that issues standard tokens works; the product is tested
  against at least two providers.
- **NFR-4** Docker Compose is the supported way to run it in version 1. Nothing in the product may
  rule out other ways later (for example, Kubernetes): no reliance on shared files between
  services for live data, and all live data in PostgreSQL.

### Uptime

- **NFR-5** Two companion instances serve checks, the API and the dashboard. Restarting or
  upgrading one at a time refuses no requests (as today).
- **NFR-6** Data changes (prices, models, groups, budgets, roles, permissions) need no restart and
  apply on every instance within about a second.
- **NFR-7** A failing price source or report job never affects request checks.

### Security

- **NFR-8** No secrets or tokens in the browser, page, URL, logs or exports. The dashboard uses an
  HTTP-only, secure, same-site session cookie, protection against cross-site request forgery, and
  a strict content security policy (no outside scripts or styles).
- **NFR-9** Least privilege: viewer and finance roles have no change permission; agents get only
  the permission sets granted; team leads see only their teams.
- **NFR-10** Content from outside sources (pricing pages, tool definitions, model names) is shown
  as text, never run.
- **NFR-11** Price source credentials, if any, are stored as secrets of the deployment, never in
  the catalog or its evidence.

### Accessibility

- **NFR-12** The dashboard meets WCAG 2.2 level AA (the common web accessibility standard): full
  keyboard use, screen-reader labels, sufficient contrast, and no information carried by color
  alone. It works at 200% zoom and on a tablet-width screen.

### Performance

- **NFR-13** Request checks keep the current target: both checks together add at most 10 ms at the
  median and 50 ms for the slowest 1% at 64 concurrent requests. Price lookups are in memory.
- **NFR-14** Dashboard screens show data within 2 seconds for a deployment with 10 million
  requests in the last 90 days and 10,000 users.
- **NFR-15** A charge appears in spending views within 10 seconds of the request finishing, under
  normal load.

## 6. Out of scope for version 1

- Running on Kubernetes or Helm (kept possible by NFR-4).
- Currencies other than US dollars, invoices, and charging back to cost centers beyond CSV export.
- Forecasting or anomaly detection on spending.
- Editing Cedar access policies or the gateway's routes from the dashboard (viewing which policy
  version decided a request is in scope).
- Directory sync of users and teams (SCIM); users and teams still come from sign-in claims.
- Recording prompt or response content.
- Re-charging past requests after a price correction (see
  [open question 5](#8-open-questions-for-the-owner)).
- Using another gateway project's price file as a source. The catalog's sources are listed in
  PRC-6.

## 7. Acceptance

Each area is accepted when a person, not a test script, completes its tasks on a fresh deployment
that is not the developer's demo stack, records a screenshot of each result, and the owner
reviews them. Automated tests are required as well but do not replace this.

| Area | How the owner verifies it |
|---|---|
| Sign-in and roles | Sign in with one click while signed in to the provider; confirm no token in browser storage or page (browser developer tools); sign in as each role and confirm what each can see and change (PA-1, TL-4, FV-4). Restart one instance mid-session and keep working. |
| Models and groups | Add a model and group in the dashboard; route a request to it without a restart; request an unregistered model and read the refusal (MDL-2, MDL-3). |
| Prices | Approve a proposal and see the next request charged at the new rate with its version shown; schedule a change and see it start on time; try to serve a model missing a rate and see it blocked; send a request that reports an unpriced usage kind and see the alert and refusal; view a model's price on a past date (PA-4 to PA-8, FV-2, FV-3). |
| Price sources | Run a source, see differences become proposals; point the comparison at a newer gateway version and see the differences listed (PRC-10, PRC-11). |
| Budgets | Find the budget closest to its limit in one click and change it; see a warning at the threshold (PA-3, BUD-2). |
| Spending | Answer "what did each team spend on each model last month" in under three clicks; export it and match totals (PA-2, FV-1). |
| Audit and refusals | Find a named user's refused requests from yesterday by filter and open one trail (PA-10, DV-3). |
| MCP tool reviews | Change a tool's definition, compare and approve it in the dashboard, and call it (PA-9). |
| Administration history | Find every change one person made today, with before and after values (PA-11). |
| Automation | Using a script with agent credentials: read prices, submit a proposal, be refused an approval it lacks permission for, apply a permitted budget change, and find each action in the history (AG-1 to AG-4). |
| Developer view | Sign in as a developer, see allowed models with prices and budget left (DV-1, DV-2). |
| Portability | Install the same release on a second environment with a different identity provider, change only settings, and repeat the sign-in and prices checks. |
| Accessibility | Complete PA-2 and PA-6 using only the keyboard, and run an automated accessibility check with no level AA failures. |

## 8. Open questions for the owner

Each has a recommended answer; the owner's answer replaces it.

1. **How is charging kept correct with prices as data?** Options A, B and C are in
   [Prices](#33-prices). *Recommended: C, after a test confirms which usage kinds the pinned
   gateway exports.*
2. **Who may approve price changes?** *Recommended: platform admins and agents with the "approve
   prices" permission; nobody approves their own proposal.*
3. **May a trusted machine source (such as a provider price API) apply changes without a person?**
   *Recommended: not in version 1. Proposals only, with bulk approval; revisit once source
   history shows it is reliable.*
4. **Which price applies to a request?** *Recommended: the version in effect when the request's
   gateway check allowed it.*
5. **Are past charges re-calculated after a price correction?** *Recommended: no in version 1.
   Charges stay as made; the dashboard shows the difference the correction would have made.*
6. **What happens when a model reports a usage kind it has no rate for?** *Recommended: charge
   the priced parts of that request, alert, and refuse new requests for the model until a rate is
   added or the kind is marked free (PRC-9).*
7. **What may a team lead change?** *Recommended: read-only for their teams in version 1;
   changing member budgets within the team's own budget is a later addition.*
8. **Is the developer "My usage" screen in version 1?** *Recommended: yes; it removes most
   "why was I refused" questions.*
9. **Where are role mappings kept?** *Recommended: in the companion's data, editable in the
   dashboard, seeded from the settings file at first start.*
10. **How are dashboard sessions stored?** *Recommended: in PostgreSQL, so both instances share
    them and sign-out takes effect everywhere.*
11. **Do agents get an MCP interface to the admin API in version 1?** *Recommended: no; the HTTP
    API with OpenAPI first, an MCP wrapper later.*
12. **How long is reporting data kept?** *Recommended: request-level records six months, as the
    audit log today; daily spending summaries 25 months.*
13. **Is a price per model name or per provider route?** A model served by two providers at
    different prices (failover) needs a rule. *Recommended: per provider route, charged by the
    route that actually answered, as named in the cost report.*
14. **Should unregistered models be refused (MDL-3)?** This changes behaviour for existing
    deployments. *Recommended: yes, with an upgrade step that seeds the registry from models seen
    in the last 30 days as proposals to approve.*
15. **Which platforms do release images support?** *Recommended: x86-64 and ARM64 in version 1,
    since the product targets many environments.*
16. **Which identity providers must acceptance cover?** *Recommended: Keycloak plus one hosted
    provider (Entra ID or Okta).*
17. **Who runs human acceptance?** *Recommended: the owner, or a person the owner names who did
    not build the feature.*
