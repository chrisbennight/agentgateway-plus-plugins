// Start with who may use a server. This is all a new server needs: everyone who is signed in may use
// every tool of the docs MCP server, including tools it adds later.
@id("mcp-docs-everyone")
permit (
  principal,
  action,
  resource == McpServer::"docs"
);

// Only the support team may use the tools of the tickets MCP server.
@id("mcp-tickets-support")
permit (
  principal in Team::"support",
  action,
  resource == McpServer::"tickets"
);

// Then name single tools. Nobody may delete a ticket, so nobody sees the delete tool.
@id("mcp-tickets-no-delete")
forbid (
  principal,
  action == Action::"tickets/delete",
  resource == McpServer::"tickets"
);

// An API key is in its team, so the policy above also permits the keys of support. This one permits
// a single key: the one named "ticket-digest" of the reports team may read tickets.
@id("mcp-tickets-read-ticket-digest")
permit (
  principal == User::"key:reports#ticket-digest",
  action == Action::"tickets/read",
  resource == McpServer::"tickets"
);

// Last, look at the arguments of a call. Security tickets (ids starting "SEC-") are never closed
// through the gateway, whoever asks. Support still sees the close tool in its tool list.
//
// A policy that reads an argument does not apply to a call without that argument. The tickets
// server refuses to close a ticket without an id, so nothing is missing here. The next policy shows
// how to require an argument.
@id("mcp-tickets-keep-security-open")
forbid (
  principal,
  action == Action::"tickets/close",
  resource == McpServer::"tickets"
)
when { context.input.id like "SEC-*" };

// Closing a ticket needs a reason. `has` requires the argument; without this policy, a call that
// leaves the reason out would pass.
@id("mcp-tickets-close-with-reason")
forbid (
  principal,
  action == Action::"tickets/close",
  resource == McpServer::"tickets"
)
unless { context.input has reason };
