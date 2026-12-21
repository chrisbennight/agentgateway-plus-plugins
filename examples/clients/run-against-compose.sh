#!/usr/bin/env bash
# Starts a fresh Compose stack with the example settings (.env.example), runs both client
# examples against it, and removes that stack with all its containers, networks, and volumes,
# whatever happens. If anything fails, it prints every service's recent log first. CI runs this.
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
  AGW_PLUS_GATEWAY_CONFIG COMPOSE_FILE COMPOSE_PROJECT_NAME COMPOSE_PROFILES \
  COMPOSE_ENV_FILES COMPOSE_PATH_SEPARATOR

compose() {
  # Port 0: Docker picks free ports; the environment wins over the environment file.
  AGW_PLUS_GATEWAY_PORT=0 AGW_PLUS_KEYCLOAK_PORT=0 AGW_PLUS_ADMIN_PORT=0 AGW_PLUS_ADMIN_PORT_2=0 \
    docker compose --project-directory "$root" --project-name "$project" \
    --file "${root}/compose.yaml" --env-file "${root}/.env.example" "$@"
}

# Set just before the stack is started, so the cleanup removes only a project this run made.
started=""

cleanup() {
  local status=$?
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
AGW_PLUS_ADMIN_PORT="$(published_port companion-1 9200)"
export AGW_PLUS_GATEWAY_PORT AGW_PLUS_KEYCLOAK_PORT AGW_PLUS_ADMIN_PORT

echo "== curl examples"
"${root}/examples/clients/curl-examples.sh"
echo "== Python examples"
python3 -I "${root}/examples/clients/python-examples.py"
echo "== both client examples passed"
