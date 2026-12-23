// An official MCP client that connects, lists the tools, and calls them, and prints what it saw
// as one line of JSON. It never chooses a protocol version unless its name says so.
//
// Usage: MCP_TOKEN=<access token> node client.mjs <url> automatic|default|pinned|older
//   automatic  @modelcontextprotocol/client in automatic mode: tries 2026-07-28 and falls back
//   default    the same client as it comes: speaks 2025-11-25
//   pinned     the same client allowed only 2026-07-28
//   older      @modelcontextprotocol/sdk, the library before it

import { Client, StreamableHTTPClientTransport } from '@modelcontextprotocol/client';
import { Client as OlderClient } from '@modelcontextprotocol/sdk/client/index.js';
import { StreamableHTTPClientTransport as OlderTransport } from '@modelcontextprotocol/sdk/client/streamableHttp.js';

const [url, kind] = process.argv.slice(2);
const info = { name: 'behaviour-tests', version: '1.0.0' };
const http = { requestInit: { headers: { authorization: `Bearer ${process.env.MCP_TOKEN}` } } };
const modes = { automatic: { mode: 'auto' }, pinned: { mode: { pin: '2026-07-28' } } };

let client;
let transport;
if (kind === 'older') {
  client = new OlderClient(info);
  transport = new OlderTransport(new URL(url), http);
} else {
  client = new Client(info, {
    capabilities: { elicitation: { form: {} } },
    ...(modes[kind] ? { versionNegotiation: modes[kind] } : {}),
  });
  client.setRequestHandler('elicitation/create', async () => ({ action: 'accept', content: { word: 'answered' } }));
  transport = new StreamableHTTPClientTransport(new URL(url), http);
}
// A call that ends in an error of the library is reported too, so the calls after it still run.
const call = async (name, args) => {
  try {
    const result = await client.callTool({ name, arguments: args });
    return { text: result.content[0].text, refused: result.isError === true };
  } catch (error) {
    return { error: error.message };
  }
};

await client.connect(transport);
const seen = {
  version: client.getNegotiatedProtocolVersion?.() ?? transport.protocolVersion,
  session: transport.sessionId ?? null,
  tools: (await client.listTools()).tools.map(tool => tool.name).sort(),
};
// The gateway says it has prompts and resources, so hosts ask for them.
seen.prompts = (await client.listPrompts()).prompts;
seen.resources = (await client.listResources()).resources;
seen.search = await call('docs_search', { query: 'budgets' });
seen.read = await call('tickets_read', { id: 'T-1' });
seen.hidden = await call('tickets_delete', { id: 'T-1' });
if (process.argv[4] === 'ask') seen.asked = await call('docs_search', { query: 'ask' });
await client.close();
console.log(JSON.stringify(seen));
