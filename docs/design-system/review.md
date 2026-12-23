# Design review: user tasks to screens

This reviews the design prototype, not the shipped dashboard.

Each user task in the [product specification](../spec/product.md#2-user-tasks) and the screen and
element in the [prototype](../../prototype/index.html) that serves it. Screenshot names refer to
[`prototype/screenshots/`](../../prototype/screenshots/) (each exists as `-light.png` and
`-dark.png`). Clicks count from the first screen after sign-in, as the spec does.

## Platform admin

| Task | Screen and element | Clicks | Screenshot |
|---|---|---|---|
| PA-1 One-click sign-in | Sign-in page, one button "Sign in with *provider*"; no form or token field | 1 | `01-sign-in` |
| PA-2 This month by team and by model | Overview: "Spending by team" and "Spending by model" panels; Spending for other ranges | 0 | `02-overview`, `03-spending` |
| PA-3 Every budget by closeness to limit; change a limit | Budgets table, sorted by "Used"; "Change" opens the drawer with before and after meters | 1, then 1 | `04-budgets`, `05-budgets-change-drawer` |
| PA-4 Every model, routes, group, status, every rate | Models registry (routes, group, status); Prices table (every route, every rate kind) | 1 | `09-models`, `10-prices` |
| PA-5 Unpriced usage, add rates, see later requests charged | Overview "No rate" item; Unpriced usage table with "Add rate"; the propose drawer | 1 to 2 | `16-unpriced-usage`, `14-propose-price-drawer` |
| PA-6 Review a proposal: old and new, source, evidence, date | Price proposals card: rate-by-rate table, source, address, fingerprint, evidence text, start | 1 | `13-price-proposals` |
| PA-7 Schedule a change and see it listed | "Approve for a later time" dialog; Prices "Scheduled" callout and copper next values; route timeline | 2 | `12-price-route-timeline`, `10-prices` |
| PA-8 Automatic changes and failing sources | Price sources: changes applied in the last run, dropped routes, failing source with last success | 1 | `15-price-sources` |
| PA-9 Compare a tool definition with the last approved one | Tool reviews queue, then the side-by-side comparison with Approve and Reject | 2 | `19-tool-reviews`, `20-tool-review-comparison` |
| PA-10 Search the audit log; open one decision trail | Audit log filters (caller, team, model or tool, outcome, reason, time range); request page | 1, then 1 | `17-audit-log`, `18-audit-request-trail` |
| PA-11 Who changed what, before and after, by person or agent | Change history event list with actor filter and before and after values | 1 | `21-change-history` |
| PA-12 Block a user or team | People and teams, Users tab "Block", or the team page "Block team", with a confirm dialog | 2 to 3 | `07-people-users`, `08-team-detail` |
| PA-13 Approve a new model | Models: "Approve model" on a pending model; "Register and approve" on a requested one | 2 | `09-models` |
| PA-14 System health | System health: both instances, report delay, reconciliation, jobs, retention | 1 | `24-system-health` |

## Team lead

| Task | Screen and element | Clicks | Screenshot |
|---|---|---|---|
| TL-1 Team spending by member and by model | Team lead Overview: "Spending by member" and "Team spending by model" | 0 | `25-overview-team-lead` |
| TL-2 Team budgets, members near a limit | Overview "Member budgets"; Budgets filtered to the team, read only | 0 to 1 | `25-overview-team-lead` |
| TL-3 Why a member was refused | Audit log (team only) with the message the caller saw; request page | 1 to 2 | `17-audit-log` with role lead |
| TL-4 Refused, not empty, for other teams; no change controls | Refusal page for another team; no change buttons and a "Read only" note everywhere | — | `26-team-lead-refused-other-team` |

## Finance viewer

| Task | Screen and element | Clicks | Screenshot |
|---|---|---|---|
| FV-1 Spending by team, organization, model for any month; CSV | Spending: group by and time range controls, table view, "Export CSV" built from the shown numbers | 1 | `03-spending` |
| FV-2 Every route's price, source, who set it, since when | Prices: Source and Since columns; route page provenance | 1 | `10-prices`, `12-price-route-timeline` |
| FV-3 A route's price on a past date | Prices "Prices on" date field, with a banner that says which date is shown | 1 | `11-prices-past-date` |
| FV-4 No control that changes anything | Read-only note; no change buttons; Access refused | — | `27-finance-refused-access` |

## Developer

| Task | Screen and element | Clicks | Screenshot |
|---|---|---|---|
| DV-1 Models allowed, with current prices | My usage "Models you may use"; Prices limited to their models | 0 | `23-my-usage-developer` |
| DV-2 Own spending, budget left, reset time | My usage figures and "Budgets that apply to you" with amount left and reset time | 0 | `23-my-usage-developer` |
| DV-3 Refusal reason, and the same refusal in own history | My usage "Your recent requests" with the exact message | 0 | `23-my-usage-developer` |

## Automation agent

| Task | Screen and element |
|---|---|
| AG-1 to AG-4 | Agents use the MCP interface, not the dashboard. The dashboard shows their side: Access lists each agent's permission sets and the defaults; proposals and changes name the agent with a robot icon and "through MCP" (`22-access`, `13-price-proposals`, `21-change-history`). |

## Every screen in the spec's list

| Spec screen | Prototype route | Screenshot |
|---|---|---|
| Sign-in | `sign-in.html` | `01-sign-in` |
| Overview | `#/overview` | `02-overview`, `25-overview-team-lead` |
| Spending | `#/spending` | `03-spending` |
| Budgets | `#/budgets` | `04-budgets`, `05-budgets-change-drawer`, `32-plain-fills` |
| People and teams | `#/people`, `#/people/team/<name>` | `06-people-teams`, `07-people-users`, `08-team-detail` |
| Models | `#/models` | `09-models` |
| Prices | `#/prices`, `#/prices/route/<id>` | `10-prices`, `11-prices-past-date`, `12-price-route-timeline` |
| Price proposals | `#/proposals` | `13-price-proposals`, `28-confirm-dialog` |
| Price sources | `#/sources` | `15-price-sources` |
| Unpriced usage | `#/unpriced` | `16-unpriced-usage`, `14-propose-price-drawer` |
| Audit log | `#/audit`, `#/audit/request/<id>` | `17-audit-log`, `18-audit-request-trail` |
| Tool reviews | `#/tool-reviews`, `#/tool-reviews/<id>` | `19-tool-reviews`, `20-tool-review-comparison` |
| Change history | `#/history` | `21-change-history` |
| Access | `#/access` | `22-access` |
| My usage | `#/my-usage` | `23-my-usage-developer` |
| System health | `#/health` | `24-system-health` |

Empty, loading and error states: `29-state-empty`, `30-state-loading`, `31-state-error`, and on
any list with the prototype's "List state" control. Tablet width (768 px, the same layout as
200% zoom on a 1536 px screen): `33-tablet-overview`, `34-tablet-prices`.

