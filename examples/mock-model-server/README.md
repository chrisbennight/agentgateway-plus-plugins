# Example chat model server: mock OpenAI-compatible server

**Not for production.** It answers every request with a fixed reply and has no authentication.

It stands in for chat and embedding model servers, so the examples need no model provider account
and no GPU. Every chat, Responses and Anthropic messages reply reports the same token usage, 11 input
tokens and 7 output tokens (embeddings: 11 input tokens), so charges are the same on every run.

The server is the workspace crate [`crates/mock-model-server`](../../crates/mock-model-server); the
behaviour tests use the same replies.

## Endpoints

| Method and path | Reply |
|---|---|
| `POST /v1/chat/completions` | A chat completion naming the requested model. With `"stream": true`, a server-sent event stream: the text, the finish reason, a usage chunk (always sent), and `[DONE]`. |
| `POST /v1/embeddings` | One three-number embedding. |
| `POST /v1/images/generations`, `POST /v1/images/edits` | Mock image data. Generation or editing on general-embed reports token usage. |
| `POST /v1/audio/speech`, `POST /v1/audio/transcriptions` | Mock audio and a transcript reporting twelve seconds of input. |
| `POST /v1/responses`, `POST /v1/messages` | A Responses API reply and an Anthropic messages reply. |
| `GET /v1/models` | The models named in `MOCK_MODEL_SERVER_MODELS`. Any model name is answered, listed or not. |
| `GET /healthz` | `{"status":"ok"}` |
| anything else | A plain JSON success naming the path. |

## Token claims in the log

So that token exchange can be checked end to end, the server logs one line per request with the
path, the model, whether a bearer token came with it, and the token's `iss`, `aud`, `sub`,
`client_id` (RFC 9068), and `act` (RFC 8693, as JSON) claims; never the token itself or any other
claim. A claim the token lacks is logged as empty. For example, a premium chat through the example
gateway logs `aud="premium"` and the caller's `sub`; the example Keycloak issues no `client_id` or
`act`. The token is decoded WITHOUT
checking its signature, issuer, audience, or expiry: it is only reported, never trusted. A real
model server that relies on the caller's identity must verify the token first.

## Run it

```sh
docker build -f examples/mock-model-server/Dockerfile -t agw-plus-mock-model-server .
docker run --rm -p 127.0.0.1:8000:8000 agw-plus-mock-model-server
curl -s 127.0.0.1:8000/v1/chat/completions -H 'content-type: application/json' \
  -d '{"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]}'
```

| Variable | Meaning |
|---|---|
| `MOCK_MODEL_SERVER_LISTEN` | Address and port. The image sets `0.0.0.0:8000`; the binary's default is `127.0.0.1:8000`. |
| `MOCK_MODEL_SERVER_MODELS` | Models in the model list, separated by commas. The image lists `general-chat,frontier-large,general-embed`, the models in the example agentgateway configuration. |
| `MOCK_MODEL_SERVER_FAIL_FILE` | Not set by default. While the file at this path exists, every request except `/healthz` gets `503`, so a server can be made to fail and recover without a restart, to try failover. The image has no shell; create the file with `docker cp`, for example into `/tmp`. |

The image is `gcr.io/distroless/cc-debian13` (pinned by digest), runs as the `nonroot` user, and
has no shell. Its health check runs `mock-model-server --health-check`, which asks the running
server for `/healthz` and exits 0 only on a 200 answer.
