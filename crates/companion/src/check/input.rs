//! What a check request says, read from agentgateway's `ext_authz` call.
//!
//! The gateway's policies send:
//!
//! - which check this is, in `protocol.grpc.context` (the check request's `context_extensions`):
//!   `check: gateway` for the gateway-level check, and `server: <label>` for the check before
//!   each attempt at that server;
//! - the requested model, in the metadata entry [`MODEL_ENTRY`] as `{'model': ...}`; at the
//!   gateway check, `{'bodyTooLarge': true}` instead when the body is larger than agentgateway
//!   holds before choosing a route (`frontendPolicies.http.maxBufferSize`);
//! - the verified identity, in three metadata entries: [`TOKEN_ENTRY`] (`{'claims': jwt}`, null
//!   without a verified token), [`TOKEN_TYPE_ENTRY`] (`{'typ': ...}`, left out when the token has
//!   no type), and [`KEY_ENTRY`] (`{'apiKey': apiKey}`, null without a verified API key);
//! - the request's path and headers, which every check request carries.
//!
//! agentgateway drops a request's HTTP/2 upgrade (`Upgrade: h2c`) before any check, so the request
//! carries on as HTTP/1.1. Any other upgrade it passes on to the server once the checks allow the
//! request, and the check sees it as an `upgrade` header (see [`CheckInput::upgrade`]).

use envoy_types::ext_authz::v3::pb::CheckRequest;
use envoy_types::pb::envoy::service::auth::v3::AttributeContext;
use envoy_types::pb::google::protobuf::value::Kind;
use envoy_types::pb::google::protobuf::{ListValue, Struct, Value as ProtoValue};
use serde_json::{Map, Value};

use crate::{MODEL_GROUP_HEADER, REQUEST_ID_HEADER, ROUTED_MODEL_HEADER};

/// The metadata entry carrying the requested model.
pub const MODEL_ENTRY: &str = "agw-plus";
/// The metadata entry carrying a verified token's claims.
pub const TOKEN_ENTRY: &str = "agw-plus-token";
/// The metadata entry carrying a verified token's type header.
pub const TOKEN_TYPE_ENTRY: &str = "agw-plus-token-type";
/// The metadata entry carrying a verified API key's metadata.
pub const KEY_ENTRY: &str = "agw-plus-key";

/// The header asking to switch protocols. agentgateway passes header names on in lowercase.
const UPGRADE_HEADER: &str = "upgrade";

/// The context key and value that mark the gateway-level check.
pub const CHECK_CONTEXT: &str = "check";
pub const GATEWAY_CHECK: &str = "gateway";
/// The value of [`CHECK_CONTEXT`] that marks the check of an MCP route, which
/// [`crate::mcp::route_check`] answers.
pub const MCP_CHECK: &str = "mcp";
/// The context key carrying the server's label in a server check.
pub const SERVER_CONTEXT: &str = "server";

/// The longest server label accepted, in bytes.
const MAX_LABEL_BYTES: usize = 256;

/// The longest requested service tier kept; a longer one is left out.
const MAX_SERVICE_TIER_BYTES: usize = 64;

/// Which check is being made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Point {
    /// The gateway-level check, before a route is chosen.
    Gateway,
    /// The check before an attempt at the server with this label.
    Server { label: String },
}

impl Point {
    pub fn metric(&self) -> crate::metrics::Point {
        match self {
            Self::Gateway => crate::metrics::Point::Gateway,
            Self::Server { .. } => crate::metrics::Point::Server,
        }
    }
}

/// A verified access token, as agentgateway passed it on.
#[derive(Clone, Debug, PartialEq)]
pub struct Token {
    pub claims: Map<String, Value>,
    /// The token's `typ` header; `None` when the token has none.
    pub token_type: Option<String>,
}

