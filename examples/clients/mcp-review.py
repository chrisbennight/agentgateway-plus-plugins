#!/usr/bin/env python3
"""Review MCP tool definitions. Provide an admin API token on standard input."""

import argparse
import http.client
import json
import sys
from urllib.parse import urlsplit


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", required=True, help="Use an HTTPS origin or a loopback HTTP origin.")
    commands = parser.add_subparsers(required=True, dest="command")
    commands.add_parser("pending", help="List pending tool reviews, newest first").add_argument("--before", type=int)
    for command, summary in [
        ("compare", "Compare the current tool definition with the last approved version"),
        ("approve", "Approve this pending tool definition"),
        ("reject", "Reject this pending tool definition"),
    ]:
        commands.add_parser(command, help=summary).add_argument("id", type=int)
    args = parser.parse_args()
    origin = urlsplit(args.url)
    if (not origin.hostname or origin.username is not None or origin.query
            or origin.fragment or origin.path not in ("", "/")):
        parser.error("Use an HTTPS origin or a loopback HTTP origin.")
    if origin.scheme == "https":
        connection = http.client.HTTPSConnection(origin.hostname, origin.port, timeout=15)
    elif origin.scheme == "http" and origin.hostname in ("127.0.0.1", "::1", "localhost"):
        connection = http.client.HTTPConnection(origin.hostname, origin.port, timeout=15)
    else:
        parser.error("Use an HTTPS origin or a loopback HTTP origin.")

    path = "/api/v1/tool-reviews"
    method = "GET"
    if args.command == "pending":
        if args.before is not None:
            path += f"?before={args.before}"
    else:
        path += f"/{args.id}"
        if args.command in ("approve", "reject"):
            method = "POST"
            path += "/" + args.command
    if sys.stdin.isatty():
        parser.error("Pipe the admin API token to standard input.")
    token = sys.stdin.readline().strip()
    if not token or not token.isascii() or not token.isprintable():
        parser.error("Pipe the admin API token to standard input.")
    try:
        connection.request(method, path, headers={"Authorization": "Bearer " + token})
        response = connection.getresponse()
        if response.status != 200:
            sys.exit(f"The admin API request failed. HTTP {response.status}")
        print(json.dumps(json.load(response), indent=2, ensure_ascii=True))
    finally:
        connection.close()


if __name__ == "__main__":
    try:
        main()
    except (OSError, http.client.HTTPException, ValueError):
        sys.exit("The admin API request failed.")
