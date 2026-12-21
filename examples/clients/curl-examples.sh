#!/usr/bin/env bash
# Client requests against the Compose stack, with curl and jq. NOT FOR PRODUCTION: it signs in
# with the published demo passwords of examples/keycloak.
#
# Start the stack first (see "Quick start" in the README), then run:
#
#   examples/clients/curl-examples.sh
#
# Each step prints the HTTP status and the important part of the answer. The script stops with
# exit status 1 at the first answer that differs from what examples/clients/README.md describes.
# It never prints an access token.
#
# The stack's ports on 127.0.0.1 come from the same settings as in the environment file:
# AGW_PLUS_GATEWAY_PORT (3000), AGW_PLUS_KEYCLOAK_PORT (8080), and AGW_PLUS_ADMIN_PORT (9200).
set -euo pipefail

for tool in curl jq; do
  command -v "$tool" > /dev/null || { echo "FAILED: this script needs ${tool}" >&2; exit 1; }
done

gateway="http://127.0.0.1:${AGW_PLUS_GATEWAY_PORT:-3000}"
keycloak="http://127.0.0.1:${AGW_PLUS_KEYCLOAK_PORT:-8080}"
admin="http://127.0.0.1:${AGW_PLUS_ADMIN_PORT:-9200}"

# What the mock model servers always answer (examples/mock-model-server).
reply_text='Reply from the fake model server.'
embedding='[0.25,0.5,0.75]'
# The refusal for the budget of step 6.
budget_message="The user budget of \$0.00 per hour is used up."

# The last answer's body is kept here, so jq can read it. Sign-in answers, which hold tokens,
# go to a file of their own that is never printed.
work="$(mktemp -d)"
body="${work}/body"
sign_in_body="${work}/sign-in"

# Set once known, so the cleanup at exit can remove the budget of step 6.
erin=""
alice_id=""

fail() {
  echo "FAILED: $*" >&2
  if [[ -s "$body" ]]; then
    echo "the answer was:" >&2
    cat "$body" >&2
    echo >&2
  fi
  exit 1
}

# Signs in a demo user at Keycloak and prints the access token, for capture in a variable.
# The password goes to curl on standard input, not on the command line. A failure is reported
# with the HTTP status only: Keycloak's answer is never printed, because it may hold a token.
sign_in() {
  local user="$1" status
  status="$(printf '%s' "${user}-demo-password" | curl --silent --show-error \
    --output "$sign_in_body" --write-out '%{http_code}' \
    "${keycloak}/realms/agw-plus/protocol/openid-connect/token" \
    --data grant_type=password --data "client_id=${2:-agw-plus-demo-cli}" \
    --data-urlencode "username=${user}" --data-urlencode "password@-")"
  # Command substitutions do not stop at errors on their own, so each failure is checked here.
  if [[ "$status" != 200 ]]; then
    rm -f "$sign_in_body"
    echo "FAILED: sign-in of ${user}: expected HTTP 200, got ${status}" >&2
    exit 1
  fi
  if ! jq --exit-status --raw-output .access_token "$sign_in_body"; then
    rm -f "$sign_in_body"
    echo "FAILED: sign-in of ${user}: the answer has no access token" >&2
    exit 1
  fi
  rm -f "$sign_in_body"
}

# Sends a request with a bearer token and prints the HTTP status; the body goes to $body.
# Usage: send METHOD URL TOKEN [JSON-BODY]
# The token goes to curl through a file descriptor (`--header @file`), not on the command line,
# so other users of the machine cannot read it in the process list.
send() {
  local method="$1" url="$2" token="$3" data="${4-}"
  local extra=()
  if [[ -n "$data" ]]; then
    extra=(--header 'content-type: application/json' --data "$data")
  fi
  curl --silent --show-error --request "$method" --output "$body" --write-out '%{http_code}' \
    --header @<(printf 'authorization: Bearer %s\n' "$token") \
    ${extra[@]+"${extra[@]}"} "$url"
}

# Checks that a step got the expected HTTP status.
expect_status() {
  local what="$1" expected="$2" got="$3"
  [[ "$got" == "$expected" ]] || fail "${what}: expected HTTP ${expected}, got ${got}"
  echo "  HTTP ${got}"
}

# Prints a value from the answer, read with a jq filter, and fails unless it equals `expected`.
# Usage: show LABEL FILTER EXPECTED
show() {
  local label="$1" filter="$2" expected="$3" value
  value="$(jq --compact-output --raw-output "$filter" "$body")" \
    || fail "the answer has no ${label} (jq filter ${filter})"
  [[ "$value" == "$expected" ]] || fail "expected ${label} ${expected}, got ${value}"
  echo "  ${label}: ${value}"
}

# Removes every budget of $0 an hour that alice has: the kind step 6 adds. Run before the first
# chat and at exit, so a budget left behind by a run that stopped early (even one whose answer
# to the budget's creation was lost) cannot refuse alice's requests in the next run. Prints how
# many it removed.
remove_zero_budgets() {
  local status listed removed=0 id version
  status="$(send GET "${admin}/api/v1/budgets?owner=user&owner_id=$(jq --raw-input --raw-output @uri <<<"$alice_id")" "$erin")"
  [[ "$status" == 200 ]] || { echo "listing alice's budgets: HTTP ${status}" >&2; return 1; }
  listed="$(jq --raw-output '.items[]
    | select(.owner_id == $id and .period == "hour" and (.limit | tonumber) == 0)
    | "\(.id) \(.version)"' --arg id "$alice_id" "$body")" || return 1
  while read -r id version; do
    [[ -n "$id" ]] || continue
    status="$(send DELETE "${admin}/api/v1/budgets/${id}?version=${version}" "$erin")"
    [[ "$status" == 204 ]] || { echo "removing budget ${id}: HTTP ${status}" >&2; return 1; }
    removed=$((removed + 1))
  done <<<"$listed"
  echo "$removed"
}

