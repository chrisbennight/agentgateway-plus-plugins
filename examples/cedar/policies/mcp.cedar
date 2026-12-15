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

// Security tickets (ids starting "SEC-") are never closed through the gateway, whoever asks. The
// condition reads the call's arguments, so support still sees the close tool in its tool list.
@id("mcp-tickets-keep-security-open")
forbid (
  principal,
  action == Action::"tickets/close",
  resource == McpServer::"tickets"
)
when { context.input.id like "SEC-*" };
