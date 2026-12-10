#!/usr/bin/env bash
# Starts a fresh Compose stack with the example settings (.env.example), runs both client
# examples against it, and removes the stack with all its containers, networks, and volumes,
# whatever happens. If anything fails, it prints every service's recent log first. CI runs this.
#
#   examples/clients/run-against-compose.sh
#
# The stack runs as its own Compose project (agw-plus-client-examples, or
# AGW_PLUS_EXAMPLES_PROJECT) on free ports of 127.0.0.1, so a stack you are already running, and
# its ports, are not touched.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
project="${AGW_PLUS_EXAMPLES_PROJECT:-agw-plus-client-examples}"

# Settings that would change which stack Compose starts, or with what, are taken from
# .env.example only.
unset POSTGRES_PASSWORD KEYCLOAK_ADMIN_PASSWORD KEYCLOAK_GATEWAY_CLIENT_SECRET \
  AGW_PLUS_GATEWAY_CONFIG COMPOSE_FILE COMPOSE_PROJECT_NAME COMPOSE_PROFILES COMPOSE_ENV_FILES \
  COMPOSE_PATH_SEPARATOR

compose() {
  # Port 0: Docker picks free ports; the environment wins over the environment file.
  AGW_PLUS_GATEWAY_PORT=0 AGW_PLUS_KEYCLOAK_PORT=0 AGW_PLUS_ADMIN_PORT=0 \
    docker compose --project-directory "$root" --project-name "$project" \
    --file "${root}/compose.yaml" --env-file "${root}/.env.example" "$@"
}

cleanup() {
  local status=$?
  if [[ "$status" -ne 0 ]]; then
    echo "the client examples failed (exit status ${status}); the services' logs follow" >&2
    # Failing to read the logs must not stop the stack being removed.
    compose logs --no-color --tail 200 >&2 || echo "could not read the logs" >&2
  fi
  compose down --volumes --remove-orphans || status=1
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# Start from a clean state, whatever an earlier interrupted run left.
compose down --volumes --remove-orphans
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
AGW_PLUS_ADMIN_PORT="$(published_port companion 9200)"
export AGW_PLUS_GATEWAY_PORT AGW_PLUS_KEYCLOAK_PORT AGW_PLUS_ADMIN_PORT

echo "== curl examples"
"${root}/examples/clients/curl-examples.sh"
echo "== Python examples"
python3 -I "${root}/examples/clients/python-examples.py"
echo "== both client examples passed"
