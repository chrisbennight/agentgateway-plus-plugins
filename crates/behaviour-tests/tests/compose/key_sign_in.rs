//! Administering the Compose stack with API keys and no identity provider for the admin
//! interface, in the same browser as [`crate::sign_in`]: the command that makes the first key,
//! and every dashboard screen each role's key is offered.

use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::admin::api;
use crate::admin::browser::Browser;
use crate::sign_in::{
    PUBLIC, attach_dashboard, browser, create_admin_key, requested, session_cookie,
    sign_in_with_key, signed_out,
};
use crate::{Stack, provider, write_file};

/// `settings` without any identity provider for the admin interface: the tables of
/// `admin.issuers`, `admin.browser_sign_in` and the role mappings `sign_in.admin_claims` removed.
fn without_admin_providers(settings: &str) -> String {
    let mut kept = String::new();
    let mut skipping = false;
    for line in settings.lines() {
        if line.starts_with('[') {
            skipping = matches!(
                line,
                "[[admin.issuers]]" | "[admin.browser_sign_in]" | "[[sign_in.admin_claims]]"
            );
        }
        if !skipping {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    kept
}

/// Reads the browser's network log: adds every address requested since the last read to
/// `addresses`, and returns the requests to the admin API that were refused or failed.
async fn failed_requests(page: &Browser, addresses: &mut Vec<String>) -> Vec<(String, u64)> {
    let entries = page.post("/se/log", json!({"type": "performance"})).await;
    let mut failed = Vec::new();
    for entry in entries.as_array().expect("log entries") {
        let message: Value = serde_json::from_str(entry["message"].as_str().expect("a message"))
            .expect("a log entry is JSON");
        let event = &message["message"];
        let params = &event["params"];
        if event["method"] == "Network.requestWillBeSent" {
            addresses.extend(params["request"]["url"].as_str().map(str::to_owned));
        }
        if event["method"] == "Network.responseReceived"
            && let Some(url) = params["response"]["url"].as_str()
            && let Some(status) = params["response"]["status"].as_u64()
            && url.contains("/api/")
            && status >= 400
        {
            failed.push((url.to_owned(), status));
        }
    }
    failed
}

/// Opens every screen the sidebar offers, each of which must show without a refused request, and
/// returns their addresses within the dashboard.
async fn every_screen(page: &Browser, role: &str, addresses: &mut Vec<String>) -> Vec<String> {
    // The sidebar fills once the page has heard who is signed in.
    let mut links = Vec::new();
    for _ in 0..150 {
        let found = page
            .script(
                "return [...document.querySelectorAll('#sidebar a.nav-link')] \
                 .map(link => link.getAttribute('href'));",
                json!([]),
            )
            .await;
        links = found.as_array().expect("links").clone();
        if !links.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let links: Vec<String> = links
        .iter()
        .map(|link| link.as_str().expect("an address").to_owned())
        .collect();
    assert!(!links.is_empty(), "{role}");
    for link in &links {
        // The page starts loading a screen when it hears of the new address; until then the
        // screen before is still there.
        page.post(
            "/execute/async",
            json!({"script":
                "const [hash, done] = arguments; \
                 if (location.hash === hash) done(); \
                 else { addEventListener('hashchange', () => done(), {once: true}); \
                        location.hash = hash; }",
                "args": [link]}),
        )
        .await;
        let mut heading = Value::Null;
        for _ in 0..150 {
            heading = page
                .script(
                    "return document.querySelector('main h1')?.textContent ?? null;",
                    json!([]),
                )
                .await;
            if !heading.is_null() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(
            heading.is_string() && heading != "Unable to open this page",
            "{role} at {link}: {heading}"
        );
        // What a screen loads after it shows is answered before the next one opens.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            failed_requests(page, addresses).await,
            [],
            "{role} at {link}"
        );
    }
    links
}

/// The whole stack with no identity provider for the admin interface. The command prints an
/// admin key and nothing else. Pasted into the sign-in page it shows every screen of an admin,
/// and keys it gives the other dashboard roles show theirs. The browser keeps the session cookie
/// and nothing else, signing out goes to no provider, and no key appears in an address or in the
/// companion's log.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds and starts the whole Compose stack; run with the compose CI job"]
async fn people_administer_with_api_keys_and_no_identity_provider() {
    if provider::use_navikt() {
        eprintln!(
            "key sign-in does not depend on the identity provider; tested with Keycloak's stack"
        );
        return;
    }
    let mut stack = Stack::new("key-sign-in");
    let settings = without_admin_providers(&provider::companion_config());
    for removed in [
        "admin.issuers",
        "admin.browser_sign_in",
        "sign_in.admin_claims",
    ] {
        assert!(!settings.contains(&format!("[{removed}]")), "{removed}");
    }
    let settings = write_file(
        &stack.project,
        "companion.toml",
        &format!("{settings}\n[log]\nlevel = \"debug\"\n"),
    );
    attach_dashboard(&mut stack, &settings);
    stack.build_and_pull();
    stack.up();
    let admin = stack.published("companion-2", "9200");
    let driver = stack.published("agentgateway", "4444");
    let first = create_admin_key(&stack);

    let mut keys = vec![("admin", first.clone())];
    for (role, team) in [
        ("viewer", None),
        ("finance_viewer", None),
        ("team_lead", Some("ml-platform")),
        ("developer", None),
    ] {
        let created = api(
            &admin,
            &first,
            "POST",
            "/keys",
            Some(json!({"name": role, "dashboard_role": role, "team": team})),
            StatusCode::CREATED,
        )
        .await;
        keys.push((
            role,
            created["secret"].as_str().expect("a secret").to_owned(),
        ));
    }

    let page = browser(&driver).await;
    page.go(&format!("{PUBLIC}/dashboard")).await;
    page.capture("sign-in-with-a-key").await;
    let mut addresses = Vec::new();
    for (role, key) in &keys {
        let who = sign_in_with_key(&page, key).await;
        assert!(
            who.starts_with("Signed in as key:") && who.ends_with(&format!("({role}).")),
            "{who}"
        );
        let cookie = session_cookie(&page).await.expect("a session cookie");
        assert_eq!(cookie["httpOnly"], true);
        assert_eq!(cookie["secure"], true);
        let kept = page
            .script(
                "return JSON.stringify([document.cookie, localStorage, sessionStorage, \
                 location.href, document.documentElement.outerHTML]);",
                json!([]),
            )
            .await;
        assert!(
            !kept.as_str().expect("text").contains(key.as_str()),
            "the {role} key stays in the browser"
        );
        let screens = every_screen(&page, role, &mut addresses).await;
        if *role == "admin" {
            for screen in [
                "overview", "budgets", "usage", "access", "health", "changes",
            ] {
                assert!(
                    screens.iter().any(|link| link == &format!("#/{screen}")),
                    "{screen}: {screens:?}"
                );
            }
        }
        page.click("//button[@id='sign-out']").await;
        signed_out(&page).await;
        assert!(
            session_cookie(&page).await.is_none(),
            "the cookie is cleared"
        );
    }
    addresses.extend(requested(&page).await);
    page.command(Method::DELETE, "/cookie", None).await;
    page.close().await;

    let logs = stack.companion_logs();
    assert!(
        logs.contains("browser sign-in: signed in with a key"),
        "the log shows sign-ins"
    );
    for (role, key) in &keys {
        assert!(!logs.contains(key.as_str()), "the {role} key in the log");
        assert!(
            !addresses
                .iter()
                .any(|address| address.contains(key.as_str())),
            "the {role} key in an address"
        );
    }
    assert!(
        !addresses.iter().any(|address| address.contains("keycloak")),
        "no identity provider is asked"
    );

    stack.compose_ok(&["down", "--volumes", "--remove-orphans"]);
    for kind in ["ps", "network", "volume"] {
        assert_eq!(stack.leftovers(kind), "", "no {kind} left");
    }
}
