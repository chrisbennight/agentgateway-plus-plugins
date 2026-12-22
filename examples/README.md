# Examples

**Not for production.** These are the pieces the first working slice needs, each runnable on its
own with no external account. [`compose.yaml`](../compose.yaml) in the repository root runs them
together (see the [README quick start](../README.md#quick-start)).

| Folder | What it is | Health check |
|---|---|---|
| [`keycloak`](keycloak/README.md) | Keycloak realm with demo users, teams, organizations, roles, and token exchange | `/health/ready` on port 9000 |
| [`mock-model-server`](mock-model-server/README.md) | Mock OpenAI-compatible chat and embeddings server with fixed token usage | `/healthz` |
| [`kserve-model`](kserve-model/README.md) | Tiny KServe v2 model that reports which token it received | `/v2/health/ready` |
| [`cedar`](cedar/README.md) | Cedar schema and example policies | `cedar-pdp --check` |
| [`companion`](companion/README.md) | Companion service settings for the first slice, with its one-dollar team budget | `/readyz` on port 9100 |
| [`agentgateway`](agentgateway/README.md) | agentgateway configuration with every setting the project relies on | `/healthz/ready` on port 15021 |
| [`mcp`](mcp/README.md) | Three public MCP servers behind the gateway, and how to connect an agent to them | `docker compose --profile mcp up --wait` |
| [`clients`](clients/README.md) | curl and Python requests against the running stack: sign in, chat, embeddings, KServe, a refused request, and an over-budget request | CI runs both against a fresh stack |

Build the images from the repository root, for example
`docker build -f examples/keycloak/Dockerfile -t agw-plus-keycloak .`. CI builds each image and
waits for its health check to pass.
