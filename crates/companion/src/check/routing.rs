//! Which server group serves the requested model.
//!
//! The service owns the mapping from model to server group. The group header must only ever
//! come from the gateway check, because the group routes match any path under `/v1/` or `/v2/`:
//!
//! - A request that names an approved model is allowed with its group's header, replacing any
//!   value the caller sent.
//! - A request that names a model the registry lacks, or one pending approval or disabled, is
//!   refused with 403 and a reason the caller can read (`model_not_registered`,
//!   `model_pending_approval`, `model_disabled`), whatever header it carries.
//! - A request to one of [`PATHS_WITHOUT_A_MODEL`] is allowed, whatever model its body names,
//!   with the group header removed, so only those paths' exact routes can match, and with a new
//!   request id, by which the model list finds the caller. Any other request that names no model
//!   is refused.
//! - A request to any other path is refused unless the path is one of the model APIs the
//!   policies have an action for ([`action_for_path`]): chat completions, the Responses API,
//!   embeddings, Anthropic messages, speech, transcription, images and KServe's inference, model metadata, and readiness paths. The group routes match
//!   every path under `/v1/` and `/v2/`, and agentgateway reads a path it has no API type for as a
//!   chat completion, so without this rule a request to an API this deployment does not support
//!   (image variations, audio translations, files, and so on) could reach a server group. This holds
//!   whichever policy the settings choose.
//! - A request whose body is larger than agentgateway holds before choosing a route
//!   (`frontendPolicies.http.maxBufferSize`, the deployment's one body size limit) is refused with
//!   413 at the gateway check, before any server is reached.
//! - A server check is refused unless its model, which agentgateway parsed from the request, is
//!   the model the gateway check routed on (the routed model header that check set).
//! - A request asking to switch protocols (an `upgrade` header, such as for WebSocket) is refused
//!   except on the configured live voice path. A server that accepted the switch would turn the connection into a tunnel whose later traffic
//!   no check sees and nothing charges.
//!
//! The mapping is the model registry held in memory (see [`crate::groups`]), which follows the
//! database while the service runs.
//!
//! KServe names the model in the path, not the body, and binary tensor bodies have no model
//! field. Under `/v2/` the model comes only from the path `/v2/models/{name}` and everything under
//! it, never from the body, so the gateway check sees the same model as the server check, whose
//! policy reads the same path segment. Any other `/v2/` path names no model.

use std::collections::HashMap;
use std::sync::Arc;

use crate::check::input::CheckInput;
use crate::check::pipeline::Refusal;
use crate::check::policy::action_for_path;
use crate::config::MAX_NAME_BYTES;
use crate::groups::{ModelGroups, Status};

/// The exact paths a request may use without naming a model: the model lists and KServe's
/// server-level health and metadata paths. Each has an exact-path route to this service.
pub const PATHS_WITHOUT_A_MODEL: [&str; 5] = [
    "/v1/models",
    "/models",
    "/v2",
    "/v2/health/live",
    "/v2/health/ready",
];

/// KServe paths that name a model: `/v2/models/{name}` and everything under it.
const KSERVE_MODEL_PREFIX: &str = "/v2/models/";

/// The reason the audit log records for a refused model the registry lacks. The list of models
/// callers asked for that are not registered finds the refusals by it, through an index whose
/// condition names it (see [`crate::migrations::INDEXES`]), so it must never change.
pub const NOT_REGISTERED_REASON: &str = "the model is not registered";

/// Where a request goes.
#[derive(Clone, Debug, PartialEq)]
pub enum Route {
    /// To this model's server group.
    Group {
        model: String,
        group: String,
    },
    /// A path that needs no model.
    WithoutModel,
    /// Refused for its model, which the audit record names: one the registry lacks (no group),
    /// or one pending approval or disabled.
    RefuseModel {
        model: String,
        group: Option<String>,
        refusal: Refusal,
    },
    Refuse(Refusal),
}

/// The model-to-group mapping.
#[derive(Clone, Debug, Default)]
pub struct ModelRouting {
    groups: Arc<ModelGroups>,
    pub(crate) live_voice: Option<String>,
}

