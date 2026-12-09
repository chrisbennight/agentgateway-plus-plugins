#!/usr/bin/env bash
# Runs the ledger prototype measurements. See docs/ledger-prototype.md.
#
#   run.sh build        build the prototype image
#   run.sh throughput [config...]
#                       requests per second and latency, without and with the prototype;
#                       configs are files in gateway/ (default: baseline direct collector)
#   run.sh overspend [config:delay...]
#                       how far one user's spending goes over a small limit, with the model
#                       answering after `delay` ms (default: direct:0 direct:1000 collector:0)
#   run.sh restart [config...]
#                       restart Postgres under load (default: direct collector)
#   run.sh duplicates   send cost reports again and check nothing is charged twice
#   run.sh all          all of the above, in that order
#   run.sh compose ...  run docker compose with this setup's settings, for example `compose ps`
#   run.sh down         stop and remove everything this setup started
#
# Results are written as JSON to target/ledger-prototype/results/ in the repository.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../.." && pwd)"
export WORK_DIR="$root/target/ledger-prototype"
AGW_IMAGE="$(tr -d '[:space:]' < "$root/deploy/agentgateway.image")"
export AGW_IMAGE
export GATEWAY_CONFIG="${GATEWAY_CONFIG:-direct}"
export MODEL_DELAY_MS="${MODEL_DELAY_MS:-0}"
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

# Records the machine and its load next to the results, because the laptop is shared.
record_machine() {
  local label="$1"
  {
    echo "label: $label"
    echo "date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo "host load: $(uptime)"
    if command -v sysctl > /dev/null 2>&1; then
      echo "host cpu: $(sysctl -n machdep.cpu.brand_string 2> /dev/null || true), $(sysctl -n hw.ncpu 2> /dev/null || true) cores, $(( $(sysctl -n hw.memsize 2> /dev/null || echo 0) / 1073741824 )) GiB"
    fi
    echo "docker: $(docker info --format '{{.Name}} {{.OperatingSystem}}, {{.NCPU}} CPUs, {{.MemTotal}} bytes, server {{.ServerVersion}}')"
    echo "docker vm load: $(docker run --rm --entrypoint cat ledger-prototype-bench:local /proc/loadavg)"
    # How long one write-ahead log flush takes right now; every audit batch and charge waits for
    # one, so this bounds the checks' latency.
    local fsync_test
    fsync_test="$(compose exec -T postgres pg_test_fsync --secs-per-test 1 \
      --filename /tmp/pg_test_fsync.out || true)"
    echo "postgres fdatasync: $(grep -m 1 -E '^ +fdatasync' <<< "$fsync_test" | tr -s ' ')"
  } > "$results/$label.machine.txt"
}

# Starts a fresh stack with the given gateway configuration and empties the ledger.
start() {
  export GATEWAY_CONFIG="$1"
  compose down --volumes --remove-orphans > /dev/null 2>&1 || true
  compose up --detach --wait postgres ledger model collector
  compose up --detach gw1 gw2
  bench setup
  warm_up
}

# Runs load that is not measured, then a checkpoint, so Postgres has created and recycled its
# write-ahead log files as a long-running server would have. Without this, the first minute of a
# fresh database creates new 16 MB log files, and those writes stall commits for hundreds of
# milliseconds on this laptop.
warm_up() {
  bench load --label "warmup-$GATEWAY_CONFIG" --concurrency 32 --duration-secs 20 \
    --warmup-secs 0 > /dev/null
  compose exec -T postgres psql --username ledger --dbname ledger --command CHECKPOINT > /dev/null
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
  mkdir -p "$WORK_DIR/keys" "$results"
  if [ ! -f "$WORK_DIR/keys/jwks.json" ]; then
    bench keys --out /keys
  fi
}

build() {
  compose build ledger
}

