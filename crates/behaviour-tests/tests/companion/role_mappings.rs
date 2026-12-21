//! Role mappings as data, with two companion instances sharing one Postgres: the settings' list
//! is written once, a change at one instance applies at the other within two seconds, and a later
//! start does not write the settings' list again.

use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde_json::json;

use crate::admin::admin_settings;
use crate::foundations::{Instance, Pair};
use crate::support::config_with;

/// Waits until `token` gets `expected` from instance `at`'s `/me`, for up to two seconds after
/// `since`.
async fn status_within_two_seconds(
    pair: &Pair,
    at: usize,
    token: &str,
    expected: StatusCode,
    since: Instant,
) {
    loop {
        let (status, body) = pair.send(at, token, "GET", "/me", None, None).await;
        assert!(
            since.elapsed() < Duration::from_secs(2),
            "instance {at} answered {status} ({body}), not {expected}, within 2 seconds"
        );
        if status == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The settings' two mappings are written once. An admin adds a mapping at one instance, and a
/// token with the claim it names is an admin at the other within two seconds; removing it at the
/// other refuses the token again within two seconds. Each change is recorded. An instance started
/// later with the same settings writes nothing: a removed settings' mapping stays removed.
#[tokio::test(flavor = "multi_thread")]
async fn role_mappings_are_data_written_once_and_changed_at_every_instance() {
    let mut pair = Pair::start().await;
    let admin = pair.token("ada", &["gateway-admin"]);
    let viewer = pair.token("vic", &["gateway-viewer"]);
    let auditor = pair.token("aud", &["auditors"]);
    let (status, listed) = pair
        .send(1, &viewer, "GET", "/role-mappings", None, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let items = listed["items"].as_array().expect("mappings").clone();
    let seeded: Vec<(&str, &str)> = items
        .iter()
        .map(|item| {
            (
                item["value"].as_str().unwrap(),
                item["role"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        seeded,
        [("gateway-admin", "admin"), ("gateway-viewer", "viewer")]
    );
    assert_eq!(
        pair.send(0, &auditor, "GET", "/me", None, None).await.0,
        StatusCode::FORBIDDEN
    );

    let mapping = json!({
        "issuer": pair.issuer.issuer(),
        "claim": "roles",
        "value": "auditors",
        "role": "admin",
    });
    let (status, added) = pair
        .send(
            0,
            &viewer,
            "POST",
            "/role-mappings",
            None,
            Some(mapping.clone()),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a viewer changes nothing: {added}"
    );
    let (status, added) = pair
        .send(
            0,
            &admin,
            "POST",
            "/role-mappings",
            None,
            Some(mapping.clone()),
        )
        .await;
    let since = Instant::now();
    assert_eq!(status, StatusCode::CREATED, "{added}");
    for at in [1, 0] {
        status_within_two_seconds(&pair, at, &auditor, StatusCode::OK, since).await;
    }
    let (status, twice) = pair
        .send(1, &admin, "POST", "/role-mappings", None, Some(mapping))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{twice}");
    let (status, body) = pair
        .send(
            1,
            &admin,
            "DELETE",
            &format!("/role-mappings/{}", added["id"]),
            None,
            None,
        )
        .await;
    let since = Instant::now();
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    for at in [0, 1] {
        status_within_two_seconds(&pair, at, &auditor, StatusCode::FORBIDDEN, since).await;
    }

    // The settings' viewer mapping is removed; a later start writes nothing again.
    let id = items[1]["id"].clone();
    let (status, body) = pair
        .send(
            0,
            &admin,
            "DELETE",
            &format!("/role-mappings/{id}"),
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let since = Instant::now();
    for at in [1, 0] {
        status_within_two_seconds(&pair, at, &viewer, StatusCode::FORBIDDEN, since).await;
    }
    let settings = config_with(&pair.database.url, &admin_settings(&pair.issuer));
    pair.instances[1] = Instance::start(settings, &[]).await;
    let (status, listed) = pair
        .send(1, &admin, "GET", "/role-mappings", None, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(
        listed["items"].as_array().expect("mappings").len(),
        1,
        "{listed}"
    );
    assert_eq!(
        pair.send(1, &viewer, "GET", "/me", None, None).await.0,
        StatusCode::FORBIDDEN
    );

    let (status, changes) = pair
        .send(
            0,
            &admin,
            "GET",
            "/changes?target_kind=role_mapping",
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changes}");
    let actions: Vec<(&str, &str)> = changes["items"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|change| {
            (
                change["action"].as_str().unwrap(),
                change["interface"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        actions,
        [
            ("role_mapping.remove", "api"),
            ("role_mapping.remove", "api"),
            ("role_mapping.create", "api"),
        ]
    );
}
