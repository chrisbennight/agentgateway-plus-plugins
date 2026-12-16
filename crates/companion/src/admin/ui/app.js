// The admin web page. It only calls the admin API on the same address, with the access token the
// admin pastes, which it keeps in memory only. Every value from the API is shown as text, never as
// markup, so names chosen by callers (such as user ids) cannot inject anything into the page.
"use strict";

const API = "/api/v1";
let token = "";
let role = "";

const element = (id) => document.getElementById(id);

function say(text, isError) {
  const message = element("message");
  message.textContent = text;
  message.classList.toggle("error", Boolean(isError));
}

// Calls the API and returns the parsed JSON answer (null for an empty one); throws an Error with
// the API's message when the answer is not a success.
async function call(method, path, body) {
  const options = { method, headers: { authorization: "Bearer " + token } };
  if (body !== undefined) {
    options.headers["content-type"] = "application/json";
    options.body = JSON.stringify(body);
  }
  const response = await fetch(API + path, options);
  const text = await response.text();
  const answer = text ? JSON.parse(text) : null;
  if (!response.ok) {
    const message = answer && answer.error ? answer.error.message : response.statusText;
    throw new Error(response.status + ": " + message);
  }
  return answer;
}

// Runs an action, showing its error if it fails.
async function attempt(action) {
  try {
    await action();
  } catch (error) {
    say(error.message, true);
  }
}

function cell(row, value) {
  const td = document.createElement("td");
  if (value instanceof Node) {
    td.appendChild(value);
  } else {
    td.textContent = value === null || value === undefined ? "" : String(value);
  }
  row.appendChild(td);
  return td;
}

function button(label, action) {
  const b = document.createElement("button");
  b.type = "button";
  b.textContent = label;
  b.addEventListener("click", () => attempt(action));
  return b;
}

// Fills a table with a header row and one row per item; `columns` are [heading, item => value].
// With `more`, a function loading the next page, a "More" button below the rows adds its rows.
function fill(tableId, columns, items, more) {
  const table = element(tableId);
  table.replaceChildren();
  const head = document.createElement("tr");
  for (const [heading] of columns) {
    const th = document.createElement("th");
    th.textContent = heading;
    head.appendChild(th);
  }
  table.appendChild(head);
  if (items.length === 0) {
    const row = document.createElement("tr");
    cell(row, "Nothing found.").colSpan = columns.length;
    table.appendChild(row);
  }
  addRows(table, columns, items, more);
}

function addRows(table, columns, items, more) {
  for (const item of items) {
    const row = document.createElement("tr");
    for (const [, value] of columns) {
      cell(row, value(item));
    }
    table.appendChild(row);
  }
  if (more) {
    const row = document.createElement("tr");
    cell(row, button("More", async () => {
      const next = await more();
      row.remove();
      addRows(table, columns, next.items, next.more);
    })).colSpan = columns.length;
    table.appendChild(row);
  }
}

// Loads one page of a list from `path` (which may already have a query) after the cursor
// `after`, and returns its items and, if there are more, a function loading the next page.
async function page(path, after) {
  const separator = path.includes("?") ? "&" : "?";
  const query = after === undefined ? "" : separator + "after=" + encodeURIComponent(after);
  const answer = await call("GET", path + query);
  const next = answer.next_after;
  return {
    items: answer.items,
    more: next === null || next === undefined ? undefined : () => page(path, next),
  };
}

const isAdmin = () => role === "admin";

async function signIn() {
  token = element("token").value.trim();
  element("token").value = "";
  const me = await call("GET", "/me");
  role = me.role;
  element("who").textContent = "Signed in as " + me.admin + " (" + me.role + ").";
  document.body.classList.toggle("viewer", !isAdmin());
  element("signed-in").hidden = false;
}

async function listRecords() {
  const kind = element("records-kind").value;
  const search = element("records-search").value.trim();
  const query = search ? "?search=" + encodeURIComponent(search) : "";
  const first = await page("/" + kind + query);
  const columns = [["Id", (item) => item.id], ["Created", (item) => item.created_at]];
  if (kind !== "organizations") {
    columns.push(["Blocked", (item) => (item.blocked ? "blocked" : "")]);
  }
  columns.push(["", (item) => recordActions(kind, item)]);
  fill("records-table", columns, first.items, first.more);
}

function recordActions(kind, item) {
  const box = document.createElement("span");
  const owner = { users: "user", teams: "team", organizations: "organization" }[kind];
  box.appendChild(button("Budgets", () => {
    element("budgets-owner").value = owner;
    element("budgets-owner-id").value = item.id;
    return listBudgets();
  }));
  if (kind !== "organizations" && isAdmin()) {
    const verb = item.blocked ? "unblock" : "block";
    box.appendChild(button(verb === "block" ? "Block" : "Unblock", async () => {
      await call("POST", "/" + kind + "/" + encodeURIComponent(item.id) + "/" + verb);
      say((verb === "block" ? "Blocked " : "Unblocked ") + item.id + ".");
      await listRecords();
    }));
  }
  return box;
}

// An input holding a limit, and a button saving it at the version shown.
function limitEditor(item, path, reload) {
  if (!isAdmin()) {
    return document.createTextNode(item.limit);
  }
  const box = document.createElement("span");
  const input = document.createElement("input");
  input.value = item.limit;
  box.appendChild(input);
  box.appendChild(button("Save", async () => {
    await call("PATCH", path, { version: item.version, limit: input.value.trim() });
    say("Changed the limit to " + input.value.trim() + ".");
    await reload();
  }));
  return box;
}