# Arguments: gateway configurations to measure (default: baseline direct collector).
throughput() {
  local config concurrency label
  if [ "$#" -eq 0 ]; then set -- baseline direct collector; fi
  for config in "$@"; do
    start "$config"
    for concurrency in 1 16 64; do
      label="throughput-$config-c$concurrency"
      record_machine "$label"
      bench load --label "$label" --concurrency "$concurrency" --duration-secs 30 --warmup-secs 5 &
      local load_pid=$!
      # CPU use of each container in the middle of the measured period.
      sleep 20
      docker stats --no-stream --format '{{.Name}} {{.CPUPerc}}' \
        | grep ledger-prototype-bench > "$results/$label.cpu.txt" || true
      wait "$load_pid"
    done
  done
  compose down --volumes --remove-orphans
}

# Arguments: variants as <gateway configuration>:<model delay in ms>
# (default: direct:0 direct:1000 collector:0).
overspend() {
  local variant config delay label
  if [ "$#" -eq 0 ]; then set -- direct:0 direct:1000 collector:0; fi
  for variant in "$@"; do
    config="${variant%%:*}"
    delay="${variant##*:}"
    label="overspend-$config-delay$delay"
    export MODEL_DELAY_MS="$delay"
    # The overspend analysis needs each charge batch's transaction id and each check's snapshot.
    export MEASURE_OVERSPEND=true
    start "$config"
    record_machine "$label"
    bench overspend --label "$label" --runs 5 --concurrency 50 --limit 0.05
  done
  export MODEL_DELAY_MS=0 MEASURE_OVERSPEND=false
  compose down --volumes --remove-orphans
}

# Arguments: gateway configurations (default: direct collector).
restart() {
  local mode label
  if [ "$#" -eq 0 ]; then set -- direct collector; fi
  for mode in "$@"; do
    label="restart-$mode"
    start "$mode"
    record_machine "$label"
    # The totals before the measured run, so only its traffic is reconciled.
    bench totals --label "$label-before"
    bench load --label "$label" --concurrency 16 --duration-secs 40 --warmup-secs 0 \
      --bucket-ms 250 --ids-out "/results/$label-ids.txt" &
    local load_pid=$!
    sleep 10
    local requested_at
    requested_at="$(date +%s)"
    echo "restarting Postgres at $(date -u +%H:%M:%S)" | tee "$results/$label.restart.txt"
    compose restart postgres
    local restarted_at
    restarted_at="$(date +%s)"
    echo "Postgres restarted at $(date -u +%H:%M:%S)" | tee -a "$results/$label.restart.txt"
    wait "$load_pid"
    compose logs --no-color --timestamps postgres | grep -E "LOG: +(received fast shutdown|shutting down|database system is ready)" \
      >> "$results/$label.restart.txt" || true
    # Through the collector no report may be lost; sent directly, lost reports are allowed only if
    # comparing the ledger with agentgateway's cost counter finds exactly the gap.
    local reports=via-collector
    if [ "$mode" = direct ]; then reports=direct; fi
    # The verdict also needs the run to have overlapped the outage: successes before the restart,
    # refusals during it, and successes after it.
    bench verify --label "$label-verify" --ids "/results/$label-ids.txt" --reports "$reports" \
      --before "/results/$label-before.json" --load "/results/$label.json" \
      --restart-requested-at "$requested_at" --restarted-at "$restarted_at"
  done
  compose down --volumes --remove-orphans
}

duplicates() {
  start direct
  record_machine duplicates
  bench load --label duplicates-load --concurrency 16 --duration-secs 10 --warmup-secs 0 \
    --ids-out /results/duplicates-ids.txt
  bench verify --label duplicates-verify-before --ids /results/duplicates-ids.txt \
    --reports direct
  bench duplicates --label duplicates
  compose down --volumes --remove-orphans
}

case "${1:-}" in
  build) build ;;
  throughput) shift; ensure_keys; throughput "$@" ;;
  overspend) shift; ensure_keys; overspend "$@" ;;
  restart) shift; ensure_keys; restart "$@" ;;
  duplicates) ensure_keys; duplicates ;;
  all)
    build
    ensure_keys
    throughput
    overspend
    restart
    duplicates
    ;;
  compose) shift; compose "$@" ;;
  down) compose down --volumes --remove-orphans ;;
  *)
    sed -n '2,18p' "$0"
    exit 2
    ;;
esac
