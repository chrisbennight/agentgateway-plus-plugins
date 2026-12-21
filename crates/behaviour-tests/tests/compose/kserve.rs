//! KServe models through the running stack, end to end: sign-in, Cedar checks at the gateway and
//! at each KServe server, failover between the two KServe server groups, token exchange for each
//! group, the metadata, readiness, and health paths, and a charge per inference call, which the
//! companion service counts itself: agentgateway passes KServe calls through without reading
//! them, so it reports no usage for them.
//!
//! The stack is the example one, with what only this test changes: Cedar policy files of the
//! test's own next to the example ones, and a primary KServe server that can be made to fail.

use std::time::Duration;

use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::provider::{IdentityProvider, assert_exchanged_by_gateway};
use crate::{
    DOWN, Stack, audit_since, client, last_audit_id, repository, set_policy, subject, summary,
    write_config,
};

/// The inference path of the example KServe model.
const INFER_PATH: &str = "/v2/models/fraud-detector/infer";

/// The test's policy files. The first keeps the ml-platform team off the KServe fallback server.
const ML_PLATFORM_NOT_ON_FALLBACK: &str = r#"
@id("test-ml-platform-not-on-kserve-fallback")
forbid (principal in Team::"ml-platform", action, resource)
when { resource has server && resource.server == "kserve-fraud-fallback" };
"#;

/// The second also keeps the support team's inference off the KServe primary server.
const SUPPORT_NOT_ON_PRIMARY: &str = r#"
@id("test-support-not-on-kserve-primary")
forbid (principal in Team::"support", action == Action::"infer", resource)
when { resource has server && resource.server == "kserve-fraud-primary" };
"#;

/// The values of the example JSON inference request; the model's score is the logistic function
/// of their mean.
const INPUTS: [f32; 3] = [1.5, 2.0, -0.25];

