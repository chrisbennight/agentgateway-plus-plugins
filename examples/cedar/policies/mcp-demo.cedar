// Policies for the servers of the MCP demo (examples/mcp/README.md). To let agents use a server you
// add, copy one of them and change the names.
//
// The policy service loads this file in every stack. The names start with `demo-` so that nothing
// here permits a server of yours.

// Everyone who is signed in may use every tool of the memory server.
@id("mcp-demo-memory-everyone")
permit (
  principal,
  action,
  resource == McpServer::"demo-memory"
);

// Everyone who is signed in may look things up in the public Terraform registry.
@id("mcp-demo-terraform-everyone")
permit (
  principal,
  action,
  resource == McpServer::"demo-terraform"
);

// Only the support team may read the shop database.
@id("mcp-demo-mongodb-support")
permit (
  principal in Team::"support",
  action,
  resource == McpServer::"demo-mongodb"
);
