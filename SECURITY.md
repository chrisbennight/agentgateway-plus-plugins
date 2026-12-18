# Security policy

## Reporting a vulnerability

Please report security problems privately through GitHub:
[report a vulnerability](https://github.com/chrisbennight/agentgateway-plus-plugins/security/advisories/new).
Do not open a public issue, pull request, or discussion about it.

Include what you found, how to reproduce it, which version or commit you tested, and the impact
you expect. The maintainer will acknowledge the report, keep you informed while it is fixed, and
credit you in the advisory unless you prefer otherwise.

## Scope

This policy covers the code and configuration in this repository: the companion service and the
Cedar policy service, and the Docker Compose deployment and examples.

Problems in agentgateway itself should go to the agentgateway project, following its
[security policy](https://github.com/agentgateway/agentgateway/security/policy). If you are not
sure where a problem belongs, report it here and we will help route it.

The examples under `examples/` are for local testing and are not meant for production use.

## Supported versions

Security fixes go into the latest release, currently
[v0.1.0](https://github.com/chrisbennight/agentgateway-plus-plugins/releases/latest).