/// An inference request as a caller sends it: its body and the headers that describe it.
struct Inference {
    what: &'static str,
    body: Vec<u8>,
    headers: Vec<(&'static str, String)>,
}

/// The example JSON inference request.
fn json_inference() -> Inference {
    Inference {
        what: "JSON",
        body: json!({"inputs": [{
            "name": "input-0", "shape": [3], "datatype": "FP32", "data": INPUTS,
        }]})
        .to_string()
        .into_bytes(),
        headers: vec![("content-type", "application/json".to_owned())],
    }
}

/// The same request with KServe's binary tensor extension: a JSON header whose length is given
/// in `Inference-Header-Content-Length`, followed by the raw little-endian tensor bytes.
fn binary_inference() -> Inference {
    let header = br#"{"inputs":[{"name":"input-0","shape":[3],"datatype":"FP32","parameters":{"binary_data_size":12}}]}"#;
    let mut body = header.to_vec();
    for value in INPUTS {
        body.extend_from_slice(&value.to_le_bytes());
    }
    Inference {
        what: "binary",
        body,
        headers: vec![
            ("content-type", "application/octet-stream".to_owned()),
            ("inference-header-content-length", header.len().to_string()),
        ],
    }
}

/// A reply through the gateway: its status and body bytes.
struct Reply {
    status: StatusCode,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// The audience of the token the answering KServe server received, which names its group.
    fn answered_by(&self) -> String {
        self.json()["parameters"]["token_aud"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }
}

/// Sends `request` to the KServe model through the gateway, signed in with `token` if given.
async fn infer(gateway: &str, token: Option<&str>, request: &Inference) -> Reply {
    let mut call = client()
        .post(format!("http://{gateway}{INFER_PATH}"))
        .body(request.body.clone());
    for (name, value) in &request.headers {
        call = call.header(*name, value);
    }
    if let Some(token) = token {
        call = call.bearer_auth(token);
    }
    let response = call.send().await.expect("the gateway answers");
    let status = response.status();
    let body = response.bytes().await.expect("body").to_vec();
    Reply { status, body }
}

/// Sends `GET path` through the gateway, signed in with `token` if given.
async fn get(gateway: &str, path: &str, token: Option<&str>) -> (StatusCode, Value) {
    let mut call = client().get(format!("http://{gateway}{path}"));
    if let Some(token) = token {
        call = call.bearer_auth(token);
    }
    let response = call.send().await.expect("the gateway answers");
    let status = response.status();
    let text = response.text().await.expect("body");
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

/// Checks that `reply` is the model's answer to the example inputs.
fn assert_scored(reply: &Reply, what: &str) {
    assert_eq!(reply.status, StatusCode::OK, "{what}: {}", reply.text());
    let answer = reply.json();
    assert_eq!(answer["model_name"], "fraud-detector", "{what}: {answer}");
    assert_eq!(
        answer["outputs"][0]["name"], "fraud-score",
        "{what}: {answer}"
    );
    let mean = INPUTS.iter().map(|value| f64::from(*value)).sum::<f64>() / 3.0;
    let expected = 1.0 / (1.0 + (-mean).exp());
    let score = answer["outputs"][0]["data"][0].as_f64().expect("a score");
    assert!((score - expected).abs() < 1e-6, "{what}: {score} {answer}");
}

/// How many inference requests the KServe server of `service` has logged receiving.
fn inference_requests(stack: &Stack, service: &str) -> usize {
    stack
        .compose_ok(&["logs", "--no-color", service])
        .lines()
        .filter(|line| line.contains("inference request:"))
        .count()
}

/// Sends `request` straight to the primary KServe server, from inside its container, with
/// `token` as the bearer token, and returns the answer's body. The token and the body travel on
/// standard input, so the token appears in no argument list.
fn direct_inference(stack: &Stack, token: &str, request: &Inference) -> Vec<u8> {
    const SCRIPT: &str = "import json, sys, urllib.request\n\
        given = json.load(sys.stdin)\n\
        headers = dict(given['headers'])\n\
        headers['authorization'] = 'Bearer ' + given['token']\n\
        call = urllib.request.Request('http://127.0.0.1:8080/v2/models/fraud-detector/infer', \
        data=bytes.fromhex(given['body']), headers=headers, method='POST')\n\
        with urllib.request.urlopen(call, timeout=10) as answer:\n\
        \x20   print(answer.read().hex())\n";
    let hex: String = request
        .body
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let input = json!({
        "token": token,
        "body": hex,
        "headers": request
            .headers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), Value::String(value.clone())))
            .collect::<serde_json::Map<String, Value>>(),
    });
    let output = stack.compose_with_input(
        &["exec", "-T", "kserve-model", "python", "-I", "-c", SCRIPT],
        input.to_string().as_bytes(),
    );
    assert!(
        output.status.success(),
        "the direct call failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    let text = text.trim();
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&text[index..index + 2], 16).expect("hex"))
        .collect()
}

/// The companion service's metrics, read from inside the gateway's container.
fn companion_metrics(stack: &Stack) -> String {
    stack.companion_metrics()
}

/// One sample of a metric with these labels, or 0 if it has none.
fn sample(metrics: &str, name: &str, labels: &str) -> f64 {
    let prefix = format!("{name}{{{labels}}} ");
    metrics
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .map_or(0.0, |value| value.parse().expect("a number"))
}

