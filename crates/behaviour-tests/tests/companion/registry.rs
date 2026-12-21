//! The model registry with two companion instances sharing one Postgres, behind the pinned
//! agentgateway:
//!
//! - a new deployment imports the settings file's model groups once, as models pending approval;
//! - a model the registry lacks, one pending approval and a disabled one are each refused at the
//!   gateway check with a reason the caller can read;
//! - approving a model at one instance makes it routable through the gateway within two seconds,
//!   with no change to the gateway's configuration;
//! - the drift lists show the models callers asked for that the registry lacks, and the server
//!   labels that served a model with no provider route.

use std::time::{Duration, Instant};

use behaviour_tests::address_from_gateway;
use behaviour_tests::gateway::{Gateway, LISTENER_PORT};
use behaviour_tests::issuer::{ACCESS_TOKEN_TYPE, TokenIssuer};
use behaviour_tests::model_server::ModelServer;
use companion::MODEL_GROUP_HEADER;
use companion::check::input::{
    CHECK_CONTEXT, GATEWAY_CHECK, MODEL_ENTRY, SERVER_CONTEXT, TOKEN_ENTRY, TOKEN_TYPE_ENTRY,
};
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::admin::admin_settings;
use crate::support::{Database, config_with, wait_until_ready};

/// The audience of tokens for the gateway's model APIs, as [`admin_settings`] names it.
const MODEL_AUDIENCE: &str = "https://models.example";

/// The group the settings file names, its server label in the gateway's configuration, and its
/// model; [`crate::support::config`] also names `fraud-detector` in `group-k`.
const GROUP: &str = "group-a";
pub(crate) const LABEL: &str = "a-primary";
pub(crate) const SEEDED: &str = "model-a";

/// The token type header, read from the raw token, as the deployment's policies send it.
const TOKEN_TYPE_EXPRESSION: &str =
    r#"unvalidatedJwtPayload("x." + jwt.rawToken.unredacted().split(".")[0] + ".x").typ"#;

