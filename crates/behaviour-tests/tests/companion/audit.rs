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
        tool: None,
        input_characters: None,
        image_size: None,
        image_quality: None,
        image_count: None,
        service_tier: None,
        action: Some("chat"),
        caller_kind: Some("token"),
        user: Some("https://issuer#alice".to_owned()),
        team: Some("blue".to_owned()),
        org: None,
        roles: Some(vec!["researcher".to_owned()]),
        model: Some("model-a".to_owned()),
        model_group: Some("group-a".to_owned()),
        allowed: true,
        status: 200,
        reason: "allowed".to_owned(),
        policy_version: Some("sha256:0123".to_owned()),
        policy_reason: Some("permitted".to_owned()),
        budget_ids: Some(vec![3, 5]),
        tool_counts: None,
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

    database.wait_until_indexes_are_built().await;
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

/// One answered check of [`no_answered_check_is_missing_from_the_audit_log_across_a_database_restart`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Answered {
    /// The request id: handed out by an allowed gateway check, then sent with its server checks.
    request_id: String,
    point: &'static str,
    status: i32,
}

/// The database server is killed and started again while checks keep arriving. Checks answered
/// while it is down are refused with 503, and every check answered with anything else, allowed
/// or refused, before, during, and after the restart, has its audit record: the service never
/// answers before the record is durable, so no answered decision is lost with the server. Each
/// request makes a gateway check, which hands out the request id, then an allowed server check
/// and a server check refused for a model in no group, both carrying the id.
#[tokio::test(flavor = "multi_thread")]
async fn no_answered_check_is_missing_from_the_audit_log_across_a_database_restart() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use companion::check::input::build::check_request;
    use companion::check::input::{
        CHECK_CONTEXT, GATEWAY_CHECK, MODEL_ENTRY, SERVER_CONTEXT, SERVER_IDENTITY_ENTRY,
        TOKEN_ENTRY, TOKEN_TYPE_ENTRY,
    };
    use companion::{REQUEST_ID_HEADER, ROUTED_MODEL_HEADER};
    use envoy_types::ext_authz::v3::pb::{CheckRequest, HttpResponse};
    use envoy_types::pb::envoy::service::auth::v3::authorization_client::AuthorizationClient;
    use serde_json::json;
    use tonic::transport::Channel;

    let database = Database::migrated_restartable().await;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let started = companion::server::start(crate::support::config(&database.url), async {
        let _ = stopped.await;
    })
    .await
    .expect("starts");
    // The check port accepts connections once the service is ready.
    crate::support::wait_until_ready(&started).await;
    let checks =
        AuthorizationClient::connect(format!("http://127.0.0.1:{}", started.checks.port()))
            .await
            .expect("connect");

    /// A chat check by alice at `context`, carrying request id `id` if given, for `model`.
    fn request(context: (&str, &str), id: Option<&str>, model: &str) -> CheckRequest {
        // A server check carries the request id and the model the gateway check routed on
        // (always model-a here), as the gateway check's answer set them.
        let headers: Vec<(&str, &str)> = id
            .map(|id| [(REQUEST_ID_HEADER, id), (ROUTED_MODEL_HEADER, "model-a")])
            .into_iter()
            .flatten()
            .collect();
        // The caller the gateway check names, which a server check receives.
        let identity = json!({"kind": "token", "user": "https://issuer#alice", "team": null,
                              "org": null, "roles": ["researcher"]});
        let metadata = [
            (
                TOKEN_ENTRY,
                json!({"claims": {"iss": "https://issuer", "sub": "alice", "roles": ["researcher"]}}),
            ),
            (TOKEN_TYPE_ENTRY, json!({"typ": "at+jwt"})),
            (SERVER_IDENTITY_ENTRY, identity),
            (MODEL_ENTRY, json!({"model": model})),
        ];
        check_request(&[context], "/v1/chat/completions", &headers, &metadata)
    }
    // The answer's status, and the request id an allow hands out; `None` if no answer came.
    async fn ask(
        mut checks: AuthorizationClient<Channel>,
        request: CheckRequest,
    ) -> Option<(i32, Option<String>)> {
        let answer = tokio::time::timeout(Duration::from_secs(10), checks.check(request))
            .await
            .ok()?
            .ok()?
            .into_inner();
        match answer.http_response? {
            HttpResponse::OkResponse(ok) => Some((
                200,
                ok.headers
                    .iter()
                    .filter_map(|option| option.header.as_ref())
                    .find(|header| header.key == REQUEST_ID_HEADER)
                    .map(|header| header.value.clone()),
            )),
            HttpResponse::DeniedResponse(denied) => {
                Some((denied.status.map_or(0, |status| status.code), None))
            }
            _ => None,
        }
    }

    let running = Arc::new(AtomicBool::new(true));
    let answered: Arc<Mutex<Vec<Answered>>> = Arc::default();
    // Set from the kill until the restarted server accepts connections: only checks refused
    // or unanswered in that window count as interrupted by the restart.
    let restarting = Arc::new(AtomicBool::new(false));
    let interrupted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut workers = Vec::new();
    for _ in 0..4 {
        let (running, answered, restarting, interrupted, checks) = (
            running.clone(),
            answered.clone(),
            restarting.clone(),
            interrupted.clone(),
            checks.clone(),
        );
        let count_interruption = move || {
            if restarting.load(Ordering::SeqCst) {
                interrupted.fetch_add(1, Ordering::SeqCst);
            }
        };
        workers.push(tokio::spawn(async move {
            while running.load(Ordering::SeqCst) {
                let gateway = ask(
                    checks.clone(),
                    request((CHECK_CONTEXT, GATEWAY_CHECK), None, "model-a"),
                )
                .await;
                let id = match gateway {
                    Some((200, Some(id))) => id,
                    Some((503, _)) | None => {
                        count_interruption();
                        // Refused while the database is down; try again shortly.
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        continue;
                    }
                    other => panic!("unexpected gateway answer: {other:?}"),
                };
                let mut done = vec![Answered {
                    request_id: id.clone(),
                    point: "gateway",
                    status: 200,
                }];
                for model in ["model-a", "no-such-model"] {
                    match ask(
                        checks.clone(),
                        request((SERVER_CONTEXT, "a-primary"), Some(&id), model),
                    )
                    .await
                    {
                        Some((503, _)) | None => {
                            count_interruption();
                        }
                        Some((status, _)) => done.push(Answered {
                            request_id: id.clone(),
                            point: "server",
                            status,
                        }),
                    }
                }
                answered.lock().expect("lock").extend(done);
            }
        }));
    }
    let count = |answered: &Arc<Mutex<Vec<Answered>>>| answered.lock().expect("lock").len();
    let wait_for = |at_least: usize| {
        let answered = answered.clone();
        behaviour_tests::wait::poll_until(
            Duration::from_secs(60),
            Duration::from_millis(50),
            move || {
                let enough = count(&answered) >= at_least;
                async move { enough.then_some(()) }
            },
        )
    };
    assert!(wait_for(150).await.is_some(), "checks are answered");
    let before_restart = count(&answered);
    restarting.store(true, Ordering::SeqCst);
    database.restart_abruptly().await;
    restarting.store(false, Ordering::SeqCst);
    let after_restart = count(&answered);
    assert!(
        wait_for(after_restart + 150).await.is_some(),
        "checks are answered again after the restart"
    );
    running.store(false, Ordering::SeqCst);
    for worker in workers {
        worker.await.expect("worker");
    }
    stop.send(()).expect("running");
    started
        .finished
        .await
        .expect("task")
        .expect("stopped cleanly");

    let mut answered = answered.lock().expect("lock").clone();
    let refused = interrupted.load(Ordering::SeqCst);
    println!(
        "{} checks answered ({before_restart} before the restart), {refused} refused with 503 \
         or unanswered between the kill and the restarted server accepting connections",
        answered.len()
    );
    assert!(
        refused > 0,
        "the restart interrupted checks while the server was down"
    );
    assert!(
        answered.iter().any(|check| check.status == 400),
        "refusals are among the answers"
    );
    // A pool connected after the restart: the test's own connections were lost with it.
    let pool = companion::db::pool(database.url.parse().expect("url"), 2).expect("pool");
    let client = pool.get().await.expect("connection");
    let rows = client
        .query(
            // Only complete records count: each names the caller with their roles, the action,
            // the group of the model it allowed, and its own decision id.
            "SELECT request_id, point, status FROM audit_log
             WHERE request_id = ANY($1) AND action = 'chat' AND user_id = 'https://issuer#alice'
               AND roles = '[\"researcher\"]' AND decision_id IS NOT NULL
               AND (status <> 200 OR model_group = 'group-a')
               AND (point = 'gateway') = (server_label IS NULL)",
            &[&answered
                .iter()
                .map(|check| check.request_id.clone())
                .collect::<Vec<_>>()],
        )
        .await
        .expect("audit rows");
    let mut recorded: Vec<Answered> = rows
        .iter()
        .map(|row| Answered {
            request_id: row.get(0),
            point: if row.get::<_, &str>(1) == "gateway" {
                "gateway"
            } else {
                "server"
            },
            status: i32::from(row.get::<_, i16>(2)),
        })
        .collect();
    answered.sort();
    recorded.sort();
    // Every answered check has its record. A record may exist for a check whose answer was
    // lost (written, then the gateway gave up), so the records may hold more, never less.
    let missing: Vec<&Answered> = answered
        .iter()
        .filter(|check| recorded.binary_search(check).is_err())
        .collect();
    assert!(
        missing.is_empty(),
        "{} answered checks have no audit record: {missing:?}",
        missing.len()
    );
}

