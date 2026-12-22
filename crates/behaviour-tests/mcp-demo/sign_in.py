#!/usr/bin/env python3
"""Stands in for a person at the browser in the tests of the MCP demo.

The client under test starts it as its browser, through the BROWSER variable, with the address to
open. It opens Keycloak's sign-in page, sends the form with the demo user in DEMO_USER, and
follows the redirects back to the client. client.py and agents/check.py call sign_in() directly.
The published demo password comes from the realm file.
"""

import html
import json
import os
import re
import sys
import urllib.parse
import urllib.request
from pathlib import Path

REALM = Path(__file__).parents[3] / "examples/keycloak/agw-plus-tools-realm.json"


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *_):
        return None


def request(url, cookies, form=None):
    """One request with the cookies so far. Keycloak marks its cookies for HTTPS only, which
    browsers relax for this computer's own address and Python's cookie jar does not."""
    data = urllib.parse.urlencode(form).encode() if form else None
    sent = urllib.request.Request(url, data, {"cookie": "; ".join(f"{k}={v}" for k, v in cookies.items())})
    try:
        answer = urllib.request.build_opener(NoRedirect).open(sent, timeout=30)
    except urllib.error.HTTPError as error:
        answer = error
    for cookie in answer.headers.get_all("set-cookie") or []:
        name, value = cookie.split(";")[0].split("=", 1)
        cookies[name] = value
    return answer.headers.get("location"), answer.read().decode()


def sign_in(url, user):
    """Signs `user` in at `url`, and returns the address Keycloak sends the browser back to."""
    users = json.loads(REALM.read_text())["users"]
    password = next(u["credentials"][0]["value"] for u in users if u["username"] == user)
    start = urllib.parse.urlparse(url).netloc
    cookies = {}
    location, page = request(url, cookies)
    for _ in range(8):
        if location:
            url = urllib.parse.urljoin(url, location)
            if urllib.parse.urlparse(url).netloc != start:
                return url
            location, page = request(url, cookies)
            continue
        form = re.search(r'<form[^>]*action="([^"]+)"', page)
        if not form or 'name="password"' not in page:
            sys.exit("Keycloak showed a page without a sign-in form: " + re.sub(r"<[^>]+>|\s+", " ", page)[-300:])
        url = urllib.parse.urljoin(url, html.unescape(form.group(1)))
        location, page = request(url, cookies, {"username": user, "password": password})
    sys.exit("sign-in did not finish")


if __name__ == "__main__":
    try:
        back = sign_in(sys.argv[1], os.environ["DEMO_USER"])
    except (SystemExit, OSError) as failed:
        # The client waits until it hears something, so tell it.
        query = urllib.parse.parse_qs(urllib.parse.urlparse(sys.argv[1]).query)
        back = query["redirect_uri"][0] + "?" + urllib.parse.urlencode({"error": str(failed)})
    urllib.request.urlopen(back, timeout=30).read()
