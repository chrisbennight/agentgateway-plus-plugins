#!/usr/bin/env bash
# Measures how much time the companion service's checks add under load. See the companion
# service's README for the results.
#
#   run.sh build                  build the companion, policy service, and measurement tool images
#   run.sh throughput [config...] requests per second and latency at 1, 16, and 64 concurrent
#                                 requests; configs are baseline (no checks), companion (both
#                                 checks, policy allows every signed-in caller), and cedar (both
#                                 checks, each asking the Cedar policy service)
#                                 (default: baseline companion). Callers sign in with access
#                                 tokens; companion-keys and cedar-keys are companion and cedar
#                                 with API keys instead
#   run.sh compose ...            run docker compose with this setup's settings
#   run.sh down                   stop and remove everything this setup started
#
# Results are written as JSON to target/companion-bench/results/ in the repository.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../.." && pwd)"
export WORK_DIR="$root/target/companion-bench"
AGW_IMAGE="$(tr -d '[:space:]' < "$root/deploy/agentgateway.image")"
export AGW_IMAGE
export GATEWAY_CONFIG="${GATEWAY_CONFIG:-companion}"
export COMPANION_CONFIG="${COMPANION_CONFIG:-companion}"
# The load generator runs as the user running this script, who owns the key and result
# directories it writes into.
BENCH_USER="$(id -u):$(id -g)"
export BENCH_USER
results="$WORK_DIR/results"
mkdir -p "$WORK_DIR/keys" "$results"

compose() {
  docker compose --file "$here/compose.yaml" "$@"
}

bench() {
  compose run --rm --no-deps bench "$@"
}

psql_run() {
  compose exec -T postgres psql --username companion --dbname companion --quiet \
    --no-align --tuples-only --command "$1"
}

# Records the machine and its load next to the results, because the laptop is shared.
record_machine() {
  local label="$1"
  {
    echo "label: $label"
    echo "date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo "host load: $(uptime)"
    if command -v sysctl > /dev/null 2>&1; then
      echo "host cpu: $(sysctl -n machdep.cpu.brand_string 2> /dev/null || true), $(sysctl -n hw.ncpu 2> /dev/null || true) cores"
    fi
    echo "docker: $(docker info --format '{{.Name}} {{.OperatingSystem}}, {{.NCPU}} CPUs, {{.MemTotal}} bytes, server {{.ServerVersion}}')"
    echo "docker vm load: $(compose exec -T postgres cat /proc/loadavg)"
    # How long one write-ahead log flush takes right now; every audit batch waits for one.
    local fsync_test
    fsync_test="$(compose exec -T postgres pg_test_fsync --secs-per-test 1 \
      --filename /tmp/pg_test_fsync.out || true)"
    echo "postgres fdatasync: $(grep -m 1 -E '^ +fdatasync' <<< "$fsync_test" | tr -s ' ')"
  } > "$results/$label.machine.txt"
}

# Gives every benchmark user, team, and organization an hourly and a weekly budget that is never
# reached, so each server check reads 6 budgets. The users, teams, and organizations are those
# of the load generator: user i is in team i % 50, and team t in organization t % 5.
create_budgets() {
  psql_run "
    INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos)
    SELECT kind, id, period, 1000000000000000
    FROM (
      SELECT 'user', 'http://ledger-bench#user-' || i FROM generate_series(0, 999) AS i
      UNION ALL SELECT 'team', 'team-' || i FROM generate_series(0, 49) AS i
      UNION ALL SELECT 'org', 'org-' || i FROM generate_series(0, 4) AS i
    ) AS owners (kind, id)
    CROSS JOIN (VALUES ('hour'), ('week')) AS periods (period);
    -- Only the budgets have rows yet. Analysing the empty usage table too would record it as
    -- empty, and Postgres would then plan the budget read as a full scan until the next
    -- automatic analysis.
    ANALYZE budgets;"
}

