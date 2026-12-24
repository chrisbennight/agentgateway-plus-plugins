//! Browser sign-in to the admin interface, through the Keycloak of the Compose stack, in a real
//! browser (headless Chromium, see [`crate::admin::browser`]). KEYCLOAK ONLY: sign-in is tested
//! with the stack's own Keycloak and no other identity provider, so with
//! `AGW_PLUS_TEST_PROVIDER=navikt` this test does nothing.
//!
//! The browser runs in agentgateway's network namespace, so it opens the admin
//! interface at the example's public address, `http://127.0.0.1:9200`, as a person on the
//! machine running the stack does, and reaches Keycloak at its own address inside the stack.
//! Browsers treat the loopback address as secure, as they do a deployment's https address, so
//! they keep the `Secure` session cookie.

use std::time::{Duration, Instant};

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::admin::browser::Browser;
use crate::provider::{IdentityProvider, use_navikt};
use crate::{Stack, client, companion_settings_override, provider, write_config, write_file};

/// The admin interface's public address in the example settings, as the browser sees it.
pub(crate) const PUBLIC: &str = "http://127.0.0.1:9200";

/// Keycloak's address inside the stack, the issuer's origin.
const KEYCLOAK: &str = "http://keycloak:8080";

/// The session cookie's name.
const COOKIE: &str = "__Host-agwp_session";

/// The image of the browser and its driver (see [`crate::admin::browser`]).
const BROWSER_IMAGE: &str = include_str!("../../../../deploy/browser-test.image");

/// Whether `text` holds a JSON Web Token: three base64url parts whose first two encode JSON
/// objects (`eyJ`), as every token Keycloak issues does (access, refresh and ID tokens).
fn holds_token(text: &str) -> bool {
    let base64url = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_';
    let bytes = text.as_bytes();
    text.match_indices("eyJ").any(|(start, _)| {
        let end = start
            + bytes[start..]
                .iter()
                .take_while(|byte| base64url(**byte))
                .count();
        bytes.get(end) == Some(&b'.') && text[end + 1..].starts_with("eyJ")
    })
}

/// `bytes` as lowercase hex, as PostgreSQL's `encode(..., 'hex')` writes it.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Sends `method path` to the admin interface at `admin` with the session cookie `cookie`, and
/// with `origin` and `csrf` if given; returns the status and the JSON body (null when empty).
async fn with_session(
    admin: &str,
    method: Method,
    path: &str,
    cookie: &str,
    origin: Option<&str>,
    csrf: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = client()
        .request(method, format!("http://{admin}{path}"))
        .header("cookie", format!("{COOKIE}={cookie}"));
    if let Some(origin) = origin {
        request = request.header("origin", origin);
    }
    if let Some(csrf) = csrf {
        request = request.header("x-csrf-token", csrf);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.expect("the admin interface answers");
    let status = response.status();
    let text = response.text().await.expect("body");
    let body = if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    };
    (status, body)
}

/// Who the session `cookie` signs in at `admin`, as `/api/v1/me` answers, or the status if it is
/// refused.
async fn me(admin: &str, cookie: &str) -> Result<Value, StatusCode> {
    let (status, body) =
        with_session(admin, Method::GET, "/api/v1/me", cookie, None, None, None).await;
    if status == StatusCode::OK {
        Ok(body)
    } else {
        Err(status)
    }
}

pub(crate) fn attach_dashboard(stack: &mut Stack, settings: &std::path::Path) {
    let override_text = format!(
        "services:\n\
         \x20 browser:\n\
         \x20   image: {image}\n\
         \x20   shm_size: 2gb\n\
         \x20   environment:\n\
         \x20     SE_START_VNC: \"false\"\n\
         \x20     SE_OFFLINE: \"true\"\n\
         \x20     VIDEO_READY_PORT: \"9099\"\n\
         \x20     SE_NODE_MAX_SESSIONS: \"2\"\n\
         \x20     SE_NODE_OVERRIDE_MAX_SESSIONS: \"true\"\n\
         \x20   network_mode: \"service:agentgateway\"\n\
         \x20 agentgateway:\n\
         \x20   ports:\n\
         \x20     - 127.0.0.1:0:4444\n{companions}",
        image = BROWSER_IMAGE.trim(),
        companions = companion_settings_override(settings),
    );
    stack.override_file = Some(write_config(&stack.project, "override", &override_text));
}

