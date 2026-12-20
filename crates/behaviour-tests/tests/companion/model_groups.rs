//! Model groups held in Postgres and changed through the admin interface while the service runs:
//! the settings seed them at the first start only; an admin creates, changes, moves models
//! between, and removes groups, each change recorded and conditional on the version read; and
//! every instance routes by the new groups within about a second, without a restart.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use companion::admin::store::{
    GroupChange, StoreError, model_groups, remove_model_group, set_model_group,
};
use companion::check::input::{CheckInput, Point};
use companion::check::routing::{ModelRouting, Route};
use companion::groups::{ModelGroups, seed};
use serde_json::Value;

use crate::support::Database;

fn settings(entries: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
    entries
        .iter()
        .map(|(group, models)| {
            (
                (*group).to_owned(),
                models.iter().map(|model| (*model).to_owned()).collect(),
            )
        })
        .collect()
}

fn change(models: &[&str], version: Option<i64>) -> GroupChange {
    GroupChange {
        models: models.iter().map(|model| (*model).to_owned()).collect(),
        version,
        from: BTreeMap::new(),
    }
}

/// The group a chat for `model` is routed to by `routing`, or the refusal's type.
fn route(routing: &ModelRouting, model: &str) -> String {
    let check = CheckInput {
        point: Point::Gateway,
        path: "/v1/chat/completions".to_owned(),
        request_id: None,
        model: Some(model.to_owned()),
        body_too_large: false,
        image: None,
        input_characters: None,
        routed_model: None,
        routed_group: None,
        token: None,
        api_key: None,
        upgrade: false,
    };
    match routing.route_gateway_check(&check) {
        Route::Group { group, .. } => group,
        Route::Refuse(refusal) => refusal.body["error"]["type"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        Route::WithoutModel => "without model".to_owned(),
    }
}

/// Polls until `routing` routes `model` to `expected`, for up to five seconds.
async fn routes_within_seconds(routing: &ModelRouting, model: &str, expected: &str) {
    let mut found = String::new();
    for _ in 0..50 {
        found = route(routing, model);
        if found == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{model} routes to {found}, not {expected}, after five seconds");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_settings_seed_the_groups_once() {
    let database = Database::migrated().await;
    let first = settings(&[("general", &["chat", "embed"]), ("kserve", &["fraud"])]);
    let mut client = database.pool.get().await.expect("connection");
    let seeded = seed(&mut client, &first).await.expect("seeded");
    assert!(seeded.written && !seeded.ignored_differences);
    let same = seed(&mut client, &first).await.expect("seeded");
    assert!(!same.written && !same.ignored_differences);
    // A later start's settings are ignored, and the difference reported.
    let other = settings(&[("general", &["chat"])]);
    let later = seed(&mut client, &other).await.expect("seeded");
    assert!(!later.written && later.ignored_differences);
    let groups = model_groups(&database.pool).await.expect("read");
    let names: Vec<(&str, Vec<&str>)> = groups
        .iter()
        .map(|group| {
            (
                group["name"].as_str().expect("name"),
                group["models"]
                    .as_array()
                    .expect("models")
                    .iter()
                    .map(|model| model.as_str().expect("model"))
                    .collect(),
            )
        })
        .collect();
    assert_eq!(
        names,
        [
            ("general", vec!["chat", "embed"]),
            ("kserve", vec!["fraud"])
        ]
    );
}

/// An admin creates a group, adds a model, moves a model from another group, and removes a
/// group. Two instances that read the groups every second route by each change within a second,
/// with no restart; a stale version is refused, and every change is recorded.
#[tokio::test(flavor = "multi_thread")]
async fn group_changes_route_at_every_instance_without_a_restart() {
    let database = Database::migrated().await;
    let mut client = database.pool.get().await.expect("connection");
    seed(
        &mut client,
        &settings(&[("general", &["chat", "embed"]), ("premium", &["large"])]),
    )
    .await
    .expect("seeded");
    drop(client);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let mut instances = Vec::new();
    for _ in 0..2 {
        let groups = Arc::new(ModelGroups::new(HashMap::new()));
        groups.refresh(&database.pool).await.expect("read");
        let mut stopped = stopped.clone();
        tokio::spawn(
            groups
                .clone()
                .keep_refreshed(database.pool.clone(), async move {
                    let _ = stopped.wait_for(|stop| *stop).await;
                }),
        );
        instances.push(ModelRouting::live(groups));
    }
    for routing in &instances {
        assert_eq!(route(routing, "chat"), "general");
        assert_eq!(route(routing, "new-model"), "model_not_found");
    }

    // A model added to a group.
    let read = model_groups(&database.pool).await.expect("read");
    let general = read.iter().find(|g| g["name"] == "general").expect("group");
    let version = general["version"].as_i64().expect("version");
    let (written, moved, changed) = set_model_group(
        &database.pool,
        "admin#erin",
        "general",
        &change(&["chat", "embed", "new-model"], Some(version)),
    )
    .await
    .expect("changed");
    assert!(changed && moved.is_empty());
    assert!(
        written["version"].as_i64().expect("version") > version,
        "{written}"
    );
    for routing in &instances {
        routes_within_seconds(routing, "new-model", "general").await;
    }
    // The version read before that change is now stale.
    assert!(matches!(
        set_model_group(
            &database.pool,
            "admin#erin",
            "general",
            &change(&["chat"], Some(version)),
        )
        .await,
        Err(StoreError::Conflict(..))
    ));
    // Creating a group that exists is refused too, and invalid names are refused.
    assert!(matches!(
        set_model_group(&database.pool, "admin#erin", "general", &change(&[], None)).await,
        Err(StoreError::Conflict(..))
    ));
    assert!(matches!(
        set_model_group(&database.pool, "admin#erin", "a b", &change(&[], None)).await,
        Err(StoreError::Invalid(_))
    ));
    assert!(matches!(
        set_model_group(
            &database.pool,
            "admin#erin",
            "fresh",
            &change(&["x", "x"], None)
        )
        .await,
        Err(StoreError::Invalid(_))
    ));

    // A new group that takes a model from another one, in one change: the model is never left
    // without a group. The move names the group it takes the model from at the version read, so
    // a move that does not, or names a version since changed, is refused.
    assert!(matches!(
        set_model_group(
            &database.pool,
            "admin#erin",
            "fast",
            &change(&["chat"], None)
        )
        .await,
        Err(StoreError::Conflict(..))
    ));
    let read = model_groups(&database.pool).await.expect("read");
    let general = read.iter().find(|g| g["name"] == "general").expect("group");
    let general_version = general["version"].as_i64().expect("version");
    let mut stale = change(&["chat"], None);
    stale.from.insert("general".to_owned(), general_version - 1);
    assert!(matches!(
        set_model_group(&database.pool, "admin#erin", "fast", &stale).await,
        Err(StoreError::Conflict(..))
    ));
    // A move prepared before another admin changed the source group is refused too, even once
    // that change took the model out of it.
    let (written, _, _) = set_model_group(
        &database.pool,
        "admin#erin",
        "general",
        &change(&["embed", "new-model"], Some(general_version)),
    )
    .await
    .expect("chat taken out of general");
    let mut prepared = change(&["chat"], None);
    prepared.from.insert("general".to_owned(), general_version);
    assert!(matches!(
        set_model_group(&database.pool, "admin#erin", "fast", &prepared).await,
        Err(StoreError::Conflict(..))
    ));
    // Put chat back, then move it with the current version.
    let general_version = written["version"].as_i64().expect("version");
    let (written, _, _) = set_model_group(
        &database.pool,
        "admin#erin",
        "general",
        &change(&["chat", "embed", "new-model"], Some(general_version)),
    )
    .await
    .expect("chat back in general");
    let general_version = written["version"].as_i64().expect("version");
    let mut moving = change(&["chat"], None);
    moving.from.insert("general".to_owned(), general_version);
    let (written, moved, _) = set_model_group(&database.pool, "admin#erin", "fast", &moving)
        .await
        .expect("created");
    assert_eq!(moved, ["general"]);
    let fast_version = written["version"].as_i64().expect("version");
    for routing in &instances {
        routes_within_seconds(routing, "chat", "fast").await;
        assert_eq!(route(routing, "embed"), "general");
    }

    // A group removed and created again under the same name gets a version never used before,
    // so a change or removal based on what was read before is refused.
    remove_model_group(&database.pool, "admin#erin", "fast", fast_version)
        .await
        .expect("removed");
    let (written, _, _) = set_model_group(
        &database.pool,
        "admin#erin",
        "fast",
        &change(&["chat"], None),
    )
    .await
    .expect("created again, chat being in no group now");
    assert_ne!(written["version"], fast_version, "{written}");
    assert!(matches!(
        remove_model_group(&database.pool, "admin#erin", "fast", fast_version).await,
        Err(StoreError::Conflict(..))
    ));

    // A group removed: its models are refused.
    let read = model_groups(&database.pool).await.expect("read");
    let premium = read.iter().find(|g| g["name"] == "premium").expect("group");
    remove_model_group(
        &database.pool,
        "admin#erin",
        "premium",
        premium["version"].as_i64().expect("version"),
    )
    .await
    .expect("removed");
    for routing in &instances {
        routes_within_seconds(routing, "large", "model_not_found").await;
    }

    let records: Vec<(String, String, Option<Value>)> = database
        .pool
        .get()
        .await
        .expect("connection")
        .query(
            "SELECT action, target_id, after::text FROM admin_changes \
             WHERE target_kind = 'model_group' ORDER BY id",
            &[],
        )
        .await
        .expect("records")
        .iter()
        .map(|row| {
            let after: Option<String> = row.get(2);
            (
                row.get(0),
                row.get(1),
                after.map(|text| serde_json::from_str(&text).expect("json")),
            )
        })
        .collect();
    let summary: Vec<(&str, &str)> = records
        .iter()
        .map(|(action, target, _)| (action.as_str(), target.as_str()))
        .collect();
    assert_eq!(
        summary,
        [
            ("model_group.change", "general"),
            ("model_group.change", "general"),
            ("model_group.change", "general"),
            ("model_group.change", "general"),
            ("model_group.create", "fast"),
            ("model_group.remove", "fast"),
            ("model_group.create", "fast"),
            ("model_group.remove", "premium"),
        ]
    );
    assert_eq!(
        records[3].2.as_ref().expect("after")["models"],
        serde_json::json!(["embed", "new-model"]),
        "the group that lost a model records what it serves now"
    );
    stop.send(true).expect("running");
}