impl ModelRouting {
    /// Routing by fixed groups: `groups` maps each model to its group.
    pub fn new(groups: HashMap<String, String>) -> Self {
        Self::live(Arc::new(ModelGroups::new(groups)))
    }

    /// Routing by the groups held in `groups`, which may change while the service runs.
    pub fn live(groups: Arc<ModelGroups>) -> Self {
        Self {
            groups,
            live_voice: None,
        }
    }

    /// The route of a gateway check.
    pub fn route_gateway_check(&self, check: &CheckInput) -> Route {
        if check.path == "/v1/realtime" {
            if !check.upgrade || self.live_voice.is_none() || check.model != self.live_voice {
                return Route::Refuse(Refusal::new(
                    404,
                    "unsupported_path",
                    "This voice session is unavailable.",
                    "live voice is disabled or the upgrade does not name its model",
                ));
            }
        } else if check.upgrade {
            return Route::Refuse(upgrade_refusal());
        }
        if check.body_too_large {
            return Route::Refuse(Refusal::new(
                413,
                "body_too_large",
                "The request body is larger than this gateway accepts.",
                "the request body is larger than the gateway's body size limit",
            ));
        }
        let path = check.path.as_str();
        // These paths are decided by the path alone, before any model the body names: they
        // never reach a server group, so whatever the body says, the routing headers go.
        if PATHS_WITHOUT_A_MODEL.contains(&path) {
            return Route::WithoutModel;
        }
        if matches!(path, "/v1/images/generations" | "/v1/images/edits")
            && check.model.is_some()
            && check.image.is_none()
        {
            return Route::Refuse(Refusal::new(
                400,
                "invalid_image_options",
                "Provide valid image size, quality and count.",
                "invalid image options",
            ));
        }
        if path == "/v1/audio/speech" && check.input_characters.is_none() {
            return Route::Refuse(Refusal::new(
                400,
                "invalid_input",
                "Speech needs a nonempty input string.",
                "missing speech input",
            ));
        }
        if action_for_path(path).is_none() {
            return Route::Refuse(Refusal::new(
                404,
                "unsupported_path",
                "This gateway does not serve this path.",
                "the path is not an API this gateway serves",
            ));
        }
        let model = if path == "/v2" || path.starts_with("/v2/") {
            kserve_model(path)
        } else {
            check.model.as_deref()
        };
        match model {
            Some(model) => self.group_of(model),
            None => Route::Refuse(Refusal::new(
                400,
                "model_required",
                "This request names no model.",
                "the request names no model",
            )),
        }
    }

    /// The route of a server check: the model the server's policy sent must be the model the
    /// gateway check routed on, and the group is the one the gateway check routed to (its group
    /// header), which the request's route matched. Looking the group up again could name another
    /// group if an admin moved the model in between, and the policy and audit record would then
    /// describe a group other than the one whose server is being tried. Without the header, the
    /// model must be in a group now.
    pub fn route_server_check(&self, check: &CheckInput) -> Route {
        if check.upgrade {
            return Route::Refuse(upgrade_refusal());
        }
        match check.model.as_deref() {
            Some(model) if check.routed_model.as_deref() != Some(model) => {
                Route::Refuse(Refusal::new(
                    400,
                    "model_mismatch",
                    "The model in the request differs from the model it was routed on.",
                    "the server check's model differs from the model the gateway check routed on",
                ))
            }
            Some(model) => match check.routed_group.as_deref() {
                Some(group) if crate::config::is_plain_name(group) => match invalid_model(model) {
                    Some(refusal) => Route::Refuse(refusal),
                    None => Route::Group {
                        model: model.to_owned(),
                        group: group.to_owned(),
                    },
                },
                _ => self.group_of(model),
            },
            None => Route::Refuse(Refusal::new(
                400,
                "model_required",
                "This request names no model.",
                "the server check carries no model",
            )),
        }
    }

