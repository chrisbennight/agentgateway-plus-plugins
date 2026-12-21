#!/usr/bin/env python3
"""Client requests against the Compose stack, in Python with the standard library only.

NOT FOR PRODUCTION: it signs in with the published demo passwords of examples/keycloak.

Start the stack first (see "Quick start" in the README), then run:

    python3 examples/clients/python-examples.py

Each step prints the HTTP status and the important part of the answer. The script stops with
exit status 1 at the first answer that differs from what examples/clients/README.md describes.
It never prints an access token.

The stack's ports on 127.0.0.1 come from the same settings as in the environment file:
AGW_PLUS_GATEWAY_PORT (3000), AGW_PLUS_KEYCLOAK_PORT (8080), and AGW_PLUS_ADMIN_PORT (9200).
"""

import base64
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from decimal import Decimal

GATEWAY = f"http://127.0.0.1:{os.environ.get('AGW_PLUS_GATEWAY_PORT', '3000')}"
KEYCLOAK = f"http://127.0.0.1:{os.environ.get('AGW_PLUS_KEYCLOAK_PORT', '8080')}"
ADMIN = f"http://127.0.0.1:{os.environ.get('AGW_PLUS_ADMIN_PORT', '9200')}"

CHAT = {"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]}
EMBED = {"model": "general-embed", "input": "Hi"}
INFER = {
    "inputs": [{"name": "input-0", "shape": [3], "datatype": "FP32", "data": [1.5, 2.0, -0.25]}]
}


# What the mock model servers always answer (examples/mock-model-server).
REPLY_TEXT = "Reply from the fake model server."
EMBEDDING = [0.25, 0.5, 0.75]
# The refusal for the budget of step 6.
BUDGET_MESSAGE = "The user budget of $0.00 per hour is used up."


class StepFailed(Exception):
    """An answer differs from what the README describes."""


def request(method, url, token=None, body=None, form=None):
    """Sends a request and returns the HTTP status and the JSON body (None if empty)."""
    headers = {}
    data = None
    if token is not None:
        headers["authorization"] = f"Bearer {token}"
    if body is not None:
        headers["content-type"] = "application/json"
        data = json.dumps(body).encode()
    if form is not None:
        headers["content-type"] = "application/x-www-form-urlencoded"
        data = urllib.parse.urlencode(form).encode()
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=30) as response:
            status, text = response.status, response.read()
    except urllib.error.HTTPError as error:
        # A refusal is an answer like any other here; the caller checks the status.
        status, text = error.code, error.read()
    if not text:
        return status, None
    try:
        return status, json.loads(text)
    except ValueError:
        return status, text.decode(errors="replace")


def expect(what, status, answer, expected):
    """Checks that a step got the expected HTTP status, and prints it."""
    if status != expected:
        raise StepFailed(f"{what}: expected HTTP {expected}, got {status}; the answer was {answer}")
    print(f"  HTTP {status}")


def show(label, value, expected):
    """Prints a value from an answer, or fails unless it equals `expected`."""
    if value != expected:
        raise StepFailed(f"expected {label} {expected!r}, got {value!r}")
    print(f"  {label}: {json.dumps(value) if not isinstance(value, str) else value}")


def sign_in(user, client_id="agw-plus-demo-cli"):
    """Signs in a demo user at Keycloak and returns the access token."""
    status, answer = request(
        "POST",
        f"{KEYCLOAK}/realms/agw-plus/protocol/openid-connect/token",
        form={
            "grant_type": "password",
            "client_id": client_id,
            "username": user,
            "password": f"{user}-demo-password",
        },
    )
    # Keycloak's refusals name the problem and carry no token, so they may be printed.
    if status != 200 or not isinstance(answer, dict) or "access_token" not in answer:
        raise StepFailed(f"sign-in of {user}: HTTP {status}, {answer}")
    return answer["access_token"]


def user_id(token):
    """A user's id in the companion service: the token's issuer and subject, joined by '#'.

    The claims are the middle part of the token, in base64url; this reads them without checking
    the signature, only to name the user.
    """
    claims = token.split(".")[1]
    claims += "=" * (-len(claims) % 4)
    decoded = json.loads(base64.urlsafe_b64decode(claims))
    return f"{decoded['iss']}#{decoded['sub']}"


def remove_zero_budgets(erin, alice_id):
    """Removes every budget of $0 an hour that alice has: the kind step 6 adds.

    Run before the first chat and at the end, so a budget left behind by a run that stopped
    early (even one whose answer to the budget's creation was lost) cannot refuse alice's
    requests in the next run. Returns how many it removed.
    """
    query = urllib.parse.urlencode({"owner": "user", "owner_id": alice_id})
    status, answer = request("GET", f"{ADMIN}/api/v1/budgets?{query}", erin)
    if status != 200:
        raise StepFailed(f"listing alice's budgets: HTTP {status}, {answer}")
    removed = 0
    for budget in answer["items"]:
        if (
            budget["owner_id"] == alice_id
            and budget["period"] == "hour"
            and Decimal(budget["limit"]) == 0
        ):
            status, answer = request(
                "DELETE",
                f"{ADMIN}/api/v1/budgets/{budget['id']}?version={budget['version']}",
                erin,
            )
            if status != 204:
                raise StepFailed(f"removing budget {budget['id']}: HTTP {status}, {answer}")
            removed += 1
    return removed