/// KServe through the running stack, with the example agentgateway configuration:
///
/// - inference with a JSON body and with a binary tensor body reaches the primary group and
///   comes back exactly as the server answers it, and the server receives a token exchanged for
///   its own group, not the caller's;
/// - a caller the policies refuse the model gets 403 at the gateway check and reaches no KServe
///   server; a caller without sign-in gets 401;
/// - the metadata, readiness, and health paths answer signed-in callers the policies allow, and
///   refuse the others;
/// - when the primary fails with 503, a request fails over to the fallback group and succeeds; a
///   caller whose team may not use the fallback never reaches it; a refusal at the primary's
///   server check does not take the primary out of rotation for other callers;
/// - every successful inference call, and nothing else, is charged the price per call in the
///   companion service's price catalog.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds and starts the whole Compose stack; run with the compose CI job"]
async fn kserve_models_are_checked_fail_over_and_are_charged_per_call() {
    crate::assert_compose_runs_the_pinned_agentgateway_image();
    let mut stack = Stack::new("kserve");
    let directory = repository()
        .join("target/behaviour-tests/compose")
        .join(&stack.project);
    let policies = directory.join("policies");
    std::fs::create_dir_all(&policies).expect("policy directory");
    for entry in std::fs::read_dir(repository().join("examples/cedar/policies")).expect("examples")
    {
        let path = entry.expect("an example").path();
        std::fs::copy(&path, policies.join(path.file_name().expect("a file name")))
            .expect("copy an example policy");
    }
    set_policy(&policies, "test.cedar", Some(ML_PLATFORM_NOT_ON_FALLBACK));
    let override_text = format!(
        "services:\n\
         \x20 kserve-model:\n\
         \x20   environment:\n\
         \x20     KSERVE_MODEL_FAIL_FILE: /tmp/fail\n\
         \x20 cedar-pdp:\n\
         \x20   environment:\n\
         \x20     CEDAR_PDP_POLICIES: /etc/cedar-pdp/test-policies\n\
         \x20   volumes:\n\
         \x20     - type: bind\n\
         \x20       source: {policies}\n\
         \x20       target: /etc/cedar-pdp/test-policies\n\
         \x20       read_only: true\n",
        policies = policies.display(),
    );
    stack.override_file = Some(write_config(&stack.project, "override", &override_text));
    stack.build_and_pull();
    stack.up();

    let gateway = stack.published("agentgateway", "3000");
    let provider = IdentityProvider::discover(&stack).await;
    // alice: team ml-platform, organization acme, researcher. carol: team support, organization
    // globex, researcher. dave: team support, no role. The example rules let researchers run and
    // see the KServe model.
    let alice = provider.user_token("alice").await;
    let carol = provider.user_token("carol").await;
    let dave = provider.user_token("dave").await;
    // The successful inference calls through the gateway, by caller; each is charged.
    let mut alice_calls = 0;
    let mut carol_calls = 0;

    // Inference, JSON and binary: answered by the primary group, byte for byte as the server
    // answers the same request sent to it directly with a token exchanged for it; the server
    // receives a token exchanged for its own group, for alice.
    let cutoff = last_audit_id(&stack);
    let primary_token = provider
        .exchanged_token(&alice, "kserve-fraud-primary")
        .await;
    for request in [json_inference(), binary_inference()] {
        let what = request.what;
        let reply = infer(&gateway, Some(&alice), &request).await;
        assert_scored(&reply, what);
        alice_calls += 1;
        let answer = reply.json();
        assert_eq!(
            answer["parameters"]["token_iss"],
            provider.issuer(),
            "{what}"
        );
        assert_eq!(
            answer["parameters"]["token_aud"], "kserve-fraud-primary",
            "{what}"
        );
        assert_exchanged_by_gateway(
            answer["parameters"]["token_client_id"]
                .as_str()
                .expect("a reported client_id"),
            answer["parameters"]["token_act"]
                .as_str()
                .expect("a reported act"),
            what,
        );
        assert_eq!(
            answer["parameters"]["token_sub"],
            subject(&alice),
            "{what}: the exchanged token is for alice"
        );
        assert!(
            direct_inference(&stack, &primary_token, &request) == reply.body,
            "{what}: the answer through the gateway differs from the server's own: {}",
            reply.text()
        );
    }
    assert_eq!(
        summary(&audit_since(&stack, cutoff)),
        [
            "gateway - ml-platform fraud-detector t 200 permitted",
            "server kserve-fraud-primary ml-platform fraud-detector t 200 permitted",
        ]
        .repeat(2)
    );

    // dave may not run the model: refused at the gateway check, and no KServe server receives
    // anything. Without sign-in, 401.
    let primary_before = inference_requests(&stack, "kserve-model");
    let fallback_before = inference_requests(&stack, "kserve-model-fallback");
    let cutoff = last_audit_id(&stack);
    let reply = infer(&gateway, Some(&dave), &json_inference()).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.text());
    assert_eq!(reply.json()["error"]["type"], "forbidden");
    let reply = infer(&gateway, None, &json_inference()).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.text());
    assert_eq!(
        summary(&audit_since(&stack, cutoff)),
        [
            "gateway - support fraud-detector f 403 no_permitting_policy",
            "gateway - - - f 401 -",
        ]
    );
    assert_eq!(inference_requests(&stack, "kserve-model"), primary_before);
    assert_eq!(
        inference_requests(&stack, "kserve-model-fallback"),
        fallback_before
    );

    // The metadata and readiness paths of the model go to its group, after the policies' `list`
    // action; the server-level paths are answered by the companion service to any signed-in
    // caller.
    for path in [
        "/v2/models/fraud-detector",
        "/v2/models/fraud-detector/ready",
    ] {
        let (status, body) = get(&gateway, path, Some(&alice)).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(body["name"], "fraud-detector", "{path}: {body}");
        let (status, body) = get(&gateway, path, Some(&dave)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
        let (status, body) = get(&gateway, path, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {body}");
    }
    let (status, body) = get(&gateway, "/v2/models/fraud-detector/ready", Some(&alice)).await;
    assert_eq!((status, &body["ready"]), (StatusCode::OK, &json!(true)));
    for token in [&alice, &dave] {
        let (status, body) = get(&gateway, "/v2", Some(token)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["name"], "agentgateway-plus-plugins", "{body}");
        for (path, expected) in [
            ("/v2/health/live", json!({"live": true})),
            ("/v2/health/ready", json!({"ready": true})),
        ] {
            assert_eq!(
                get(&gateway, path, Some(token)).await,
                (StatusCode::OK, expected),
                "{path}"
            );
        }
    }
    for path in ["/v2", "/v2/health/live", "/v2/health/ready"] {
        let (status, body) = get(&gateway, path, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {body}");
    }

    // The primary KServe server fails: it answers inference with 503 while its fail file exists.
    // carol's request fails over to the fallback group within itself and succeeds, answered by
    // the fallback with a token exchanged for it: its own records show an attempt allowed on the
    // primary (which answered 503) and then one on the fallback. The route retries failed
    // attempts twice, so the first request normally fails over within itself; on a heavily
    // loaded gateway every attempt can still be chosen for the primary and the caller gets its
    // error. The failure then takes the primary out of rotation for a few seconds, and a request
    // sent meanwhile would go straight to the fallback, which shows no failover; so a request
    // that did not fail over within itself is followed by another only once the primary is back
    // in rotation.
    stack.compose_ok(&[
        "exec",
        "-T",
        "kserve-model",
        "python",
        "-I",
        "-c",
        "open('/tmp/fail', 'w').close()",
    ]);
    let primary_attempt = "server kserve-fraud-primary support fraud-detector t 200 permitted";
    let fallback_attempt = "server kserve-fraud-fallback support fraud-detector t 200 permitted";
    let mut tries = Vec::new();
    let (failed_over, failed_over_cutoff) = loop {
        let cutoff = last_audit_id(&stack);
        let reply = infer(&gateway, Some(&carol), &json_inference()).await;
        if reply.status == StatusCode::OK {
            carol_calls += 1;
        }
        // Only this request was sent since the cutoff, so these are its records.
        let attempts = summary(&audit_since(&stack, cutoff));
        let within_itself = reply.status == StatusCode::OK
            && attempts.first().map(String::as_str)
                == Some("gateway - support fraud-detector t 200 permitted")
            && attempts.last().map(String::as_str) == Some(fallback_attempt)
            && attempts[1..attempts.len() - 1]
                .iter()
                .all(|attempt| attempt == primary_attempt)
            && attempts.len() >= 3;
        tries.push((reply.status, attempts.clone()));
        if within_itself {
            break (reply, cutoff);
        }
        assert!(
            tries.len() < 3,
            "no request failed over within itself: {tries:?}"
        );
        // agentgateway keeps a failed server out of rotation for 3 seconds by default.
        tokio::time::sleep(Duration::from_secs(5)).await;
    };
    eprintln!("carol's requests while the primary fails: {tries:?}");
    assert_scored(&failed_over, "carol's request that failed over");
    assert_eq!(failed_over.answered_by(), "kserve-fraud-fallback");

    // alice's team may not use the fallback server: while the primary fails she gets no answer,
    // every attempt on the fallback is refused at its server check, and the fallback server
    // receives none of her requests. The fallback's log of carol's request is waited for first.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let fallback_before = inference_requests(&stack, "kserve-model-fallback");
    let cutoff = last_audit_id(&stack);
    let mut statuses = Vec::new();
    for _ in 0..5 {
        let reply = infer(&gateway, Some(&alice), &json_inference()).await;
        assert_ne!(reply.status, StatusCode::OK, "{}", reply.text());
        statuses.push(reply.status);
    }
    assert!(
        statuses.contains(&StatusCode::FORBIDDEN),
        "the fallback's server check refuses alice: {statuses:?}"
    );
    let records = audit_since(&stack, cutoff);
    let on_fallback: Vec<String> = summary(&records)
        .into_iter()
        .filter(|record| record.starts_with("server kserve-fraud-fallback"))
        .collect();
    assert!(
        !on_fallback.is_empty()
            && on_fallback.iter().all(|record| {
                record == "server kserve-fraud-fallback ml-platform fraud-detector f 403 forbidden"
            }),
        "{records:?}"
    );
    assert_eq!(
        inference_requests(&stack, "kserve-model-fallback"),
        fallback_before,
        "the fallback server received none of alice's requests"
    );

    // The primary recovers, and agentgateway puts it back in rotation.
    stack.compose_ok(&[
        "exec",
        "-T",
        "kserve-model",
        "python",
        "-I",
        "-c",
        "import os; os.remove('/tmp/fail')",
    ]);
    let mut reply = infer(&gateway, Some(&alice), &json_inference()).await;
    for _ in 0..80 {
        if reply.status == StatusCode::OK {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        reply = infer(&gateway, Some(&alice), &json_inference()).await;
    }
    assert_scored(&reply, "alice once the primary recovers");
    alice_calls += 1;
    assert_eq!(reply.answered_by(), "kserve-fraud-primary");

    // A refusal at the primary's server check stays with its caller: once the support team may
    // not run inference on the primary, carol is refused there again and again, never moves on
    // to the fallback, and the refusals do not take the primary out of rotation: alice's next
    // request is answered by the primary, though her team may not use the fallback.
    set_policy(
        &policies,
        "test.cedar",
        Some(&format!(
            "{ML_PLATFORM_NOT_ON_FALLBACK}{SUPPORT_NOT_ON_PRIMARY}"
        )),
    );
    stack.compose_ok(&["kill", "--signal", "SIGHUP", "cedar-pdp"]);
    let mut reply = infer(&gateway, Some(&carol), &json_inference()).await;
    for _ in 0..40 {
        if reply.status != StatusCode::OK {
            break;
        }
        carol_calls += 1;
        tokio::time::sleep(Duration::from_millis(250)).await;
        reply = infer(&gateway, Some(&carol), &json_inference()).await;
    }
    assert_eq!(
        reply.status,
        StatusCode::FORBIDDEN,
        "the new policies are in use"
    );
    let fallback_before = inference_requests(&stack, "kserve-model-fallback");
    let cutoff = last_audit_id(&stack);
    for _ in 0..5 {
        let reply = infer(&gateway, Some(&carol), &json_inference()).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.text());
        assert_eq!(reply.json()["error"]["type"], "forbidden");
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let reply = infer(&gateway, Some(&alice), &json_inference()).await;
    assert_scored(&reply, "alice after carol's refusals");
    alice_calls += 1;
    assert_eq!(reply.answered_by(), "kserve-fraud-primary");
    let mut expected = [
        "gateway - support fraud-detector t 200 permitted",
        "server kserve-fraud-primary support fraud-detector f 403 forbidden",
    ]
    .repeat(5);
    expected.extend([
        "gateway - ml-platform fraud-detector t 200 permitted",
        "server kserve-fraud-primary ml-platform fraud-detector t 200 permitted",
    ]);
    assert_eq!(summary(&audit_since(&stack, cutoff)), expected);
    assert_eq!(
        inference_requests(&stack, "kserve-model-fallback"),
        fallback_before,
        "the fallback server received none of carol's refused requests"
    );

    // Charging: agentgateway passes KServe calls through without reading them, so it reports
    // them without usage. The companion service counts each successful inference call itself
    // and charges it the price per call; the metadata, readiness and health paths, failed
    // calls, and refused ones are not charged. Every request the gateway check allowed sends one
    // report; waiting until the receiver has counted one for each shows that the inference
    // calls' reports have all arrived before the tables are read.
    let allowed: f64 = stack
        .sql("SELECT count(*) FROM audit_log WHERE point = 'gateway' AND allowed")
        .trim()
        .parse()
        .expect("a number");
    let counted = |metrics: &str| {
        // Requests with nothing to charge (the metadata, readiness and health paths, refused
        // attempts) are counted without usage.
        ["charged", "without_usage"]
            .iter()
            .map(|outcome| {
                sample(
                    metrics,
                    "companion_cost_report_records_total",
                    &format!("outcome=\"{outcome}\""),
                )
            })
            .sum::<f64>()
    };
    let mut reported = String::new();
    for _ in 0..120 {
        reported = companion_metrics(&stack);
        if counted(&reported) >= allowed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(
        counted(&reported) >= allowed,
        "a report for each of the {allowed} allowed requests: {reported}"
    );
    let answered: usize = stack
        .sql(
            "SELECT count(DISTINCT request_id) FROM audit_log \
             WHERE point = 'server' AND allowed AND action = 'infer'",
        )
        .trim()
        .parse()
        .expect("a number");
    assert!(
        answered >= alice_calls + carol_calls,
        "every successful inference call passed a server check: {answered}"
    );
    // Each successful call is charged $0.0001, the example price per call, at the server that
    // answered it.
    let calls = alice_calls + carol_calls;
    assert_eq!(
        stack
            .sql(
                "SELECT count(*), sum(c.cost_nanos), count(*) FILTER (WHERE a.action = 'infer') \
                 FROM charges c JOIN audit_log a \
                   ON a.request_id = c.request_id AND a.point = 'gateway'"
            )
            .trim(),
        format!("{calls}|{}|{calls}", calls * 100_000)
    );
    assert_eq!(stack.sql("SELECT count(*) FROM unpriced_usage").trim(), "0");
    // carol's request that failed over is charged at the route of the server that answered it,
    // the fallback, not the primary it tried first.
    assert_eq!(
        stack
            .sql(&format!(
                "SELECT r.server_label FROM charges c \
                 JOIN audit_log a ON a.request_id = c.request_id AND a.point = 'gateway' \
                 JOIN provider_routes r ON r.id = c.route_id \
                 WHERE a.id > {failed_over_cutoff} ORDER BY a.id LIMIT 1"
            ))
            .trim(),
        "kserve-fraud-fallback"
    );
    let reply = infer(&gateway, Some(&alice), &json_inference()).await;
    assert_scored(&reply, "alice after the charged calls");

    stack.compose_ok(&DOWN);
    for kind in ["ps", "network", "volume"] {
        assert_eq!(stack.leftovers(kind), "", "no {kind} left");
    }
}
