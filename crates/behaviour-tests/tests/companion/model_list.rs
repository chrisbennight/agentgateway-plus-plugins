//! The model list's request id against Postgres: it serves at most one listing attempt, whatever
//! the outcome, only shortly after its gateway check, and of attempts made at the same time
//! exactly one is served while the others are refused and recorded.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use companion::audit::{AuditLog, writer_pool};
use companion::check::pipeline::AuditRecord;
use companion::check::policy::{AllowSignedIn, CedarAuthzen, ConfiguredPolicy};
use companion::config::CedarSettings;
use companion::metrics::Metrics;
use companion::models::{CLAIM_WINDOW, ListAnswer, ModelList};

use crate::support::Database;

/// The models the lists below show.
fn models() -> std::sync::Arc<companion::groups::ModelGroups> {
    std::sync::Arc::new(companion::groups::ModelGroups::new(
        [
            ("model-a".to_owned(), "group-a".to_owned()),
            ("fraud-detector".to_owned(), "group-k".to_owned()),
        ]
        .into(),
    ))
}

/// The audit log writers, on their own connections to `database`.
fn audit(database: &Database) -> AuditLog {
    AuditLog::start(
        writer_pool(database.url.parse().expect("url"), 1).expect("pool"),
        1,
        Arc::new(Metrics::default()),
    )
}

/// Writes an allowed gateway check of `/v1/models` by alice at `at`, with request id `id`.
async fn gateway_check(audit: &AuditLog, id: &str, at: SystemTime) {
    let mut record = AuditRecord::new(at, "gateway", "/v1/models");
    record.request_id = Some(id.to_owned());
    record.caller_kind = Some("token");
    record.user = Some("https://issuer#alice".to_owned());
    record.roles = Some(vec!["researcher".to_owned()]);
    record.allowed = true;
    record.status = 200;
    record.reason = "allowed".to_owned();
    audit
        .record_together(&[record])
        .await
        .expect("gateway record written");
}

/// A policy whose service refuses connections: every listing fails.
async fn unreachable_policy() -> ConfiguredPolicy {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    drop(listener);
    ConfiguredPolicy::Cedar(Box::new(
        CedarAuthzen::new(&CedarSettings {
            url: format!("http://{address}"),
            timeout_ms: 150,
            tool_call_timeout_ms: 1_500,
            tool_list_timeout_ms: 5_000,
        })
        .expect("policy"),
    ))
}

fn status(answer: &ListAnswer) -> u16 {
    match answer {
        ListAnswer::Listed(_) => 200,
        ListAnswer::Refused(refusal) => refusal.status,
    }
}

/// The model list records of `id`: model, shown, status, and reason, in order.
async fn list_records(database: &Database, id: &str) -> Vec<(Option<String>, bool, i16, String)> {
    let client = database.pool.get().await.expect("connection");
    client
        .query(
            "SELECT model, allowed, status, reason FROM audit_log
             WHERE request_id = $1 AND point = 'list' AND action = 'list' ORDER BY id",
            &[&id],
        )
        .await
        .expect("rows")
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect()
}

/// An attempt that fails (the policy service is down) uses up its id: a second attempt with a
/// working policy is refused with 403. An id whose gateway check is older than the window is
/// refused too. A fresh id is served once, with one record per model. A request that does not
/// read the list is refused with 405 and uses up its id too.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_id_serves_one_attempt_and_only_shortly_after_its_gateway_check() {
    let database = Database::migrated().await;
    let audit = audit(&database);
    let failing = ModelList::new(
        database.pool.clone(),
        models(),
        Arc::default(),
        unreachable_policy().await,
        audit.clone(),
    );
    let working = ModelList::new(
        database.pool.clone(),
        models(),
        Arc::default(),
        ConfiguredPolicy::AllowSignedIn(AllowSignedIn),
        audit.clone(),
    );
    let now = SystemTime::now();

    let failed = "00000000000000000000000000000001";
    gateway_check(&audit, failed, now).await;
    assert_eq!(status(&failing.list(Some(failed), true, now).await), 503);
    assert_eq!(status(&working.list(Some(failed), true, now).await), 403);
    assert_eq!(
        list_records(&database, failed).await,
        [
            (None, false, 503, "the policy stage failed".to_owned()),
            (
                None,
                false,
                403,
                "this request id was already used for a model list".to_owned()
            ),
        ]
    );

    let old = "00000000000000000000000000000002";
    gateway_check(&audit, old, now - CLAIM_WINDOW - Duration::from_secs(1)).await;
    assert_eq!(status(&working.list(Some(old), true, now).await), 403);
    let within = "00000000000000000000000000000003";
    gateway_check(&audit, within, now - CLAIM_WINDOW + Duration::from_secs(1)).await;
    let ListAnswer::Listed(body) = working.list(Some(within), true, now).await else {
        panic!("a fresh id is served");
    };
    assert_eq!(body["data"].as_array().map(Vec::len), Some(2));
    assert_eq!(status(&working.list(Some(within), true, now).await), 403);
    assert_eq!(
        list_records(&database, old).await,
        [(
            None,
            false,
            403,
            "the gateway check of this request id is too long ago".to_owned()
        )]
    );
    assert_eq!(
        list_records(&database, within).await,
        [
            (
                Some("fraud-detector".to_owned()),
                true,
                200,
                "shown in the model list".to_owned()
            ),
            (
                Some("model-a".to_owned()),
                true,
                200,
                "shown in the model list".to_owned()
            ),
            (
                None,
                false,
                403,
                "this request id was already used for a model list".to_owned()
            ),
        ]
    );
    let unknown = "00000000000000000000000000000004";
    assert_eq!(status(&working.list(Some(unknown), true, now).await), 403);

    // A request that does not read the list (say, a POST) is refused, and uses up its id.
    let posted = "00000000000000000000000000000005";
    gateway_check(&audit, posted, now).await;
    assert_eq!(status(&working.list(Some(posted), false, now).await), 405);
    assert_eq!(status(&working.list(Some(posted), true, now).await), 403);
    assert_eq!(
        list_records(&database, posted).await,
        [
            (
                None,
                false,
                405,
                "the model list request does not read the list".to_owned()
            ),
            (
                None,
                false,
                403,
                "this request id was already used for a model list".to_owned()
            ),
        ]
    );
}

