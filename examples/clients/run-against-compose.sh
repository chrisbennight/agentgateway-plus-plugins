#!/usr/bin/env bash
# Starts a fresh Compose stack with the example settings (.env.example) and the MCP demo, runs both
# client examples and the MCP demo's client against it, and removes that stack with all its
# containers, networks, and volumes, whatever happens. If anything fails, it prints every service's
# recent log first. CI runs this. It needs Python 3.10 or later.
#
#   examples/clients/run-against-compose.sh
#
# Each run starts a Compose project of its own, named agw-plus-client-examples- and a random
# suffix, on free ports of 127.0.0.1, and removes only that project: a stack you are already
# running (the project agw-plus), another run of this script, and their ports are not touched.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
suffix="$(od -An -N6 -tx1 /dev/urandom | tr -d ' \n')"
project="agw-plus-client-examples-${suffix}"
# A safeguard: the name above can never be the main stack's, which this script must not remove.
[[ "$project" != agw-plus ]] || { echo "refusing to use the project name agw-plus" >&2; exit 1; }

# Settings that would change which stack Compose starts, or with what, are taken from
# .env.example and compose.yaml only.
unset POSTGRES_PASSWORD KEYCLOAK_ADMIN_PASSWORD TOKEN_EXCHANGE_CLIENT_SECRET DASHBOARD_CLIENT_SECRET \
  AGW_PLUS_GATEWAY_CONFIG AGW_PLUS_MCP_GATEWAY_CONFIG COMPOSE_FILE COMPOSE_PROJECT_NAME COMPOSE_PROFILES \
  COMPOSE_ENV_FILES COMPOSE_PATH_SEPARATOR

compose() {
  # Port 0: Docker picks free ports; the environment wins over the environment file.
  AGW_PLUS_GATEWAY_PORT=0 AGW_PLUS_KEYCLOAK_PORT=0 AGW_PLUS_ADMIN_PORT=0 AGW_PLUS_MCP_PORT=0 \
    docker compose --project-directory "$root" --project-name "$project" \
    --file "${root}/compose.yaml" --env-file "${root}/.env.example" --profile mcp "$@"
}

# Set just before the stack is started, so the cleanup removes only a project this run made.
started=""
scratch="$(mktemp -d)"

cleanup() {
  local status=$?
  rm -rf "$scratch"
  if [[ -n "$started" ]]; then
    if [[ "$status" -ne 0 ]]; then
      echo "the client examples failed (exit status ${status}); the services' logs follow" >&2
      # Failing to read the logs must not stop the stack being removed.
      compose logs --no-color --tail 200 >&2 || echo "could not read the logs" >&2
    fi
    compose down --volumes --remove-orphans || status=1
  fi
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

echo "== starting the stack as Compose project ${project}"
started=yes
compose up --detach --wait --wait-timeout 600

# The host port Docker published for a service's container port.
published_port() {
  local address
  address="$(compose port "$1" "$2")"
  [[ "$address" == 127.0.0.1:* ]] || { echo "unexpected address for $1: ${address}" >&2; return 1; }
  echo "${address##*:}"
}
AGW_PLUS_GATEWAY_PORT="$(published_port agentgateway 3000)"
AGW_PLUS_KEYCLOAK_PORT="$(published_port keycloak 8080)"
AGW_PLUS_ADMIN_PORT="$(published_port agentgateway 9200)"
export AGW_PLUS_GATEWAY_PORT AGW_PLUS_KEYCLOAK_PORT AGW_PLUS_ADMIN_PORT

echo "== curl examples"
"${root}/examples/clients/curl-examples.sh"
echo "== Python examples"
python3 -I "${root}/examples/clients/python-examples.py"

echo "== MCP demo"
AGW_PLUS_MCP_PORT="$(published_port agentgateway-mcp 3000)"
python3 -m venv "${scratch}/venv"
"${scratch}/venv/bin/pip" install --quiet --disable-pip-version-check \
  "$(grep --only-matching --max-count=1 'mcp==[0-9.]*' "${root}/examples/mcp/connect.py")"
# An admin creates an API key that may use tools, as examples/mcp/README.md describes. The secret
# and erin's token are only in variables and never printed.
token="$(curl --silent --show-error --fail \
  "http://127.0.0.1:${AGW_PLUS_KEYCLOAK_PORT}/realms/agw-plus/protocol/openid-connect/token" \
  --data grant_type=password --data client_id=agw-plus-admin-cli \
  --data username=erin --data password=erin-demo-password | jq --exit-status --raw-output .access_token)"
key="$(curl --silent --show-error --fail "http://127.0.0.1:${AGW_PLUS_ADMIN_PORT}/api/v1/keys" \
  --header @<(printf 'authorization: Bearer %s\n' "$token") \
  --data '{"name": "demo-agent", "team": "support", "tool_access": true}' | jq --exit-status --raw-output .secret)"
# The last call asks the public Terraform registry. Neither its answer nor a failure to get one
# decides the result, so the exit status is only reported.
"${scratch}/venv/bin/python" "${root}/examples/mcp/connect.py" --key "$key" \
  --url "http://127.0.0.1:${AGW_PLUS_MCP_PORT}/mcp" > "${scratch}/mcp.txt" \
  || echo "the MCP demo's client ended with an error" >&2
cat "${scratch}/mcp.txt"

# Fails unless the client's output has this text in the answer of this tool.
answer_has() {
  awk -v tool="$1: " '/^demo-/ { shown = index($0, tool) == 1 } shown' "${scratch}/mcp.txt" \
    | grep --fixed-strings "$2" > /dev/null \
    || { echo "the answer of $1 does not have: $2" >&2; return 1; }
}
# The client says so when a server's tool is missing from the list.
if grep "not in your list" "${scratch}/mcp.txt" >&2; then exit 1; fi
grep --fixed-strings "Connected with protocol 2026-07-28." "${scratch}/mcp.txt" > /dev/null \
  || { echo "the MCP demo's client did not connect with protocol 2026-07-28" >&2; exit 1; }
answer_has demo-memory_read_graph "likes tea"
answer_has demo-mongodb_find "resulted in 3 documents"
for item in desk chair shelf; do
  answer_has demo-mongodb_find "\"item\":\"${item}\""
done
echo "== the client examples and the MCP demo passed"
