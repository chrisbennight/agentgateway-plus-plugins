//! Model groups follow the settings file while the service runs: a group added to the file routes
//! requests within about a second, with no restart, and an invalid edit keeps the groups in use.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use companion::check::input::{CheckInput, Point};
use companion::check::routing::{ModelRouting, Route};
use companion::groups::ModelGroups;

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

fn settings(groups: &str) -> String {
    format!(
        "[database]\nurl = \"postgres://companion@db:5432/companion\"\n\n\
         [model_groups]\n{groups}\n\n[policy]\nkind = \"allow-signed-in\"\n"
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_group_edited_in_the_settings_file_routes_without_a_restart() {
    let directory = std::env::temp_dir().join(format!("companion-groups-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("directory");
    let path = directory.join("companion.toml");
    std::fs::write(&path, settings("general = [\"chat\"]")).expect("written");
    let groups = Arc::new(ModelGroups::new(HashMap::from([(
        "chat".to_owned(),
        "general".to_owned(),
    )])));
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(groups.clone().keep_reloaded(path.clone(), async {
        let _ = stopped.await;
    }));
    let routing = ModelRouting::live(groups);
    assert_eq!(route(&routing, "new-model"), "model_not_found");

    std::fs::write(
        &path,
        settings("general = [\"chat\"]\nfast = [\"new-model\"]"),
    )
    .expect("edited");
    let mut found = String::new();
    for _ in 0..50 {
        found = route(&routing, "new-model");
        if found == "fast" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(found, "fast", "the new group routes within five seconds");

    // An invalid edit (a model in two groups) is refused, and the groups in use stay.
    std::fs::write(&path, settings("general = [\"chat\"]\nfast = [\"chat\"]")).expect("edited");
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    assert_eq!(route(&routing, "new-model"), "fast");
    assert_eq!(route(&routing, "chat"), "general");

    stop.send(()).expect("running");
    task.await.expect("stopped");
    let _ = std::fs::remove_dir_all(&directory);
}
