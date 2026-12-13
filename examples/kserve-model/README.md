# Example KServe model server

**Not for production.** The model is a fixed formula, and the server reports the claims of the
token it receives without verifying the token.

It gives the examples a KServe v2 server (the Open Inference Protocol) that needs no GPU and no
model file, so the gateway's KServe routing, failover, and token exchange can be tried and tested.

## The model

[`model.py`](model.py) serves one model, `fraud-detector`, with the KServe Python SDK. It takes
one numeric input tensor of any shape and returns `fraud-score`, the logistic function of the
inputs' mean: a number between 0 and 1.

```sh
curl -s 127.0.0.1:8080/v2/models/fraud-detector/infer -H 'content-type: application/json' \
  -d '{"inputs": [{"name": "input-0", "shape": [3], "datatype": "FP32", "data": [1.5, 2.0, -0.25]}]}'
```

## Seeing which token arrived

Each inference request reports some claims of its bearer token, so a test can check that the
gateway exchanged the caller's token for one addressed to this server group:

- the reply's `parameters` hold `token_present`, `token_iss`, `token_aud`, `token_sub`,
  `token_client_id` (RFC 9068), and `token_act` (RFC 8693, as JSON); a claim the token lacks, or
  every claim when there is no token, is an empty string;
- the server logs the same values on one line, for example
  `inference request: token_present=True iss='http://keycloak:8080/realms/agw-plus' aud='kserve-fraud-primary' sub='...' client_id='' act=''`.

The token itself is never logged or returned, and other claims, such as the user's team, are left
out.

## Making it fail

While the file named by the environment variable `KSERVE_MODEL_FAIL_FILE` exists (not set by
default), every inference request is logged as above and then answered with `503`, so the gateway's
failover to another server group can be tried without a restart. Health, readiness, and metadata
requests still succeed. For example, with `KSERVE_MODEL_FAIL_FILE=/tmp/fail`:

```sh
docker exec <container> python -I -c "open('/tmp/fail', 'w').close()"   # fail
docker exec <container> python -I -c "import os; os.remove('/tmp/fail')"  # recover
```

## Run it

```sh
docker build -f examples/kserve-model/Dockerfile -t agw-plus-kserve-model .
docker run --rm -p 127.0.0.1:8080:8080 agw-plus-kserve-model
```

Health and readiness come from the KServe SDK: `GET /v2/health/live`, `GET /v2/health/ready`, and
`GET /v2/models/fraud-detector/ready`. The image's health check calls `/v2/health/ready`. Only
the HTTP endpoints are served (`--enable_grpc=false`).

## Pinned versions

- Python 3.13.18 (`python:3.13.18-slim-trixie`, pinned by digest), and uv 0.13.13 (pinned by
  digest) in the build stage only. The image runs as user 65532, not root.
- `kserve==0.21.0` in [`pyproject.toml`](pyproject.toml). [`uv.lock`](uv.lock) pins every other
  package to an exact version with its hashes; the image build uses `uv sync --locked`, which
  refuses a lock file that does not match `pyproject.toml`.

To change a version, edit `pyproject.toml` and run `uv lock` in this folder. To run the model
without Docker: `uv run --locked model.py --enable_grpc=false`.

psutil 5.9.8, the newest version KServe accepts, has no Linux wheel for ARM, so building the image
on an ARM machine compiles it from its source archive (also pinned by hash) with a C compiler from
Debian, in the build stage only. On x86-64, as in CI, every package is a prebuilt wheel.