/// Eight attempts at once with the same unused id, for several ids: each id is served exactly
/// once, and every other attempt gets 403 with its own refusal record, never 503. The database's
/// default isolation level is repeatable read, under which a second claim would fail rather than
/// find the first; the service's connections run at read committed whatever the default.
#[tokio::test(flavor = "multi_thread")]
async fn attempts_at_the_same_time_with_one_id_get_one_list_and_recorded_refusals() {
    let database = Database::migrated().await;
    database
        .execute(
            "DO $$ BEGIN
                 EXECUTE format('ALTER DATABASE %I SET default_transaction_isolation = %L',
                                current_database(), 'repeatable read');
             END $$",
        )
        .await;
    use deadpool_postgres::tokio_postgres;
    let (raw, connection) = tokio_postgres::connect(&database.url, tokio_postgres::NoTls)
        .await
        .expect("connect");
    tokio::spawn(connection);
    let isolation = |row: tokio_postgres::Row| row.get::<_, String>(0);
    assert_eq!(
        isolation(
            raw.query_one("SHOW transaction_isolation", &[])
                .await
                .expect("show")
        ),
        "repeatable read",
        "a connection that sets nothing gets the database's default"
    );
    // A new pool, so its connections are made after the change.
    let service = companion::db::pool(database.url.parse().expect("url"), 16).expect("pool");
    let client = service.get().await.expect("connection");
    assert_eq!(
        isolation(
            client
                .query_one("SHOW transaction_isolation", &[])
                .await
                .expect("show")
        ),
        "read committed",
        "the service's connections run at read committed"
    );
    drop(client);
    let audit = audit(&database);
    let list = Arc::new(ModelList::new(
        service.clone(),
        models(),
        Arc::default(),
        ConfiguredPolicy::AllowSignedIn(AllowSignedIn),
        audit.clone(),
    ));
    for index in 0..10 {
        let id = format!("{index:032x}");
        let now = SystemTime::now();
        gateway_check(&audit, &id, now).await;
        let attempts: Vec<_> = (0..8)
            .map(|_| {
                let (list, id) = (list.clone(), id.clone());
                tokio::spawn(async move { status(&list.list(Some(&id), true, now).await) })
            })
            .collect();
        let mut statuses = Vec::new();
        for attempt in attempts {
            statuses.push(attempt.await.expect("attempt"));
        }
        statuses.sort_unstable();
        assert_eq!(statuses, [200, 403, 403, 403, 403, 403, 403, 403], "{id}");
        let records = list_records(&database, &id).await;
        assert_eq!(
            records.iter().filter(|record| record.2 == 403).count(),
            7,
            "{records:?}"
        );
        assert_eq!(
            records.iter().filter(|record| record.0.is_some()).count(),
            2,
            "one record per model, once: {records:?}"
        );
    }
}

/// The largest batch request a model list can send fits within the policy service's request
/// limit: the most models the settings allow, each name as long as allowed (model names cannot
/// hold the characters JSON escapes), and the largest caller the identity checks let through,
/// every identity value made of control characters, which JSON writes as six bytes each.
#[test]
fn the_largest_listing_request_fits_the_policy_services_limit() {
    use companion::check::identity::{Caller, CallerKind, MAX_IDENTITY_BYTES, MAX_ROLES};
    use companion::check::policy::list_request;
    use companion::config::{MAX_MODELS, MAX_NAME_BYTES};

    let worst = |bytes: usize| "\u{1}".repeat(bytes);
    let caller = Caller {
        kind: CallerKind::Token,
        user: Some(worst(MAX_IDENTITY_BYTES)),
        team: Some(worst(MAX_IDENTITY_BYTES)),
        org: Some(worst(MAX_IDENTITY_BYTES)),
        roles: vec![worst(MAX_IDENTITY_BYTES); MAX_ROLES],
    };
    let models: Vec<(String, String)> = (0..MAX_MODELS)
        .map(|index| {
            let mut name = format!("{index:04}");
            name.push_str(&"x".repeat(MAX_NAME_BYTES - name.len()));
            (name, "g".repeat(MAX_NAME_BYTES))
        })
        .collect();
    let request =
        serde_json::to_vec(&list_request(&caller, &models).expect("request")).expect("serializes");
    assert!(
        request.len() <= cedar_pdp::http::DEFAULT_MAX_BODY_BYTES,
        "{} bytes, above the policy service's {} byte limit",
        request.len(),
        cedar_pdp::http::DEFAULT_MAX_BODY_BYTES
    );
    println!(
        "the largest listing request is {} bytes; the policy service accepts {}",
        request.len(),
        cedar_pdp::http::DEFAULT_MAX_BODY_BYTES
    );
}
