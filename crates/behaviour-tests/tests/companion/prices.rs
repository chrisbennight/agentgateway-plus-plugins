//! The price catalog with two companion instances sharing one Postgres, behind the pinned
//! agentgateway (the deployment of [`crate::registry`]):
//!
//! - price versions are never changed or removed, and a priced route keeps its history;
//! - a version scheduled for later lists as scheduled at both instances and then applies at its
//!   effective time, with prices at a past date still readable;
//! - a price saved at one instance applies at the other, and in the model list callers get
//!   through the gateway, with no restart.

use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::registry::{Deployment, LABEL, SEEDED};

/// The deployment, with its imported model approved and given one provider route; returns the
/// route's id.
pub(crate) async fn priced_deployment() -> (Deployment, i64) {
    let deployment = Deployment::start().await;
    deployment.decide(0, SEEDED, "approve").await;
    let (status, route) = deployment
        .api(
            0,
            "POST",
            &format!("/models/{SEEDED}/routes"),
            Some(json!({"server_label": LABEL, "upstream_provider": "custom"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{route}");
    let id = route["id"].as_i64().expect("a route id");
    (deployment, id)
}

/// Saves a version of `route` at instance `at`; returns the status and the answer.
async fn save(deployment: &Deployment, at: usize, route: i64, price: Value) -> (StatusCode, Value) {
    deployment
        .api(
            at,
            "POST",
            &format!("/provider-routes/{route}/prices"),
            Some(price),
        )
        .await
}

/// The time `seconds` from now by the database's clock, as the API writes times.
pub(crate) async fn database_time_in(deployment: &Deployment, seconds: f64) -> String {
    let client = deployment.database.pool.get().await.expect("connection");
    client
        .query_one(
            "SELECT to_char((clock_timestamp() + make_interval(secs => $1)) AT TIME ZONE 'UTC',
                            'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')",
            &[&seconds],
        )
        .await
        .expect("the time")
        .get(0)
}

/// The id of the price version in effect for `route` at instance `at`, now, or at `moment`.
pub(crate) async fn price_in_effect(
    deployment: &Deployment,
    at: usize,
    route: i64,
    moment: Option<&str>,
) -> Option<i64> {
    let moment = moment.map_or_else(String::new, |time| {
        format!("&at={}", time.replace(':', "%3A"))
    });
    let (status, prices) = deployment
        .api(at, "GET", &format!("/prices?model={SEEDED}{moment}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{prices}");
    let item = prices["items"]
        .as_array()
        .expect("routes")
        .iter()
        .find(|item| item["route_id"] == route)
        .expect("the route is listed")
        .clone();
    item["price"]["id"].as_i64()
}

/// Waits up to `within` for instance `at` to show version `id` in effect for `route`; returns
/// when it first did.
pub(crate) async fn applied_at(
    deployment: &Deployment,
    at: usize,
    route: i64,
    id: i64,
    within: Duration,
) -> Instant {
    let since = Instant::now();
    loop {
        if price_in_effect(deployment, at, route, None).await == Some(id) {
            return Instant::now();
        }
        assert!(
            since.elapsed() < within,
            "instance {at} did not apply version {id} within {within:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The rate kinds and rates of `model`'s first price in the model list the caller gets through
/// the gateway.
pub(crate) async fn listed_rates(deployment: &Deployment, model: &str) -> Vec<(String, String)> {
    let response = deployment
        .gateway
        .client()
        .get(deployment.gateway.url("/v1/models"))
        .bearer_auth(deployment.caller())
        .send()
        .await
        .expect("the gateway answers");
    let status = response.status();
    let list: Value = serde_json::from_str(&response.text().await.expect("body")).expect("JSON");
    assert_eq!(status, StatusCode::OK, "{list}");
    let entry = list["data"]
        .as_array()
        .expect("models")
        .iter()
        .find(|entry| entry["id"] == model)
        .unwrap_or_else(|| panic!("{model} is listed: {list}"));
    entry["prices"][0]["rates"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|rate| {
            (
                rate["kind"].as_str().expect("a kind").to_owned(),
                rate["rate"].as_str().expect("a rate").to_owned(),
            )
        })
        .collect()
}

/// A saved version is never changed or removed, by the API or by SQL, and its route cannot be
/// removed. A save at a stale version, too early, or with an unknown rate kind is refused. Once
/// in effect, the model shows the route's price and warns of a usage kind without a rate.
#[tokio::test(flavor = "multi_thread")]
async fn versions_are_immutable_and_a_priced_route_keeps_its_history() {
    let (deployment, route) = priced_deployment().await;

    // Approved with a route but no price: a warning, never a refusal.
    let (_, model) = deployment
        .api(0, "GET", &format!("/models/{SEEDED}"), None)
        .await;
    assert_eq!(
        model["price_warnings"],
        json!([{"reason": "no_price", "route_id": route, "server_label": LABEL}])
    );
    let (status, _) = deployment
        .api(
            0,
            "PATCH",
            &format!("/models/{SEEDED}"),
            Some(json!({"version": model["version"], "usage_kinds": ["input_text", "output"]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, saved) = save(
        &deployment,
        0,
        route,
        json!({
            "rates": [
                {"kind": "input_text", "rate": "1.25"},
                {"kind": "input_text", "rate": "2.50", "condition": {"service_tier": "priority"}},
            ],
            "source": {"kind": "pricing_page", "url": "https://example.com/pricing",
                       "read_at": "2026-12-01T09:00:00Z", "evidence_sha256": "a".repeat(64)},
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{saved}");
    assert_eq!(saved["standing"], "scheduled");
    assert_eq!(saved["set_by_kind"], "person");
    assert_eq!(saved["source"]["kind"], "pricing_page");
    assert_eq!(saved["rates"].as_array().map(Vec::len), Some(2));
    let first = saved["id"].as_i64().expect("an id");

    // A save that did not read the latest version, one taking effect too soon, and one with an
    // unknown rate kind.
    let one_rate = json!([{"kind": "output", "rate": "5"}]);
    let (status, refused) = save(&deployment, 1, route, json!({"rates": one_rate})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["error"]["current"]["id"], first);
    let soon = database_time_in(&deployment, 1.0).await;
    let (status, refused) = save(
        &deployment,
        1,
        route,
        json!({"based_on": first, "effective_at": soon, "rates": one_rate}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let (status, refused) = save(
        &deployment,
        1,
        route,
        json!({"based_on": first, "rates": [{"kind": "tea_cups", "rate": "1"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");

    // Neither the version nor its rates can be changed, removed or added to, nor a rate kind's
    // unit changed, even with SQL.
    let client = deployment.database.pool.get().await.expect("connection");
    for statement in [
        "UPDATE price_versions SET effective_at = now()",
        "DELETE FROM price_versions",
        "TRUNCATE price_versions CASCADE",
        "UPDATE price_rates SET rate = 0",
        "DELETE FROM price_rates",
        "TRUNCATE price_rates",
        "UPDATE rate_kinds SET unit = 'per_request'",
        &format!(
            "INSERT INTO price_rates (version_id, rate_kind, rate) VALUES ({first}, 'output', 1)"
        ),
    ] {
        let refused = client.batch_execute(statement).await;
        assert!(refused.is_err(), "{statement} is refused");
    }
    let (status, refused) = deployment
        .api(
            0,
            "DELETE",
            &format!("/provider-routes/{route}?version=1"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");

    // In effect two seconds after it was saved, at both instances: the model shows the route's
    // price, and warns that output has no rate.
    for at in [0, 1] {
        applied_at(&deployment, at, route, first, Duration::from_secs(5)).await;
    }
    let (_, model) = deployment
        .api(1, "GET", &format!("/models/{SEEDED}"), None)
        .await;
    assert_eq!(model["routes"][0]["price"]["id"], first);
    assert_eq!(model["routes"][0]["price"]["standing"], "in_effect");
    assert_eq!(
        model["price_warnings"],
        json!([{"reason": "no_rate", "route_id": route, "server_label": LABEL,
                "usage_kind": "output"}])
    );
    let (_, history) = deployment
        .api(1, "GET", &format!("/provider-routes/{route}/prices"), None)
        .await;
    assert_eq!(history["versions"].as_array().map(Vec::len), Some(1));
    assert_eq!(history["versions"][0], {
        let mut expected = saved.clone();
        expected["standing"] = "in_effect".into();
        expected
    });
    let (_, changes) = deployment
        .api(0, "GET", "/changes?target_kind=price_version", None)
        .await;
    assert_eq!(changes["items"][0]["action"], "price_version.create");
    assert_eq!(changes["items"][0]["target_id"], first.to_string());
    let (_, kinds) = deployment.api(1, "GET", "/rate-kinds", None).await;
    assert!(
        kinds["items"]
            .as_array()
            .expect("kinds")
            .iter()
            .any(|kind| kind["name"] == "cache_read" && kind["unit"] == "per_million_tokens")
    );
}

/// A price saved at one instance applies at the other and in the model list through the gateway
/// two seconds later, with no restart. A version scheduled for a later time lists as scheduled at
/// both instances until then, and then applies; the price at a past date is still the one that
/// applied then.
#[tokio::test(flavor = "multi_thread")]
async fn a_scheduled_version_lists_as_scheduled_and_then_applies_on_both_instances() {
    let (deployment, route) = priced_deployment().await;

    // Applied now, at the second instance: two seconds later both apply it, and the caller's
    // model list shows it.
    let saved_at = Instant::now();
    let (status, first) = save(
        &deployment,
        1,
        route,
        json!({"rates": [{"kind": "input_text", "rate": "1.00"},
                         {"kind": "output", "rate": "4.00"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let first_id = first["id"].as_i64().expect("an id");
    for at in [0, 1] {
        let applied = applied_at(&deployment, at, route, first_id, Duration::from_secs(5)).await;
        assert!(
            applied.duration_since(saved_at) < Duration::from_secs(4),
            "instance {at} applied the price {:?} after it was saved",
            applied.duration_since(saved_at)
        );
    }
    assert_eq!(
        listed_rates(&deployment, SEEDED).await,
        [
            ("input_text".to_owned(), "1.00".to_owned()),
            ("output".to_owned(), "4.00".to_owned())
        ]
    );

    // Scheduled four seconds ahead at the first instance: listed as scheduled at both.
    let effective_at = database_time_in(&deployment, 4.0).await;
    let (status, second) = save(
        &deployment,
        0,
        route,
        json!({"based_on": first_id, "effective_at": effective_at,
               "rates": [{"kind": "input_text", "rate": "2.00"},
                         {"kind": "output", "rate": "8.00"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    let second_id = second["id"].as_i64().expect("an id");
    // Each instance reads the catalog on its own, so each is waited for.
    let listed = Instant::now();
    for at in [0, 1] {
        let scheduled = loop {
            let (_, scheduled) = deployment.api(at, "GET", "/scheduled-prices", None).await;
            if scheduled["items"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
            {
                break scheduled;
            }
            assert!(
                listed.elapsed() < Duration::from_millis(1_500),
                "instance {at} lists the scheduled version"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(scheduled["items"][0]["id"], second_id);
        assert_eq!(scheduled["items"][0]["standing"], "scheduled");
    }
    for at in [0, 1] {
        let (_, history) = deployment
            .api(at, "GET", &format!("/provider-routes/{route}/prices"), None)
            .await;
        let standings: Vec<(i64, &str)> = history["versions"]
            .as_array()
            .expect("versions")
            .iter()
            .map(|version| {
                (
                    version["id"].as_i64().expect("an id"),
                    version["standing"].as_str().expect("a standing"),
                )
            })
            .collect();
        assert_eq!(
            standings,
            [(second_id, "scheduled"), (first_id, "in_effect")],
            "instance {at}"
        );
        assert_eq!(
            price_in_effect(&deployment, at, route, None).await,
            Some(first_id)
        );
    }

    // At its effective time it applies at both instances, and in the model list.
    for at in [0, 1] {
        applied_at(&deployment, at, route, second_id, Duration::from_secs(8)).await;
    }
    assert_eq!(
        listed_rates(&deployment, SEEDED).await,
        [
            ("input_text".to_owned(), "2.00".to_owned()),
            ("output".to_owned(), "8.00".to_owned())
        ]
    );
    let (_, scheduled) = deployment.api(1, "GET", "/scheduled-prices", None).await;
    assert_eq!(scheduled["items"], json!([]));
    let (_, history) = deployment
        .api(1, "GET", &format!("/provider-routes/{route}/prices"), None)
        .await;
    assert_eq!(history["versions"][0]["standing"], "in_effect");
    assert_eq!(history["versions"][1]["standing"], "superseded");

    // Prices at a past date: before the first version none, then the first, then the second.
    let first_at = first["effective_at"].as_str().expect("a time");
    let before_first = first["saved_at"].as_str().expect("a time");
    for (moment, expected) in [
        (before_first, None),
        (first_at, Some(first_id)),
        (effective_at.as_str(), Some(second_id)),
    ] {
        assert_eq!(
            price_in_effect(&deployment, 1, route, Some(moment)).await,
            expected,
            "at {moment}"
        );
    }
}