function removeButton(item, path, reload) {
  if (!isAdmin()) {
    return "";
  }
  return button("Remove", async () => {
    await call("DELETE", path + "?version=" + item.version);
    say("Removed.");
    await reload();
  });
}

function periodText(item) {
  return item.period === "custom" ? item.length + " from " + item.start : item.period;
}

async function listBudgets() {
  const owner = element("budgets-owner").value;
  const ownerId = element("budgets-owner-id").value.trim();
  const query = new URLSearchParams();
  if (owner) query.set("owner", owner);
  if (ownerId) query.set("owner_id", ownerId);
  const text = query.toString();
  const first = await page("/budgets" + (text ? "?" + text : ""));
  fill("budgets-table", [
    ["Owner", (item) => item.owner + " " + item.owner_id],
    ["Period", periodText],
    ["Limit", (item) => limitEditor(item, "/budgets/" + item.id, listBudgets)],
    ["Spent", (item) => item.spent],
    ["Remaining", (item) => item.remaining],
    ["Period started", (item) => item.period_start],
    ["Resets at", (item) => item.resets_at],
    ["", (item) => removeButton(item, "/budgets/" + item.id, listBudgets)],
  ], first.items, first.more);
}

function newEntry(named) {
  const entry = {
    owner: element("new-owner").value,
    period: element("new-period").value,
    limit: element("new-limit").value.trim(),
  };
  if (named) entry.id = element("new-owner-id").value.trim();
  if (entry.period === "custom") {
    entry.length = element("new-length").value.trim();
    entry.start = element("new-start").value.trim();
  }
  return entry;
}

async function addBudget() {
  const entry = newEntry(true);
  await call("POST", "/budgets", entry);
  say("Added a " + entry.period + " budget for " + entry.owner + " " + entry.id + ".");
  element("budgets-owner").value = entry.owner;
  element("budgets-owner-id").value = entry.id;
  await listBudgets();
}

async function addDefault() {
  const entry = newEntry(false);
  await call("POST", "/default-budgets", entry);
  say("Added a default " + entry.period + " budget for new " + entry.owner + " records.");
  await listDefaults();
}

async function listDefaults() {
  const answer = await call("GET", "/default-budgets");
  fill("defaults-table", [
    ["Owner kind", (item) => item.owner],
    ["Period", periodText],
    ["Limit", (item) => limitEditor(item, "/default-budgets/" + item.id, listDefaults)],
    ["", (item) => removeButton(item, "/default-budgets/" + item.id, listDefaults)],
  ], answer.items);
}

async function listRequests() {
  const kind = element("requests-kind").value;
  const id = element("requests-id").value.trim();
  const answer = await call("GET", "/requests?" + kind + "=" + encodeURIComponent(id));
  fill("requests-table", [
    ["Started", (item) => item.started_at],
    ["Request id", (item) => item.request_id],
    ["Model or tool", (item) => item.model || item.last_decision?.tool],
    ["Action", (item) => item.last_decision?.action],
    ["Outcome", (item) => item.outcome],
    ["Why", (item) => (item.last_decision ? item.last_decision.reason : item.gateway.reason)],
    ["Cost", (item) => (item.cost === null ? "not charged" : "$" + item.cost)],
  ], answer.items);
}

async function listDecisions() {
  const by = element("decisions-by").value;
  const id = element("decisions-request").value.trim();
  const answer = await call("GET", "/decisions?" + by + "=" + encodeURIComponent(id));
  fill("decisions-table", [
    ["Recorded", (item) => item.recorded_at],
    ["Request id", (item) => item.request_id],
    ["Check", (item) => item.point + (item.server ? " " + item.server : "")],
    ["Caller", (item) => item.user || item.team],
    ["Model or tool", (item) => item.model || item.tool],
    ["Action", (item) => item.action],
    ["Policy version", (item) => item.policy_version],
    ["Allowed", (item) => (item.allowed ? "yes" : "no")],
    ["Status", (item) => item.status],
    ["Reason", (item) => item.reason],
  ], answer.items);
}

async function listChanges() {
  const answer = await call("GET", "/changes");
  fill("changes-table", [
    ["Recorded", (item) => item.recorded_at],
    ["Admin", (item) => item.admin],
    ["Action", (item) => item.action],
    ["Target", (item) => item.target_kind + " " + item.target_id],
    ["Before", (item) => (item.before === null ? "" : JSON.stringify(item.before))],
    ["After", (item) => (item.after === null ? "" : JSON.stringify(item.after))],
  ], answer.items);
}

async function exportBudgets() {
  const file = await call("GET", "/export");
  element("budget-file").value = JSON.stringify(file, null, 2);
  say("Exported " + file.budgets.length + " budgets and " + file.defaults.length + " defaults.");
}

async function importBudgets() {
  const file = JSON.parse(element("budget-file").value);
  const done = await call("POST", "/import", file);
  say("Imported: " + done.budgets_created + " added, " + done.budgets_changed + " changed, " +
      done.budgets_unchanged + " unchanged" + (done.defaults_replaced ? ", defaults replaced." : "."));
}

document.addEventListener("DOMContentLoaded", () => {
  const on = (id, action) => element(id).addEventListener("click", () => attempt(action));
  element("sign-in-button").addEventListener("click", async () => {
    try {
      await signIn();
    } catch (error) {
      element("who").textContent = error.message;
    }
  });
  on("records-list", listRecords);
  on("budgets-list", listBudgets);
  on("new-budget", addBudget);
  on("new-default", addDefault);
  on("defaults-list", listDefaults);
  on("requests-list", listRequests);
  on("decisions-list", listDecisions);
  on("changes-list", listChanges);
  on("export", exportBudgets);
  on("import", importBudgets);
});