def approve_pending(erin):
    """Approves the models the settings file imported, as an admin does once on a new deployment.

    The settings file's models are imported pending at the first start; models others proposed
    are left pending. After approving any, it waits two seconds, in which every companion
    instance reads the approval. Returns how many it approved.
    """
    status, answer = request("GET", f"{ADMIN}/api/v1/models?status=pending&limit=500", erin)
    if status != 200:
        raise StepFailed(f"listing the pending models: HTTP {status}, {answer}")
    approved = 0
    for model in answer["items"]:
        if model["proposed_by"] != "settings":
            continue
        name = urllib.parse.quote(model["name"], safe="")
        status, answer = request(
            "POST",
            f"{ADMIN}/api/v1/models/{name}/approve",
            erin,
            {"version": model["version"]},
        )
        if status != 200:
            raise StepFailed(f"approving {model['name']}: HTTP {status}, {answer}")
        approved += 1
    if approved:
        time.sleep(2)
    return approved


def error_of(answer):
    """The `error` object of a refusal, or an empty one."""
    if isinstance(answer, dict) and isinstance(answer.get("error"), dict):
        return answer["error"]
    return {}


def run():
    print("1. alice and erin (an admin) sign in")
    alice = sign_in("alice")
    erin = sign_in("erin", "agw-plus-admin-cli")
    print("  signed in (the tokens are not shown)")
    alice_id = user_id(alice)
    try:
        removed = remove_zero_budgets(erin, alice_id)
        print(f"  $0 budgets of alice left by an earlier run, removed: {removed}")
        print(f"  models pending approval, approved: {approve_pending(erin)}")
        steps(alice, erin, alice_id)
    finally:
        # Remove the budget of step 6 also when a step fails, so the script can run again.
        remove_zero_budgets(erin, alice_id)


def steps(alice, erin, alice_id):
    print("2. alice chats with general-chat")
    status, answer = request("POST", f"{GATEWAY}/v1/chat/completions", alice, CHAT)
    expect("alice's chat", status, answer, 200)
    show("reply", answer["choices"][0]["message"]["content"], REPLY_TEXT)

    print("3. alice embeds text with general-embed")
    status, answer = request("POST", f"{GATEWAY}/v1/embeddings", alice, EMBED)
    expect("alice's embedding", status, answer, 200)
    show("embedding", answer["data"][0]["embedding"], EMBEDDING)

    print("4. alice runs the KServe model fraud-detector")
    status, answer = request("POST", f"{GATEWAY}/v2/models/fraud-detector/infer", alice, INFER)
    expect("alice's inference", status, answer, 200)
    scores = [o["data"][0] for o in answer["outputs"] if o["name"] == "fraud-score"]
    show("fraud-score between 0 and 1", len(scores) == 1 and 0 < scores[0] < 1, True)
    show("fraud-score", round(scores[0], 3), 0.747)

    print("5. dave (team support, not a researcher) is refused the KServe model")
    dave = sign_in("dave")
    status, answer = request("POST", f"{GATEWAY}/v2/models/fraud-detector/infer", dave, INFER)
    expect("dave's inference", status, answer, 403)
    error = error_of(answer)
    show("error", error.get("type"), "forbidden")
    show("message", error.get("message"), "You may not use this model.")

    print("6. erin gives alice a budget of $0 an hour; alice's next chat is refused")
    status, budget = request(
        "POST",
        f"{ADMIN}/api/v1/budgets",
        erin,
        {"owner": "user", "id": alice_id, "period": "hour", "limit": "0"},
    )
    expect("erin adds the budget", status, budget, 201)
    show("limit", budget["limit"], "0.00")
    status, answer = request("POST", f"{GATEWAY}/v1/chat/completions", alice, CHAT)
    expect("alice's chat over budget", status, answer, 429)
    error = error_of(answer)
    show("error", error.get("type"), "budget_exceeded")
    refused = error.get("budget", {})
    shown = f"{refused.get('owner')} {refused.get('period')} {refused.get('limit')}"
    show("budget", shown, "user hour $0.00")
    message = error.get("message", "")
    show("message naming the budget", message.startswith(BUDGET_MESSAGE), True)
    print(f"  message: {message}")

    print("7. erin removes the budget; alice may chat again")
    show("budgets removed", remove_zero_budgets(erin, alice_id), 1)
    status, answer = request("POST", f"{GATEWAY}/v1/chat/completions", alice, CHAT)
    expect("alice's chat after the budget is removed", status, answer, 200)
    show("reply", answer["choices"][0]["message"]["content"], REPLY_TEXT)

    print("Every step gave the expected answer.")


def main():
    try:
        run()
        return 0
    except (StepFailed, KeyError, IndexError, TypeError) as error:
        # A missing field in an answer is reported like any other unexpected answer.
        failure = f"{type(error).__name__}: {error}"
    except urllib.error.URLError as error:
        failure = f"cannot reach the stack: {error.reason}"
    # Print the steps so far before the failure, also when the output goes to a pipe.
    sys.stdout.flush()
    print(f"FAILED: {failure}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
