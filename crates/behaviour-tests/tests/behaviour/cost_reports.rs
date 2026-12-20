//! What agentgateway reports about the cost of each request, and how a cost report is matched to
//! the authorization checks made for the same request.
//!
//! The companion service charges budgets from these reports, so the cost must be the one
//! agentgateway's catalog sets (the only source of prices), it must appear in every report the deployment reads (the access log, its OpenTelemetry
//! export, and the cost metric), and each report must carry an id the authorization checks also
//! saw. A model with no price must be recognisable, because the companion service refuses it.

use std::time::Duration;

use behaviour_tests::address_from_gateway;
use behaviour_tests::ext_authz::{Decision, ExtAuthzServer, checked_header};
use behaviour_tests::gateway::{Gateway, LISTENER_PORT};
use behaviour_tests::issuer::{DEFAULT_AUDIENCE, TokenIssuer};
use behaviour_tests::metrics::{samples, scrape};
use behaviour_tests::model_server::{INPUT_TOKENS, ModelServer, OUTPUT_TOKENS};
use behaviour_tests::otlp::{OtlpLogsReceiver, attribute, int_attribute, string_attribute};
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::report_support::{
    COST_FIELD, COST_METRIC, assert_cost, chat, custom_ai_backend, expected_cost, model_samples,
    parse_cost, price_overlay, wait_for_access_log, wait_for_model_metric, wait_for_otlp_records,
};

/// The header the route-level check sets to a new id for each request.
const REQUEST_ID_HEADER: &str = "x-agw-plus-request-id";

/// The access log field (and OTLP attribute) the id is copied into.
const REQUEST_ID_FIELD: &str = "agw_plus.request_id";

/// A self-hosted model served through a `custom` provider, priced only by an entry in
/// agentgateway's `modelCatalog`.
const PRICED_MODEL: &str = "agw-plus-priced-model";

/// A model with a built-in price in agentgateway 1.8.1, served through the `openAI` provider.
const BUILT_IN_MODEL: &str = "gpt-4o-mini";

/// A model no catalog prices.
const UNPRICED_MODEL: &str = "agw-plus-unpriced-model";

/// The `id` field agentgateway puts in a check request (`attributes.request.http.id`).
fn check_request_id(check: &envoy_types::ext_authz::v3::pb::CheckRequest) -> String {
    check
        .attributes
        .as_ref()
        .and_then(|attributes| attributes.request.as_ref())
        .and_then(|request| request.http.as_ref())
        .map(|http| http.id.clone())
        .unwrap_or_default()
}

/// The access log settings: copy the request id header into every entry. Without
/// `otlp.fields`, the OTLP export uses the same fields.
fn access_log_with_request_id(otlp: &OtlpLogsReceiver) -> Value {
    json!({
        "add": {REQUEST_ID_FIELD: format!("request.headers[\"{REQUEST_ID_HEADER}\"]")},
        "otlp": {"host": address_from_gateway(otlp.port())},
    })
}

/// An `extAuthz` policy calling `server` over gRPC.
fn ext_authz(server: &ExtAuthzServer) -> Value {
    json!({"host": server.address_from_gateway()})
}

