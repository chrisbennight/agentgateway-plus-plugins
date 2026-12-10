#!/usr/bin/env bash
# Client requests against the Compose stack, with curl and jq. NOT FOR PRODUCTION: it signs in
# with the published demo passwords of examples/keycloak.
#
# Start the stack first (see "Run the stack" in the README), then run:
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

gateway="http://127.0.0.1:${AGW_PLUS_GATEWAY_PORT:-3000}"
keycloak="http://127.0.0.1:${AGW_PLUS_KEYCLOAK_PORT:-8080}"
admin="http://127.0.0.1:${AGW_PLUS_ADMIN_PORT:-9200}"

# The last answer's body is kept here, so jq can read it.
work="$(mktemp -d)"
body="${work}/body"

# Set while the zero budget of step 6 exists, so it is removed even if the script stops early.
zero_budget_id=""
zero_budget_version=""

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
# The password goes to curl on standard input, not on the command line.
sign_in() {
  local user="$1" status
  status="$(printf '%s' "${user}-demo-password" | curl --silent --show-error \
    --output "$body" --write-out '%{http_code}' \
    "${keycloak}/realms/agw-plus/protocol/openid-connect/token" \
    --data grant_type=password --data client_id=agw-plus-demo-cli \
    --data-urlencode "username=${user}" --data-urlencode "password@-")"
  # Keycloak's refusals name the problem and carry no token, so fail() may print them.
  [[ "$status" == 200 ]] || fail "sign-in of ${user}: expected HTTP 200, got ${status}"
  # Command substitutions do not stop at errors on their own, so each failure is checked here.
  jq --exit-status --raw-output .access_token "$body" || fail "sign-in of ${user}: no access token"
  # The answer holds the token: remove it now.
  rm -f "$body"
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

# Prints a value from the answer, read with a jq filter, and fails if it is missing or false.
show() {
  local label="$1" filter="$2" value
  value="$(jq --exit-status --compact-output --raw-output "$filter" "$body")" \
    || fail "the answer has no ${label} (jq filter ${filter})"
  echo "  ${label}: ${value}"
}

# Removes the zero budget if it is still there.
remove_zero_budget() {
  if [[ -n "$zero_budget_id" ]]; then
    local status
    status="$(send DELETE "${admin}/api/v1/budgets/${zero_budget_id}?version=${zero_budget_version}" "$erin")"
    if [[ "$status" != 204 ]]; then
      echo "could not remove alice's zero budget (HTTP ${status}); remove budget" \
        "${zero_budget_id} in the admin interface" >&2
      return 1
    fi
    zero_budget_id=""
  fi
}

cleanup() {
  local status=$?
  remove_zero_budget || status=1
  rm -rf "$work"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

chat='{"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]}'
embed='{"model": "general-embed", "input": "Hi"}'
infer='{"inputs": [{"name": "input-0", "shape": [3], "datatype": "FP32", "data": [1.5, 2.0, -0.25]}]}'

echo "1. alice signs in"
alice="$(sign_in alice)"
echo "  signed in (the token is not shown)"

echo "2. alice chats with general-chat"
status="$(send POST "${gateway}/v1/chat/completions" "$alice" "$chat")"
expect_status "alice's chat" 200 "$status"
show reply '.choices[0].message.content'

echo "3. alice embeds text with general-embed"
status="$(send POST "${gateway}/v1/embeddings" "$alice" "$embed")"
expect_status "alice's embedding" 200 "$status"
show embedding '.data[0].embedding | select(length > 0)'

echo "4. alice runs the KServe model fraud-detector"
status="$(send POST "${gateway}/v2/models/fraud-detector/infer" "$alice" "$infer")"
expect_status "alice's inference" 200 "$status"
show fraud-score '.outputs[] | select(.name == "fraud-score") | .data[0] | select(0 < . and . < 1)'

echo "5. dave (team support, not a researcher) is refused the KServe model"
dave="$(sign_in dave)"
status="$(send POST "${gateway}/v2/models/fraud-detector/infer" "$dave" "$infer")"
expect_status "dave's inference" 403 "$status"
show error '.error | select(.type == "forbidden") | .type'
show message '.error.message'

echo "6. erin (an admin) gives alice a budget of \$0 an hour; alice's next chat is refused"
erin="$(sign_in erin)"
# A user's id is the token's issuer and subject, joined by '#'. The claims are the middle part of
# the token, in base64url; this reads them without checking the signature, only to name alice.
alice_id="$(jq --raw-input --raw-output --exit-status '
  split(".")[1] | gsub("-"; "+") | gsub("_"; "/")
  | . + ("=" * ((4 - length % 4) % 4)) | @base64d | fromjson | "\(.iss)#\(.sub)"' <<<"$alice")"
new_budget="$(jq --null-input --compact-output --arg id "$alice_id" \
  '{owner: "user", id: $id, period: "hour", limit: "0"}')"
status="$(send POST "${admin}/api/v1/budgets" "$erin" "$new_budget")"
expect_status "erin adds the budget" 201 "$status"
zero_budget_id="$(jq --exit-status --raw-output .id "$body")"
zero_budget_version="$(jq --exit-status --raw-output .version "$body")"
show limit '.limit'
status="$(send POST "${gateway}/v1/chat/completions" "$alice" "$chat")"
expect_status "alice's chat over budget" 429 "$status"
show error '.error | select(.type == "budget_exceeded") | .type'
show message '.error.message'

echo "7. erin removes the budget; alice may chat again"
status="$(send DELETE "${admin}/api/v1/budgets/${zero_budget_id}?version=${zero_budget_version}" "$erin")"
expect_status "erin removes the budget" 204 "$status"
zero_budget_id=""
status="$(send POST "${gateway}/v1/chat/completions" "$alice" "$chat")"
expect_status "alice's chat after the budget is removed" 200 "$status"
show reply '.choices[0].message.content'

echo "Every step gave the expected answer."
