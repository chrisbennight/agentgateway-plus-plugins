#!/usr/bin/env python3
"""Client requests against the Compose stack, in Python with the standard library only.

NOT FOR PRODUCTION: it signs in with the published demo passwords of examples/keycloak.

Start the stack first (see "Run the stack" in the README), then run:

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
import urllib.error
import urllib.parse
import urllib.request

GATEWAY = f"http://127.0.0.1:{os.environ.get('AGW_PLUS_GATEWAY_PORT', '3000')}"
KEYCLOAK = f"http://127.0.0.1:{os.environ.get('AGW_PLUS_KEYCLOAK_PORT', '8080')}"
ADMIN = f"http://127.0.0.1:{os.environ.get('AGW_PLUS_ADMIN_PORT', '9200')}"

CHAT = {"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]}
EMBED = {"model": "general-embed", "input": "Hi"}
INFER = {
    "inputs": [{"name": "input-0", "shape": [3], "datatype": "FP32", "data": [1.5, 2.0, -0.25]}]
}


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


def show(label, value, ok=True):
    """Prints a value from an answer, or fails if it is missing or not as expected."""
    if value is None or not ok:
        raise StepFailed(f"unexpected {label}: {value!r}")
    print(f"  {label}: {json.dumps(value) if not isinstance(value, str) else value}")


def sign_in(user):
    """Signs in a demo user at Keycloak and returns the access token."""
    status, answer = request(
        "POST",
        f"{KEYCLOAK}/realms/agw-plus/protocol/openid-connect/token",
        form={
            "grant_type": "password",
            "client_id": "agw-plus-demo-cli",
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


def error_of(answer):
    """The `error` object of a refusal, or an empty one."""
    if isinstance(answer, dict) and isinstance(answer.get("error"), dict):
        return answer["error"]
    return {}


def run():
    print("1. alice signs in")
    alice = sign_in("alice")
    print("  signed in (the token is not shown)")

    print("2. alice chats with general-chat")
    status, answer = request("POST", f"{GATEWAY}/v1/chat/completions", alice, CHAT)
    expect("alice's chat", status, answer, 200)
    show("reply", answer["choices"][0]["message"]["content"])

    print("3. alice embeds text with general-embed")
    status, answer = request("POST", f"{GATEWAY}/v1/embeddings", alice, EMBED)
    expect("alice's embedding", status, answer, 200)
    embedding = answer["data"][0]["embedding"]
    show("embedding", embedding, ok=len(embedding) > 0)

    print("4. alice runs the KServe model fraud-detector")
    status, answer = request("POST", f"{GATEWAY}/v2/models/fraud-detector/infer", alice, INFER)
    expect("alice's inference", status, answer, 200)
    scores = [o["data"][0] for o in answer["outputs"] if o["name"] == "fraud-score"]
    show("fraud-score", scores[0] if scores else None, ok=bool(scores) and 0 < scores[0] < 1)

    print("5. dave (team support, not a researcher) is refused the KServe model")
    dave = sign_in("dave")
    status, answer = request("POST", f"{GATEWAY}/v2/models/fraud-detector/infer", dave, INFER)
    expect("dave's inference", status, answer, 403)
    error = error_of(answer)
    show("error", error.get("type"), ok=error.get("type") == "forbidden")
    show("message", error.get("message"))

    print("6. erin (an admin) gives alice a budget of $0 an hour; alice's next chat is refused")
    erin = sign_in("erin")
    status, budget = request(
        "POST",
        f"{ADMIN}/api/v1/budgets",
        erin,
        {"owner": "user", "id": user_id(alice), "period": "hour", "limit": "0"},
    )
    expect("erin adds the budget", status, budget, 201)
    # Remove the budget even if a check below fails, so the script can run again.
    try:
        show("limit", budget["limit"])
        status, answer = request("POST", f"{GATEWAY}/v1/chat/completions", alice, CHAT)
        expect("alice's chat over budget", status, answer, 429)
        error = error_of(answer)
        show("error", error.get("type"), ok=error.get("type") == "budget_exceeded")
        show("message", error.get("message"))
    finally:
        print("7. erin removes the budget; alice may chat again")
        status, answer = request(
            "DELETE",
            f"{ADMIN}/api/v1/budgets/{budget['id']}?version={budget['version']}",
            erin,
        )
        expect("erin removes the budget", status, answer, 204)

    status, answer = request("POST", f"{GATEWAY}/v1/chat/completions", alice, CHAT)
    expect("alice's chat after the budget is removed", status, answer, 200)
    show("reply", answer["choices"][0]["message"]["content"])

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
