# /// script
# requires-python = ">=3.10"
# dependencies = ["mcp==2.4.0"]
# ///
"""Connects to the MCP demo with the official Python client library, and uses a tool on each server.

    python connect.py                 sign in with your browser, as dave or bob
    python connect.py --key KEY       use an API key instead

The client knows only the address of the gateway and the ID of a client registered with the
identity provider. It finds the rest itself, from the gateway's answer to its first request.
"""

import argparse
import asyncio
import sys
import webbrowser
from http.server import BaseHTTPRequestHandler, HTTPServer
from urllib.parse import parse_qs, urlparse

import httpx2
from mcp import Client
from mcp.client.auth import OAuthClientProvider
from mcp.client.streamable_http import streamable_http_client
from mcp.shared.auth import AuthorizationCodeResult, OAuthClientInformationFull, OAuthClientMetadata

# One tool on each server. The MongoDB filter is an open-ended argument: any nested object.
CALLS = [
    ("demo-memory_create_entities", {"entities": [{"name": "Ada", "entityType": "person", "observations": ["likes tea"]}]}),
    ("demo-memory_read_graph", {}),
    ("demo-mongodb_find", {
        "connectionId": "preconfigured",
        "database": "shop",
        "collection": "orders",
        "filter": {"$and": [{"status": "open"}, {"address.city": {"$in": ["Oslo", None]}}, {"total": {"$gte": 99.5}}]},
    }),
    ("demo-terraform_get_latest_provider_version", {"namespace": "hashicorp", "name": "random"}),
]


class Memory:
    """Keeps the tokens until the program ends. A real client would store them safely."""

    def __init__(self, client):
        self.client, self.tokens = client, None

    async def get_client_info(self):
        return self.client

    async def set_client_info(self, client):
        self.client = client

    async def get_tokens(self):
        return self.tokens

    async def set_tokens(self, tokens):
        self.tokens = tokens


def browser_sign_in(url, client_id):
    """Signs a person in with their browser, and receives the answer on a port of this computer."""
    answer = {}

    class Callback(BaseHTTPRequestHandler):
        def do_GET(self):
            answer.update({name: values[0] for name, values in parse_qs(urlparse(self.path).query).items()})
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"You can close this page. The terminal shows whether you are signed in.")

        def log_message(self, *_):
            pass

    server = HTTPServer(("127.0.0.1", 0), Callback)
    redirect = f"http://127.0.0.1:{server.server_port}/callback"

    async def open_browser(address):
        answer.clear()
        print("Sign in with your browser. If it does not open, go to:\n ", address, file=sys.stderr)
        # Not waited for: some browsers return only when they are closed.
        asyncio.get_running_loop().run_in_executor(None, webbrowser.open, address)

    async def wait_for_answer():
        while not {"code", "error"} & answer.keys():
            await asyncio.to_thread(server.handle_request)
        if "error" in answer:
            sys.exit(f"The identity provider refused: {answer.get('error_description', answer['error'])}")
        return AuthorizationCodeResult(code=answer["code"], state=answer.get("state"), iss=answer.get("iss"))

    details = {"redirect_uris": [redirect], "token_endpoint_auth_method": "none"}
    client = OAuthClientInformationFull(client_id=client_id, **details)
    return OAuthClientProvider(url, OAuthClientMetadata(**details), Memory(client), open_browser, wait_for_answer)


async def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--url", default="http://127.0.0.1:3100/mcp")
    parser.add_argument("--client-id", default="agw-plus-agents")
    parser.add_argument("--key", help="an API key, instead of signing in")
    parser.add_argument("--mode", default="auto", help="auto, or a protocol version such as 2026-07-28")
    options = parser.parse_args()

    if options.key:
        http = httpx2.AsyncClient(headers={"x-api-key": options.key}, timeout=60)
    else:
        http = httpx2.AsyncClient(auth=browser_sign_in(options.url, options.client_id), timeout=60)
    async with http, Client(streamable_http_client(options.url, http_client=http), mode=options.mode) as client:
        tools = {tool.name for tool in (await client.list_tools()).tools}
        print(f"Connected with protocol {client.protocol_version}. You can use {len(tools)} tools:")
        print(" ", ", ".join(sorted(tools)))
        for name, arguments in CALLS:
            if name not in tools:
                print(f"\n{name}: not in your list")
                continue
            result = await client.call_tool(name, arguments)
            text = " ".join(part.text for part in result.content if part.type == "text")
            print(f"\n{name}: {'error: ' if result.is_error else ''}{text[:1500]}")


if __name__ == "__main__":
    asyncio.run(main())
