//! How an API key's metadata, including its team, reaches the authorization service.
//!
//! The companion service charges an API key's requests to the team named in the key's metadata
//! and refuses a key without a team, so the check must see that metadata. The deployment writes
//! API keys in agentgateway's configuration file under the route-level `apiKey` policy, as
//! `keyHash` entries with `team` metadata, because only those keys get both the route-level and
//! the backend-level check. The tests of keys in agentgateway's Postgres store (standalone mode,
//! `hybrid` storage, created through the admin API) only record why that store is not used.
//!
//! agentgateway does not send API key metadata to the authorization service by default: the
//! policy must put it in the check's metadata with a CEL expression (`protocol.grpc.metadata`).
//! The `apiKey` CEL variable holds the key's metadata fields, flattened, and the key itself,
//! redacted.

use std::time::Duration;

use behaviour_tests::ext_authz::{ExtAuthzServer, checked_header, checked_metadata};
use behaviour_tests::gateway::{ADMIN_PORT, Gateway, LISTENER_PORT};
use behaviour_tests::model_server::ModelServer;
use behaviour_tests::postgres::Postgres;
use behaviour_tests::wait::poll_until;
use reqwest::StatusCode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::report_support::{Reply, chat, custom_ai_backend, random_hex};

/// The metadata namespace the policies below use for the key's metadata.
const METADATA_NAMESPACE: &str = "agw_plus";

/// The `extAuthz` policy the deployment uses: the whole `apiKey` CEL variable goes into the
/// check's metadata under [`METADATA_NAMESPACE`].
fn ext_authz_with_key_metadata(server: &ExtAuthzServer) -> Value {
    json!({
        "host": server.address_from_gateway(),
        "protocol": {"grpc": {"metadata": {METADATA_NAMESPACE: "{'apiKey': apiKey}"}}},
    })
}

/// The metadata a key is created with.
fn key_metadata() -> Value {
    json!({"name": "ci-pipeline", "team": "blue", "user": "ci-bot"})
}

/// Checks that `check` carries the key's metadata and never the key itself.
fn assert_check_sees_key_metadata(check: &envoy_types::ext_authz::v3::pb::CheckRequest, key: &str) {
    let metadata = checked_metadata(check, METADATA_NAMESPACE)
        .unwrap_or_else(|| panic!("no {METADATA_NAMESPACE} metadata in the check: {check:?}"));
    let api_key = &metadata["apiKey"];
    assert_eq!(api_key["team"], "blue", "{metadata}");
    assert_eq!(api_key["name"], "ci-pipeline", "{metadata}");
    assert_eq!(api_key["user"], "ci-bot", "{metadata}");
    assert_eq!(api_key["key"], "<redacted>", "{metadata}");
    let check_text = format!("{check:?}");
    assert!(
        !check_text.contains(key),
        "the key itself reached the authorization service"
    );
    assert_eq!(
        checked_header(check, "authorization"),
        None,
        "the key's header should be removed before the check"
    );
}

async fn chat_with_key(gateway: &Gateway, key: &str) -> Reply {
    let authorization = format!("Bearer {key}");
    chat(gateway, "any-model", &[("authorization", &authorization)]).await
}

