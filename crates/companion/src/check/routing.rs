//! Which server group serves the requested model.
//!
//! The service owns the mapping from model to server group. The group header must only ever
//! come from the gateway check, because the group routes match any path under `/v1/` or `/v2/`:
//!
//! - A request that names a model in a group is allowed with the group header, replacing any
//!   value the caller sent.
//! - A request that names a model in no group is refused, whatever header it carries.
//! - A request to one of [`PATHS_WITHOUT_A_MODEL`] is allowed, whatever model its body names,
//!   with the group header removed, so only those paths' exact routes can match, and with a new
//!   request id, by which the model list finds the caller. Any other request that names no model
//!   is refused.
//!
//! KServe names the model in the path, not the body, and binary tensor bodies have no model
//! field. Under `/v2/` the model comes only from the path `/v2/models/{name}` and everything under
//! it, never from the body, so the gateway check sees the same model as the server check, whose
//! policy reads the same path segment. Any other `/v2/` path names no model.

use std::collections::HashMap;

use crate::check::input::CheckInput;
use crate::check::pipeline::Refusal;
use crate::config::MAX_NAME_BYTES;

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
    Refuse(Refusal),
}

/// The model-to-group mapping from the settings.
#[derive(Clone, Debug, Default)]
pub struct ModelRouting {
    groups: HashMap<String, String>,
}

impl ModelRouting {
    /// `groups` maps each model to its group.
    pub fn new(groups: HashMap<String, String>) -> Self {
        Self { groups }
    }

    /// The route of a gateway check.
    pub fn route_gateway_check(&self, check: &CheckInput) -> Route {
        let path = check.path.as_str();
        // These paths are decided by the path alone, before any model the body names: they
        // never reach a server group, so whatever the body says, the routing headers go.
        if PATHS_WITHOUT_A_MODEL.contains(&path) {
            return Route::WithoutModel;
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

    /// The route of a server check: the model the server's policy sent must be in a group.
    pub fn route_server_check(&self, check: &CheckInput) -> Route {
        match check.model.as_deref() {
            Some(model) => self.group_of(model),
            None => Route::Refuse(Refusal::new(
                400,
                "model_required",
                "This request names no model.",
                "the server check carries no model",
            )),
        }
    }

    fn group_of(&self, model: &str) -> Route {
        if model.is_empty() || model.len() > MAX_NAME_BYTES || model.contains('\0') {
            return Route::Refuse(Refusal::new(
                400,
                "invalid_model",
                "The model name is not valid.",
                "the model name is empty, too long, or not storable text",
            ));
        }
        match self.groups.get(model) {
            Some(group) => Route::Group {
                model: model.to_owned(),
                group: group.clone(),
            },
            None => Route::Refuse(Refusal::new(
                404,
                "model_not_found",
                "No server group serves this model.",
                "no server group serves the model",
            )),
        }
    }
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
            token: None,
            api_key: None,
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
            Route::Refuse(refusal) => refusal.status,
            other => panic!("not refused: {other:?}"),
        }
    }

    #[test]
    fn a_model_in_a_group_goes_to_that_group() {
        assert_eq!(
            gateway("/v1/chat/completions", Some("model-a")),
            group("model-a", "group-a")
        );
        assert_eq!(
            status(gateway("/v1/chat/completions", Some("model-x"))),
            404
        );
        assert_eq!(status(gateway("/v1/chat/completions", Some(""))), 400);
        assert_eq!(status(gateway("/v1/chat/completions", Some("a\0b"))), 400);
    }

    #[test]
    fn only_the_fixed_paths_may_name_no_model() {
        for path in PATHS_WITHOUT_A_MODEL {
            assert_eq!(gateway(path, None), Route::WithoutModel, "{path}");
        }
        for path in [
            "/v1/foo",
            "/v1/chat/completions",
            "/v2/repository/index",
            "/v2/models/",
            "/v2/models",
        ] {
            assert_eq!(status(gateway(path, None)), 400, "{path}");
        }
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
        assert_eq!(status(gateway("/v2/models/unknown/infer", None)), 404);
        assert_eq!(
            status(gateway("/v2/repository/index", Some("model-a"))),
            400
        );
        assert_eq!(status(gateway("/v2/models/", Some("model-a"))), 400);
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
            404
        );
    }
}
