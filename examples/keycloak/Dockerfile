# Demo identity provider for the examples. NOT FOR PRODUCTION: it runs Keycloak in development
# mode with its built-in file database and imports a realm whose users and client secret are
# published demo values. Build from the repository root:
#   docker build -f examples/keycloak/Dockerfile -t agw-plus-keycloak .
FROM quay.io/keycloak/keycloak:26.8.2@sha256:8671e6d0c04be1cbad611282a4f01180c548af08a2b028686b00245e90c24406

# Keycloak imports every realm file in this directory when started with --import-realm. A realm
# that already exists in the database is left as it is.
COPY --chown=keycloak:root examples/keycloak/agw-plus-realm.json examples/keycloak/agw-plus-tools-realm.json /opt/keycloak/data/import/

# KC_HEALTH_ENABLED turns on /health/ready on the management port (9000).
# KC_HOSTNAME fixes the issuer in every token to the address the gateway uses inside Docker, so a
# token has the same issuer however it was requested. Override it if Keycloak is reached under
# another name.
# The realm agw-plus-tools has an address of its own, which people reach from their computer. It
# holds the published ports of Keycloak and of the MCP gateway.
ENV KC_HEALTH_ENABLED=true \
    KC_HOSTNAME=http://keycloak:8080 \
    AGW_PLUS_KEYCLOAK_PORT=8080 \
    AGW_PLUS_MCP_PORT=3100

# The image has no curl or wget, so the check speaks HTTP through bash's /dev/tcp.
HEALTHCHECK --interval=5s --timeout=3s --start-period=60s --retries=3 \
    CMD ["/bin/bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/9000 && printf 'GET /health/ready HTTP/1.0\\r\\nHost: localhost\\r\\n\\r\\n' >&3 && head -n 1 <&3 | grep -q ' 200'"]

EXPOSE 8080 9000
CMD ["start-dev", "--import-realm"]