/// What one check request says.
#[derive(Clone, Debug, PartialEq)]
pub struct CheckInput {
    pub point: Point,
    /// The request's path, without its query.
    pub path: String,
    /// The request id header as the gateway passed it on, if any. Only the server check trusts
    /// it, because only the gateway check can have set it.
    pub request_id: Option<String>,
    /// The model the policy's expression computed, when it is text.
    pub model: Option<String>,
    /// Whether the policy's expression marked the body as larger than the gateway holds.
    pub body_too_large: bool,
    pub input_characters: Option<i64>,
    pub image: Option<ImageOptions>,
    /// The service tier the body asks for, such as `priority`, at the gateway check. A price's
    /// service tier condition matches it when the usage report gives no tier.
    pub service_tier: Option<String>,
    /// The routed model header as the gateway passed it on, if any. Only the server check trusts
    /// it, because the gateway check replaces any value the caller sent.
    pub routed_model: Option<String>,
    /// The group header as the gateway passed it on, if any: the group the gateway check routed
    /// to. Only the server check trusts it, for the same reason.
    pub routed_group: Option<String>,
    pub token: Option<Token>,
    /// A verified API key's metadata.
    pub api_key: Option<Map<String, Value>>,
    /// Whether the request asks to switch to another protocol, such as WebSocket: it carries an
    /// `upgrade` header. A server that accepts the switch turns the connection into a tunnel
    /// whose later traffic no check sees.
    pub upgrade: bool,
}

/// Why a check request could not be read. This is a fault in the gateway's configuration, not
/// in the caller's request.
#[derive(Debug, PartialEq, Eq)]
pub enum InputError {
    /// The policy sent neither `check: gateway` nor `server: <label>`.
    UnknownPoint,
    /// The server label is empty, too long, or contains a NUL character.
    BadServerLabel,
}

impl std::fmt::Display for InputError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::UnknownPoint => {
                "the check's policy sent neither `check: gateway` nor `server: <label>` in its context"
            }
            Self::BadServerLabel => "the server label is empty, too long, or not storable text",
        })
    }
}

impl std::error::Error for InputError {}

/// Only the fields needed to match an image rate and count successful output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageOptions {
    pub size: String,
    pub quality: String,
    pub count: i64,
}

impl ImageOptions {
    pub fn read(fields: &Map<String, Value>) -> Option<Self> {
        let option = |key: &str| match fields.get(key) {
            None | Some(Value::Null) => Some("auto".to_owned()),
            Some(Value::String(value))
                if !value.is_empty() && value.len() <= 128 && !value.contains(char::is_control) =>
            {
                Some(value.clone())
            }
            _ => None,
        };
        let count = match fields.get("n") {
            None | Some(Value::Null) => 1,
            Some(value) => value.as_i64().or_else(|| {
                let n = value.as_f64()?;
                (n.fract() == 0.0 && (1.0..=i32::MAX as f64).contains(&n)).then_some(n as i64)
            })?,
        };
        // Bound the count so any supported unit rate fits the ledger after completion.
        let max_count = i64::MAX / crate::money::MAX_COST_PER_REQUEST_NANOS;
        (1..=max_count).contains(&count).then_some(Self {
            size: option("size")?,
            quality: option("quality")?,
            count,
        })
    }
}

impl CheckInput {
    pub(super) fn needs_upload(&self) -> bool {
        self.point == Point::Gateway
            && matches!(
                self.path.as_str(),
                "/v1/audio/transcriptions" | "/v1/images/edits"
            )
    }

