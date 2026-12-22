#!/usr/bin/env python3
"""Connects Claude Code and Codex to the running MCP demo, as examples/mcp/README.md describes.

Each signs in as a demo user and also uses the demo key, without an account at Anthropic or OpenAI
and without a model. Both must list the tools of all three servers. Codex also calls a tool,
because its app server lets a program do that; Claude Code calls tools only when a model asks.
A script stands in for the person at the browser. Everything the clients save goes to a temporary
directory.

Usage: check.py [TOOL ...]    More tools that both clients must list, such as learn_search.
"""

import json
import os
import pty
import re
import select
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).parent
sys.path.insert(0, str(HERE.parent))
from sign_in import sign_in  # noqa: E402

import urllib.request  # noqa: E402

ADDRESS = "http://127.0.0.1:3100/mcp"
CLIENT_ID = "agw-plus-agents"
KEY = "agw-plus-demo-tools-key"
# One tool of each server.
TOOLS = ("demo-memory_read_graph", "demo-mongodb_find", "demo-terraform_get_latest_provider_version")
# The operator of the machine may be signed in to either client; this check must not use that.
PRIVATE = ("ANTHROPIC_", "CLAUDE", "OPENAI_", "CODEX_")


def run(env, *command):
    result = subprocess.run(command, env=env, cwd=env["HOME"], stdin=subprocess.DEVNULL,
                            capture_output=True, text=True, timeout=120)
    return result.returncode, result.stdout + result.stderr


def must(env, *command):
    code, output = run(env, *command)
    if code:
        sys.exit(f"{command} failed: {output[-2000:]}")
    return output


def log_in(env, *command):
    """Runs a client's login on a terminal of its own and signs in at the address it prints."""
    ours, theirs = pty.openpty()
    client = subprocess.Popen(command, env={**env, "COLUMNS": "4000"}, cwd=env["HOME"],
                              stdin=theirs, stdout=theirs, stderr=theirs, close_fds=True)
    os.close(theirs)
    output, signed_in, end = "", False, time.monotonic() + 90
    try:
        while time.monotonic() < end:
            if select.select([ours], [], [], 0.5)[0]:
                try:
                    output += os.read(ours, 65536).decode(errors="replace")
                except OSError:  # Linux reports the closed terminal this way.
                    break
            elif client.poll() is not None:
                break
            page = re.search(r"http://127\.0\.0\.1:\d+/realms/[^\s\x1b\x07]+(?=[\s\x1b\x07])", output)
            if page and not signed_in:
                signed_in = True
                urllib.request.urlopen(sign_in(page.group(0), "dave"), timeout=30).read()
        code = client.wait(timeout=30)
    finally:
        if client.poll() is None:
            client.kill()
        os.close(ours)
    if code or not signed_in:
        # The address holds one-time values of the sign-in, so only the text around it is shown.
        sys.exit(f"{command} failed ({code}): " + re.sub(r"http\S+", "<address>", output)[-2000:])


def expect_tools(client, tools):
    missing = [t for t in (*TOOLS, *sys.argv[1:]) if not any(name.endswith(t) for name in tools)]
    if missing:
        sys.exit(f"{client} did not list {missing}, only {sorted(tools)}")
    print(f"{client}: connected, {len(tools)} tools listed")


def claude(env):
    must(env, "claude", "mcp", "add", "--scope", "user", "--transport", "http", "--client-id", CLIENT_ID,
         "--callback-port", "8765", "demo", ADDRESS)
    log_in(env, "claude", "mcp", "login", "demo")
    must(env, "claude", "mcp", "add", "--scope", "user", "--transport", "http", "demo-key", ADDRESS,
         "--header", f"x-api-key: {KEY}")
    # Without an account the prompt itself fails, after the client has connected and said what it found.
    _, output = run({**env, "MCP_CONNECTION_NONBLOCKING": "0"},
                    "claude", "-p", "hi", "--output-format", "stream-json", "--verbose")
    events = [json.loads(line) for line in output.splitlines() if line.startswith("{")]
    start = next((e for e in events if e.get("subtype") == "init"), None)
    if not start:
        sys.exit(f"Claude Code did not say what it connected to: {output[-2000:]}")
    for server in ("demo", "demo-key"):
        prefix = f"mcp__{server}__"
        expect_tools(f"Claude Code, {'key' if 'key' in server else 'signed in'}",
                     [t for t in start["tools"] if t.startswith(prefix)])


class CodexServer:
    """Codex's app server, the interface its editor extensions use."""

    def __init__(self, env):
        self.process = subprocess.Popen(["codex", "app-server"], env=env, cwd=env["HOME"], text=True,
                                        stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.id = 0
        self.ask("initialize", clientInfo={"name": "mcp-demo-check", "title": "MCP demo check", "version": "1"})
        self.send(method="initialized")

    def send(self, **message):
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()

    def ask(self, method, **params):
        self.id += 1
        self.send(id=self.id, method=method, params=params)
        for line in self.process.stdout:
            answer = json.loads(line)
            if answer.get("id") == self.id and "method" not in answer:
                if "error" in answer:
                    sys.exit(f"Codex answered {method} with {answer['error']}")
                return answer["result"]
        sys.exit(f"Codex ended before it answered {method}")


def codex(env):
    config = Path(env["CODEX_HOME"]) / "config.toml"
    config.write_text(f'[mcp_servers.demo-key]\nurl = "{ADDRESS}"\nhttp_headers = {{ "x-api-key" = "{KEY}" }}\n')
    log_in(env, "codex", "mcp", "add", "demo", "--url", ADDRESS, "--oauth-client-id", CLIENT_ID)
    server = CodexServer(env)
    try:
        listed = {s["name"]: s["tools"] for s in server.ask("mcpServerStatus/list")["data"]}
        thread = server.ask("thread/start", cwd=env["HOME"], ephemeral=True)["thread"]["id"]
        for name in ("demo", "demo-key"):
            client = f"Codex, {'key' if 'key' in name else 'signed in'}"
            expect_tools(client, listed.get(name, {}))
            result = server.ask("mcpServer/tool/call", threadId=thread, server=name, tool="demo-mongodb_find", arguments={
                "connectionId": "preconfigured", "database": "shop", "collection": "orders",
                "filter": {"$and": [{"status": "open"}, {"address.city": {"$in": ["Oslo", None]}}]}})
            if result.get("isError") or "Oslo" not in json.dumps(result["content"]):
                sys.exit(f"{client}: demo-mongodb_find answered {json.dumps(result)[:2000]}")
            print(f"{client}: called demo-mongodb_find and got the orders")
    finally:
        server.process.terminate()
        server.process.wait(timeout=30)


def main():
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as directory:
        home = Path(directory)
        (home / "codex").mkdir()
        env = {k: v for k, v in os.environ.items() if not k.startswith(PRIVATE)}
        env.update(HOME=directory, CLAUDE_CONFIG_DIR=str(home / "claude"), CODEX_HOME=str(home / "codex"),
                   CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1", DISABLE_TELEMETRY="1", BROWSER="true",
                   PATH=f"{HERE / 'node_modules/.bin'}:{os.environ['PATH']}")
        for name in ("claude", "codex"):
            print(must(env, name, "--version").strip())
        claude(env)
        codex(env)


if __name__ == "__main__":
    main()
