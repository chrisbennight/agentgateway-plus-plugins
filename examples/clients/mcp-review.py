#!/usr/bin/env python3
"""Review MCP tool definitions. Provide an admin API token on standard input."""

import argparse
import http.client
import json
import sys
from urllib.parse import urlencode, urlsplit


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", required=True, help="Use an HTTPS origin or a loopback HTTP origin.")
    commands = parser.add_subparsers(required=True, dest="command")
    for state in ("pending", "rejected"):
        listing = commands.add_parser(state, help=f"List {state} tools, newest first")
        listing.add_argument("--server", help="Only the tools of this MCP server")
        listing.add_argument("--before", type=int)
    commands.add_parser(
        "compare", help="Compare the current tool definition with the last approved version"
    ).add_argument("id", type=int)
    for command, reverses in [("approve", "rejected"), ("reject", "approved")]:
        decision = commands.add_parser(command, help=f"{command.capitalize()} a pending tool definition")
        decision.add_argument("id", type=int)
        decision.add_argument(f"--{reverses}", action="store_const", const=reverses, default="pending",
                              dest="state", help=f"Reverse the decision about a tool that is {reverses}")
    everything = commands.add_parser("approve-all", help="Approve every pending definition of one server")
    everything.add_argument("server")
    everything.add_argument("pending_set", help="The pending_set that `pending --server` printed")
    commands.add_parser("modes", help="Show the review modes and what each server has recorded")
    mode = commands.add_parser("mode", help="Change a review mode")
    mode.add_argument("mode", choices=["off", "record", "require", "inherit"])
    mode.add_argument("--server", help="Change one server, not all servers without their own mode")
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
    body = None
    if args.command in ("pending", "rejected"):
        query = {"state": args.command, "server": args.server, "before": args.before}
        path += "?" + urlencode({name: value for name, value in query.items() if value is not None})
    elif args.command == "approve-all":
        method = "POST"
        path += "/approve-pending"
        body = {"server": args.server, "pending_set": args.pending_set}
    elif args.command in ("modes", "mode"):
        path = "/api/v1/tool-review-modes"
    else:
        path += f"/{args.id}"
        if args.command in ("approve", "reject"):
            method = "POST"
            path += "/" + args.command
            body = {"state": args.state}
    if sys.stdin.isatty():
        parser.error("Pipe the admin API token to standard input.")
    token = sys.stdin.readline().strip()
    if not token or not token.isascii() or not token.isprintable():
        parser.error("Pipe the admin API token to standard input.")

    def request(method, body=None):
        headers = {"Authorization": "Bearer " + token}
        if body is not None:
            headers["Content-Type"] = "application/json"
        connection.request(method, path, None if body is None else json.dumps(body), headers)
        response = connection.getresponse()
        if response.status == 409 and args.command == "mode":
            sys.exit("Nothing changed: someone else changed the mode just now. Run `modes` to see it.")
        if response.status == 409:
            sys.exit("Nothing changed: the review is not as you saw it. List it again.")
        if response.status != 200:
            sys.exit(f"The admin API request failed. HTTP {response.status}")
        return json.load(response)

    try:
        answer = request(method, body)
        if args.command == "mode":
            # The API refuses a change unless it names the mode it replaces. A server that is not
            # listed has the mode of the deployment.
            seen = {"mode": answer["mode"], "source": answer["source"]}
            if args.server is not None:
                seen["source"] = "deployment"
                for server in answer["servers"]:
                    if server["server"] == args.server:
                        seen = {"mode": server["mode"], "source": server["source"]}
            answer = request("PATCH", {"server": args.server, "mode": args.mode, "seen": seen})
        print(json.dumps(answer, indent=2, ensure_ascii=True))
    finally:
        connection.close()


if __name__ == "__main__":
    try:
        main()
    except (OSError, http.client.HTTPException, ValueError):
        sys.exit("The admin API request failed.")
