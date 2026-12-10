//! The audit writer against Postgres: one bad record in a large batch refuses only its own check,
//! found by splitting the batch; a failure of the whole batch refuses every check at once.

use std::time::{Duration, Instant, SystemTime};

use companion::audit::{AuditHealth, MAX_BATCH, Waiter, write_batch};
use companion::check::pipeline::AuditRecord;
use companion::metrics::Metrics;

use crate::support::Database;

fn record(index: usize) -> AuditRecord {
    AuditRecord {
        recorded_at: SystemTime::now(),
        request_id: Some(format!("{index:032x}")),
        point: "server",
        server_label: Some("a-primary".to_owned()),
        caller_kind: Some("token"),
        user: Some("https://issuer#alice".to_owned()),
        team: Some("blue".to_owned()),
        org: None,
        model: Some("model-a".to_owned()),
        model_group: Some("group-a".to_owned()),
        allowed: true,
        status: 200,
        reason: "allowed".to_owned(),
        policy_version: Some("sha256:0123".to_owned()),
        policy_reason: Some("permitted".to_owned()),
        budget_ids: Some(vec![3, 5]),
    }
}

async fn audit_rows(database: &Database) -> i64 {
    let client = database.pool.get().await.expect("connection");
    client
        .query_one("SELECT count(*) FROM audit_log", &[])
        .await
        .expect("count")
        .get(0)
}

/// The median of `samples`.
fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

/// Writes `records` as the audit writer does, and returns each record's outcome and how long
/// after the start its waiting check heard of it.
async fn write_timed(
    database: &Database,
    records: &[AuditRecord],
    metrics: &Metrics,
) -> Vec<(Result<(), String>, Duration)> {
    let started = Instant::now();
    let (mut waiters, receivers): (Vec<Option<Waiter>>, Vec<_>) = records
        .iter()
        .map(|_| {
            let (sender, receiver) = tokio::sync::oneshot::channel();
            (Some(sender), receiver)
        })
        .unzip();
    let heard: Vec<_> = receivers
        .into_iter()
        .map(|receiver| {
            tokio::spawn(async move {
                let outcome = receiver.await.expect("every waiter hears its outcome");
                (outcome, started.elapsed())
            })
        })
        .collect();
    write_batch(
        &database.pool,
        records,
        &mut waiters,
        metrics,
        &AuditHealth::new(database.pool.clone()),
    )
    .await;
    let mut results = Vec::with_capacity(heard.len());
    for task in heard {
        results.push(task.await.expect("task"));
    }
    results
}

/// A full batch with one record Postgres cannot store (a NUL character, which only a bug could
/// let past the identity checks): only that record fails, every other record is written, and the
/// split takes about `2 * log2(batch size)` extra statements rather than one per record. Prints
/// how long the good records waited compared with a clean batch.
#[tokio::test(flavor = "multi_thread")]
async fn one_bad_record_in_a_large_batch_is_found_by_splitting() {
    let database = Database::migrated().await;
    let metrics = Metrics::default();
    let clean: Vec<AuditRecord> = (0..MAX_BATCH).map(record).collect();
    // Warm up the connections and the prepared statement, then time clean batches.
    write_batch(
        &database.pool,
        &clean,
        &mut [],
        &metrics,
        &AuditHealth::new(database.pool.clone()),
    )
    .await;
    let mut clean_times = Vec::new();
    for _ in 0..5 {
        let outcomes = write_timed(&database, &clean, &metrics).await;
        assert!(outcomes.iter().all(|(outcome, _)| outcome.is_ok()));
        clean_times.push(
            outcomes
                .iter()
                .map(|(_, waited)| *waited)
                .max()
                .expect("records"),
        );
    }

    let bad_index = MAX_BATCH / 3;
    let mut with_bad = clean.clone();
    with_bad[bad_index].reason = "allowed\0".to_owned();
    let mut median_waits = Vec::new();
    let mut longest_waits = Vec::new();
    for _ in 0..5 {
        let before_rows = audit_rows(&database).await;
        let before_statements = metrics.audit_statements.get();
        let outcomes = write_timed(&database, &with_bad, &metrics).await;
        let statements = metrics.audit_statements.get() - before_statements;

        for (index, (outcome, _)) in outcomes.iter().enumerate() {
            assert_eq!(
                outcome.is_err(),
                index == bad_index,
                "record {index}: {outcome:?}"
            );
        }
        let good_waits: Vec<Duration> = outcomes
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != bad_index)
            .map(|(_, (_, waited))| *waited)
            .collect();
        longest_waits.push(*good_waits.iter().max().expect("records"));
        median_waits.push(median(good_waits));
        let error = outcomes[bad_index].0.as_ref().expect_err("refused");
        assert!(
            error.contains("22021"),
            "the error names the SQLSTATE: {error}"
        );
        assert!(
            !error.contains("allowed"),
            "the error must not quote the record: {error}"
        );
        assert!(
            !error.contains("byte sequence") && !error.contains("0x00"),
            "the error must not pass on Postgres's message: {error}"
        );
        assert_eq!(
            audit_rows(&database).await - before_rows,
            (MAX_BATCH - 1) as i64,
            "every good record is written, once"
        );
        // One statement for the whole batch, then two per level of splitting.
        let levels = usize::BITS - (MAX_BATCH - 1).leading_zeros();
        assert!(
            statements <= 1 + 2 * u64::from(levels),
            "{statements} statements for a batch of {MAX_BATCH}"
        );
    }
    let clean = median(clean_times);
    let typical = median(median_waits);
    let longest = median(longest_waits);
    println!(
        "audit batch of {MAX_BATCH} records: a clean batch took {clean:?}; with one bad record, \
         a good record waited {typical:?} at the median and {longest:?} at the longest \
         (medians of 5 runs)"
    );
    // Splitting must not approach one statement per record; a generous bound keeps a busy
    // machine from failing the test.
    assert!(longest < Duration::from_secs(5), "{longest:?}");
}