/// The deployment's arrangement: a route-level check that hands out a request id, a backend-level
/// check before each attempt, and a priced custom model. The id appears in every report of the
/// request, and the backend-level check sees it.
#[tokio::test(flavor = "multi_thread")]
async fn custom_price_is_the_reported_cost_with_an_id_the_checks_saw() {
    let model = ModelServer::start().await.expect("start model server");
    let route_check = ExtAuthzServer::start_with(
        Decision::AllowWithNewId {
            header: REQUEST_ID_HEADER.to_owned(),
        },
        Duration::ZERO,
    )
    .await
    .expect("start route-level check");
    let backend_check = ExtAuthzServer::start().await.expect("start backend check");
    let otlp = OtlpLogsReceiver::start()
        .await
        .expect("start OTLP receiver");
    let mut backend = custom_ai_backend("self-hosted", &model);
    backend["ai"]["policies"] = json!({"extAuthz": ext_authz(&backend_check)});
    let gateway = Gateway::start(json!({
        "config": {
            "logging": {"format": "json"},
            "modelCatalog": [price_overlay("custom", PRICED_MODEL, "3", "5")],
        },
        "frontendPolicies": {"accessLog": access_log_with_request_id(&otlp)},
        "gateways": {"default": {"port": LISTENER_PORT}},
        "routes": [{
            "name": "chat",
            "policies": {"extAuthz": ext_authz(&route_check)},
            "backends": [backend],
        }],
    }))
    .await
    .expect("start gateway");

    let reply = chat(&gateway, PRICED_MODEL, &[]).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);
    let cost = expected_cost(3.0, 5.0);

    let issued = route_check.issued_ids();
    assert_eq!(issued.len(), 1, "one route-level check, one id");
    let id = issued[0].as_str();
    let backend_checks = backend_check.checks();
    assert_eq!(backend_checks.len(), 1, "one backend-level check");
    assert_eq!(
        checked_header(&backend_checks[0], REQUEST_ID_HEADER),
        Some(id),
        "the backend-level check does not see the id the route-level check handed out"
    );
    assert_eq!(
        model.requests()[0].header(REQUEST_ID_HEADER),
        Some(id),
        "the id did not reach the model server"
    );
    // agentgateway's own `id` field cannot match a report to its checks: the two checks of this
    // one request carry different values.
    let route_checks = route_check.checks();
    assert_eq!(route_checks.len(), 1, "one route-level check");
    let route_check_id = check_request_id(&route_checks[0]);
    let backend_check_id = check_request_id(&backend_checks[0]);
    assert!(
        !route_check_id.is_empty(),
        "the route-level check has no id"
    );
    assert_ne!(
        route_check_id, backend_check_id,
        "the route-level and backend-level checks of one request share an id"
    );

    // (a) The access log.
    let entries = wait_for_access_log(&gateway, 1).await;
    let entry = &entries[0];
    let logged_cost = entry[COST_FIELD]
        .as_str()
        .unwrap_or_else(|| panic!("no {COST_FIELD} text in the access log entry: {entry}"));
    assert_cost(parse_cost(logged_cost), cost, "access log");
    assert_eq!(entry[REQUEST_ID_FIELD], id, "access log entry: {entry}");

    // (b) The OTLP export of the access log.
    let records = wait_for_otlp_records(&otlp, 1).await;
    let record = &records[0];
    let exported_cost = string_attribute(record, COST_FIELD)
        .unwrap_or_else(|| panic!("no {COST_FIELD} text attribute in the OTLP record: {record:?}"));
    assert_cost(parse_cost(exported_cost), cost, "OTLP export");
    assert_eq!(string_attribute(record, REQUEST_ID_FIELD), Some(id));
    assert_eq!(
        int_attribute(record, "gen_ai.usage.input_tokens"),
        Some(i64::try_from(INPUT_TOKENS).expect("small"))
    );
    assert_eq!(
        int_attribute(record, "gen_ai.usage.output_tokens"),
        Some(i64::try_from(OUTPUT_TOKENS).expect("small"))
    );

    // (c) The cost metric.
    let (_, series) = wait_for_model_metric(&gateway, COST_METRIC, PRICED_MODEL).await;
    assert_eq!(series.len(), 1, "one cost series for the model: {series:?}");
    assert_cost(series[0].value, cost, "cost metric");
}