/// A key created through the admin API is stored in Postgres and, once it reaches the traffic
/// path, its metadata reaches the check. agentgateway needed `config.database.url` (Postgres),
/// `config.storage.mode: hybrid`, an `apiKey` policy in the `llm` section, and the admin API
/// reachable to create the key.
#[tokio::test(flavor = "multi_thread")]
async fn api_key_metadata_from_postgres_reaches_ext_authz() {
    let model = ModelServer::start().await.expect("start model server");
    let check = ExtAuthzServer::start().await.expect("start check service");
    let postgres = Postgres::start().await.expect("start Postgres");
    let gateway = Gateway::start_reaching(
        json!({
            "config": {
                "adminAddr": format!("0.0.0.0:{ADMIN_PORT}"),
                "database": {"url": postgres.url_from_gateway()},
                "storage": {"mode": "hybrid"},
            },
            "llm": {
                "port": LISTENER_PORT,
                "policies": {
                    "apiKey": {"mode": "strict", "keys": []},
                    "extAuthz": ext_authz_with_key_metadata(&check),
                },
                "models": [{
                    "name": "any-model",
                    "provider": {"custom": {"formats": [{"type": "completions"}]}},
                    "params": {"baseUrl": model.base_url_from_gateway()},
                }],
            },
        }),
        &[postgres.container_address()],
    )
    .await
    .expect("start gateway");
    let key = format!("agw-plus-test-{}", random_hex());

    // Control: the key does not work before it is created.
    let reply = chat_with_key(&gateway, &key).await;
    assert_eq!(
        reply.status,
        StatusCode::UNAUTHORIZED,
        "body: {}",
        reply.body
    );
    assert_eq!(
        check.check_count(),
        0,
        "a refused key should not be checked"
    );

    let created = gateway
        .client()
        .put(gateway.admin_url("/api/config/resources/llm.apiKey"))
        .json(&json!({"resources": [{"value": {"key": key, "metadata": key_metadata()}}]}))
        .send()
        .await
        .expect("admin API reachable");
    let status = created.status();
    let created: Value = created.json().await.expect("admin API answers JSON");
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["resources"][0]["source"], "database", "{created}");

    let stored = postgres
        .query(
            "SELECT value_json->'metadata'->>'team' FROM agw_config_resources \
             WHERE kind = 'llm.apiKey' AND deleted_at IS NULL",
        )
        .await
        .expect("query Postgres");
    assert_eq!(stored.trim(), "blue", "the key is not stored in Postgres");

    // New keys reach the traffic path a moment after they are stored.
    let reply = poll_until(
        Duration::from_secs(15),
        Duration::from_millis(250),
        || async {
            let reply = chat_with_key(&gateway, &key).await;
            (reply.status != StatusCode::UNAUTHORIZED).then_some(reply)
        },
    )
    .await
    .expect("the new key was not accepted within 15 seconds");
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);

    let checks = check.checks();
    assert_eq!(checks.len(), 1);
    assert_check_sees_key_metadata(&checks[0], &key);
    // agentgateway adds its own fields to the metadata of keys created through the admin API.
    let metadata = checked_metadata(&checks[0], METADATA_NAMESPACE).expect("metadata");
    let api_key = &metadata["apiKey"];
    assert!(api_key["agentgateway.dev/id"].is_string(), "{metadata}");
    assert!(
        api_key["agentgateway.dev/createdAt"].is_number(),
        "{metadata}"
    );
}

/// Keys stored in Postgres belong to the `apiKey` policy of the `llm` section. With only a
/// route-level `apiKey` policy, agentgateway refuses to store a key.
#[tokio::test(flavor = "multi_thread")]
async fn postgres_api_keys_need_the_llm_section_api_key_policy() {
    let model = ModelServer::start().await.expect("start model server");
    let postgres = Postgres::start().await.expect("start Postgres");
    let gateway = Gateway::start_reaching(
        json!({
            "config": {
                "adminAddr": format!("0.0.0.0:{ADMIN_PORT}"),
                "database": {"url": postgres.url_from_gateway()},
                "storage": {"mode": "hybrid"},
            },
            "gateways": {"default": {"port": LISTENER_PORT}},
            "routes": [{
                "name": "chat",
                "policies": {"apiKey": {"mode": "strict", "keys": []}},
                "backends": [custom_ai_backend("self-hosted", &model)],
            }],
        }),
        &[postgres.container_address()],
    )
    .await
    .expect("start gateway");

    let response = gateway
        .client()
        .put(gateway.admin_url("/api/config/resources/llm.apiKey"))
        .json(&json!({"resources": [{"value": {
            "key": format!("agw-plus-test-{}", random_hex()),
            "metadata": key_metadata(),
        }}]}))
        .send()
        .await
        .expect("admin API reachable");
    let status = response.status();
    let body = response.text().await.expect("admin API answers");
    assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
    assert!(
        body.contains("DB-backed API keys require llm.policies.apiKey"),
        "body: {body}"
    );
}

/// Requests with a key stored in Postgres cannot get a check before each server attempt. Stored
/// keys need the `apiKey` policy of the `llm` section, `llm.models` entries accept no backend
/// policies, and a model can only refer to an `llm.providers` entry, not to a backend that carries
/// an `extAuthz` policy. This is why the deployment writes API keys in the configuration file
/// under the route-level `apiKey` policy instead (see `docs/design.md`).
///
/// If this test starts failing after an upgrade, agentgateway may now support backend-level checks
/// for keys in its database, and the decision in `docs/design.md` should be revisited.
#[tokio::test(flavor = "multi_thread")]
async fn llm_section_models_cannot_use_a_backend_with_a_check() {
    let model = ModelServer::start().await.expect("start model server");
    let route_check = ExtAuthzServer::start().await.expect("start route check");
    let backend_check = ExtAuthzServer::start().await.expect("start backend check");
    let postgres = Postgres::start().await.expect("start Postgres");
    let mut backend = custom_ai_backend("self-hosted", &model);
    backend["name"] = json!("self-hosted");
    backend["ai"]["policies"] = json!({"extAuthz": ext_authz_with_key_metadata(&backend_check)});
    let started = Gateway::start_reaching(
        json!({
            "config": {
                "adminAddr": format!("0.0.0.0:{ADMIN_PORT}"),
                "database": {"url": postgres.url_from_gateway()},
                "storage": {"mode": "hybrid"},
            },
            "backends": [backend],
            "llm": {
                "port": LISTENER_PORT,
                "policies": {
                    "apiKey": {"mode": "strict", "keys": []},
                    "extAuthz": ext_authz_with_key_metadata(&route_check),
                },
                "models": [{"name": "any-model", "provider": {"reference": "self-hosted"}}],
            },
        }),
        &[postgres.container_address()],
    )
    .await;
    match started {
        Ok(_) => panic!(
            "agentgateway accepted an llm model served by a backend with a check; \
             revisit the API key decision in docs/design.md"
        ),
        Err(error) => assert!(
            error
                .to_string()
                .contains("model any-model references unknown provider self-hosted"),
            "the gateway failed to start for another reason: {error}"
        ),
    }
}

