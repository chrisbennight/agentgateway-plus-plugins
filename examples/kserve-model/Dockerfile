# syntax=docker/dockerfile:1
# Tiny KServe v2 model server for the examples. NOT FOR PRODUCTION: it reports the claims of the
# token it receives without verifying it. Build from the repository root:
#   docker build -f examples/kserve-model/Dockerfile -t agw-plus-kserve-model .

FROM ghcr.io/astral-sh/uv:0.13.13@sha256:b22461f453ec935bce4a4c3f81f6a0b108868936a28d19ba268187a561bb27af AS uv

# Install the locked dependencies into a virtual environment. --locked refuses to start if uv.lock
# does not match pyproject.toml, and uv checks every download against the hashes in uv.lock.
FROM docker.io/library/python:3.13.18-slim-trixie@sha256:168d3a5d10f2152f8e8d77b6843ac82c22a846cfefeef7afdf9aa630404e82a7 AS build
COPY --from=uv /uv /usr/local/bin/uv
ENV UV_COMPILE_BYTECODE=1 \
    UV_LINK_MODE=copy \
    UV_PYTHON_DOWNLOADS=never \
    UV_PROJECT_ENVIRONMENT=/opt/venv
WORKDIR /app
COPY examples/kserve-model/pyproject.toml examples/kserve-model/uv.lock ./
# psutil 5.9.8, the newest version KServe 0.21.0 accepts, publishes no Linux wheel for ARM, so on
# ARM machines it is compiled from its source archive (whose hash uv.lock also pins) and the
# build stage needs a C compiler from Debian. On x86-64, as in CI, every package is a prebuilt
# wheel and no compiler is installed. Neither the compiler nor uv reaches the runtime image.
RUN if [ "$(uname -m)" != "x86_64" ]; then \
        apt-get update && apt-get install -y --no-install-recommends gcc libc6-dev \
        && rm -rf /var/lib/apt/lists/*; \
    fi
RUN --mount=type=cache,target=/root/.cache/uv \
    uv sync --locked --no-dev --no-install-project

# The runtime image has the virtual environment and the model, and no uv.
FROM docker.io/library/python:3.13.18-slim-trixie@sha256:168d3a5d10f2152f8e8d77b6843ac82c22a846cfefeef7afdf9aa630404e82a7
COPY --from=build /opt/venv /opt/venv
COPY examples/kserve-model/model.py /app/model.py
ENV PATH=/opt/venv/bin:$PATH \
    PYTHONUNBUFFERED=1
# An unprivileged user with no home directory or login shell.
USER 65532:65532
WORKDIR /app
EXPOSE 8080
HEALTHCHECK --interval=5s --timeout=3s --start-period=30s --retries=3 \
    CMD ["python", "-I", "-c", "import sys, urllib.request; sys.exit(0 if urllib.request.urlopen('http://127.0.0.1:8080/v2/health/ready', timeout=2).status == 200 else 1)"]
# Only the HTTP (REST) endpoints are served; the gateway does not use gRPC.
ENTRYPOINT ["python", "-I", "/app/model.py"]
CMD ["--http_port=8080", "--enable_grpc=false"]
