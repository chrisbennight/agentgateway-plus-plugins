// An MCP server called docs, built with an official library, with one tool, `search`.
//
// Usage: node server.mjs current|older|silent
//   current  @modelcontextprotocol/server, which speaks 2026-07-28 and the older versions
//   older    @modelcontextprotocol/sdk, which speaks only the older versions, with sessions
//   silent   the same, until it has been searched for "silence". From then on it starts the
//            answer to `tools/list` and never sends the list
//
// Listens on a free port on every interface, so a container can reach it, and prints the port.
// Searching for "ask" makes the server ask the person for a word first.

import { randomUUID } from 'node:crypto';
import http from 'node:http';
import { toNodeHandler } from '@modelcontextprotocol/node';
import { McpServer as OlderServer } from '@modelcontextprotocol/sdk/server/mcp.js';
import { ListToolsRequestSchema } from '@modelcontextprotocol/sdk/types.js';
import { StreamableHTTPServerTransport } from '@modelcontextprotocol/sdk/server/streamableHttp.js';
import { McpServer, acceptedContent, createMcpHandler, inputRequired } from '@modelcontextprotocol/server';
import { z } from 'zod';

const info = { name: 'docs', version: '1.0.0' };
const search = { description: 'Search the documents', inputSchema: z.object({ query: z.string() }) };
const text = value => ({ content: [{ type: 'text', text: value }] });

function current() {
  return toNodeHandler(
    createMcpHandler(
      () => {
        const server = new McpServer(info);
        server.registerTool('search', search, async ({ query }, context) => {
          if (query !== 'ask') return text(`found ${query}`);
          const answer = acceptedContent(context.mcpReq.inputResponses, 'word');
          if (answer) return text(`found ${answer.word}`);
          return inputRequired({
            inputRequests: {
              word: inputRequired.elicit({
                message: 'Which word?',
                requestedSchema: { type: 'object', properties: { word: { type: 'string' } }, required: ['word'] },
              }),
            },
          });
        });
        return server;
      },
      { legacy: 'stateless' },
    ),
  );
}

function older(canGoSilent) {
  let silent = false;
  const sessions = new Map();
  return async (request, response) => {
    const id = request.headers['mcp-session-id'];
    if (id) {
      const transport = sessions.get(id);
      if (!transport) return response.writeHead(404).end();
      return transport.handleRequest(request, response);
    }
    // The transport itself refuses anything but `initialize` until it has a session.
    const transport = new StreamableHTTPServerTransport({
      sessionIdGenerator: randomUUID,
      onsessioninitialized: started => sessions.set(started, transport),
    });
    const server = new OlderServer(info);
    server.registerTool('search', search, async ({ query }) => {
      if (query === 'silence') silent = canGoSilent;
      if (query !== 'ask') return text(`found ${query}`);
      const answer = await server.server.elicitInput({
        message: 'Which word?',
        requestedSchema: { type: 'object', properties: { word: { type: 'string' } }, required: ['word'] },
      });
      return text(`found ${answer.content?.word}`);
    });
    if (silent) server.server.setRequestHandler(ListToolsRequestSchema, () => new Promise(() => {}));
    await server.connect(transport);
    return transport.handleRequest(request, response);
  };
}

const handlers = { current, older: () => older(false), silent: () => older(true) };
const listener = http.createServer(handlers[process.argv[2]]());
listener.listen(0, '0.0.0.0', () => console.log(listener.address().port));