# Starts a fresh stack for one measured configuration.
start() {
  case "${1%-keys}" in
    baseline) export GATEWAY_CONFIG=baseline COMPANION_CONFIG=companion ;;
    companion) export GATEWAY_CONFIG=companion COMPANION_CONFIG=companion ;;
    cedar) export GATEWAY_CONFIG=companion COMPANION_CONFIG=companion-cedar ;;
    *) echo "unknown configuration: $1" >&2; exit 2 ;;
  esac
  case "$1" in
    baseline-keys) echo "the baseline has no checks, so it takes no API keys" >&2; exit 2 ;;
    *-keys) credential=(--credential api-key --database postgres://companion@postgres:5432/companion) ;;
    *) credential=(--credential token) ;;
  esac
  compose down --volumes --remove-orphans > /dev/null 2>&1 || true
  compose up --detach --wait postgres cedar-pdp companion model
  compose up --detach gw1 gw2
  create_budgets
  approve_models
  warm_up
}

# A new database imports the settings file's models pending an admin's approval; approves them
# as an admin would, and saves the bench model's price ($1 and $2 per million input and output
# tokens, so each request costs a tenth of a cent), then waits for the companion to read the
# changes (it polls every 500 ms) and for the price to take effect.
approve_models() {
  psql_run "UPDATE models SET status = 'approved', version = version + 1
              WHERE status = 'pending';
            INSERT INTO data_revisions (area, revision) VALUES ('registry', 1)
              ON CONFLICT (area) DO UPDATE SET revision = data_revisions.revision + 1;
            INSERT INTO provider_routes (model, server_label, upstream_provider, upstream_model)
              VALUES ('bench-model', 'bench-server', 'custom', 'bench-model')
              ON CONFLICT (model, server_label) DO NOTHING;
            WITH version AS (
              INSERT INTO price_versions (route_id, effective_at, saved_at, set_by, set_by_kind,
                                          source_kind)
              SELECT id, now() + interval '2 seconds', now(), 'bench', 'person', 'person'
              FROM provider_routes WHERE model = 'bench-model' AND server_label = 'bench-server'
              RETURNING id)
            INSERT INTO price_rates (version_id, rate_kind, rate)
              SELECT version.id, rate.kind, rate.rate
              FROM version, (VALUES ('input_text', 1::numeric), ('output', 2::numeric))
                AS rate(kind, rate);
            INSERT INTO data_revisions (area, revision) VALUES ('prices', 1)
              ON CONFLICT (area) DO UPDATE SET revision = data_revisions.revision + 1;" > /dev/null
  sleep 3
}

# Runs load that is not measured, then a checkpoint, so Postgres has created and recycled its
# write-ahead log files as a long-running server would have.
warm_up() {
  bench load --label "warmup-$GATEWAY_CONFIG-$COMPANION_CONFIG" --concurrency 32 --duration-secs 20 \
    --warmup-secs 0 "${credential[@]}" > /dev/null
  psql_run CHECKPOINT > /dev/null
}

# Refuses to run an agentgateway image that its release workflow did not sign for this exact
# version, as CI does. Without cosign, it stops unless SKIP_SIGNATURE_CHECK=1 is set, and says so.
verify_signature() {
  case "$AGW_IMAGE" in
    *@sha256:*) ;;
    *) echo "deploy/agentgateway.image must pin a digest" >&2; exit 1 ;;
  esac
  local version="${AGW_IMAGE%@*}"
  version="${version##*:}"
  case "$version" in
    v[0-9]*) ;;
    *) echo "deploy/agentgateway.image must name a release tag, such as :v1.8.1" >&2; exit 1 ;;
  esac
  if ! command -v cosign > /dev/null 2>&1; then
    if [ "${SKIP_SIGNATURE_CHECK:-}" = 1 ]; then
      echo "WARNING: cosign is not installed; NOT verifying the signature of $AGW_IMAGE" \
        "(SKIP_SIGNATURE_CHECK=1)" >&2
      return
    fi
    echo "cosign is needed to verify $AGW_IMAGE; install it, or set SKIP_SIGNATURE_CHECK=1" >&2
    exit 1
  fi
  cosign verify "$AGW_IMAGE" \
    --certificate-identity "https://github.com/agentgateway/agentgateway/.github/workflows/release.yml@refs/tags/${version}" \
    --certificate-oidc-issuer https://token.actions.githubusercontent.com > /dev/null
  echo "verified the signature of $AGW_IMAGE"
}

ensure_keys() {
  verify_signature
  if [ ! -f "$WORK_DIR/keys/jwks.json" ]; then
    bench keys
  fi
}

