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
fn models() -> Vec<(String, String)> {
    vec![
        ("model-a".to_owned(), "group-a".to_owned()),
        ("fraud-detector".to_owned(), "group-k".to_owned()),
    ]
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
        .record_all(vec![record])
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
    ConfiguredPolicy::Cedar(
        CedarAuthzen::new(&CedarSettings {
            url: format!("http://{address}"),
            timeout_ms: 150,
        })
        .expect("policy"),
    )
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
/// refused too. A fresh id is served once, with one record per model.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_id_serves_one_attempt_and_only_shortly_after_its_gateway_check() {
    let database = Database::migrated().await;
    let audit = audit(&database);
    let failing = ModelList::new(
        database.pool.clone(),
        models(),
        unreachable_policy().await,
        audit.clone(),
    );
    let working = ModelList::new(
        database.pool.clone(),
        models(),
        ConfiguredPolicy::AllowSignedIn(AllowSignedIn),
        audit.clone(),
    );
    let now = SystemTime::now();

    let failed = "00000000000000000000000000000001";
    gateway_check(&audit, failed, now).await;
    assert_eq!(status(&failing.list(Some(failed), now).await), 503);
    assert_eq!(status(&working.list(Some(failed), now).await), 403);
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
    assert_eq!(status(&working.list(Some(old), now).await), 403);
    let within = "00000000000000000000000000000003";
    gateway_check(&audit, within, now - CLAIM_WINDOW + Duration::from_secs(1)).await;
    let ListAnswer::Listed(body) = working.list(Some(within), now).await else {
        panic!("a fresh id is served");
    };
    assert_eq!(body["data"].as_array().map(Vec::len), Some(2));
    assert_eq!(status(&working.list(Some(within), now).await), 403);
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
    assert_eq!(status(&working.list(Some(unknown), now).await), 403);
}

/// Eight attempts at once with the same unused id, for several ids: each id is served exactly
/// once, and every other attempt gets 403 with its own refusal record, never 503.
#[tokio::test(flavor = "multi_thread")]
async fn attempts_at_the_same_time_with_one_id_get_one_list_and_recorded_refusals() {
    let database = Database::migrated().await;
    let audit = audit(&database);
    let list = Arc::new(ModelList::new(
        database.pool.clone(),
        models(),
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
                tokio::spawn(async move { status(&list.list(Some(&id), now).await) })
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
