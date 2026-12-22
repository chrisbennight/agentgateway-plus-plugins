"""Drives the MCP demo with an official Python client library, for tests/compose/mcp_demo.rs.

    python client.py URL MODE

It works with both generations of the library: 2.x, where MODE is `auto` or a protocol version, and
1.x, which ignores MODE. The caller is the API key in DEMO_KEY, or the person in DEMO_USER, who
signs in at Keycloak starting from the gateway's refusal of the first request.

It keeps one connection open, and answers each line of standard input with one line of JSON:
`{"list": true}` lists the tools, `{"describe": NAME}` gives the description of one, and
`{"call": NAME, "arguments": {...}}` calls it.
"""

import asyncio
import contextlib
import json
import os
import sys
from urllib.parse import parse_qs, urlparse

import mcp
from mcp.client.auth import OAuthClientProvider
from mcp.shared.auth import OAuthClientInformationFull, OAuthClientMetadata

from sign_in import sign_in

CLIENT_ID = "agw-plus-agents"
REDIRECT = "http://127.0.0.1/callback"
NEW_LIBRARY = hasattr(mcp, "Client")


class Storage:
    def __init__(self):
        details = {"redirect_uris": [REDIRECT], "token_endpoint_auth_method": "none"}
        self.client, self.tokens = OAuthClientInformationFull(client_id=CLIENT_ID, **details), None

    async def get_client_info(self):
        return self.client

    async def set_client_info(self, client):
        self.client = client

    async def get_tokens(self):
        return self.tokens

    async def set_tokens(self, tokens):
        self.tokens = tokens


def person(url, user):
    """The library's own sign-in, with a script in place of the person at the browser."""
    answer = {}

    async def open_browser(address):
        back = await asyncio.to_thread(sign_in, address, user)
        answer.update({name: values[0] for name, values in parse_qs(urlparse(back).query).items()})

    async def wait_for_answer():
        if NEW_LIBRARY:
            from mcp.shared.auth import AuthorizationCodeResult

            return AuthorizationCodeResult(code=answer["code"], state=answer["state"], iss=answer.get("iss"))
        return answer["code"], answer["state"]

    details = OAuthClientMetadata(redirect_uris=[REDIRECT], token_endpoint_auth_method="none")
    return OAuthClientProvider(url, details, Storage(), open_browser, wait_for_answer)


@contextlib.asynccontextmanager
async def connect(url, mode):
    """A connected client, and the protocol version it settled on."""
    key = os.environ.get("DEMO_KEY")
    headers = {"x-api-key": key} if key else {}
    auth = None if key else person(url, os.environ["DEMO_USER"])
    if NEW_LIBRARY:
        import httpx2
        from mcp.client.streamable_http import streamable_http_client

        async with (
            httpx2.AsyncClient(headers=headers, auth=auth, timeout=60) as http,
            mcp.Client(streamable_http_client(url, http_client=http), mode=mode) as client,
        ):
            yield client, client.protocol_version
    else:
        from mcp.client.streamable_http import streamablehttp_client

        async with (
            streamablehttp_client(url, headers=headers, auth=auth) as (read, write, session_id),
            mcp.ClientSession(read, write) as client,
        ):
            version = (await client.initialize()).protocolVersion
            assert session_id() is None, "the gateway handed out a session ID"
            yield client, version


async def answer(client, request):
    if "list" in request:
        return {"tools": sorted(tool.name for tool in (await client.list_tools()).tools)}
    if "describe" in request:
        tools = {tool.name: tool for tool in (await client.list_tools()).tools}
        return {"description": tools[request["describe"]].description}
    result = await client.call_tool(request["call"], request["arguments"])
    failed = result.is_error if NEW_LIBRARY else result.isError
    return {"failed": failed, "text": " ".join(part.text for part in result.content if part.type == "text")}


async def main(url, mode):
    async with connect(url, mode) as (client, version):
        print(json.dumps({"protocol": version}), flush=True)
        while line := await asyncio.to_thread(sys.stdin.readline):
            try:
                done = await asyncio.wait_for(answer(client, json.loads(line)), 60)
            except Exception as error:  # Any failure is the answer: the test decides about it.
                done = {"error": f"{type(error).__name__}: {error}"}
            print(json.dumps(done), flush=True)


asyncio.run(main(*sys.argv[1:]))