/// The id comes from the route-level check, so a caller cannot choose it: a header the caller
/// sends with the same name is replaced. agentgateway's own trace id would also be visible to the
/// checks (in the `traceparent` header) and in the OTLP record, but only when tracing is on, and a
/// caller that sends a `traceparent` header chooses it, so two requests can share one trace id.
/// That is why the cost report is matched with the id the check hands out.
#[tokio::test(flavor = "multi_thread")]
async fn caller_cannot_choose_the_request_id_but_chooses_the_trace_id() {
    const CALLER_TRACEPARENT: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
    const CALLER_TRACE_ID: &str = "0af7651916cd43dd8448eb211c80319c";
    let model = ModelServer::start().await.expect("start model server");
    let route_check = ExtAuthzServer::start_with(
        Decision::AllowWithNewId {
            header: REQUEST_ID_HEADER.to_owned(),
        },
        Duration::ZERO,
    )
    .await
    .expect("start route-level check");
    let backend_check = ExtAuthzServer::start().await.expect("start backend check");
    let otlp = OtlpLogsReceiver::start()
        .await
        .expect("start OTLP receiver");
    let mut backend = custom_ai_backend("self-hosted", &model);
    backend["ai"]["policies"] = json!({"extAuthz": ext_authz(&backend_check)});
    let gateway = Gateway::start(json!({
        "config": {
            "logging": {"format": "json"},
            // Traces go to the log receiver, which does not accept them; only the trace ids in
            // the log records matter here.
            "tracing": {"otlpEndpoint": otlp.url_from_gateway(), "randomSampling": "true"},
        },
        "frontendPolicies": {"accessLog": access_log_with_request_id(&otlp)},
        "gateways": {"default": {"port": LISTENER_PORT}},
        "routes": [{
            "name": "chat",
            "policies": {"extAuthz": ext_authz(&route_check)},
            "backends": [backend],
        }],
    }))
    .await
    .expect("start gateway");

    let caller_headers = [
        (REQUEST_ID_HEADER, "chosen-by-the-caller"),
        ("traceparent", CALLER_TRACEPARENT),
    ];
    // The requests ask for different models, so each report can be told apart. They are sent one
    // after the other, so the n-th id handed out belongs to the n-th request.
    let models = ["first-model", "second-model"];
    for model_name in models {
        let reply = chat(&gateway, model_name, &caller_headers).await;
        assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);
    }

    let issued = route_check.issued_ids();
    assert_eq!(issued.len(), 2);
    assert_ne!(issued[0], issued[1], "each request gets its own id");
    let backend_ids: Vec<_> = backend_check
        .checks()
        .iter()
        .map(|check| checked_header(check, REQUEST_ID_HEADER).map(str::to_owned))
        .collect();
    assert_eq!(
        backend_ids,
        vec![Some(issued[0].clone()), Some(issued[1].clone())],
        "the backend-level checks should see the handed-out ids, not the caller's"
    );
    for check in route_check
        .checks()
        .iter()
        .chain(backend_check.checks().iter())
    {
        let traceparent = checked_header(check, "traceparent").unwrap_or_default();
        assert!(
            traceparent.contains(CALLER_TRACE_ID),
            "the checks should see the caller's trace id in `traceparent`: {traceparent:?}"
        );
    }

    let upstream = model.requests();
    for (index, model_name) in models.iter().enumerate() {
        let request = &upstream[index];
        assert_eq!(
            request.json().map(|body| body["model"].clone()),
            Some(json!(model_name)),
            "upstream requests arrived out of order"
        );
        // Exactly one value: the caller's own value must not survive next to the issued one.
        let values: Vec<_> = request
            .headers
            .get_all(REQUEST_ID_HEADER)
            .iter()
            .map(|value| value.to_str().unwrap_or("<not text>"))
            .collect();
        assert_eq!(values, vec![issued[index].as_str()], "{model_name}");
    }

    let records = wait_for_otlp_records(&otlp, 2).await;
    assert_eq!(records.len(), 2, "{records:?}");
    for (index, model_name) in models.iter().enumerate() {
        let record = records
            .iter()
            .find(|record| string_attribute(record, "gen_ai.request.model") == Some(model_name))
            .unwrap_or_else(|| panic!("no OTLP record for {model_name}: {records:?}"));
        assert_eq!(
            string_attribute(record, REQUEST_ID_FIELD),
            Some(issued[index].as_str()),
            "the report for {model_name} carries another request's id"
        );
    }
    for record in &records {
        let trace_id: String = record
            .trace_id
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            trace_id, CALLER_TRACE_ID,
            "both records carry the trace id the caller chose"
        );
    }
}