    fn group_of(&self, model: &str) -> Route {
        if let Some(refusal) = invalid_model(model) {
            return Route::Refuse(refusal);
        }
        let groups = self.groups.current();
        let (group, refusal) = match groups.lookup(model) {
            Some((group, Status::Approved)) => {
                return Route::Group {
                    model: model.to_owned(),
                    group: group.to_owned(),
                };
            }
            Some((group, Status::Pending)) => (
                Some(group),
                Refusal::new(
                    403,
                    "model_pending_approval",
                    "This model is waiting for an administrator's approval.",
                    "the model is pending approval",
                ),
            ),
            Some((group, Status::Disabled)) => (
                Some(group),
                Refusal::new(
                    403,
                    "model_disabled",
                    "This model has been disabled by an administrator.",
                    "the model is disabled",
                ),
            ),
            None => (
                None,
                Refusal::new(
                    403,
                    "model_not_registered",
                    "This model is not registered with this gateway. Ask an administrator to \
                     add it.",
                    NOT_REGISTERED_REASON,
                ),
            ),
        };
        Route::RefuseModel {
            model: model.to_owned(),
            group: group.map(str::to_owned),
            refusal,
        }
    }
}

/// The refusal of a model name that is empty, too long, or not storable text, if it is one.
fn invalid_model(model: &str) -> Option<Refusal> {
    (model.is_empty() || model.len() > MAX_NAME_BYTES || model.contains('\0')).then(|| {
        Refusal::new(
            400,
            "invalid_model",
            "The model name is not valid.",
            "the model name is empty, too long, or not storable text",
        )
    })
}

/// The refusal of a request asking to switch protocols.
fn upgrade_refusal() -> Refusal {
    Refusal::new(
        400,
        "upgrade_not_supported",
        "This path does not support protocol upgrades. Send the request without an Upgrade header.",
        "the request asks to switch protocols",
    )
}

