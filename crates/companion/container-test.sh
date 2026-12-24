#!/usr/bin/env bash
# Starts the companion service image with Postgres, waits until the container reports healthy,
# restarts it on the same database (its migrations must be safe to run again), and waits until it
# is healthy again. Then starts it without a settings file, with environment variables only, and
# creates a model group with a new admin key. Removes everything it started.
#
#   crates/companion/container-test.sh IMAGE
set -euo pipefail

image="${1:?usage: container-test.sh IMAGE}"
root="$(cd "$(dirname "$0")/../.." && pwd)"
postgres_image="$(tr -d '[:space:]' < "$root/deploy/postgres-test.image")"
name="companion-container-test-$$"
settings="$(mktemp -d)"

cleanup() {
  docker rm --force --volumes "$name" "$name-variables" "$name-postgres" > /dev/null 2>&1 || true
  docker network rm "$name" > /dev/null 2>&1 || true
  rm -rf "$settings"
}
trap cleanup EXIT

# Waits until the health check of the container $1 passes, or fails after 90 seconds.
wait_until_healthy() {
  local status
  for _ in $(seq 90); do
    status="$(docker inspect --format '{{.State.Health.Status}}' "$1")"
    if [ "$status" = healthy ]; then
      return 0
    fi
    sleep 1
  done
  echo "the companion container did not become healthy (last status: $status)" >&2
  docker logs "$1" >&2 || true
  return 1
}

docker network create "$name" > /dev/null
# No password: the database is reachable only on this private network and holds only test data.
docker run --detach --name "$name-postgres" --network "$name" --network-alias postgres \
  --env POSTGRES_HOST_AUTH_METHOD=trust --env POSTGRES_USER=companion \
  --env POSTGRES_DB=companion "$postgres_image" > /dev/null

cat > "$settings/companion.toml" <<'SETTINGS'
[listen]
checks = "0.0.0.0:9000"
cost_reports = "0.0.0.0:4317"
http = "0.0.0.0:9100"

[database]
url = "postgres://companion@postgres:5432/companion"

[model_groups]
group-a = ["model-a"]

[policy]
kind = "allow-signed-in"
SETTINGS
# The directory is copied with its own mode, and the service runs as an unprivileged user.
chmod 0755 "$settings"
chmod 0644 "$settings/companion.toml"

# The settings are copied in rather than mounted, because Docker on macOS can mount only some
# host directories.
docker create --name "$name" --network "$name" "$image" > /dev/null
docker cp "$settings/." "$name:/etc/companion"
docker start "$name" > /dev/null
wait_until_healthy "$name"
echo "the companion container is healthy"

# Every migration in the source tree, as the service logs them: "1, 2, 3". The image must hold
# all of them, so a stale image built from older sources fails here.
migrations="$(find "$root/crates/companion/src/migrations" -name '*.sql' -exec basename {} \; \
  | sed -E -n 's/^0*([0-9]+)_.*\.sql$/\1/p' | sort -n | paste -sd, - | sed 's/,/, /g')"
# The logs are read in full first: with pipefail, grep -q stopping early would fail docker logs.
logs="$(docker logs "$name" 2>&1)"
if ! grep -qF "applied=[$migrations] already_applied=[]" <<<"$logs"; then
  echo "the first start should apply every migration: $migrations" >&2
  docker logs "$name" >&2
  exit 1
fi

docker restart "$name" > /dev/null
wait_until_healthy "$name"
# The logs are read in full first: with pipefail, grep -q stopping early would fail docker logs.
logs="$(docker logs "$name" 2>&1)"
if ! grep -qF "applied=[] already_applied=[$migrations]" <<<"$logs"; then
  echo "after a restart every migration should already be applied: $migrations" >&2
  docker logs "$name" >&2
  exit 1
fi
echo "the companion container is healthy again after a restart, with nothing left to migrate"

# Without a settings file: the database, the admin interface's address, and addresses that reach
# outside the container.
docker exec "$name-postgres" createdb --username companion variables_only
docker run --detach --name "$name-variables" --network "$name" --publish 127.0.0.1::9200 \
  --env COMPANION_DATABASE_URL=postgres://companion@postgres:5432/variables_only \
  --env COMPANION_ADMIN_RESOURCE=http://localhost:9200 \
  --env COMPANION_ADMIN_LISTEN=0.0.0.0:9200 \
  --env COMPANION_LISTEN_HTTP=0.0.0.0:9100 "$image" > /dev/null
wait_until_healthy "$name-variables"
key="$(docker exec "$name-variables" /usr/local/bin/companion --create-admin-key)"
admin="$(docker port "$name-variables" 9200/tcp | head -n 1)"
# The key goes to curl on standard input, so it is in no process's arguments.
printf 'Authorization: Bearer %s\n' "$key" | curl --silent --show-error --fail-with-body \
  --header @- --header 'Content-Type: application/json' --data '{"name":"group-a"}' \
  "http://$admin/api/v1/model-groups" > /dev/null
echo "the companion container runs with environment variables only, and an admin key made a model group"