/// A catalog overlay in agentgateway's configuration sets a model's price. A price it sets for a
/// model name replaces agentgateway's built-in price for that model. The control gateway, without the overlay, shows
/// the built-in price is really there.
#[tokio::test(flavor = "multi_thread")]
async fn custom_price_replaces_the_built_in_price() {
    let model = ModelServer::start().await.expect("start model server");
    let built_in_otlp = OtlpLogsReceiver::start()
        .await
        .expect("start OTLP receiver");
    let overridden_otlp = OtlpLogsReceiver::start()
        .await
        .expect("start OTLP receiver");
    let config = |catalog: Value, otlp: &OtlpLogsReceiver| {
        json!({
            "config": {"logging": {"format": "json"}, "modelCatalog": catalog},
            "frontendPolicies": {"accessLog": {"otlp": {"host": address_from_gateway(otlp.port())}}},
            "gateways": {"default": {"port": LISTENER_PORT}},
            "routes": [{
                "name": "chat",
                "backends": [{"ai": {
                    "name": "openai",
                    "provider": {"openAI": {}},
                    // Plain HTTP to the fake instead of TLS to OpenAI.
                    "hostOverride": model.address_from_gateway(),
                }}],
            }],
        })
    };
    let (built_in, overridden) = tokio::join!(
        Gateway::start(config(json!([]), &built_in_otlp)),
        Gateway::start(config(
            json!([price_overlay("openai", BUILT_IN_MODEL, "1000", "2000")]),
            &overridden_otlp
        )),
    );
    let built_in = built_in.expect("start gateway with built-in prices");
    let overridden = overridden.expect("start gateway with the overlay");

    for gateway in [&built_in, &overridden] {
        let reply = chat(gateway, BUILT_IN_MODEL, &[]).await;
        assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);
    }
    let built_in_entry = &wait_for_access_log(&built_in, 1).await[0];
    let built_in_cost = parse_cost(
        built_in_entry[COST_FIELD]
            .as_str()
            .unwrap_or_else(|| panic!("{BUILT_IN_MODEL} has no built-in price: {built_in_entry}")),
    );
    let overridden_entry = &wait_for_access_log(&overridden, 1).await[0];
    let overridden_cost = parse_cost(
        overridden_entry[COST_FIELD]
            .as_str()
            .unwrap_or_else(|| panic!("no cost with the overlay: {overridden_entry}")),
    );
    let overlay_cost = expected_cost(1000.0, 2000.0);
    assert_cost(overridden_cost, overlay_cost, "access log with the overlay");
    assert!(
        (built_in_cost - overridden_cost).abs() > 1e-9,
        "the built-in cost {built_in_cost} equals the overlay's, so the test proves nothing"
    );

    // The OTLP export and the cost counter the ledger is reconciled against agree.
    for (gateway, otlp, cost, what) in [
        (&built_in, &built_in_otlp, built_in_cost, "built-in"),
        (&overridden, &overridden_otlp, overlay_cost, "overlay"),
    ] {
        let record = &wait_for_otlp_records(otlp, 1).await[0];
        let exported = string_attribute(record, COST_FIELD)
            .unwrap_or_else(|| panic!("{what}: no {COST_FIELD} text attribute: {record:?}"));
        assert_cost(parse_cost(exported), cost, &format!("{what} OTLP export"));
        let (_, series) = wait_for_model_metric(gateway, COST_METRIC, BUILT_IN_MODEL).await;
        assert_eq!(series.len(), 1, "{what}: {series:?}");
        assert_cost(series[0].value, cost, &format!("{what} cost metric"));
    }
}

/// Tiers that replace every built-in tier of a model, by service tier, with one that changes no
/// rate: an overlay entry replaces the built-in tiers of each service tier it gives tiers for.
/// The same tiers the example configuration gives each price (`SERVICE_TIERS`).
fn neutral_tiers() -> Value {
    let mut tiers = vec![json!({"rates": {}})];
    tiers.extend(
        SERVICE_TIERS
            .iter()
            .map(|tier| json!({"serviceTier": tier, "rates": {}})),
    );
    Value::Array(tiers)
}

/// Every service tier agentgateway 1.8.1 prices differently from the standard rates.
const SERVICE_TIERS: [&str; 6] = [
    "standard",
    "flex",
    "priority",
    "reserved",
    "ultrafast",
    "fast",
];

