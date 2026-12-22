// Policies for the servers of the MCP demo (examples/mcp/README.md). To let agents use a server you
// add, copy one of them and change the names.

// Everyone who is signed in may use every tool of the memory server.
@id("mcp-memory-everyone")
permit (
  principal,
  action,
  resource == McpServer::"memory"
);

// Everyone who is signed in may look things up in the public Terraform registry.
@id("mcp-terraform-everyone")
permit (
  principal,
  action,
  resource == McpServer::"terraform"
);

// Only the support team may read the shop database.
@id("mcp-mongodb-support")
permit (
  principal in Team::"support",
  action,
  resource == McpServer::"mongodb"
);