## What the design could not satisfy, or needs a decision

1. **Sign-in when already signed in.** PA-1 asks for one click; SGN-2 asks for no typing. The
   page needs a rule for when it appears. Recommendation: visiting the dashboard without a session
   redirects straight to the identity provider (zero clicks with single sign-on), and this page is
   shown only after signing out or when the provider is unreachable, so a signed-out person is not
   signed straight back in.
2. **The provider's display name is not a listed setting.** The button reads "Sign in with
   *provider*". NFR-2 lists the provider's address as a setting but not a name to show; one is
   needed (default: "your identity provider").
3. **Past-date prices pick a day, not a time.** FV-3 says "a past date". Prices change at exact
   times, so the picker shows prices at 00:00 UTC on that day. If finance needs a time of day,
   the field becomes a date and time.
4. **The plain-fills choice needs a home.** The fix "plain fills available wherever hatching would
   make a value harder to read" is a per-person setting in the prototype, kept in the browser.
   Whether it is saved with the person's profile in the companion is a build decision.
5. **Some actions are shown, not drawn in full.** Forms for adding a model, editing a model group,
   adding a price source, editing role mappings, adding an agent, budget defaults, and import and
   export open a short notice in the prototype instead of a full form. They use the same drawer,
   field and dialog components as the budget and price forms, which are drawn in full.
6. **Grouping other than by team.** Spending's "Group by" control lists all the groupings SPD-1
   names, but the sample data only charts teams.
7. **Agents have no dashboard view of their own.** AG-1 to AG-4 are served by the MCP interface;
   the dashboard only shows agent permissions and agent actions. This matches the spec.
8. **Direction changes.** Warning moved from amber to ochre, crimson moved away from copper, and
   the chart palette dropped its orange and pink, so states and series cannot be confused. Chart
   bars are plain, with hatching kept to meters. See
   [Changes from the direction](README.md#changes-from-the-direction).
9. **The seal changes the project symbol.** It drops the green arcs, as direction C proposed. The
   repository's README artwork in `docs/artwork/` is unchanged until the owner approves the seal.
10. **Automated accessibility checks are not a full audit.** axe-core passes on every screen in
    both themes and the keyboard checks pass, but screen-reader use and forced-colours mode were
    not tested by hand.