/// How a key is written in the configuration file.
#[derive(Clone, Copy, Debug)]
enum KeyForm {
    /// The key itself, under `key`.
    Plain,
    /// Its SHA-256 hash, under `keyHash`, so the file holds no usable key.
    Hash,
}

/// Starts a gateway whose route accepts `key`, written in `form`, with route-level and
/// backend-level checks that send the key's metadata when `send_metadata` is set, sends one request
/// with the key, and returns the route-level and backend-level checks it made.
async fn checks_for_static_key(
    form: KeyForm,
    send_metadata: bool,
    key: &str,
) -> Vec<(&'static str, envoy_types::ext_authz::v3::pb::CheckRequest)> {
    let model = ModelServer::start().await.expect("start model server");
    let route_check = ExtAuthzServer::start().await.expect("start route check");
    let backend_check = ExtAuthzServer::start().await.expect("start backend check");
    let policy = |server: &ExtAuthzServer| {
        if send_metadata {
            ext_authz_with_key_metadata(server)
        } else {
            json!({"host": server.address_from_gateway()})
        }
    };
    let key_entry = match form {
        KeyForm::Plain => json!({"key": key, "metadata": key_metadata()}),
        KeyForm::Hash => json!({"keyHash": sha256_reference(key), "metadata": key_metadata()}),
    };
    let mut backend = custom_ai_backend("self-hosted", &model);
    backend["ai"]["policies"] = json!({"extAuthz": policy(&backend_check)});
    let gateway = Gateway::start(json!({
        "gateways": {"default": {"port": LISTENER_PORT}},
        "routes": [{
            "name": "chat",
            "policies": {
                "apiKey": {"mode": "strict", "keys": [key_entry]},
                "extAuthz": policy(&route_check),
            },
            "backends": [backend],
        }],
    }))
    .await
    .expect("start gateway");

    let reply = chat_with_key(&gateway, key).await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "{form:?}; body: {}",
        reply.body
    );
    let mut checks = Vec::new();
    for (level, server) in [("route", &route_check), ("backend", &backend_check)] {
        let made = server.checks();
        assert_eq!(made.len(), 1, "{form:?}: {level}-level checks");
        checks.push((level, made[0].clone()));
    }
    checks
}

/// The `sha256:<hex>` form agentgateway accepts in `keyHash`.
pub(crate) fn sha256_reference(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("sha256:{hex}")
}

/// Keys written in the configuration file carry metadata too, and with a route-level `apiKey`
/// policy both the route-level check and the backend-level check before each attempt see it. This
/// holds for a key written as itself and for a key written as its SHA-256 hash, the form the
/// deployment uses.
#[tokio::test(flavor = "multi_thread")]
async fn static_api_key_metadata_reaches_route_and_backend_checks() {
    for form in [KeyForm::Plain, KeyForm::Hash] {
        let key = format!("agw-plus-test-{}", random_hex());
        for (_, check) in checks_for_static_key(form, true, &key).await {
            assert_check_sees_key_metadata(&check, &key);
        }
    }
}

/// Without `protocol.grpc.metadata`, the checks carry no key metadata at all: agentgateway does
/// not send it by default.
#[tokio::test(flavor = "multi_thread")]
async fn api_key_metadata_is_not_sent_without_the_metadata_setting() {
    let key = format!("agw-plus-test-{}", random_hex());
    for (level, check) in checks_for_static_key(KeyForm::Plain, false, &key).await {
        assert_eq!(
            checked_metadata(&check, METADATA_NAMESPACE),
            None,
            "{level}-level check"
        );
        let metadata = check
            .attributes
            .as_ref()
            .and_then(|attributes| attributes.metadata_context.as_ref());
        assert!(
            metadata.is_none_or(|metadata| metadata.filter_metadata.is_empty()),
            "{level}-level check has metadata without the setting: {metadata:?}"
        );
    }
}