/// The audit log only grows: changing a record, deleting one younger than six months, or
/// emptying the table is refused, even for the table's owner; a record older than six months may
/// be deleted by a retention job. Every record gets its own decision id.
#[tokio::test(flavor = "multi_thread")]
async fn the_audit_log_refuses_changes_and_early_deletion() {
    let database = Database::migrated().await;
    database
        .execute(
            "INSERT INTO audit_log (recorded_at, point, allowed, status, reason)
             VALUES (now(), 'gateway', true, 200, 'allowed'),
                    (now() - interval '7 months', 'gateway', true, 200, 'allowed')",
        )
        .await;
    let client = database.pool.get().await.expect("connection");
    for refused in [
        "UPDATE audit_log SET allowed = false",
        "UPDATE audit_log SET reason = 'changed' WHERE recorded_at < now() - interval '7 months'",
        "DELETE FROM audit_log",
        "DELETE FROM audit_log WHERE recorded_at > now() - interval '1 day'",
        "TRUNCATE audit_log",
    ] {
        let error = client
            .batch_execute(refused)
            .await
            .expect_err(refused)
            .to_string();
        assert!(error.contains("db error"), "{refused}: {error}");
    }
    let pruned = client
        .execute(
            "DELETE FROM audit_log WHERE recorded_at < now() - interval '6 months'",
            &[],
        )
        .await
        .expect("an old record may be deleted");
    assert_eq!(pruned, 1);
    let row = client
        .query_one(
            "SELECT count(*), count(DISTINCT decision_id) FROM audit_log",
            &[],
        )
        .await
        .expect("count");
    assert_eq!((row.get::<_, i64>(0), row.get::<_, i64>(1)), (1, 1));
}