/// When Postgres refuses the whole batch for a reason that has nothing to do with any record
/// (here: the writer may not insert), every record fails at once, with one statement and no
/// splitting.
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_of_the_whole_batch_refuses_every_record_without_splitting() {
    let database = Database::migrated().await;
    database
        .execute("CREATE ROLE reader LOGIN; GRANT SELECT ON audit_log TO reader;")
        .await;
    let reader = database.pool_as("reader");
    let metrics = Metrics::default();
    let batch: Vec<AuditRecord> = (0..500).map(record).collect();
    let health = AuditHealth::new(reader.clone());
    let outcomes = write_batch(&reader, &batch, &mut [], &metrics, &health).await;
    assert!(
        outcomes
            .iter()
            .all(|outcome| { outcome.as_ref().is_err_and(|error| error.contains("42501")) })
    );
    assert_eq!(metrics.audit_statements.get(), 1, "no splitting");
    assert_eq!(audit_rows(&database).await, 0);
    assert!(
        health.check().await.is_err(),
        "a failing writer is reported"
    );

    // Postgres down: the pool cannot connect at all.
    let unreachable = companion::db::pool(
        "postgres://nobody@127.0.0.1:1/none".parse().expect("url"),
        1,
    )
    .expect("pool");
    let metrics = Metrics::default();
    let outcomes = write_batch(
        &unreachable,
        &batch,
        &mut [],
        &metrics,
        &AuditHealth::new(unreachable.clone()),
    )
    .await;
    assert!(outcomes.iter().all(Result::is_err));
    assert_eq!(metrics.audit_statements.get(), 1, "no splitting");
}

/// A stuck lock on the audit log: the service's writes give up within their time limit, so
/// checks are refused instead of piling up, readiness reports not ready, and both recover once
/// the lock is released.
#[tokio::test(flavor = "multi_thread")]
async fn a_stuck_audit_log_refuses_checks_within_the_deadline_and_reports_not_ready() {
    use behaviour_tests::gateway::http_client;
    use behaviour_tests::wait::poll_until;
    use companion::check::input::build::check_request;
    use companion::check::input::{
        CHECK_CONTEXT, GATEWAY_CHECK, MODEL_ENTRY, TOKEN_ENTRY, TOKEN_TYPE_ENTRY,
    };
    use envoy_types::ext_authz::v3::pb::HttpResponse;
    use envoy_types::pb::envoy::service::auth::v3::authorization_client::AuthorizationClient;
    use serde_json::json;

    let database = Database::migrated().await;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let started = companion::server::start(crate::support::config(&database.url), async {
        let _ = stopped.await;
    })
    .await
    .expect("starts");
    let base = format!("http://127.0.0.1:{}", started.http.port());
    let client = http_client();
    let readiness = |expect_ready: bool| {
        let client = client.clone();
        let base = base.clone();
        poll_until(
            Duration::from_secs(15),
            Duration::from_millis(200),
            move || {
                let request = client.get(format!("{base}/readyz"));
                async move {
                    let ready = request.send().await.ok()?.status().is_success();
                    (ready == expect_ready).then_some(())
                }
            },
        )
    };
    assert!(readiness(true).await.is_some(), "never ready");

    let mut checks =
        AuthorizationClient::connect(format!("http://127.0.0.1:{}", started.checks.port()))
            .await
            .expect("connect");
    let request = check_request(
        &[(CHECK_CONTEXT, GATEWAY_CHECK)],
        "/v1/chat/completions",
        &[],
        &[
            (MODEL_ENTRY, json!({"model": "model-a"})),
            (
                TOKEN_ENTRY,
                json!({"claims": {"iss": "https://issuer", "sub": "alice"}}),
            ),
            (TOKEN_TYPE_ENTRY, json!({"typ": "at+jwt"})),
        ],
    );
    let status = |response: envoy_types::ext_authz::v3::pb::CheckResponse| match response
        .http_response
    {
        Some(HttpResponse::OkResponse(_)) => 200,
        Some(HttpResponse::DeniedResponse(denied)) => denied.status.map_or(0, |status| status.code),
        _ => 0,
    };
    let answer = checks
        .check(request.clone())
        .await
        .expect("check")
        .into_inner();
    assert_eq!(status(answer), 200, "allowed before the lock");

    let mut holder = database.pool.get().await.expect("connection");
    let lock = holder.transaction().await.expect("transaction");
    lock.batch_execute("LOCK TABLE audit_log IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("lock");
    let started_check = Instant::now();
    let answer = checks
        .check(request.clone())
        .await
        .expect("check")
        .into_inner();
    let waited = started_check.elapsed();
    assert_eq!(status(answer), 503, "refused while the audit log is stuck");
    assert!(
        waited
            < Duration::from_millis(
                u64::from(companion::audit::STATEMENT_TIMEOUT_MILLISECONDS) + 2_000
            ),
        "the refusal took {waited:?}"
    );
    assert!(
        readiness(false).await.is_some(),
        "still ready with a stuck audit log"
    );

    lock.rollback().await.expect("release the lock");
    assert!(
        readiness(true).await.is_some(),
        "not ready again after the lock was released"
    );
    let answer = checks.check(request).await.expect("check").into_inner();
    assert_eq!(status(answer), 200, "allowed after the lock");
    stop.send(()).expect("running");
    started
        .finished
        .await
        .expect("task")
        .expect("stopped cleanly");
}
