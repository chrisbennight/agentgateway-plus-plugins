// Everyone who is signed in may use every tool of the docs MCP server.
@id("mcp-docs-everyone")
permit (
  principal,
  action in Action::"docs",
  resource == McpServer::"docs"
);

// Only the support team may use the tools of the tickets MCP server.
@id("mcp-tickets-support")
permit (
  principal in Team::"support",
  action in Action::"tickets",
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

// Security tickets (ids starting "SEC-") are never closed through the gateway, whoever asks. The
// condition reads the call's arguments, so support still sees the close tool in its tool list.
@id("mcp-tickets-keep-security-open")
forbid (
  principal,
  action == Action::"tickets/close",
  resource == McpServer::"tickets"
)
when { context.input.id like "SEC-*" };