# Saves the companion service's metrics to $results/$1.
save_metrics() {
  compose exec -T postgres wget -q -O - http://companion:9100/metrics > "$results/$1"
}

# Prints, for each check point, how many checks the service answered between two saved metrics
# files and their median and slowest 1% time, read from the check duration histogram. Within a
# bucket the time is interpolated linearly, so the figures are only as fine as the buckets.
check_times() {
  awk '
    /^companion_check_duration_seconds_bucket/ {
      match($0, /le="[^"]*"/); le = substr($0, RSTART + 4, RLENGTH - 5)
      match($0, /point="[^"]*"/); point = substr($0, RSTART + 7, RLENGTH - 8)
      key = point SUBSEP le
      if (FILENAME == ARGV[1]) { before[key] = $NF } else { after[key] = $NF; points[point] = 1; les[le] = 1 }
    }
    END {
      n = 0
      for (le in les) if (le != "+Inf") bounds[++n] = le + 0
      for (i = 1; i <= n; i++) for (j = i + 1; j <= n; j++) if (bounds[j] < bounds[i]) { t = bounds[i]; bounds[i] = bounds[j]; bounds[j] = t }
      for (point in points) {
        total = after[point SUBSEP "+Inf"] - before[point SUBSEP "+Inf"]
        printf "%s check: %d checks", point, total
        split("0.5 0.99", quantiles, " ")
        for (q = 1; q <= 2; q++) {
          target = quantiles[q] * total; previous = 0; lower = 0; value = "over " bounds[n] * 1000 " ms"
          for (i = 1; i <= n; i++) {
            le = bounds[i]
            for (name in les) if (name + 0 == le && name != "+Inf") key = point SUBSEP name
            count = after[key] - before[key]
            if (count >= target) {
              width = count - previous
              fraction = width > 0 ? (target - previous) / width : 0
              value = sprintf("%.2f ms", (lower + fraction * (le - lower)) * 1000)
              break
            }
            previous = count; lower = le
          }
          printf ", %s %s", (q == 1 ? "median" : "99th percentile"), value
        }
        printf "\n"
      }
    }' "$1" "$2"
}

build() {
  compose build companion cedar-pdp model
}

# Arguments: gateway configurations to measure (default: baseline companion).
throughput() {
  local config concurrency label
  if [ "$#" -eq 0 ]; then set -- baseline companion; fi
  for config in "$@"; do
    start "$config"
    for concurrency in 1 16 64; do
      label="throughput-$config-c$concurrency"
      record_machine "$label"
      if [ "$config" != baseline ]; then
        # Saved after the load's own 5-second warm-up, so the times cover the measured period.
        ( sleep 5 && save_metrics "$label.metrics-before.txt" ) &
      fi
      bench load --label "$label" --concurrency "$concurrency" --duration-secs 30 --warmup-secs 5 \
        "${credential[@]}" &
      local load_pid=$!
      # CPU use of each container in the middle of the measured period.
      sleep 20
      docker stats --no-stream --format '{{.Name}} {{.CPUPerc}}' \
        | grep companion-bench > "$results/$label.cpu.txt" || true
      wait "$load_pid"
      if [ "$config" != baseline ]; then
        wait
        save_metrics "$label.metrics-after.txt"
        check_times "$results/$label.metrics-before.txt" "$results/$label.metrics-after.txt" \
          | tee "$results/$label.check-times.txt"
      fi
    done
    if [ "$config" != baseline ]; then
      # What the companion service decided and counted, to show any refusals it caused.
      psql_run "SELECT point, allowed, status, count(*) FROM audit_log GROUP BY 1, 2, 3 ORDER BY 1, 2, 3" \
        > "$results/throughput-$config.decisions.txt"
      compose exec -T postgres wget -q -O - http://companion:9100/metrics \
        | grep -E '^companion_(checks_total|stage_errors_total|audit_records_total|cost_report)' \
        > "$results/throughput-$config.metrics.txt" || true
    fi
  done
  compose down --volumes --remove-orphans
}

case "${1:-}" in
  build) build ;;
  throughput) shift; ensure_keys; throughput "$@" ;;
  compose) shift; compose "$@" ;;
  down) compose down --volumes --remove-orphans ;;
  *)
    sed -n '2,12p' "$0"
    exit 2
    ;;
esac
