// An official MCP client that starts with only the MCP address: it has no token, finds out from
// the gateway's first answer where to sign in, signs in, and uses a tool. Prints the tools it is
// shown and that tool's answer as one line of JSON.
//
// Usage: node sign-in.mjs <gateway url> <public MCP address> <issuer> <issuer's address here>

import { Client, StreamableHTTPClientTransport, UnauthorizedError } from '@modelcontextprotocol/client';

const [gateway, address, issuer, issuerHere] = process.argv.slice(2);
// The public address leads to the test gateway. Answers name the issuer by the address where the
// gateway reaches it, and the library sends a code without TLS only to this machine itself, so
// that name is replaced with the address here.
const reach = async (url, init) => {
  const { origin } = new URL(address);
  const known = [origin, issuerHere].some(name => String(url).startsWith(`${name}/`));
  if (!known) throw new Error(`the client was sent to another address: ${url}`);
  const answer = await fetch(String(url).replace(origin, gateway), init);
  if (!String(url).includes('/.well-known/')) return answer;
  return new Response((await answer.text()).replaceAll(issuer, issuerHere), answer);
};

const kept = {};
let code;
const provider = {
  redirectUrl: 'http://127.0.0.1/callback',
  clientMetadata: { redirect_uris: ['http://127.0.0.1/callback'], token_endpoint_auth_method: 'none' },
  clientInformation: () => ({ client_id: 'registered-client' }),
  tokens: () => kept.tokens,
  saveTokens: tokens => { kept.tokens = tokens; },
  codeVerifier: () => kept.verifier,
  saveCodeVerifier: verifier => { kept.verifier = verifier; },
  redirectToAuthorization: async url => {
    const answer = await reach(url, { redirect: 'manual' });
    code = new URL(answer.headers.get('location')).searchParams.get('code');
  },
};
const connect = async () => {
  const client = new Client({ name: 'behaviour-tests', version: '1.0.0' });
  const transport = new StreamableHTTPClientTransport(new URL(address), { authProvider: provider, fetch: reach });
  try {
    await client.connect(transport);
  } catch (error) {
    if (kept.tokens || !(error instanceof UnauthorizedError)) throw error;
    await transport.finishAuth(code);
    return undefined;
  }
  return client;
};
const signedInAtFirst = await connect();
if (signedInAtFirst) throw new Error('the gateway let the client in without a token');
const client = await connect();
const tools = (await client.listTools()).tools.map(tool => tool.name).sort();
const read = await client.callTool({ name: tools.at(-1), arguments: { id: 'T-1' } });
await client.close();
console.log(JSON.stringify({ tools, read: read.content[0].text }));