    pub fn read(request: &CheckRequest) -> Result<Self, InputError> {
        let attributes = request.attributes.as_ref();
        let context = |key: &str| {
            attributes
                .and_then(|attributes| attributes.context_extensions.get(key))
                .map(String::as_str)
        };
        let point = match (context(SERVER_CONTEXT), context(CHECK_CONTEXT)) {
            (Some(label), _) => {
                if label.is_empty() || label.len() > MAX_LABEL_BYTES || label.contains('\0') {
                    return Err(InputError::BadServerLabel);
                }
                Point::Server {
                    label: label.to_owned(),
                }
            }
            (None, Some(GATEWAY_CHECK)) => Point::Gateway,
            _ => return Err(InputError::UnknownPoint),
        };
        let http = attributes
            .and_then(|attributes| attributes.request.as_ref())
            .and_then(|request| request.http.as_ref());
        let path = http.map(|http| http.path.as_str()).unwrap_or_default();
        let path = path
            .split_once('?')
            .map_or(path, |(path, _)| path)
            .to_owned();
        let request_id = http
            .and_then(|http| http.headers.get(REQUEST_ID_HEADER))
            .cloned();
        let routed_model = http
            .and_then(|http| http.headers.get(ROUTED_MODEL_HEADER))
            .cloned();
        let routed_group = http
            .and_then(|http| http.headers.get(MODEL_GROUP_HEADER))
            .cloned();
        let upgrade = http.is_some_and(|http| http.headers.contains_key(UPGRADE_HEADER));
        let metadata = |entry: &str| {
            attributes
                .and_then(|attributes| attributes.metadata_context.as_ref())
                .and_then(|metadata| metadata.filter_metadata.get(entry))
        };
        let field =
            |entry: &str, name: &str| metadata(entry).and_then(|entry| entry.fields.get(name));
        let model = match field(MODEL_ENTRY, "model").and_then(|value| value.kind.as_ref()) {
            Some(Kind::StringValue(model)) if model.len() <= crate::config::MAX_NAME_BYTES => {
                Some(model.clone())
            }
            Some(Kind::StringValue(_)) => Some(String::new()),
            _ => None,
        };
        let model = if path == "/v1/realtime" {
            http.and_then(|h| {
                if h.method != "GET"
                    || !h
                        .headers
                        .get(UPGRADE_HEADER)?
                        .eq_ignore_ascii_case("websocket")
                {
                    return None;
                }
                let mut query = form_urlencoded::parse(h.path.split_once('?')?.1.as_bytes());
                let (key, value) = query.next()?;
                (key == "model" && query.next().is_none()).then(|| value.into_owned())
            })
        } else {
            model
        };

        let body_too_large = matches!(
            field(MODEL_ENTRY, "bodyTooLarge").and_then(|value| value.kind.as_ref()),
            Some(Kind::BoolValue(true))
        );
        let token = attributes.and_then(verified_token);
        let api_key = match field(KEY_ENTRY, "apiKey").and_then(|value| value.kind.as_ref()) {
            Some(Kind::StructValue(key)) => Some(struct_to_json(key)),
            _ => None,
        };
        let image = if point == Point::Gateway && path == "/v1/images/generations" {
            metadata(MODEL_ENTRY).and_then(|data| {
                let mut options = Map::new();
                for name in ["n", "size", "quality"] {
                    let value = data.fields.get(name)?;
                    match value.kind.as_ref()? {
                        Kind::NullValue(_) | Kind::NumberValue(_) => {}
                        Kind::StringValue(s) if s.len() <= 128 => {}
                        _ => return None,
                    }
                    options.insert(name.to_owned(), value_to_json(value));
                }
                ImageOptions::read(&options)
            })
        } else {
            None
        };
        let service_tier = if point == Point::Gateway && path != "/v1/realtime" {
            match field(MODEL_ENTRY, "service_tier").and_then(|value| value.kind.as_ref()) {
                Some(Kind::StringValue(tier))
                    if !tier.is_empty()
                        && tier.len() <= MAX_SERVICE_TIER_BYTES
                        && !tier.contains(char::is_control) =>
                {
                    Some(tier.clone())
                }
                // Anything else names no tier: it is not a reason to refuse the request.
                _ => None,
            }
        } else {
            None
        };
        let path_is_speech = point == Point::Gateway && path == "/v1/audio/speech";
        Ok(Self {
            point,
            path,
            request_id,
            model,
            body_too_large,
            image,
            service_tier,
            input_characters: if path_is_speech {
                field(MODEL_ENTRY, "input").and_then(|value| match &value.kind {
                    Some(Kind::StringValue(text)) if !text.is_empty() => {
                        i64::try_from(text.chars().count()).ok()
                    }
                    _ => None,
                })
            } else {
                None
            },
            routed_model,
            routed_group,
            token,
            api_key,
            upgrade,
        })
    }
}

/// The access token the gateway verified, from the entries [`TOKEN_ENTRY`] and
/// [`TOKEN_TYPE_ENTRY`]. Callers cannot write these.
pub(crate) fn verified_token(attributes: &AttributeContext) -> Option<Token> {
    let entries = &attributes.metadata_context.as_ref()?.filter_metadata;
    let Some(Kind::StructValue(claims)) = &entries.get(TOKEN_ENTRY)?.fields.get("claims")?.kind
    else {
        return None;
    };
    let typ = entries
        .get(TOKEN_TYPE_ENTRY)
        .and_then(|entry| entry.fields.get("typ")?.kind.as_ref());
    Some(Token {
        claims: struct_to_json(claims),
        token_type: match typ {
            Some(Kind::StringValue(typ)) => Some(typ.clone()),
            _ => None,
        },
    })
}

/// A protocol buffer `Struct` as a JSON object.
pub fn struct_to_json(fields: &Struct) -> Map<String, Value> {
    fields
        .fields
        .iter()
        .map(|(key, value)| (key.clone(), value_to_json(value)))
        .collect()
}

