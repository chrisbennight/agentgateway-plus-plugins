# Intaglio design system

The visual language of the admin dashboard, in the **Intaglio** direction the owner chose: banknote
engraving, with deep indigo ink on cool paper, money figures in a serif with aligned digits,
engraved hatching inside budget meters, and a guilloche band (the fine looping linework printed on
banknotes) marking the page as official.

This document is the specification. The clickable prototype in [`prototype/`](../../prototype/)
shows every screen of the [product specification](../spec/product.md#4-the-dashboard) built from
these rules, and [`review.md`](review.md) maps each user task to the screen that serves it. The
prototype is not the shipped [dashboard](../../crates/companion/README.md#dashboard), which has
since gained screens such as Tool access.

Where this document differs from the brand directions document (section C, kept outside the
repository), this document wins. The changes, and why, are listed under
[Changes from the direction](#changes-from-the-direction).

## Contents

- [Principles](#principles)
- [Colour](#colour)
- [Typography](#typography)
- [Space, shape and depth](#space-shape-and-depth)
- [Motion](#motion)
- [Icons](#icons)
- [Status vocabulary](#status-vocabulary)
- [Engraving](#engraving)
- [Data visualisation](#data-visualisation)
- [Components](#components)
- [Logo and favicon](#logo-and-favicon)
- [Changes from the direction](#changes-from-the-direction)
- [Checks and how to rerun them](#checks-and-how-to-rerun-them)

## Principles

1. **Figures first.** Money, counts and rates are the content. Nothing decorative is drawn
   behind, under or across a figure, a table or a chart.
2. **Ornament marks the frame, not the content.** The guilloche band runs along the top of the
   page frame and the top edge of dialogs; the seal sits in the navigation and on the sign-in page.
   That is all the engraving there is.
3. **State is a shape and a word.** Every state that matters carries a shaped lamp and a word.
   Colour repeats the message; it never carries it alone.
4. **Plain words.** Sentence case, plain verbs, one name per action ("Save budget" leads to
   "Budget saved"), refusal messages exactly as the caller saw them, and times always marked UTC.
5. **Read-only is visible.** Roles that cannot change anything see no change controls and a small
   "Read only" note, never disabled buttons they cannot explain.

## Colour

Every value lives in [`tokens.json`](tokens.json), which the checks read, and in the CSS custom
properties at the top of [`prototype/assets/app.css`](../../prototype/assets/app.css). Change both
together. Light is the default; dark follows the operating system, with a manual switch.

### Interface colours

| Token | Use | Light | Dark |
|---|---|---|---|
| `canvas` | Page background ("paper") | `#F5F6F8` | `#121326` |
| `surface` | Panels, tables, drawers | `#FFFFFF` | `#1A1B33` |
| `surface-2` | Table headers, hover rows, code and evidence boxes | `#EEEFF4` | `#22243F` |
| `border` | Hairlines between panels and rows | `#D8DAE3` | `#32344F` |
| `control-border` | Inputs and secondary buttons (3:1) | `#878AA0` | `#74779A` |
| `text` | Body text and figures | `#1B1C33` | `#ECECF6` |
| `text-2` | Secondary text, labels, axis text | `#55586F` | `#A3A5BE` |
| `primary` | Indigo ink: titles, links, primary buttons, selection, focus ring | `#33358A` | `#A9ABF2` |
| `primary-hover` | Primary button hover | `#272973` | `#C3C4F7` |
| `on-primary` | Text on primary | `#FFFFFF` | `#14152A` |
| `primary-tint` | Selected navigation item, "pending" callouts | `#EBEBF3` | `#2E2F4E` |
| `meter-track` | Unfilled part of a meter | `#E4E5F5` | `#2C2E4D` |

### State colours

Each state has a text colour (4.5:1 on panels), a fill (3:1 on panels and on the meter track,
for lamps, meters and rules) and a tint (callout backgrounds only; state text on the tint is 4.5:1).

| State | Text, light | Fill, light | Tint, light | Text, dark | Fill, dark | Tint, dark |
|---|---|---|---|---|---|---|
| Good | `#1D6B4F` | `#2A8A66` | `#EAF3F0` | `#6FD3A8` | `#3FAF84` | `#1F303E` |
| Warning (ochre) | `#7A5A00` | `#957400` | `#F6F3E6` | `#E8C14E` | `#D9AE2E` | `#353032` |
| Critical (crimson) | `#A1154A` | `#B01E4C` | `#F7E8ED` | `#FF8AAE` | `#F26690` | `#382640` |
| Scheduled (copper) | `#8A4B22` | `#8A4B22` | `#F3EDE9` | `#E9A470` | `#E9A470` | `#372E3C` |
| Pending | uses `primary` | | `primary-tint` | uses `primary` | | `primary-tint` |
| Neutral (disabled, not granted) | `#55586F` | `#878AA0` | | `#A3A5BE` | `#74779A` | |

**Copper and crimson are separated in hue, not only in name.** Measured in OKLCH (a colour space
where equal steps look equally different), crimson sits at hue 6 and copper at 51 in the light
theme, 45 degrees apart; in the dark theme 56 degrees apart. Warning was moved from amber to ochre
(hue 84 to 90) so it is also at least 31 degrees from copper. The direction's original values were
34 degrees (crimson to copper) and 15 degrees (copper to amber). On top of the hue gap, each state
has its own lamp shape and word (see [Status vocabulary](#status-vocabulary)).

### Verified contrast

[`contrast-report.txt`](contrast-report.txt) is the full output. It has two parts:

- **WCAG 2.2 AA contrast**, by `tools/contrast.py` (the brand directions' script, unchanged) on
  `tokens.json`: 64 pairs per the table above, 4.5:1 for text and 3:1 for borders, fills, the
  focus ring and meter fills on their track. All pass (`EXIT=0`).
- **Status hue separation**, by `tools/status_hues.py`: scheduled against critical, scheduled
  against warning, and warning against critical, for text and fill colours in both themes, each at
  least 30 degrees apart. All pass (`EXIT=0`).

## Typography

Both families are under the SIL Open Font License and ship with the dashboard as WOFF2 files, so
nothing loads from outside the network. The licences are next to the files in
[`prototype/assets/fonts/`](../../prototype/assets/fonts/).

| Family | Files | Use |
|---|---|---|
| **IBM Plex Sans** | Latin subset, 400, 500, 600 (about 70 KB in total) | All interface text, tables, labels, buttons |
| **Source Serif 4** | Latin subset, variable weight and optical size (about 120 KB) | Page titles, panel titles, money figures in stat panels, drawer and dialog titles |

| Size | Use |
|---|---|
| 12 px | Hints, axis labels, tags, secondary lines in a table cell |
| 14 px | Body, tables, buttons (the base size) |
| 16 px | Page subtitles, sign-in text |
| 20 px | Panel titles (serif 600), attention counts |
| 28 px | Drawer and dialog titles, sign-in name, page titles on narrow screens |
| 40 px | Page titles (serif 600, indigo); stat figures on My usage |
| 56 px | Overview stat figures (serif 600) |

- Line height: sans 1.45, serif 1.15 to 1.3 for titles and 1.05 for large figures.
- **Numeric figures.** Every number is lining. Columns of numbers, axis ticks and any value that
  must align use tabular figures (`font-variant-numeric: lining-nums tabular-nums`) and are
  right-aligned. Large standalone figures use proportional lining figures, so "$412.38" does not
  look loosely spaced.
- Money: `$1,234.56`; rates keep up to four decimals and at least two (`$0.125`, `$0.0004`,
  `$3.00`); quantities use thousands separators; every time says UTC.
- Sentence case everywhere. No all-capital labels, no letter-spaced eyebrows.
- Monospace appears in exactly one place: untrusted text from outside (tool definitions and price
  evidence), where every character must be read as written.

## Space, shape and depth

| | Value |
|---|---|
| Spacing scale | 4, 8, 12, 16, 24, 32, 48, 64 px |
| Page padding | 32 px (16 px below 960 px wide) |
| Gap between panels | 24 px |
| Panel padding | 24 px |
| Row height | 44 px for tables (40 px header rows, 36 px sub-rows) |
| Controls | 40 px high (32 px small), 48 px for the sign-in button |
| Corner radius | 8 px panels and dialogs; 6 px controls; 4 px tags; meters fully rounded |
| Elevation | None on panels (a hairline border only). One shadow for things that float: drawers, dialogs, tooltips, toasts. Dialogs and drawers dim the page with a scrim. |
| Layout | 248 px navigation column and a content column up to 1440 px. Below 960 px the navigation becomes a "Menu" panel. |

## Motion

- Only motion that answers an action: the drawer slides 24 px in over 200 ms with
  `cubic-bezier(0.2, 0, 0, 1)`; loading rows pulse. Nothing animates on page load.
- `prefers-reduced-motion: reduce` turns all animation off.

## Icons

- **Navigation and actions:** Lucide outline icons (ISC licence, copied in as inline SVG from
  `lucide-static`, no icon font), 20 px with a 1.25 px stroke to match the fine linework; 16 to 18
  px with a 1.5 px stroke inside buttons and tags.
- **Status lamps:** hand-drawn filled glyphs on a 16-unit grid, one shape per state (below). The
  inner mark is cut out in the panel colour.
- **Actors:** a person, a robot (agent) or a feed symbol (trusted source) wherever a change or a
  proposal names who made it.

## Status vocabulary

A status is always **lamp shape + word**, in the state's text colour. Words are fixed so people
learn them; use only these.

| State | Lamp shape | Words |
|---|---|---|
| Good | Filled circle with a tick | Approved, Allowed, Healthy, Active, Applied, Match, Complete, In effect, Granted |
| Warning | Filled triangle with "!" | Near limit, No rate, Incomplete, Lost reports, Dropped, Partly unpriced |
| Critical | Filled stop octagon with a cross | Used up, Refused, Blocked, Failing, Not allowed |
| Scheduled | Filled calendar with a clock | Scheduled, Starts *date* |
| Pending | Filled hourglass | Pending approval, Pending review, Past date |
| Neutral | Filled circle with a dash | Disabled, Not granted |

Rules:

- **Budgets:** under 80% a meter has no lamp and no word, only the percentage. From 80% (a
  setting) it shows the warning lamp and "Near limit"; at 100% the critical lamp and "Used up".
  The percentage and the dollar amounts are always written.
- **Scheduled is never critical.** A scheduled change uses copper, the calendar lamp and the word
  "Scheduled" or "Starts *date*". A refusal uses crimson, the octagon and its reason. The two
  never share an icon.
- **A missing price is a warning, never critical:** it never refuses a request.
- In forced-colours mode (Windows high contrast) lamps draw in the system text colour; the shape
  and word still carry the meaning.

## Engraving

The engraving is generated, not traced: [`tools/engraving.mjs`](tools/engraving.mjs) writes every
strand as a sampled curve (sums of sine waves in polar or straight coordinates) to plain SVG.

**Where it may appear**

| Element | Where | Details |
|---|---|---|
| Guilloche band | The top 28 px of the page frame, above the toolbar; the sign-in page top | `guilloche-band.svg`, a seamless 160 × 28 tile repeated sideways; 80% opacity in dark |
| Dialog band | The top 10 px of a dialog, outside its content | The same tile at a smaller size |
| Seal | Navigation (64 px) and sign-in page (152 px) | See [Logo](#logo-and-favicon) |
| Hatching | Inside budget meter fills only | 45-degree lines, 4-unit pitch, over a 35% wash of the same colour |
| Certificate rule | Around the Overview and My usage figure strip | A 1 px indigo rule with a hairline outline 3 px outside it; no linework |

**Where it may never appear:** behind or beside text, figures, table cells, chart plots or
inputs; on bars in charts (they are plain fills); on hover or focus states.

**Plain fills.** In the prototype, the "Meter fills" control switches meter fills from "Engraved"
to "Plain"; the shipped dashboard has no such control. Forced-colours mode and print use plain fills
automatically. The meter value is always also written as a percentage and dollars, so hatching
never has to be read precisely.

## Data visualisation

The method follows the dataviz skill: choose the form first, colour by job, validate the palette
with its script, thin marks, a legend for two or more series, a table view for every chart.

### Palettes (validated)

| Palette | Light (on `#FFFFFF`) | Dark (on `#1A1B33`) |
|---|---|---|
| Categorical, fixed order | `#4447B0` `#0E9499` `#9F57C2` `#6F8A2A` `#2C83C4` | `#7E82EA` `#18A8A4` `#BA7BE8` `#93AA45` `#4FA3E3` |
| Other (sixth series and beyond) | `#878AA0` | `#74779A` |
| Sequential, light to dark (dark: dark to light) | `#A5A8E0` `#8184D0` `#6064C0` `#4447B0` `#33358A` `#1F2060` | `#4A4E9E` `#6266C6` `#7E82EA` `#A0A3F0` `#C3C5F6` `#E2E3FB` |

All four pass every check of the dataviz validator (lightness band, chroma floor, colour-blind
separation of neighbours, normal-vision floor, contrast against the panel; for the sequential
ramps, one hue, steady lightness steps and a light end that clears the panel). The output is in
[`palette-validation.txt`](palette-validation.txt).

The categorical palette contains **no orange, red or pink**: copper, ochre and crimson belong to
states, and a chart series must never look like a state.

### Rules

- **Colour follows the entity**, never its rank: ml-platform is always slot 1, research slot 2,
  and so on, on every chart and in every filter.
- Bars at most 24 px thick, 4 px rounded at the data end and square at the baseline, a 2 px gap
  between stacked segments. Lines 2 px; end markers 8 px with a 2 px panel-coloured ring.
- Gridlines are 1 px solid, one step off the panel; axis text is `text-2`. Values and labels use
  text colours, never the series colour; a swatch beside the name carries identity.
- A legend above every chart with two or more series. One series has no legend; its title says
  what is plotted.
- Every chart has "Show as table" with the same numbers, and the CSV export uses the same numbers
  as the screen.
- Hover shows a tooltip per column; each column is also a keyboard stop that shows the same
  tooltip and has a full spoken label.
- No dual axes. No pie charts. Status colours are never series colours.
- **Big figures use the serif.** The dataviz skill's default puts hero figures in the interface
  sans; the approved spec chose serif money figures for Intaglio, so the spec wins. Figures in
  tables and charts stay in Plex Sans tabular figures.

### Forms used

| Data | Form |
|---|---|
| Spending over time by team, user, model | Stacked columns with legend and table view |
| Spending this month by team or model | Horizontal bars, labelled, value at the end |
| A headline amount | Serif figure in the certificate strip |
| Budget use | Meter with written percent, amounts and reset time |
| Events per day (unpriced usage, refusals by reason) | 7-day sparkline next to the count |

## Components

Each component below exists in the prototype; the screen named in brackets shows it best.

**Navigation** (every screen). Left column, 248 px, on the panel colour. The seal and the name
"agentgateway-plus-plugins Admin" at the top, then groups with small sentence-case headings:
Spending, Prices and models, Oversight, Administration, You. Links are 40 px high with an icon
and a word; the current page has an indigo tint, an indigo 3 px rule at the left edge, bold text
and `aria-current="page"`. Counts of waiting items sit at the right of a link. Only screens the
role may open are listed. Below 960 px the column becomes a "Menu" panel that Escape closes.

**Toolbar** (every screen). Under the guilloche band: the signed-in person and role, and Sign out.
The prototype adds review-only controls (view as role, theme, meter fills, list state) beside a
dashed "Prototype with sample data" marker; they are not part of the product.

**Page header** (every screen). Optional breadcrumb, the title in 40 px indigo serif, one or two
plain sentences of what the screen is for (at most 72 characters a line), and the page's actions
at the right: at most one primary button.

**Stat panels: the certificate** (Overview, My usage). Three figures side by side in a strip with
the certificate rule. Each has a label above, the serif figure, and one line below that explains
it or links on. A budget meter may sit under a figure.

**Tables** (Prices, Budgets, Audit log). Header row on `surface-2`, 44 px rows with hairlines,
24 px side padding. Numbers right-aligned with tabular figures. A row's name is a row header
(`th scope="row"`), with a secondary line in 12 px `text-2`. Totals sit in a footer row under a
2 px text-colour rule. A table wider than its panel scrolls sideways inside the panel and becomes
a named, focusable region. A pager shows "Showing 1 to 12 of 2,184".

**Budget meters** (Budgets, Overview). An 8 px track in `meter-track` with the fill in indigo,
ochre or crimson by state, a hairline tick at the 80% threshold, and beside it the percentage
and the status. Under it the amounts ("$46.20 of $50.00") and "Resets 21 Dec, 00:00 UTC". The
change drawer shows a "Now" meter and a "With the new limit" meter so the effect is seen before
saving.

**Price rows with rate kinds and provenance** (Prices). One row per provider route: the model
name as a link, the provider and the model name at the provider beneath it. Columns for the four
common rate kinds (input, output, cache read, cache write); every other kind (reasoning, image,
audio, per second, per image, per request, per search) listed by name in "Other rates and tiers",
with its unit when it is not per million tokens. Tiers show as "1 tier: prompt longer than 200K
tokens". A missing expected rate shows the warning lamp and "No rate" in its cell. A scheduled
rate shows under the current value in copper with the calendar lamp ("$0.15 from 1 Jan"). The
source column shows a tag (Trusted list, Reviewed, Set by a person) and a line saying where the
price came from and who approved it. The route page lists every rate kind with its unit, the tiers
as sub-rows, the full provenance (set by, approved by, source, address, time read, evidence
fingerprint, in effect since) and the timeline.

**Proposal and approval cards** (Price proposals). Header: selection box for bulk approval, the
proposal number and route, who proposed it (with a person or agent icon) through which interface,
and "Pending approval". Left: the rate-by-rate table, Now, Proposed and Change ("Down 20%", "New
rate"), with "No rate" when a rate is new. Right: source, address, time read, fingerprint, and the
evidence as plain text. Footer: one sentence saying what approval does, then Reject, "Approve for
a later time" and "Approve now" (or "Approve as scheduled"). On your own proposal the buttons are
disabled and the footer says "You proposed this, so someone else must approve it."

**Scheduled-change timeline** (route page, request trail). A vertical line with one dot per
version, newest first. The version in effect has a filled indigo dot and "In effect"; a scheduled
version has a copper square marker and "Scheduled"; past versions have hollow dots. Each entry
has its start time, its rates and who set and approved it. The same component, oldest first,
shows a request's decision trail.

**Event lists** (Change history). One row per change: time, an actor icon (person, agent,
source), what changed, "erin through the dashboard" with a link to the thing changed, and the
before and after values ("$40.00 > $50.00", the old value struck through and the new one bold;
screen readers hear "Before" and "After").

**Forms** (budget drawer, propose-a-price drawer, filters). A label above every field; hints in
12 px under it; errors under it in crimson with the octagon lamp, and the field gets a 2 px
crimson border and `aria-invalid`. Money inputs are right-aligned with tabular figures. Filters
sit in one row above the list they filter.

**Drawers and dialogs.** Changes to one row open a drawer from the right (560 px), so the row
stays in view; it traps focus, closes on Escape or Cancel, and returns focus to the button that
opened it. Confirmations of irreversible or wide-reaching actions (approve, reject, block,
remove) use a centred dialog with the guilloche band on its top edge, a serif title as a
question, one sentence of consequence and two buttons, the action named exactly ("Block mallory",
not "OK"). Destructive actions use the danger button (crimson outline).

**Empty, loading and error states** (any list; use "List state" in the prototype). Empty: a
serif heading that says what is missing, one sentence on why or what to do, and a primary action
when there is one. Loading: grey rows that pulse (static when motion is reduced), announced as
"Loading budgets". Error: "Budgets could not load", what happened, what still works, "Try again"
and a link to System health.

**Refusal page** (team lead opening another team, finance opening Access). The page title says
what cannot be opened, a critical callout explains which role allows it and whom to ask, and a
button leads to the person's start page. The server enforces the same rule; this page is what a
refused person sees, never empty data.

**Sign-in page.** Paper background, the guilloche band, the seal, the product name and "Admin",
one sentence, and one primary button: "Sign in with *identity provider*". The provider's name is
a setting. No form, no token field. A note under the button says the person may come straight
back if already signed in.

## Logo and favicon

Hand-built SVG in [`logo/`](logo/), generated by `tools/engraving.mjs` and committed.

| File | Use |
|---|---|
| `seal.svg`, `seal-dark.svg` | The seal: the existing plug-and-keyhole symbol, unchanged in shape, as a solid indigo shape inside a ring and a guilloche rosette of two strand families (18 and 11 lobes). Use at 48 px and above. |
| `mark.svg`, `mark-dark.svg` | The small mark: the plug inside a plain ring. Use below 48 px, where the rosette would blur. |
| `favicon.svg` | The small mark, switching to the dark ink when the browser is dark. |
| `guilloche-band.svg`, `guilloche-band-dark.svg` | The band tile. |

Alternative text for the seal: "agentgateway-plus-plugins seal: a plug with a keyhole inside an
engraved rosette". In the dashboard the seal is decorative next to the written name, so it has
empty alternative text there. The seal drops the symbol's green arcs, as the direction proposed;
the README artwork in `docs/artwork/` is unchanged until the owner approves the seal.

## Changes from the direction

| Direction C said | This system | Why |
|---|---|---|
| Warning amber `#8C5300` / `#B97A12` (dark `#F0B35A` / `#D9952F`) | Ochre `#7A5A00` / `#957400` (dark `#E8C14E` / `#D9AE2E`) | Amber sat 15 degrees from copper; ochre sits at least 31 degrees away. The light fill also needed 3:1 on the meter track. |
| Critical `#A8233A` / `#B8293F` (dark `#FF8A9B` / `#EE5F75`) | Crimson `#A1154A` / `#B01E4C` (dark `#FF8AAE` / `#F26690`) | Moves crimson away from copper, to a 45 degree gap (56 in dark). |
| Copper `#8A4B22` / `#E6A57A` | Copper `#8A4B22` / `#E9A470` | Light kept; dark nudged toward orange for the same reason. |
| Categorical slots included orange `#B5622C` and pink `#B04A8E` | Indigo, teal, violet, olive, blue | The orange was the copper hue and the pink sat next to crimson; series must not look like states. |
| Sequential ramp started at `#E4E5F5` | Starts at `#A5A8E0` | The validator found the light end too faint against the panel (1.25:1, needs 2:1). |
| Hatched fills on bars and meters, on by default | Hatching on meters only; chart bars are plain; plain meter fills are a setting | The owner's fix: decoration must not compete with numbers. |
| Budget editing in a dialog over the table | A drawer at the side | Keeps the budget row in view, as the direction's own known-errors list suggested. |
| Status icons "as in Ledger" | Six hand-drawn lamp shapes, including a calendar-with-clock for scheduled | Scheduled and critical must never share an icon. |

## Checks and how to rerun them

```sh
# Colour contrast and status hue separation (writes nothing; copy the output into contrast-report.txt)
python3 docs/design-system/tools/contrast.py docs/design-system/tokens.json
python3 docs/design-system/tools/status_hues.py docs/design-system/tokens.json

# Chart palettes: the dataviz skill's validator, one run per palette (see palette-validation.txt)
node <dataviz skill>/scripts/validate_palette.js "#4447B0,#0E9499,#9F57C2,#6F8A2A,#2C83C4" --mode light --surface "#FFFFFF"

# Logo, favicon and band
node docs/design-system/tools/engraving.mjs

# Screenshots of every screen in both themes, axe-core WCAG 2.2 AA check and keyboard check
cd prototype/tools && npm ci && npx playwright install chromium && npm run check
```

The palette validator belongs to the dataviz skill and is not copied into this repository;
`palette-validation.txt` records the exact commands and results.