/// The model a KServe path names: `{name}` in `/v2/models/{name}` and everything under it.
fn kserve_model(path: &str) -> Option<&str> {
    let rest = path.strip_prefix(KSERVE_MODEL_PREFIX)?;
    let name = rest.split('/').next().unwrap_or_default();
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::input::Point;

    fn routing() -> ModelRouting {
        ModelRouting::new(HashMap::from([
            ("model-a".to_owned(), "group-a".to_owned()),
            ("fraud-detector".to_owned(), "group-k".to_owned()),
        ]))
    }

    fn check(point: Point, path: &str, model: Option<&str>) -> CheckInput {
        CheckInput {
            point,
            path: path.to_owned(),
            request_id: None,
            model: model.map(str::to_owned),
            body_too_large: false,
            image: None,
            input_characters: None,
            service_tier: None,
            // The gateway check routed on the same model, unless a test says otherwise.
            routed_model: model.map(str::to_owned),
            routed_group: None,
            token: None,
            credentials: Default::default(),
            identity: None,
            upgrade: false,
        }
    }

    fn gateway(path: &str, model: Option<&str>) -> Route {
        routing().route_gateway_check(&check(Point::Gateway, path, model))
    }

    fn group(model: &str, group: &str) -> Route {
        Route::Group {
            model: model.to_owned(),
            group: group.to_owned(),
        }
    }

    fn status(route: Route) -> u16 {
        match route {
            Route::Refuse(refusal) | Route::RefuseModel { refusal, .. } => refusal.status,
            other => panic!("not refused: {other:?}"),
        }
    }

    /// The status and error type of a refusal.
    fn refusal(route: Route) -> (u16, String) {
        match route {
            Route::Refuse(refusal) | Route::RefuseModel { refusal, .. } => (
                refusal.status,
                refusal.body["error"]["type"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            ),
            other => panic!("not refused: {other:?}"),
        }
    }

    fn unsupported() -> (u16, String) {
        (404, "unsupported_path".to_owned())
    }

    #[test]
    fn a_model_in_a_group_goes_to_that_group() {
        assert_eq!(
            gateway("/v1/chat/completions", Some("model-a")),
            group("model-a", "group-a")
        );
        assert_eq!(
            refusal(gateway("/v1/chat/completions", Some("model-x"))),
            (403, "model_not_registered".to_owned())
        );
        assert_eq!(status(gateway("/v1/chat/completions", Some(""))), 400);
        assert_eq!(status(gateway("/v1/chat/completions", Some("a\0b"))), 400);
    }

    /// A model the registry lacks, one pending approval and a disabled one are each refused with
    /// their own reason, naming the model and, when it has one, its group.
    #[test]
    fn only_approved_models_are_routed() {
        let routing = ModelRouting::live(Arc::new(ModelGroups::holding(
            crate::groups::Groups::with_status([
                ("ok".to_owned(), "g".to_owned(), Status::Approved),
                ("waiting".to_owned(), "g".to_owned(), Status::Pending),
                ("off".to_owned(), "h".to_owned(), Status::Disabled),
            ]),
        )));
        let route = |model: &str| {
            routing.route_gateway_check(&check(Point::Gateway, "/v1/chat/completions", Some(model)))
        };
        assert_eq!(route("ok"), group("ok", "g"));
        for (model, group, kind, reason) in [
            (
                "unknown",
                None,
                "model_not_registered",
                NOT_REGISTERED_REASON,
            ),
            (
                "waiting",
                Some("g"),
                "model_pending_approval",
                "the model is pending approval",
            ),
            ("off", Some("h"), "model_disabled", "the model is disabled"),
        ] {
            match route(model) {
                Route::RefuseModel {
                    model: refused,
                    group: refused_group,
                    refusal,
                } => {
                    assert_eq!(refused, model);
                    assert_eq!(refused_group.as_deref(), group, "{model}");
                    assert_eq!(refusal.status, 403, "{model}");
                    assert_eq!(refusal.body["error"]["type"], kind, "{model}");
                    assert_eq!(refusal.reason, reason, "{model}");
                }
                other => panic!("{model} not refused: {other:?}"),
            }
        }
    }

    /// The index the list of unregistered models reads names the refusal's recorded reason.
    #[test]
    fn the_unregistered_models_index_names_the_refusal_reason() {
        let index = crate::migrations::INDEXES
            .iter()
            .find(|step| step.name == "audit_log_unregistered_models")
            .expect("the index step");
        assert!(
            index
                .on
                .ends_with(&format!("reason = '{NOT_REGISTERED_REASON}'")),
            "{}",
            index.on
        );
    }

    #[test]
    fn only_the_fixed_paths_may_name_no_model() {
        for path in PATHS_WITHOUT_A_MODEL {
            assert_eq!(gateway(path, None), Route::WithoutModel, "{path}");
        }
        assert_eq!(
            refusal(gateway("/v1/chat/completions", None)),
            (400, "model_required".to_owned())
        );
        for path in [
            "/v1/foo",
            "/v2/repository/index",
            "/v2/models/",
            "/v2/models",
        ] {
            assert_eq!(refusal(gateway(path, None)), unsupported(), "{path}");
        }
    }

    #[test]
    fn only_the_model_apis_with_a_policy_action_reach_a_group() {
        // Other APIs, the model's own path, MCP and agent-to-agent paths, and admin paths are
        // refused even when the body names a model that has a group.
        for path in [
            "/v1/responses/compact",
            "/v1/completions",
            "/v1/moderations",
            "/v1/files",
            "/v1/batches",
            "/v1/rerank",
            "/v1/realtime",
            "/v1/messages/count_tokens",
            "/v1/models/model-a",
            "/v1/chat/completions/",
            "/v1//chat/completions",
            "/other/v1/chat/completions",
            "/chat/completions",
            "/mcp",
            "/sse",
            "/",
            "/.well-known/agent-card.json",
            "/admin",
            "/v2/models/fraud-detector/generate",
        ] {
            assert_eq!(
                refusal(gateway(path, Some("model-a"))),
                unsupported(),
                "{path}"
            );
        }
        for path in [
            "/v1/chat/completions",
            "/v1/responses",
            "/v1/embeddings",
            "/v1/messages",
        ] {
            assert_eq!(
                gateway(path, Some("model-a")),
                group("model-a", "group-a"),
                "{path}"
            );
        }
    }

    #[test]
    fn a_request_asking_to_switch_protocols_is_refused_at_both_checks() {
        let upgrade = |point: Point, path: &str, model: Option<&str>| CheckInput {
            upgrade: true,
            ..check(point, path, model)
        };
        let routing = routing();
        for (path, model) in [
            ("/v2/models/fraud-detector/infer", None),
            ("/v1/chat/completions", Some("model-a")),
            ("/v1/models", None),
        ] {
            assert_eq!(
                refusal(routing.route_gateway_check(&upgrade(Point::Gateway, path, model))),
                (400, "upgrade_not_supported".to_owned()),
                "{path}"
            );
        }
        let server = Point::Server {
            label: "a-primary".to_owned(),
        };
        assert_eq!(
            refusal(routing.route_server_check(&upgrade(
                server,
                "/v1/chat/completions",
                Some("model-a")
            ))),
            (400, "upgrade_not_supported".to_owned())
        );
    }

    #[test]
    fn the_paths_without_a_model_ignore_any_model_the_body_names() {
        for path in PATHS_WITHOUT_A_MODEL {
            for model in [Some("model-a"), Some("unknown-model"), Some(""), None] {
                assert_eq!(
                    gateway(path, model),
                    Route::WithoutModel,
                    "{path} {model:?}"
                );
            }
        }
    }

    #[test]
    fn under_v2_the_model_comes_only_from_the_path() {
        for path in [
            "/v2/models/fraud-detector",
            "/v2/models/fraud-detector/infer",
            "/v2/models/fraud-detector/ready",
            "/v2/models/fraud-detector/versions/1/infer",
        ] {
            assert_eq!(
                gateway(path, None),
                group("fraud-detector", "group-k"),
                "{path}"
            );
            // A body naming another grouped model counts for nothing.
            assert_eq!(
                gateway(path, Some("model-a")),
                group("fraud-detector", "group-k"),
                "{path}"
            );
        }
        assert_eq!(status(gateway("/v2/models/unknown/infer", None)), 403);
        assert_eq!(
            refusal(gateway("/v2/repository/index", Some("model-a"))),
            unsupported()
        );
        assert_eq!(
            refusal(gateway("/v2/models/", Some("model-a"))),
            unsupported()
        );
        // The model list path under /v2 needs no model even if the body names one.
        assert_eq!(
            gateway("/v2/health/ready", Some("model-a")),
            Route::WithoutModel
        );
    }

    #[test]
    fn a_server_check_needs_a_model_in_a_group() {
        let server = || Point::Server {
            label: "a-primary".to_owned(),
        };
        let routing = routing();
        assert_eq!(
            routing.route_server_check(&check(server(), "/v1/chat/completions", Some("model-a"))),
            group("model-a", "group-a")
        );
        assert_eq!(
            status(routing.route_server_check(&check(server(), "/v1/chat/completions", None))),
            400
        );
        assert_eq!(
            status(routing.route_server_check(&check(server(), "/v1/chat/completions", Some("x")))),
            403
        );
    }

    /// The server check names the group the gateway check routed to, even if an admin has moved
    /// the model to another group since, because that group's route is the one being tried.
    #[test]
    fn a_server_check_keeps_the_group_the_gateway_check_routed_to() {
        let server = Point::Server {
            label: "a-primary".to_owned(),
        };
        let mut input = check(server, "/v1/chat/completions", Some("model-a"));
        input.routed_group = Some("group-old".to_owned());
        assert_eq!(
            routing().route_server_check(&input),
            group("model-a", "group-old")
        );
        input.model = Some(String::new());
        input.routed_model = Some(String::new());
        assert_eq!(status(routing().route_server_check(&input)), 400);
    }

    #[test]
    fn a_server_check_refuses_a_model_other_than_the_routed_one() {
        let server = Point::Server {
            label: "a-primary".to_owned(),
        };
        let routing = routing();
        // Another model of a group, and a request the gateway check routed on no model at all.
        for routed in [Some("fraud-detector"), None] {
            let mut input = check(server.clone(), "/v1/chat/completions", Some("model-a"));
            input.routed_model = routed.map(str::to_owned);
            assert_eq!(
                refusal(routing.route_server_check(&input)),
                (400, "model_mismatch".to_owned()),
                "routed on {routed:?}"
            );
        }
    }

    #[test]
    fn a_body_over_the_limit_is_refused_with_413_on_every_path() {
        let routing = routing();
        for (path, model) in [
            ("/v1/chat/completions", None),
            ("/v2/models/fraud-detector/infer", None),
            ("/v1/models", None),
        ] {
            let mut input = check(Point::Gateway, path, model);
            input.body_too_large = true;
            assert_eq!(
                refusal(routing.route_gateway_check(&input)),
                (413, "body_too_large".to_owned()),
                "{path}"
            );
        }
    }
}
