# The public memory MCP server for the demo stack, at an exact version with locked dependencies.
# NOT FOR PRODUCTION: everyone who may use it shares one memory, which is lost when the container
# is removed. Build from the repository root:
#   docker build -f examples/mcp/memory-server/Dockerfile -t agw-plus-memory-server .
FROM docker.io/library/node:24-alpine@sha256:deb5d6677935319519001805859a80efb24b45a7e9e291f574809f3b938eba6f
WORKDIR /app
COPY examples/mcp/memory-server/package.json examples/mcp/memory-server/package-lock.json ./
RUN npm ci --ignore-scripts --omit=dev --no-audit --no-fund && mkdir /memory && chown node:node /memory
ENV HOST=0.0.0.0 \
    MEMORY_FILE_PATH=/memory/memory.jsonl
USER node
EXPOSE 3001
HEALTHCHECK --interval=2s --timeout=3s --start-period=30s --retries=15 \
    CMD ["node", "-e", "require('net').connect(3001, '127.0.0.1').on('connect', () => process.exit(0)).on('error', () => process.exit(1))"]
CMD ["node", "node_modules/@modelcontextprotocol/server-memory/dist/index.js", "--transport", "streamable-http"]
