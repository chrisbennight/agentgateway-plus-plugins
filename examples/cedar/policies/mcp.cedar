// Everyone who is signed in may use every tool of the docs MCP server. A line like this is all a
// new server needs.
@id("mcp-docs-everyone")
permit (
  principal,
  action,
  resource in McpServer::"docs"
);

// Only the support team may use the tools of the tickets MCP server.
@id("mcp-tickets-support")
permit (
  principal in Team::"support",
  action,
  resource in McpServer::"tickets"
);

// One tool, by name: nobody deletes tickets, so nobody is shown the tool.
@id("mcp-tickets-no-delete")
forbid (
  principal,
  action,
  resource == McpTool::"tickets/delete"
);

// Advanced: a rule on an argument. Security tickets (ids starting "SEC-") are never closed through
// the gateway, whoever asks. The schema declares the argument `id` of this tool so that the rule
// can read it. Support still sees the tool in its tool list, because other tickets may be closed.
@id("mcp-tickets-keep-security-open")
forbid (
  principal,
  action == Action::"tickets/close",
  resource
)
when { context.input.id like "SEC-*" };