# Approves the models the settings file imported, as an admin does once on a new deployment,
# whose settings file's models are imported pending; models others proposed are left pending.
# Then waits two seconds, in which every companion instance reads the approval. Prints how many
# it approved.
approve_pending() {
  local status listed approved=0 name version
  status="$(send GET "${admin}/api/v1/models?status=pending&limit=500" "$erin")"
  [[ "$status" == 200 ]] || { echo "listing the pending models: HTTP ${status}" >&2; return 1; }
  listed="$(jq --raw-output '.items[] | select(.proposed_by == "settings") | "\(.name | @uri) \(.version)"' "$body")" || return 1
  while read -r name version; do
    [[ -n "$name" ]] || continue
    status="$(send POST "${admin}/api/v1/models/${name}/approve" "$erin" "{\"version\": ${version}}")"
    [[ "$status" == 200 ]] || { echo "approving ${name}: HTTP ${status}" >&2; return 1; }
    approved=$((approved + 1))
  done <<<"$listed"
  if [[ "$approved" -gt 0 ]]; then
    sleep 2
  fi
  echo "$approved"
}

cleanup() {
  local status=$?
  if [[ -n "$erin" && -n "$alice_id" ]]; then
    remove_zero_budgets > /dev/null || {
      echo "could not remove alice's \$0 budget; remove it in the admin interface" >&2
      status=1
    }
  fi
  rm -rf "$work"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

chat='{"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]}'
embed='{"model": "general-embed", "input": "Hi"}'
infer='{"inputs": [{"name": "input-0", "shape": [3], "datatype": "FP32", "data": [1.5, 2.0, -0.25]}]}'

echo "1. alice and erin (an admin) sign in"
alice="$(sign_in alice)"
erin="$(sign_in erin agw-plus-admin-cli)"
echo "  signed in (the tokens are not shown)"
# A user's id is the token's issuer and subject, joined by '#'. The claims are the middle part of
# the token, in base64url; this reads them without checking the signature, only to name alice.
alice_id="$(jq --raw-input --raw-output --exit-status '
  split(".")[1] | gsub("-"; "+") | gsub("_"; "/")
  | . + ("=" * ((4 - length % 4) % 4)) | @base64d | fromjson | "\(.iss)#\(.sub)"' <<<"$alice")" \
  || fail "cannot read alice's id from her token"
removed="$(remove_zero_budgets)" || fail "cannot remove a \$0 budget an earlier run left"
echo "  \$0 budgets of alice left by an earlier run, removed: ${removed}"
approved="$(approve_pending)" || fail "cannot approve the models pending approval"
echo "  models pending approval, approved: ${approved}"

echo "2. alice chats with general-chat"
status="$(send POST "${gateway}/v1/chat/completions" "$alice" "$chat")"
expect_status "alice's chat" 200 "$status"
show reply '.choices[0].message.content' "$reply_text"

echo "3. alice embeds text with general-embed"
status="$(send POST "${gateway}/v1/embeddings" "$alice" "$embed")"
expect_status "alice's embedding" 200 "$status"
show embedding '.data[0].embedding' "$embedding"

echo "4. alice runs the KServe model fraud-detector"
status="$(send POST "${gateway}/v2/models/fraud-detector/infer" "$alice" "$infer")"
expect_status "alice's inference" 200 "$status"
show "fraud-score between 0 and 1" \
  '.outputs[] | select(.name == "fraud-score") | .data[0] | 0 < . and . < 1' true
show fraud-score '.outputs[] | select(.name == "fraud-score") | .data[0] * 1000 | round / 1000' 0.747

echo "5. dave (team support, not a researcher) is refused the KServe model"
dave="$(sign_in dave)"
status="$(send POST "${gateway}/v2/models/fraud-detector/infer" "$dave" "$infer")"
expect_status "dave's inference" 403 "$status"
show error '.error.type' forbidden
show message '.error.message' 'You may not use this model.'

echo "6. erin gives alice a budget of \$0 an hour; alice's next chat is refused"
new_budget="$(jq --null-input --compact-output --arg id "$alice_id" \
  '{owner: "user", id: $id, period: "hour", limit: "0"}')"
status="$(send POST "${admin}/api/v1/budgets" "$erin" "$new_budget")"
expect_status "erin adds the budget" 201 "$status"
show limit '.limit' 0.00
status="$(send POST "${gateway}/v1/chat/completions" "$alice" "$chat")"
expect_status "alice's chat over budget" 429 "$status"
show error '.error.type' budget_exceeded
show budget '.error.budget | "\(.owner) \(.period) \(.limit)"' "user hour \$0.00"
show "message naming the budget" ".error.message | startswith(\"${budget_message}\")" true
jq --raw-output '"  message: \(.error.message)"' "$body"

echo "7. erin removes the budget; alice may chat again"
removed="$(remove_zero_budgets)" || fail "cannot remove the budget"
[[ "$removed" == 1 ]] || fail "expected to remove 1 budget, removed ${removed}"
echo "  removed"
status="$(send POST "${gateway}/v1/chat/completions" "$alice" "$chat")"
expect_status "alice's chat after the budget is removed" 200 "$status"
show reply '.choices[0].message.content' "$reply_text"

echo "Every step gave the expected answer."