fn value_to_json(value: &ProtoValue) -> Value {
    match &value.kind {
        None | Some(Kind::NullValue(_)) => Value::Null,
        Some(Kind::NumberValue(number)) => serde_json::Number::from_f64(*number)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        Some(Kind::StringValue(text)) => Value::String(text.clone()),
        Some(Kind::BoolValue(flag)) => Value::Bool(*flag),
        Some(Kind::StructValue(fields)) => Value::Object(struct_to_json(fields)),
        Some(Kind::ListValue(list)) => list.values.iter().map(value_to_json).collect(),
        // The protobuf type may gain kinds later; such a value counts as absent.
        Some(_) => Value::Null,
    }
}

/// A JSON object as a protocol buffer `Struct`.
pub fn json_to_struct(fields: &Map<String, Value>) -> Struct {
    let mut converted = Struct::default();
    converted.fields = fields
        .iter()
        .map(|(key, value)| (key.clone(), json_to_value(value)))
        .collect();
    converted
}

fn json_to_value(value: &Value) -> ProtoValue {
    let kind = match value {
        Value::Null => Kind::NullValue(0),
        Value::Bool(flag) => Kind::BoolValue(*flag),
        Value::Number(number) => Kind::NumberValue(number.as_f64().unwrap_or_default()),
        Value::String(text) => Kind::StringValue(text.clone()),
        Value::Array(items) => {
            let mut list = ListValue::default();
            list.values = items.iter().map(json_to_value).collect();
            Kind::ListValue(list)
        }
        Value::Object(fields) => Kind::StructValue(json_to_struct(fields)),
    };
    let mut converted = ProtoValue::default();
    converted.kind = Some(kind);
    converted
}

/// Builders for check requests shaped like agentgateway's, for tests here and elsewhere.
pub mod build {
    use envoy_types::ext_authz::v3::pb::CheckRequest;
    use envoy_types::pb::envoy::config::core::v3::Metadata;
    use envoy_types::pb::envoy::service::auth::v3::AttributeContext;
    use envoy_types::pb::envoy::service::auth::v3::attribute_context::{HttpRequest, Request};
    use serde_json::Value;

    use super::json_to_struct;

    /// A check request with this context, path, headers, and metadata entries (each a JSON
    /// object).
    pub fn check_request(
        context: &[(&str, &str)],
        path: &str,
        headers: &[(&str, &str)],
        metadata: &[(&str, Value)],
    ) -> CheckRequest {
        let mut http = HttpRequest::default();
        http.path = path.to_owned();
        for (name, value) in headers {
            http.headers.insert((*name).to_owned(), (*value).to_owned());
        }
        let mut request = Request::default();
        request.http = Some(http);
        let mut filter_metadata = Metadata::default();
        for (entry, value) in metadata {
            if let Value::Object(fields) = value {
                filter_metadata
                    .filter_metadata
                    .insert((*entry).to_owned(), json_to_struct(fields));
            }
        }
        let mut attributes = AttributeContext::default();
        attributes.request = Some(request);
        attributes.metadata_context = Some(filter_metadata);
        for (key, value) in context {
            attributes
                .context_extensions
                .insert((*key).to_owned(), (*value).to_owned());
        }
        let mut check = CheckRequest::default();
        check.attributes = Some(attributes);
        check
    }
}

#[cfg(test)]
mod tests {
    use super::build::check_request;
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_a_gateway_check_with_a_token() {
        let request = check_request(
            &[(CHECK_CONTEXT, GATEWAY_CHECK)],
            "/v1/chat/completions?stream=true",
            &[(REQUEST_ID_HEADER, "chosen-by-the-caller")],
            &[
                (MODEL_ENTRY, json!({"model": "model-a"})),
                (
                    TOKEN_ENTRY,
                    json!({"claims": {"iss": "https://issuer", "sub": "alice"}}),
                ),
                (TOKEN_TYPE_ENTRY, json!({"typ": "at+jwt"})),
                (KEY_ENTRY, json!({"apiKey": null})),
            ],
        );
        let input = CheckInput::read(&request).expect("readable");
        assert_eq!(input.point, Point::Gateway);
        assert_eq!(input.path, "/v1/chat/completions");
        assert_eq!(input.request_id.as_deref(), Some("chosen-by-the-caller"));
        assert_eq!(input.model.as_deref(), Some("model-a"));
        let token = input.token.expect("token");
        assert_eq!(token.claims["sub"], "alice");
        assert_eq!(token.token_type.as_deref(), Some("at+jwt"));
        assert_eq!(input.api_key, None);
        assert!(!input.upgrade);
    }