/// A built-in model's price tiers survive an overlay that sets only its rates: a reply served at
/// the `priority` service tier is priced at agentgateway's built-in priority rates, not ours.
/// Neutral tiers for every service tier in the overlay replace them, so the reply is priced at
/// our rates.
#[tokio::test(flavor = "multi_thread")]
async fn built_in_tiers_survive_an_overlay_unless_replaced_with_neutral_ones() {
    // A model server whose replies say they were served at the priority tier.
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", 0))
        .await
        .expect("bind");
    let port = listener.local_addr().expect("address").port();
    let app = axum::Router::new().fallback(|| async {
        axum::Json(json!({
            "id": "chatcmpl-tiers",
            "object": "chat.completion",
            "created": 1_800_000_000,
            "model": BUILT_IN_MODEL,
            "service_tier": "priority",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Hi"},
                "finish_reason": "stop",
            }],
            "usage": {
                "prompt_tokens": INPUT_TOKENS,
                "completion_tokens": OUTPUT_TOKENS,
                "total_tokens": INPUT_TOKENS + OUTPUT_TOKENS,
            },
        }))
    });
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let config = |model: Value| {
        json!({
            "config": {
                "logging": {"format": "json"},
                "modelCatalog": [{"inline": {"providers": {"openai": {"models": {
                    BUILT_IN_MODEL: model,
                }}}}}],
            },
            "gateways": {"default": {"port": LISTENER_PORT}},
            "routes": [{
                "name": "chat",
                "backends": [{"ai": {
                    "name": "openai",
                    "provider": {"openAI": {}},
                    "hostOverride": address_from_gateway(port),
                }}],
            }],
        })
    };
    let rates = json!({"input": "1000", "output": "2000"});
    let (rates_only, with_neutral_tiers) = tokio::join!(
        Gateway::start(config(json!({"rates": rates}))),
        Gateway::start(config(json!({"rates": rates, "tiers": neutral_tiers()}))),
    );
    let rates_only = rates_only.expect("start gateway with rates only");
    let with_neutral_tiers = with_neutral_tiers.expect("start gateway with neutral tiers");
    let mut costs = Vec::new();
    for gateway in [&rates_only, &with_neutral_tiers] {
        let reply = chat(gateway, BUILT_IN_MODEL, &[]).await;
        assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);
        let entry = &wait_for_access_log(gateway, 1).await[0];
        costs.push(parse_cost(
            entry[COST_FIELD]
                .as_str()
                .unwrap_or_else(|| panic!("no cost: {entry}")),
        ));
    }
    server.abort();
    let ours = expected_cost(1000.0, 2000.0);
    assert!(
        (costs[0] - ours).abs() > 1e-9,
        "with rates only, the built-in priority tier decides the cost: {}",
        costs[0]
    );
    assert_cost(
        costs[1],
        ours,
        "with neutral tiers, our rates decide the cost",
    );
}

/// A model with no price at all is reported with its token counts but without a cost, in the
/// access log, in the OTLP export, and in the cost metric. agentgateway counts the failed price
/// lookup as `Missing`.
#[tokio::test(flavor = "multi_thread")]
async fn model_without_a_price_is_reported_without_a_cost() {
    let model = ModelServer::start().await.expect("start model server");
    let otlp = OtlpLogsReceiver::start()
        .await
        .expect("start OTLP receiver");
    let gateway = Gateway::start(json!({
        "config": {"logging": {"format": "json"}},
        "frontendPolicies": {"accessLog": {"otlp": {"host": address_from_gateway(otlp.port())}}},
        "gateways": {"default": {"port": LISTENER_PORT}},
        "routes": [{"name": "chat", "backends": [custom_ai_backend("self-hosted", &model)]}],
    }))
    .await
    .expect("start gateway");

    let before = scrape(&gateway)
        .await
        .expect("scrape metrics before the request");
    let reply = chat(&gateway, UNPRICED_MODEL, &[]).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);

    let entry = &wait_for_access_log(&gateway, 1).await[0];
    assert!(entry.get(COST_FIELD).is_none(), "access log entry: {entry}");
    assert_eq!(entry["gen_ai.usage.input_tokens"], INPUT_TOKENS);
    assert_eq!(entry["gen_ai.usage.output_tokens"], OUTPUT_TOKENS);

    let record = &wait_for_otlp_records(&otlp, 1).await[0];
    // Absent with any value type, not only as text.
    assert!(
        attribute(record, COST_FIELD).is_none(),
        "OTLP record: {record:?}"
    );
    assert_eq!(
        int_attribute(record, "gen_ai.usage.input_tokens"),
        Some(i64::try_from(INPUT_TOKENS).expect("small"))
    );
    assert_eq!(
        int_attribute(record, "gen_ai.usage.output_tokens"),
        Some(i64::try_from(OUTPUT_TOKENS).expect("small"))
    );

    // The lookup is counted when the request is priced, so once it appears any cost would too.
    let (metrics, lookups) = wait_for_model_metric(
        &gateway,
        "agentgateway_cost_catalog_lookups_total",
        UNPRICED_MODEL,
    )
    .await;
    assert!(
        model_samples(&metrics, COST_METRIC, UNPRICED_MODEL).is_empty(),
        "{metrics}"
    );
    assert_eq!(lookups.len(), 1, "{lookups:?}");
    assert_eq!(lookups[0].labels["status"], "Missing");
    assert_eq!(
        missing_lookups(&metrics) - missing_lookups(&before),
        1.0,
        "the request should add one `Missing` lookup"
    );
    assert_cost(
        total(&metrics, COST_METRIC),
        total(&before, COST_METRIC),
        "the total of all cost series across the unpriced request",
    );
}