/// One running companion instance, stopped when dropped.
struct Instance {
    started: companion::server::Started,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for Instance {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

impl Instance {
    async fn start(settings: companion::config::Config) -> Self {
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let started = companion::server::start(settings, async {
            let _ = stopped.await;
        })
        .await
        .expect("starts");
        wait_until_ready(&started).await;
        Self {
            started,
            stop: Some(stop),
        }
    }
}

/// An `extAuthz` policy calling the companion service at `host` with `context`.
fn check_policy(host: &str, context: Value, model: &str) -> Value {
    json!({
        "host": host,
        "protocol": {"grpc": {
            "context": context,
            "metadata": {
                MODEL_ENTRY: model,
                TOKEN_ENTRY: "{'claims': jwt}",
                TOKEN_TYPE_ENTRY: format!("{{'typ': {TOKEN_TYPE_EXPRESSION}}}"),
            },
        }},
        "policies": {"http": {"requestTimeout": "300ms"}},
    })
}

/// Two instances started on a new deployment's empty database, the gateway checking every
/// request at the first and sending the model list to it, one model group with one server, and
/// the admins' identity provider.
pub(crate) struct Deployment {
    pub(crate) database: Database,
    issuer: TokenIssuer,
    instances: [Instance; 2],
    server: ModelServer,
    pub(crate) gateway: Gateway,
}

impl Deployment {
    pub(crate) async fn start() -> Self {
        let database = Database::empty().await;
        let issuer = TokenIssuer::start().await.expect("issuer");
        let settings = || config_with(&database.url, &admin_settings(&issuer));
        // Both start at once, as a new deployment's instances do.
        let (first, second) =
            tokio::join!(Instance::start(settings()), Instance::start(settings()));
        let server = ModelServer::start().await.expect("model server");
        let host = address_from_gateway(first.started.checks.port());
        let gateway = Gateway::start(json!({
            "frontendPolicies": {"http": {"maxBufferSize": 65536}},
            "gateways": {"default": {
                "port": LISTENER_PORT,
                "jwtAuth": {
                    "mode": "strict",
                    "issuer": issuer.issuer(),
                    "audiences": [MODEL_AUDIENCE],
                    "jwks": {"url": issuer.jwks_url_from_gateway()},
                },
                "extAuthz": check_policy(
                    &host,
                    json!({CHECK_CONTEXT: GATEWAY_CHECK}),
                    "has(request.body) ? {'model': json(request.body).model} \
                     : {'bodyTooLarge': true}",
                ),
            }},
            "routes": [{
                // The model list, served by the first instance, as in the example configuration.
                "name": "companion-paths",
                "matches": [{"path": {"exact": "/v1/models"}}],
                "backends": [{"host": address_from_gateway(first.started.http.port())}],
            }, {
                "name": GROUP,
                "matches": [{
                    "path": {"pathPrefix": "/v1/"},
                    "headers": [{"name": MODEL_GROUP_HEADER, "value": {"exact": GROUP}}],
                }],
                "policies": {"ai": {"routes": {"/v1/chat/completions": "completions"}}},
                "backends": [{"ai": {"groups": [{"providers": [{
                    "name": LABEL,
                    "provider": {"custom": {"formats": [{"type": "completions"}]}},
                    "hostOverride": server.address_from_gateway(),
                    "policies": {"extAuthz": check_policy(
                        &host,
                        json!({SERVER_CONTEXT: LABEL}),
                        "{'model': llm.requestModel}",
                    )},
                }]}]}}],
            }],
        }))
        .await
        .expect("gateway");
        Self {
            database,
            issuer,
            instances: [first, second],
            server,
            gateway,
        }
    }

    /// An admin's access token.
    fn admin(&self) -> String {
        self.token("ada", &["gateway-admin"], None)
    }

    /// An access token of `subject` with the role claim values `roles`, issued to the client
    /// `client` (its `azp` claim) if given, as a client credentials grant gives an agent's.
    pub(crate) fn token(&self, subject: &str, roles: &[&str], client: Option<&str>) -> String {
        let mut claims = self.issuer.standard_claims(subject);
        claims["roles"] = json!(roles);
        if let Some(client) = client {
            claims["azp"] = json!(client);
        }
        self.issuer
            .mint(Some(ACCESS_TOKEN_TYPE), &claims)
            .expect("token")
    }

    /// The identity provider's issuer, which names everyone it signs in: `issuer#subject`.
    pub(crate) fn issuer(&self) -> String {
        self.issuer.issuer()
    }

    /// The address of instance `at`'s admin interface.
    pub(crate) fn admin_url(&self, at: usize) -> String {
        let admin = self.instances[at]
            .started
            .admin
            .expect("an admin interface");
        format!("http://127.0.0.1:{}", admin.port())
    }

    /// A caller's access token for the model APIs.
    pub(crate) fn caller(&self) -> String {
        let mut claims = self.issuer.standard_claims("alice");
        claims["aud"] = json!(MODEL_AUDIENCE);
        self.issuer
            .mint(Some(ACCESS_TOKEN_TYPE), &claims)
            .expect("token")
    }

    /// Sends `method path` with `body` to instance `at`'s admin API as an admin; returns the
    /// status and the body (null when empty).
    pub(crate) async fn api(
        &self,
        at: usize,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        self.api_as(at, &self.admin(), method, path, body).await
    }

    /// Like [`Deployment::api`], with `token`.
    pub(crate) async fn api_as(
        &self,
        at: usize,
        token: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let method = reqwest::Method::from_bytes(method.as_bytes()).expect("a method");
        let mut request = reqwest::Client::new()
            .request(
                method,
                format!("{}{}{path}", self.admin_url(at), companion::admin::API),
            )
            .bearer_auth(token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.expect("the admin API answers");
        let status = response.status();
        let text = response.text().await.expect("body");
        let body = if text.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).expect("a JSON body")
        };
        (status, body)
    }

    /// A chat request for `model` through the gateway; returns the status and the body.
    async fn chat(&self, model: &str) -> (StatusCode, Value) {
        let response = self
            .gateway
            .client()
            .post(self.gateway.url("/v1/chat/completions"))
            .bearer_auth(self.caller())
            .json(&json!({"model": model, "messages": [{"role": "user", "content": "Hi"}]}))
            .send()
            .await
            .expect("the gateway answers");
        let status = response.status();
        let text = response.text().await.expect("body");
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    /// The refusal type of a chat for `model`, which must be refused with 403.
    async fn refusal(&self, model: &str) -> String {
        let (status, body) = self.chat(model).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{model}: {body}");
        body["error"]["type"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    /// Approves (or disables) `model` at instance `at`, at the version the API shows.
    pub(crate) async fn decide(&self, at: usize, model: &str, decision: &str) -> Value {
        let (status, shown) = self.api(at, "GET", &format!("/models/{model}"), None).await;
        assert_eq!(status, StatusCode::OK, "{shown}");
        let (status, decided) = self
            .api(
                at,
                "POST",
                &format!("/models/{model}/{decision}"),
                Some(json!({"version": shown["version"]})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        decided
    }

    /// What a chat for `model` gets: `served`, or the refusal's status and type.
    async fn outcome(&self, model: &str) -> String {
        let (status, body) = self.chat(model).await;
        if status == StatusCode::OK {
            "served".to_owned()
        } else {
            format!(
                "{status} {}",
                body["error"]["type"].as_str().unwrap_or_default()
            )
        }
    }

    /// How long after `since` a chat for `model` first gets `wanted` (see
    /// [`Deployment::outcome`]), trying every 50 ms for up to five seconds.
    async fn answered_with(&self, since: Instant, model: &str, wanted: &str) -> Duration {
        let mut last = String::new();
        while since.elapsed() < Duration::from_secs(5) {
            last = self.outcome(model).await;
            if last == wanted {
                return since.elapsed();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{model} was not answered with {wanted} within five seconds, but {last}");
    }
}

/// Both instances of a new deployment start at once; exactly one imports the settings file's
/// groups and models, every model pending approval, recorded as changes by the settings. Each
/// refusal reason reaches the caller through the gateway, and approving a model at the second
/// instance makes it routable at the first, which checks the gateway's requests, within two
/// seconds and with no change to the gateway's configuration.
#[tokio::test(flavor = "multi_thread")]
async fn each_refusal_reaches_the_caller_and_approval_makes_a_model_routable() {
    let deployment = Deployment::start().await;
    let count = async |sql: &str| -> i64 {
        let client = deployment.database.pool.get().await.expect("connection");
        client.query_one(sql, &[]).await.expect("count").get(0)
    };

    // The import, once, by the settings.
    let (status, models) = deployment.api(1, "GET", "/models", None).await;
    assert_eq!(status, StatusCode::OK, "{models}");
    let listed: Vec<(String, String, String, String)> = models["items"]
        .as_array()
        .expect("models")
        .iter()
        .map(|model| {
            let text = |field: &str| model[field].as_str().expect(field).to_owned();
            (
                text("name"),
                text("group"),
                text("status"),
                text("proposed_by"),
            )
        })
        .collect();
    let pending = |name: &str, group: &str| {
        (
            name.to_owned(),
            group.to_owned(),
            "pending".to_owned(),
            "settings".to_owned(),
        )
    };
    assert_eq!(
        listed,
        [pending("fraud-detector", "group-k"), pending(SEEDED, GROUP)]
    );
    assert_eq!(
        count(
            "SELECT count(*) FROM admin_changes
             WHERE admin = 'settings' AND actor_kind = 'settings' AND interface = 'settings'"
        )
        .await,
        4,
        "two groups and two models, imported once"
    );

    // A model the registry lacks, and one pending approval, are refused with their reasons and
    // reach no server.
    assert_eq!(
        deployment.refusal("unheard-of").await,
        "model_not_registered"
    );
    assert_eq!(deployment.refusal(SEEDED).await, "model_pending_approval");
    assert_eq!(deployment.server.request_count(), 0);

    // An approval at the second instance: the first serves the model within two seconds.
    let approved = deployment.decide(1, SEEDED, "approve").await;
    assert_eq!(
        (&approved["status"], &approved["changed"]),
        (&json!("approved"), &json!(true))
    );
    let took = deployment
        .answered_with(Instant::now(), SEEDED, "served")
        .await;
    assert!(took < Duration::from_secs(2), "routable after {took:?}");

    // A model proposed through the API, in the group the gateway already routes, is served once
    // approved: no change to the gateway's configuration.
    let (status, proposed) = deployment
        .api(
            1,
            "POST",
            "/models",
            Some(json!({"name": "brand-new", "group": GROUP, "usage_kinds": ["output", "input_text"]})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{proposed}");
    assert_eq!(proposed["status"], "pending");
    assert_eq!(proposed["usage_kinds"], json!(["input_text", "output"]));
    deployment
        .answered_with(
            Instant::now(),
            "brand-new",
            "403 Forbidden model_pending_approval",
        )
        .await;
    // A stale version is refused and approves nothing.
    let (status, stale) = deployment
        .api(
            1,
            "POST",
            "/models/brand-new/approve",
            Some(json!({"version": 99})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{stale}");
    assert_eq!(stale["error"]["current"]["status"], "pending");
    deployment.decide(1, "brand-new", "approve").await;
    let took = deployment
        .answered_with(Instant::now(), "brand-new", "served")
        .await;
    assert!(took < Duration::from_secs(2), "routable after {took:?}");
    let served: Vec<String> = deployment
        .server
        .requests()
        .iter()
        .map(|request| {
            serde_json::from_slice::<Value>(&request.body).expect("a JSON body")["model"]
                .as_str()
                .expect("a model")
                .to_owned()
        })
        .collect();
    assert!(
        served.iter().any(|model| model == "brand-new"),
        "{served:?}"
    );

    // Disabled at the second instance: refused at the first within two seconds.
    let disabled = deployment.decide(1, "brand-new", "disable").await;
    assert_eq!(disabled["status"], "disabled");
    let took = deployment
        .answered_with(Instant::now(), "brand-new", "403 Forbidden model_disabled")
        .await;
    assert!(took < Duration::from_secs(2), "refused after {took:?}");

    // Every decision is in the change history, by the admin.
    let (_, changes) = deployment
        .api(
            0,
            "GET",
            "/changes?target_kind=model&target_id=brand-new",
            None,
        )
        .await;
    let actions: Vec<&str> = changes["items"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|change| change["action"].as_str().expect("an action"))
        .collect();
    assert_eq!(actions, ["model.disable", "model.approve", "model.propose"]);

    // A restart of both instances imports nothing again, even a model added to the settings
    // file since: the registry is as the admin left it.
    drop(deployment.instances);
    let mut settings = config_with(
        &deployment.database.url,
        &admin_settings(&deployment.issuer),
    );
    settings
        .model_groups
        .entry(GROUP.to_owned())
        .or_default()
        .push("added-later".to_owned());
    let again = Instance::start(settings).await;
    drop(again);
    assert_eq!(
        count("SELECT count(*) FROM models WHERE name = 'added-later'").await,
        0
    );
    assert_eq!(
        count("SELECT count(*) FROM admin_changes WHERE admin = 'settings'").await,
        4
    );
    assert_eq!(
        count("SELECT count(*) FROM models WHERE status = 'approved'").await,
        1
    );
}

/// The drift lists: a model callers asked for that the registry lacks is listed until it is
/// registered, and a server label that served a model with no provider route is listed until
/// the route is added. The registry's own data is untrusted text in data fields only.
#[tokio::test(flavor = "multi_thread")]
async fn the_drift_lists_show_unregistered_models_and_labels_without_a_route() {
    let deployment = Deployment::start().await;
    for _ in 0..2 {
        assert_eq!(
            deployment.refusal("asked-for").await,
            "model_not_registered"
        );
    }
    deployment.decide(0, SEEDED, "approve").await;
    deployment
        .answered_with(Instant::now(), SEEDED, "served")
        .await;

    let (status, unregistered) = deployment.api(1, "GET", "/unregistered-models", None).await;
    assert_eq!(status, StatusCode::OK, "{unregistered}");
    assert_eq!(unregistered["days"], 30);
    let items = unregistered["items"].as_array().expect("items");
    assert_eq!(items.len(), 1, "{unregistered}");
    assert_eq!(items[0]["model"], "asked-for");
    assert_eq!(items[0]["requests"], 2);

    let (status, unrouted) = deployment.api(1, "GET", "/unrouted-labels", None).await;
    assert_eq!(status, StatusCode::OK, "{unrouted}");
    let items = unrouted["items"].as_array().expect("items");
    assert_eq!(items.len(), 1, "{unrouted}");
    assert_eq!(
        (&items[0]["server_label"], &items[0]["model"]),
        (&json!(LABEL), &json!(SEEDED))
    );

    // Registering the model, and adding the route, take each off its list.
    let (status, proposed) = deployment
        .api(
            0,
            "POST",
            "/models",
            Some(json!({"name": "asked-for", "group": GROUP})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{proposed}");
    let (_, unregistered) = deployment.api(1, "GET", "/unregistered-models", None).await;
    assert_eq!(unregistered["items"], json!([]));
    let (status, route) = deployment
        .api(
            0,
            "POST",
            &format!("/models/{SEEDED}/routes"),
            Some(json!({"server_label": LABEL, "upstream_provider": "custom"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{route}");
    assert_eq!(route["upstream_model"], SEEDED);
    let (_, unrouted) = deployment.api(1, "GET", "/unrouted-labels", None).await;
    assert_eq!(unrouted["items"], json!([]));
    let (_, model) = deployment
        .api(1, "GET", &format!("/models/{SEEDED}"), None)
        .await;
    assert_eq!(model["routes"][0]["server_label"], LABEL);

    // The same label twice for one model is refused; a removed route lists the label again.
    let (status, _) = deployment
        .api(
            0,
            "POST",
            &format!("/models/{SEEDED}/routes"),
            Some(json!({"server_label": LABEL, "upstream_provider": "custom"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = deployment
        .api(
            1,
            "DELETE",
            &format!(
                "/provider-routes/{}?version={}",
                route["id"], route["version"]
            ),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, unrouted) = deployment.api(1, "GET", "/unrouted-labels", None).await;
    assert_eq!(unrouted["items"].as_array().map(Vec::len), Some(1));
}

/// The registry holds at most 1000 pending and approved models. A full registry refuses a new
/// proposal, and disabling a model makes room for one; a disabled model can be approved again
/// while fewer than 1000 models are served.
#[tokio::test(flavor = "multi_thread")]
async fn disabling_models_makes_room_in_a_full_registry() {
    let deployment = Deployment::start().await;
    {
        let client = deployment.database.pool.get().await.expect("connection");
        let pending: i64 = client
            .query_one("SELECT count(*) FROM models", &[])
            .await
            .expect("count")
            .get(0);
        client
            .execute(
                "INSERT INTO models (name, group_name, status, proposed_by)
                 SELECT 'filler-' || i, $1, 'pending', 'test'
                 FROM generate_series(1, 1000 - $2::bigint) AS i",
                &[&GROUP, &pending],
            )
            .await
            .expect("filled");
    }
    let propose = || {
        deployment.api(
            0,
            "POST",
            "/models",
            Some(json!({"name": "one-more", "group": GROUP})),
        )
    };
    let (status, refused) = propose().await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");

    let disabled = deployment.decide(0, "filler-1", "disable").await;
    assert_eq!(disabled["status"], "disabled");
    let (status, proposed) = propose().await;
    assert_eq!(status, StatusCode::CREATED, "{proposed}");

    // Re-approving the disabled model counts only the served models, which are far fewer.
    let (status, approved) = deployment
        .api(
            0,
            "POST",
            "/models/filler-1/approve",
            Some(json!({"version": disabled["version"]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{approved}");

    // With 1000 models served, no further approval passes, of a pending model or a disabled one.
    {
        let client = deployment.database.pool.get().await.expect("connection");
        client
            .execute(
                "UPDATE models SET status = 'approved' WHERE name <> 'one-more'",
                &[],
            )
            .await
            .expect("approved");
    }
    let shown = deployment.api(0, "GET", "/models/one-more", None).await.1;
    let (status, refused) = deployment
        .api(
            0,
            "POST",
            "/models/one-more/approve",
            Some(json!({"version": shown["version"]})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
}

/// Groups are data: one is added and described; one with models cannot be removed; a model moves
/// between groups; an empty group can be removed, at the version read.
#[tokio::test(flavor = "multi_thread")]
async fn groups_are_added_changed_and_removed_through_the_api() {
    let deployment = Deployment::start().await;
    let (status, created) = deployment
        .api(
            0,
            "POST",
            "/model-groups",
            Some(json!({"name": "group-new", "description": "Spare capacity"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let (status, _) = deployment
        .api(
            0,
            "POST",
            "/model-groups",
            Some(json!({"name": "group-new"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, changed) = deployment
        .api(
            1,
            "PATCH",
            "/model-groups/group-new",
            Some(json!({"version": created["version"], "description": "Overflow"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["version"], 2);

    // A group with models cannot be removed.
    let (status, refused) = deployment
        .api(1, "DELETE", "/model-groups/group-a?version=1", None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");

    // A model moved to the new group, and back: the group then has no models and can be
    // removed at its version.
    let (_, model) = deployment
        .api(0, "GET", &format!("/models/{SEEDED}"), None)
        .await;
    let (status, moved) = deployment
        .api(
            1,
            "PATCH",
            &format!("/models/{SEEDED}"),
            Some(json!({"version": model["version"], "group": "group-new"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(moved["group"], "group-new");
    deployment
        .api(
            1,
            "PATCH",
            &format!("/models/{SEEDED}"),
            Some(json!({"version": moved["version"], "group": GROUP})),
        )
        .await;
    let (status, _) = deployment
        .api(0, "DELETE", "/model-groups/group-new?version=1", None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "a stale version");
    let (status, _) = deployment
        .api(0, "DELETE", "/model-groups/group-new?version=2", None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, groups) = deployment.api(0, "GET", "/model-groups", None).await;
    let names: Vec<&str> = groups["items"]
        .as_array()
        .expect("groups")
        .iter()
        .map(|group| group["name"].as_str().expect("a name"))
        .collect();
    assert_eq!(names, ["group-a", "group-k"]);
}