    #[test]
    fn reads_the_body_size_mark_and_the_routed_model() {
        let request = check_request(
            &[(SERVER_CONTEXT, "a-primary")],
            "/v1/chat/completions",
            &[
                (ROUTED_MODEL_HEADER, "model-a"),
                (MODEL_GROUP_HEADER, "group-a"),
            ],
            &[(MODEL_ENTRY, json!({"model": "model-b"}))],
        );
        let input = CheckInput::read(&request).expect("readable");
        assert_eq!(input.routed_model.as_deref(), Some("model-a"));
        assert_eq!(input.routed_group.as_deref(), Some("group-a"));
        assert_eq!(input.model.as_deref(), Some("model-b"));
        assert!(!input.body_too_large);

        let request = check_request(
            &[(CHECK_CONTEXT, GATEWAY_CHECK)],
            "/v1/chat/completions",
            &[],
            &[(MODEL_ENTRY, json!({"bodyTooLarge": true}))],
        );
        let input = CheckInput::read(&request).expect("readable");
        assert!(input.body_too_large);
        assert_eq!(input.model, None);
        assert_eq!(input.routed_model, None);
    }

    #[test]
    fn a_request_asking_to_switch_protocols_is_marked() {
        let request = check_request(
            &[(CHECK_CONTEXT, GATEWAY_CHECK)],
            "/v2/models/model-k/infer",
            &[("connection", "upgrade"), ("upgrade", "websocket")],
            &[],
        );
        assert!(CheckInput::read(&request).expect("readable").upgrade);
    }

    #[test]
    fn reads_a_server_check_with_an_api_key_and_no_token() {
        let request = check_request(
            &[(SERVER_CONTEXT, "a-primary")],
            "/v1/chat/completions",
            &[],
            &[
                (MODEL_ENTRY, json!({"model": "model-a"})),
                (TOKEN_ENTRY, json!({"claims": null})),
                (
                    KEY_ENTRY,
                    json!({"apiKey": {"team": "blue", "key": "<redacted>"}}),
                ),
            ],
        );
        let input = CheckInput::read(&request).expect("readable");
        assert_eq!(
            input.point,
            Point::Server {
                label: "a-primary".to_owned()
            }
        );
        assert_eq!(input.token, None);
        assert_eq!(input.api_key.expect("key")["team"], "blue");
    }

    #[test]
    fn a_check_without_a_known_point_or_with_a_bad_label_cannot_be_read() {
        let unknown = check_request(&[(CHECK_CONTEXT, "route")], "/", &[], &[]);
        assert_eq!(CheckInput::read(&unknown), Err(InputError::UnknownPoint));
        assert_eq!(
            CheckInput::read(&CheckRequest::default()),
            Err(InputError::UnknownPoint)
        );
        for label in ["", "a\0b"] {
            let bad = check_request(&[(SERVER_CONTEXT, label)], "/", &[], &[]);
            assert_eq!(CheckInput::read(&bad), Err(InputError::BadServerLabel));
        }
    }

    #[test]
    fn a_model_that_is_not_text_counts_as_no_model() {
        let request = check_request(
            &[(CHECK_CONTEXT, GATEWAY_CHECK)],
            "/v1/chat/completions",
            &[],
            &[(MODEL_ENTRY, json!({"model": 42}))],
        );
        assert_eq!(CheckInput::read(&request).expect("readable").model, None);
    }

    #[test]
    fn the_gateway_check_reads_the_requested_service_tier_and_ignores_a_bad_one() {
        let tier = |point: (&str, &str), value: serde_json::Value| {
            let request = check_request(
                &[point],
                "/v1/chat/completions",
                &[],
                &[(
                    MODEL_ENTRY,
                    json!({"model": "model-a", "service_tier": value}),
                )],
            );
            CheckInput::read(&request).expect("readable").service_tier
        };
        let gateway = (CHECK_CONTEXT, GATEWAY_CHECK);
        assert_eq!(
            tier(gateway, json!("priority")).as_deref(),
            Some("priority")
        );
        for bad in [
            json!(null),
            json!(""),
            json!(3),
            json!("a\u{0}b"),
            json!("x".repeat(65)),
        ] {
            assert_eq!(tier(gateway, bad.clone()), None, "{bad}");
        }
        // Only the gateway check's record is used for charging.
        assert_eq!(tier((SERVER_CONTEXT, "a-primary"), json!("priority")), None);
    }
}
