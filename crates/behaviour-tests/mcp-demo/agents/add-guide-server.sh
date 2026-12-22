#!/bin/sh
# Adds the server of the guide's section "4. Add a server" to the running MCP demo, with the
# entry and the policy exactly as examples/mcp/README.md prints them. Changes files in this checkout.
set -eu
cd "$(dirname "$0")/../../../.."

# The first block of the given language in that section, without the indentation of the list.
block() {
  awk -v start="^ *\`\`\`$1\$" '
    /^## 4\. / { section = 1 }
    section && !inside && $0 ~ start { inside = 1; next }
    inside && /^ *```$/ { exit }
    inside { sub(/^   /, ""); print }' examples/mcp/README.md
}

entry="$(mktemp)"
block yaml > "$entry"
grep -q 'name: learn' "$entry"
# After the last entry of `targets`, which ends where the next route begins.
awk -v entry="$entry" '
  /^- name: tool-calls$/ { while ((getline line < entry) > 0) print line }
  { print }' examples/mcp/gateway.yaml > "$entry.gateway"
cat "$entry.gateway" > examples/mcp/gateway.yaml
rm "$entry" "$entry.gateway"

block cedar > examples/cedar/policies/my-servers.cedar
grep -q 'McpServer::"learn"' examples/cedar/policies/my-servers.cedar

docker compose kill --signal SIGHUP cedar-pdp
docker compose --profile mcp restart agentgateway-mcp
docker compose --profile mcp up --wait
