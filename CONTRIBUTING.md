# Contributing

Thank you for helping. This guide covers setting up a development environment, running the
checks, and submitting a change.

## Before you start

Look for an existing issue, or open one describing the problem or the change you have in mind.
Issues say what a change must deliver; a pull request should deliver one issue.

To report a security problem, do not open an issue. Follow [SECURITY.md](SECURITY.md) instead.

## Set up a development environment

You need:

- **Rust**, installed with [rustup](https://rustup.rs/). The repository's `rust-toolchain.toml`
  selects the exact toolchain, and rustup installs it the first time you run `cargo`.
- **cargo-deny**, for the dependency checks: `cargo install --locked cargo-deny`.
- **Docker**, for the behaviour tests, which run the pinned agentgateway image.

## Run the checks

These are the same checks CI runs on every pull request:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked --exclude behaviour-tests
cargo deny check
```

To fix formatting, run `cargo fmt --all`.

The behaviour tests check the agentgateway features this project relies on, using the image
pinned in `deploy/agentgateway.image` against fake servers, so they need no accounts and, once the
image has been pulled on the first run, no internet access. They need Docker:

```sh
cargo test -p behaviour-tests --locked
```

See [crates/behaviour-tests/README.md](crates/behaviour-tests/README.md) for what each test covers.

### End-to-end tests

The end-to-end tests build and start the whole Docker Compose stack in
[`compose.yaml`](compose.yaml), sign in at Keycloak as the demo users, send real requests through
agentgateway, and check what the callers receive, what reaches the model servers, and what the
companion service writes to the audit log and the spend ledger. CI runs them on every push and
pull request. Install the pinned browser accessibility checker with npm and the official MCP client
library (Python 3.10 or later) with its script, and run the tests from the repository root.

```sh
npm ci --prefix crates/behaviour-tests/dashboard --ignore-scripts
crates/behaviour-tests/mcp-demo/install.sh
cargo test -p behaviour-tests --locked --test compose -- --include-ignored --test-threads=1 \
    --skip rotation::keycloak_key_rotation_is_picked_up_without_a_restart
```

The command skips one end-to-end test: signing-key rotation at Keycloak, which waits up to half
an hour for the gateway to fetch Keycloak's keys again. The workflow
[`key-rotation.yml`](.github/workflows/key-rotation.yml) runs it every week, and can be started
by hand from the Actions tab. Run it locally with:

```sh
cargo test -p behaviour-tests --locked --test compose -- --ignored --exact \
    rotation::keycloak_key_rotation_is_picked_up_without_a_restart --nocapture
```

They need Docker with Compose, take several minutes (most of it building the images on the first
run), and use `.env.example` as their only setting, so no `.env` file is needed. Each run uses
its own Compose project and free ports on 127.0.0.1, so a stack you are running is left alone. A
failing test prints the last lines of every service's log, and every run removes its containers,
networks, and volumes when it ends, whether it passed or failed. If a run is interrupted, list
what it left with `docker compose ls --all --filter name=agw-plus-test-`.

## Submit a change

1. Create a branch from `main`.
2. Keep the change to what the issue asks for. Add or update tests for the behaviour you change,
   and update the documentation it affects.
3. Write commit messages that explain why the change is needed.
4. Open a pull request that links the issue and fill in the template. Write `Part of #12`, or
   `Closes #12` only when the pull request meets every acceptance criterion of the issue, because
   GitHub closes the issue when a pull request with `Closes` is merged.
5. CI must pass before a pull request is merged.

By contributing, you agree that your contribution is licensed under the
[Apache License 2.0](LICENSE).