/// The number of `Missing` price lookups for the unpriced model; none when the series is absent.
fn missing_lookups(metrics: &str) -> f64 {
    model_samples(
        metrics,
        "agentgateway_cost_catalog_lookups_total",
        UNPRICED_MODEL,
    )
    .iter()
    .filter(|sample| sample.labels.get("status").map(String::as_str) == Some("Missing"))
    .map(|sample| sample.value)
    .sum()
}

/// The sum of every sample of metric `name`, whatever its labels.
fn total(metrics: &str, name: &str) -> f64 {
    samples(metrics, name)
        .iter()
        .map(|sample| sample.value)
        .sum()
}

/// Since 1.8 the recorded user prefers the token's email. Setting `standardAttributes.user`
/// explicitly makes it the user in the access log and its OTLP export; here the issuer and
/// subject, which identify a person across identity providers. The control gateway, without the
/// setting, records the email.
#[tokio::test(flavor = "multi_thread")]
async fn explicit_standard_user_attribute_is_the_recorded_user() {
    let model = ModelServer::start().await.expect("start model server");
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let otlp = OtlpLogsReceiver::start()
        .await
        .expect("start OTLP receiver");
    let config = |standard_attributes: Value| {
        json!({
            "config": {"logging": {"format": "json"}, "standardAttributes": standard_attributes},
            "frontendPolicies": {"accessLog": {"otlp": {"host": address_from_gateway(otlp.port())}}},
            "gateways": {"default": {"port": LISTENER_PORT}},
            "routes": [{
                "name": "chat",
                "policies": {"jwtAuth": {
                    "mode": "strict",
                    "issuer": issuer.issuer(),
                    "audiences": [DEFAULT_AUDIENCE],
                    "jwks": {"url": issuer.jwks_url_from_gateway()},
                }},
                "backends": [custom_ai_backend("self-hosted", &model)],
            }],
        })
    };
    let (default_user, explicit_user) = tokio::join!(
        Gateway::start(config(json!({}))),
        Gateway::start(config(json!({"user": "jwt.iss + '#' + jwt.sub"}))),
    );
    let default_user = default_user.expect("start gateway with the default user");
    let explicit_user = explicit_user.expect("start gateway with the explicit user");

    let mut claims = issuer.standard_claims("alice-subject");
    claims["email"] = json!("alice@example.com");
    let token = issuer.mint(Some("at+jwt"), &claims).expect("mint token");
    let authorization = format!("Bearer {token}");
    let expected_user = format!("{}#alice-subject", issuer.issuer());

    let reply = chat(
        &default_user,
        "any-model",
        &[("authorization", &authorization)],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);
    let entry = &wait_for_access_log(&default_user, 1).await[0];
    assert_eq!(entry["agentgateway.user"], "alice@example.com", "{entry}");
    // Wait for the control's record so the next one can be told apart.
    wait_for_otlp_records(&otlp, 1).await;

    let reply = chat(
        &explicit_user,
        "any-model",
        &[("authorization", &authorization)],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);
    let entry = &wait_for_access_log(&explicit_user, 1).await[0];
    assert_eq!(
        entry["agentgateway.user"],
        expected_user.as_str(),
        "{entry}"
    );
    let records = wait_for_otlp_records(&otlp, 2).await;
    assert_eq!(
        string_attribute(&records[1], "agentgateway.user"),
        Some(expected_user.as_str())
    );
}

