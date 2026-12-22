#!/bin/sh
# Installs both generations of the official Python client library, for tests/compose/mcp_demo.rs.
set -eu
cd "$(dirname "$0")"
for generation in 1 2; do
  python3 -m venv ".venv-$generation"
  ".venv-$generation/bin/python" -m pip install --quiet --disable-pip-version-check \
    --only-binary :all: --requirement "requirements-$generation.txt"
done