/// Records written together are all written, or, if Postgres refuses any of them, none is.
#[tokio::test(flavor = "multi_thread")]
async fn records_written_together_are_all_or_nothing() {
    use companion::audit::{AuditLog, writer_pool};
    use std::sync::Arc;

    let database = Database::migrated().await;
    let audit = AuditLog::start(
        writer_pool(database.url.parse().expect("url"), 1).expect("pool"),
        1,
        Arc::new(Metrics::default()),
    );
    let mut records: Vec<AuditRecord> = (0..10).map(record).collect();
    records[7].reason = "allowed\0".to_owned();
    assert!(audit.record_together(&records).await.is_err());
    assert_eq!(audit_rows(&database).await, 0, "none of them is written");
    records[7].reason = "allowed".to_owned();
    audit.record_together(&records).await.expect("written");
    assert_eq!(audit_rows(&database).await, 10);
}

/// Model lists record their decisions on the audit writers' connections. While the database is
/// slow and lists hold all of them, a permitted check waits for one and is recorded, not refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_is_recorded_while_model_lists_use_every_connection() {
    use companion::audit::{AuditLog, writer_pool};
    use companion::check::pipeline::AuditStage;
    use std::sync::Arc;

    const WRITERS: usize = 4;
    let database = Database::migrated().await;
    database
        .execute(
            "CREATE FUNCTION slow_audit_write() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN PERFORM pg_sleep(0.5); RETURN NULL; END $$;
             CREATE TRIGGER slow BEFORE INSERT ON audit_log
             FOR EACH STATEMENT EXECUTE FUNCTION slow_audit_write()",
        )
        .await;
    let pool = writer_pool(database.url.parse().expect("url"), WRITERS).expect("pool");
    let connections = pool.status().max_size;
    let lists = connections + connections / 2;
    // Opened beforehand, so that only the writes take time below.
    let opened = futures_util::future::join_all((0..connections).map(|_| pool.get())).await;
    assert!(opened.iter().all(Result::is_ok), "connections");
    drop(opened);
    let audit = AuditLog::start(pool, WRITERS, Arc::new(Metrics::default()));

    // The lists ask for their connections first, so the check has to wait for one.
    let list_records: Vec<[AuditRecord; 1]> = (0..lists).map(|index| [record(index)]).collect();
    let started = Instant::now();
    let (listed, checked) = tokio::join!(
        futures_util::future::join_all(
            list_records
                .iter()
                .map(|records| audit.record_together(records))
        ),
        audit.record(record(lists)),
    );
    let took = started.elapsed();
    assert!(checked.is_ok(), "the check after {took:?}: {checked:?}");
    assert!(listed.iter().all(Result::is_ok), "the lists: {listed:?}");
    assert!(
        took >= Duration::from_secs(1),
        "nothing waited for a connection: {took:?}"
    );
    assert_eq!(
        audit_rows(&database).await,
        i64::try_from(lists + 1).expect("a small number")
    );
}