/// A price changed in agentgateway's configuration applies to the next request while the same
/// gateway keeps running: agentgateway's catalog is the only source of prices, so changing a
/// price, or giving a model without one a price, needs no restart anywhere. A marker route that
/// changes with the prices shows, independently of any cost, when the new file is in use; the
/// first requests after that are priced at the new rates.
#[tokio::test(flavor = "multi_thread")]
async fn a_catalog_price_change_applies_without_a_restart() {
    let model = ModelServer::start().await.expect("start model server");
    let config = |marker: &str, catalog: Value| {
        json!({
            "config": {"logging": {"format": "json"}, "modelCatalog": catalog},
            "gateways": {"default": {"port": LISTENER_PORT}},
            "routes": [
                {
                    "name": "marker",
                    "matches": [{"path": {"exact": "/reload-marker"}}],
                    "policies": {"directResponse": {"body": marker, "status": 200}},
                },
                {"name": "chat", "backends": [custom_ai_backend("self-hosted", &model)]},
            ],
        })
    };
    let gateway = Gateway::start(config(
        "before",
        json!([price_overlay("custom", PRICED_MODEL, "3", "5")]),
    ))
    .await
    .expect("start gateway");
    let marker = || async {
        let response = gateway
            .client()
            .get(gateway.url("/reload-marker"))
            .send()
            .await
            .ok()?;
        response.text().await.ok()
    };
    assert_eq!(marker().await.as_deref(), Some("before"));

    let reply = chat(&gateway, PRICED_MODEL, &[]).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);
    let reply = chat(&gateway, UNPRICED_MODEL, &[]).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);
    // The marker request has an access log entry too.
    let chats = |entries: Vec<Value>| -> Vec<Value> {
        entries
            .into_iter()
            .filter(|entry| entry["http.path"] == "/v1/chat/completions")
            .collect()
    };
    let entries = chats(wait_for_access_log(&gateway, 3).await);
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert_cost(
        parse_cost(entries[0][COST_FIELD].as_str().expect("a cost")),
        expected_cost(3.0, 5.0),
        "before the change",
    );
    assert!(entries[1].get(COST_FIELD).is_none(), "{}", entries[1]);

    gateway
        .replace_config(config(
            "after",
            json!([
                price_overlay("custom", PRICED_MODEL, "30", "50"),
                price_overlay("custom", UNPRICED_MODEL, "7", "11"),
            ]),
        ))
        .await
        .expect("rewrite configuration");
    let reloaded = behaviour_tests::wait::poll_until(
        Duration::from_secs(30),
        Duration::from_millis(200),
        || async { (marker().await.as_deref() == Some("after")).then_some(()) },
    )
    .await;
    assert!(reloaded.is_some(), "the new configuration was never loaded");

    // The next request of each model, and no later one, is priced at the new rates.
    let reply = chat(&gateway, PRICED_MODEL, &[]).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);
    let reply = chat(&gateway, UNPRICED_MODEL, &[]).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);
    let entries = behaviour_tests::wait::poll_until(
        Duration::from_secs(30),
        Duration::from_millis(200),
        || async {
            let entries = chats(crate::report_support::access_log(&gateway).await);
            (entries.len() >= 4).then_some(entries)
        },
    )
    .await
    .expect("four chat entries");
    let [_, _, changed, newly_priced] = entries.as_slice() else {
        panic!("exactly four chat entries: {entries:?}");
    };
    assert_cost(
        parse_cost(changed[COST_FIELD].as_str().expect("a cost")),
        expected_cost(30.0, 50.0),
        "the changed price",
    );
    assert_cost(
        parse_cost(newly_priced[COST_FIELD].as_str().expect("a cost")),
        expected_cost(7.0, 11.0),
        "the newly priced model",
    );
}