/// A browser at the admin interface, with a fresh profile, logging every network request.
pub(crate) async fn browser(driver: &str) -> Browser {
    Browser::start_with(
        driver,
        &["127.0.0.1", "keycloak"],
        json!({"performance": "ALL"}),
    )
    .await
}

/// The browser's current address.
async fn url(page: &Browser) -> String {
    page.command(Method::GET, "/url", None)
        .await
        .as_str()
        .expect("an address")
        .to_owned()
}

/// Runs `script` in the page until it returns something other than null or false, for up to 30
/// seconds, and returns that.
async fn wait_for(page: &Browser, what: &str, script: &str) -> Value {
    for _ in 0..150 {
        // A page in the middle of loading may not run scripts yet; that counts as not there.
        if let Some(value) = page.try_script(script).await
            && !(value.is_null() || value == false)
        {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("waited for {what}; the browser is at {}", url(page).await);
}

/// Waits until the page at the admin interface's address shows who is signed in, and returns it.
pub(crate) async fn signed_in(page: &Browser) -> String {
    wait_for(
        page,
        "the signed-in page",
        &format!(
            "return location.href === '{PUBLIC}/dashboard' && document.getElementById('who') \
             ? document.getElementById('who').textContent : null;"
        ),
    )
    .await
    .as_str()
    .expect("text")
    .to_owned()
}

/// Runs `companion --create-admin-key` in the first instance's container, as an operator does,
/// and returns the secret: the command writes it, and nothing else, to standard output. No
/// failure shows the output.
pub(crate) fn create_admin_key(stack: &Stack) -> String {
    let output = stack.compose(&[
        "exec",
        "-T",
        "companion-1",
        "/usr/local/bin/companion",
        "--create-admin-key",
    ]);
    assert!(
        output.status.success(),
        "no key: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed = String::from_utf8(output.stdout).expect("text");
    let secret = printed.strip_suffix('\n').expect("one line");
    let random = secret.strip_prefix("agwp_").expect("a key's secret");
    assert!(random.len() == 64 && random.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains(random),
        "the secret is on standard error"
    );
    secret.to_owned()
}

/// Pastes `key` into the sign-in page and waits for the signed-in page.
pub(crate) async fn sign_in_with_key(page: &Browser, key: &str) -> String {
    wait_for(
        page,
        "the key field",
        "return !!document.getElementById('key');",
    )
    .await;
    page.type_into("//input[@id='key']", key).await;
    page.click("//button[@id='sign-in-key']").await;
    signed_in(page).await
}

/// Waits for the page shown after signing out.
pub(crate) async fn signed_out(page: &Browser) {
    let message = wait_for(
        page,
        "the sign-in page",
        &format!(
            "return location.href === '{PUBLIC}/auth/signed-out' && \
             document.getElementById('message') ? document.getElementById('message').textContent \
             : null;"
        ),
    )
    .await;
    assert_eq!(message, "You are signed out.");
}

/// Waits until the browser shows Keycloak's sign-in form, and signs in as the demo user `user`.
pub(crate) async fn keycloak_sign_in(page: &Browser, user: &str) {
    wait_for(
        page,
        "Keycloak's sign-in form",
        &format!(
            "return location.origin === '{KEYCLOAK}' && !!document.getElementById('username');"
        ),
    )
    .await;
    page.type_into("//input[@id='username']", user).await;
    page.type_into("//input[@id='password']", &format!("{user}-demo-password"))
        .await;
    page.click("//*[@id='kc-login']").await;
}

/// The session cookie the browser holds, with its attributes, if any.
pub(crate) async fn session_cookie(page: &Browser) -> Option<Value> {
    page.command(Method::GET, "/cookie", None)
        .await
        .as_array()
        .expect("cookies")
        .iter()
        .find(|cookie| cookie["name"] == COOKIE)
        .cloned()
}

/// The session cookie's value, which the browser must hold.
async fn cookie_value(page: &Browser) -> String {
    session_cookie(page).await.expect("a session cookie")["value"]
        .as_str()
        .expect("a value")
        .to_owned()
}

/// The page's whole HTML.
async fn html(page: &Browser) -> String {
    page.script("return document.documentElement.outerHTML;", json!([]))
        .await
        .as_str()
        .expect("HTML")
        .to_owned()
}

/// Every address the browser requested, from its network log.
pub(crate) async fn requested(page: &Browser) -> Vec<String> {
    let entries = page.post("/se/log", json!({"type": "performance"})).await;
    entries
        .as_array()
        .expect("log entries")
        .iter()
        .filter_map(|entry| {
            let message: Value =
                serde_json::from_str(entry["message"].as_str().expect("a message")).ok()?;
            let event = &message["message"];
            (event["method"] == "Network.requestWillBeSent")
                .then(|| {
                    event["params"]["request"]["url"]
                        .as_str()
                        .map(str::to_owned)
                })
                .flatten()
        })
        .collect()
}

/// Waits, for up to 2 seconds after `since`, until the session `cookie` has `role` at `admin`,
/// and returns how long it took.
async fn role_within_two_seconds(
    admin: &str,
    cookie: &str,
    role: &str,
    since: Instant,
) -> Duration {
    loop {
        let me = me(admin, cookie).await.expect("the session works");
        let took = since.elapsed();
        assert!(
            took < Duration::from_secs(2),
            "the role became {role} within 2 seconds: {me}"
        );
        if me["role"] == role {
            return took;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The whole stack from a clean state with the example settings, and a headless browser in the
/// gateway's network, opening the admin interface at the example's public
/// address `http://127.0.0.1:9200`.
///
/// erin opens the admin interface: the browser goes straight to Keycloak, with no sign-in page
/// first, and back to the signed-in page once she signs in. The session cookie is `HttpOnly`,
/// `Secure`, `SameSite=Lax` and host-only, and the session works at both instances. Changes made
/// with the cookie but without the session's CSRF token, or from another address, are refused
/// and change nothing; signing out from another address is refused too. frank signs in as a
/// viewer; a role mapping erin adds makes him an admin at the other instance within 2 seconds,
/// and removing it makes him a viewer again within 2 seconds; both changes are recorded as
/// erin's, through the dashboard. Signing out ends the session at both instances, signs her out at
/// Keycloak, and shows the sign-in page, whose one button goes to Keycloak's sign-in form. Signed
/// in again, she drops the session cookie, and opening the admin interface signs her in again
/// through Keycloak without typing anything. With Keycloak stopped, the sign-in page says it
/// cannot be reached. Both instances restart, and erin's session still works at both. No token
/// appears in any page, any address the browser
/// requested, the companion's log, or the session table, which holds only digests of cookies.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds and starts the whole Compose stack; run with the compose CI job"]
async fn people_sign_in_to_the_admin_interface_through_keycloak() {
    if use_navikt() {
        eprintln!("browser sign-in is tested with the stack's Keycloak only");
        return;
    }
    let mut stack = Stack::new("sign-in");
    // The example settings, logging everything, so the check below that no token is logged
    // covers the most detailed log.
    let settings = write_file(
        &stack.project,
        "companion.toml",
        &format!(
            "{}\n[log]\nlevel = \"debug\"\n",
            provider::companion_config()
        ),
    );
    assert!(
        provider::companion_config().contains(&format!("public_url = \"{PUBLIC}\"")),
        "the example's public address"
    );
    attach_dashboard(&mut stack, &settings);
    stack.build_and_pull();
    stack.compose_ok(&["up", "--wait", "--wait-timeout", "600"]);
    let provider = IdentityProvider::discover(&stack).await;
    let driver = stack.published("agentgateway", "4444");

    let erin_id = provider.user_id(&provider.admin_token("erin").await);
    let frank_id = provider.user_id(&provider.admin_token("frank").await);
    let mut pages = Vec::new();
    let mut addresses = Vec::new();
    let mut cookies = Vec::new();

    // The public address must still handle both the sign-in and its callback when the
    // first instance is down. Only the second instance can create this session.
    stack.compose_ok(&["stop", "companion-1"]);
    // erin opens the admin interface: straight to Keycloak, and back once she signs in.
    let page = browser(&driver).await;
    page.go(&format!("{PUBLIC}/dashboard")).await;
    keycloak_sign_in(&page, "erin").await;
    assert_eq!(
        signed_in(&page).await,
        format!("Signed in as {erin_id} (admin).")
    );
    let before_sign_in: Vec<String> = requested(&page).await;
    assert!(
        !before_sign_in
            .iter()
            .any(|address| address.contains("/auth/login") || address.contains("/auth/signed-out")),
        "no sign-in page before Keycloak: {before_sign_in:?}"
    );
    addresses.extend(before_sign_in);
    pages.push(html(&page).await);
    let cookie = session_cookie(&page).await.expect("a session cookie");
    assert_eq!(cookie["httpOnly"], true, "{}", cookie["name"]);
    assert_eq!(cookie["secure"], true);
    assert_eq!(cookie["sameSite"], "Lax");
    assert_eq!(cookie["path"], "/");
    assert_eq!(cookie["domain"], "127.0.0.1", "a host-only cookie");
    let erin = cookie_value(&page).await;
    cookies.push(erin.clone());
    let csrf = page
        .script("return document.getElementById('csrf').value;", json!([]))
        .await
        .as_str()
        .expect("the CSRF token")
        .to_owned();

    // The restarted first instance recognizes the session the second one created.
    stack.compose_ok(&["up", "--wait", "--no-deps", "companion-1"]);
    let first = stack.published("companion-1", "9200");
    let second = stack.published("companion-2", "9200");
    for admin in [&first, &second] {
        assert_eq!(
            me(admin, &erin).await,
            Ok(json!({"admin": erin_id, "role": "admin", "roles": ["admin"]}))
        );
    }

    // Forged changes are refused and change nothing: without the CSRF token, with another one,
    // and from another address.
    let mapping = json!({
        "issuer": provider.issuer(),
        "claim": "roles",
        "value": "gateway-viewer",
        "role": "admin",
    });
    let mappings = |admin: String, cookie: String| async move {
        with_session(
            &admin,
            Method::GET,
            "/api/v1/role-mappings",
            &cookie,
            None,
            None,
            None,
        )
        .await
    };
    let (status, stored) = mappings(second.clone(), erin.clone()).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    assert_eq!(
        stored["items"].as_array().expect("mappings").len(),
        3,
        "the example's admin, viewer and agent mappings: {stored}"
    );
    for (origin, token) in [
        (Some(PUBLIC), None),
        (Some(PUBLIC), Some("0123456789")),
        (Some("http://evil.example"), Some(csrf.as_str())),
        (None, Some(csrf.as_str())),
        (None, None),
    ] {
        let (status, body) = with_session(
            &second,
            Method::POST,
            "/api/v1/role-mappings",
            &erin,
            origin,
            token,
            Some(mapping.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{origin:?}: {body}");
        assert_eq!(body["error"]["type"], "csrf", "{body}");
    }
    let forged_sign_out = client()
        .post(format!("http://{first}/auth/logout"))
        .header("cookie", format!("{COOKIE}={erin}"))
        .header("origin", "http://evil.example")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("csrf={csrf}"))
        .send()
        .await
        .expect("an answer");
    assert_eq!(forged_sign_out.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        mappings(first.clone(), erin.clone()).await,
        (StatusCode::OK, stored)
    );
    assert_eq!(
        me(&first, &erin).await.expect("still signed in")["role"],
        "admin"
    );

    // frank signs in as a viewer. A role mapping erin adds through her session makes him an
    // admin at the other instance within 2 seconds, and removing it makes him a viewer again.
    let other = browser(&driver).await;
    other.go(&format!("{PUBLIC}/dashboard")).await;
    keycloak_sign_in(&other, "frank").await;
    assert_eq!(
        signed_in(&other).await,
        format!("Signed in as {frank_id} (viewer).")
    );
    let frank = cookie_value(&other).await;
    cookies.push(frank.clone());
    let (status, added) = with_session(
        &first,
        Method::POST,
        "/api/v1/role-mappings",
        &erin,
        Some(PUBLIC),
        Some(&csrf),
        Some(mapping),
    )
    .await;
    let since = Instant::now();
    assert_eq!(status, StatusCode::CREATED, "{added}");
    let took = role_within_two_seconds(&second, &frank, "admin", since).await;
    eprintln!("the added mapping applied at the second instance after {took:?}");
    let took = role_within_two_seconds(&first, &frank, "admin", since).await;
    eprintln!("the added mapping applied at the first instance after {took:?}");
    other.go(&format!("{PUBLIC}/dashboard")).await;
    assert_eq!(
        signed_in(&other).await,
        format!("Signed in as {frank_id} (admin, viewer).")
    );
    pages.push(html(&other).await);
    let (status, body) = with_session(
        &first,
        Method::DELETE,
        &format!("/api/v1/role-mappings/{}", added["id"]),
        &erin,
        Some(PUBLIC),
        Some(&csrf),
        None,
    )
    .await;
    let since = Instant::now();
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let took = role_within_two_seconds(&second, &frank, "viewer", since).await;
    eprintln!("the removed mapping applied at the second instance after {took:?}");
    let took = role_within_two_seconds(&first, &frank, "viewer", since).await;
    eprintln!("the removed mapping applied at the first instance after {took:?}");
    let (status, changes) = with_session(
        &second,
        Method::GET,
        "/api/v1/changes?target_kind=role_mapping",
        &frank,
        None,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{changes}");
    let recorded: Vec<(&str, &str, &str)> = changes["items"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|change| {
            (
                change["action"].as_str().expect("an action"),
                change["admin"].as_str().expect("an admin"),
                change["interface"].as_str().expect("an interface"),
            )
        })
        .collect();
    assert_eq!(
        recorded,
        [
            ("role_mapping.remove", erin_id.as_str(), "dashboard"),
            ("role_mapping.create", erin_id.as_str(), "dashboard"),
        ],
        "{changes}"
    );
    addresses.extend(requested(&other).await);
    other.close().await;

    // Signing out ends the session at both instances, signs her out at Keycloak too, and shows
    // the sign-in page.
    page.click("//button[@id='sign-out']").await;
    wait_for(
        &page,
        "Keycloak's sign-out",
        &format!(
            "return location.origin === '{KEYCLOAK}' && !!document.getElementById('kc-logout');"
        ),
    )
    .await;
    page.click("//*[@id='kc-logout']").await;
    let message = wait_for(
        &page,
        "the sign-in page",
        &format!(
            "return location.href === '{PUBLIC}/auth/signed-out' && \
             document.getElementById('message') ? document.getElementById('message').textContent \
             : null;"
        ),
    )
    .await;
    assert_eq!(message, "You are signed out.");
    page.capture("sign-in").await;
    pages.push(html(&page).await);
    assert!(
        session_cookie(&page).await.is_none(),
        "the cookie is cleared"
    );
    for admin in [&first, &second] {
        assert_eq!(me(admin, &erin).await, Err(StatusCode::UNAUTHORIZED));
    }

    // One click on the sign-in page goes to Keycloak's sign-in form.
    let button = page
        .script(
            "return document.getElementById('sign-in').textContent;",
            json!([]),
        )
        .await;
    assert_eq!(button, "Sign in with Keycloak");
    page.click("//a[@id='sign-in']").await;
    keycloak_sign_in(&page, "erin").await;
    assert_eq!(
        signed_in(&page).await,
        format!("Signed in as {erin_id} (admin).")
    );
    cookies.push(cookie_value(&page).await);

    // Single sign-on: without the session cookie, opening the admin interface signs her in
    // again through Keycloak, without typing anything.
    page.command(Method::DELETE, &format!("/cookie/{COOKIE}"), None)
        .await;
    page.go(&format!("{PUBLIC}/dashboard")).await;
    assert_eq!(
        signed_in(&page).await,
        format!("Signed in as {erin_id} (admin).")
    );
    let renewed = cookie_value(&page).await;
    assert!(!cookies.contains(&renewed), "a new session");
    cookies.push(renewed);
    pages.push(html(&page).await);
    addresses.extend(requested(&page).await);
    page.close().await;

    // With Keycloak stopped, the sign-in page says it cannot be reached.
    stack.compose_ok(&["stop", "keycloak"]);
    let page = browser(&driver).await;
    page.go(&format!("{PUBLIC}/dashboard")).await;
    let message = wait_for(
        &page,
        "the sign-in page",
        "return document.getElementById('message') ? \
         document.getElementById('message').textContent : null;",
    )
    .await;
    assert_eq!(
        message,
        "Keycloak cannot be reached right now. Try again shortly."
    );
    assert_eq!(url(&page).await, format!("{PUBLIC}/dashboard"));
    pages.push(html(&page).await);
    // An API key still signs in, made while the provider is down, and signing out of its
    // session goes to no provider.
    let key = create_admin_key(&stack);
    let who = sign_in_with_key(&page, &key).await;
    assert!(
        who.starts_with("Signed in as key:admin-") && who.ends_with("(admin)."),
        "{who}"
    );
    cookies.push(cookie_value(&page).await);
    pages.push(html(&page).await);
    page.click("//button[@id='sign-out']").await;
    signed_out(&page).await;
    assert!(
        session_cookie(&page).await.is_none(),
        "the cookie is cleared"
    );
    let offered = page
        .script(
            "return [!!document.getElementById('sign-in'), !!document.getElementById('key')];",
            json!([]),
        )
        .await;
    assert_eq!(offered, json!([true, true]), "both ways to sign in");
    pages.push(html(&page).await);
    addresses.extend(requested(&page).await);
    page.close().await;
    for page in &pages {
        assert!(!page.contains(&key), "the key in a page");
    }
    for address in &addresses {
        assert!(!address.contains(&key), "the key in an address");
    }
    assert!(!stack.companion_logs().contains(&key), "the key in the log");

    // Both instances restart, with Keycloak still stopped; erin's session survives at both.
    let erin = cookies[cookies.len() - 2].clone();
    stack.compose_ok(&["restart", "companion-1", "companion-2"]);
    let first = stack.published("companion-1", "9200");
    let second = stack.published("companion-2", "9200");
    for admin in [&first, &second] {
        let mut answer = Err(StatusCode::SERVICE_UNAVAILABLE);
        for _ in 0..300 {
            answer = me(admin, &erin).await;
            if answer != Err(StatusCode::SERVICE_UNAVAILABLE) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert_eq!(
            answer,
            Ok(json!({"admin": erin_id, "role": "admin", "roles": ["admin"]}))
        );
    }
    // Session cookies are compared here, never put into SQL: a failed database command prints
    // its arguments, and a cookie there would be a working credential in the test output.
    let digests = stack.sql("SELECT encode(id_digest, 'hex') FROM sessions");
    let digests: Vec<&str> = digests.lines().map(str::trim).collect();
    let erin_digest = hex(&Sha256::digest(erin.as_bytes()));
    assert!(
        digests.contains(&erin_digest.as_str()),
        "the session table holds the cookie's digest"
    );

    // No token anywhere: in the pages, the addresses the browser requested, the companion's
    // log, or the session table, which holds no cookie value either.
    assert!(
        addresses
            .iter()
            .any(|address| address.contains("/auth/callback?"))
    );
    // A failure names only the page, never the address, which would hold what it found.
    for address in &addresses {
        let page = address.split('?').next().unwrap_or_default();
        assert!(!holds_token(address), "a token in an address of {page}");
        for name in ["access_token", "id_token", "refresh_token"] {
            assert!(!address.contains(name), "{name} in an address of {page}");
        }
        for cookie in &cookies {
            assert!(
                !address.contains(cookie.as_str()),
                "a session cookie in an address"
            );
        }
    }
    let codes: Vec<String> = addresses
        .iter()
        .filter(|address| address.starts_with(&format!("{PUBLIC}/auth/callback?")))
        .filter_map(|address| {
            let query = address.split_once('?')?.1;
            form_urlencoded::parse(query.as_bytes())
                .find(|(name, _)| name == "code")
                .map(|(_, code)| code.into_owned())
        })
        .collect();
    assert!(!codes.is_empty(), "the sign-ins returned codes");
    for html in &pages {
        assert!(!holds_token(html), "a token in a page");
        for cookie in &cookies {
            assert!(
                !html.contains(cookie.as_str()),
                "a session cookie in a page"
            );
        }
    }
    let logs = stack.companion_logs();
    assert!(
        logs.contains("browser sign-in: signed in"),
        "the log shows sign-ins"
    );
    assert!(!holds_token(&logs), "a token in the companion's log");
    let secret = crate::example_setting("DASHBOARD_CLIENT_SECRET");
    assert!(
        !logs.contains(&secret),
        "the client secret in the companion's log"
    );
    let gateway_logs = stack.compose_ok(&["logs", "--no-color", "agentgateway"]);
    for value in cookies.iter().chain(&codes) {
        assert!(
            !gateway_logs.contains(value.as_str()),
            "a cookie or code in the gateway's log"
        );
        assert!(
            !logs.contains(value.as_str()),
            "a cookie or code in the companion's log"
        );
    }
    let stored = stack.sql(
        "SELECT count(*) FROM sessions WHERE claims::text LIKE '%eyJ%' OR csrf_token LIKE 'eyJ%'",
    );
    assert_eq!(stored.trim(), "0", "no token in the session table");
    let digests = stack.sql("SELECT encode(id_digest, 'hex') FROM sessions");
    for cookie in &cookies {
        assert!(
            !digests.contains(cookie.as_str()),
            "no cookie value in the session table"
        );
    }

    stack.compose_ok(&["down", "--volumes", "--remove-orphans"]);
    for kind in ["ps", "network", "volume"] {
        assert_eq!(stack.leftovers(kind), "", "no {kind} left");
    }
}

#[test]
fn tokens_are_recognized() {
    assert!(holds_token("x eyJhbGciOi.eyJzdWIi.c2ln y"));
    assert!(holds_token("eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiIxIn0.abc"));
    assert!(!holds_token("client_data=eyJydSI6Imh0dHAifQ&tab_id=1"));
    assert!(!holds_token("eyJ.notjson"));
}
