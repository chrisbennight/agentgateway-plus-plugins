//! Charging cost reports against Postgres, and the cost report receiver over gRPC.

use std::sync::Arc;
use std::time::Duration;

use behaviour_tests::gateway::http_client;
use behaviour_tests::wait::poll_until;
use companion::charging::{Receiver, record};
use companion::ledger::{ChargeOutcome, Report, charge};
use companion::metrics::Metrics;
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_client::LogsServiceClient;
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_server::LogsService;
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use tonic::codec::CompressionEncoding;

use crate::support::{Database, config};

/// The top of an hour, in seconds since the epoch: 2026-12-07T22:00:00Z.
const HOUR: i64 = 1_796_680_800;

fn id(index: u32) -> String {
    format!("{index:032x}")
}

fn report(index: u32, cost_nanos: i64) -> Report {
    Report {
        request_id: id(index),
        cost_nanos,
    }
}

/// Records a gateway-level decision for request `index` at `time`, by `user` (if any) in team
/// `blue` and organization `acme`.
fn gateway_decision(index: u32, time: i64, user: Option<&str>, allowed: bool) -> String {
    let user = user.map_or("NULL".to_owned(), |user| format!("'{user}'"));
    format!(
        "INSERT INTO audit_log (recorded_at, request_id, point, user_id, team_id, org_id, allowed,
                                status, reason)
         VALUES (to_timestamp({time}), '{}', 'gateway', {user}, 'blue', 'acme', {allowed},
                 {}, 'test');",
        id(index),
        if allowed { 200 } else { 401 },
    )
}

/// Each budget's running totals, as (budget id, period start, spent), sorted.
async fn usage(database: &Database) -> Vec<(i64, i64, i64)> {
    let client = database.pool.get().await.expect("connection");
    client
        .query(
            "SELECT budget_id, floor(extract(epoch FROM period_start))::bigint, spent_nanos
             FROM budget_usage ORDER BY 1, 2",
            &[],
        )
        .await
        .expect("usage")
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect()
}

/// A batch is charged once, to every budget of the request's user, team, and organization, in
/// the period in which the request started; repeats in the batch or in a later delivery charge
/// nothing; reports without a gateway allow are unmatched; a running total stops at the largest
/// count instead of failing; and overlapping batches in different orders do not deadlock.
#[tokio::test(flavor = "multi_thread")]
async fn charging_is_idempotent_and_counts_in_the_period_the_request_started() {
    let database = Database::migrated().await;
    database
        .execute(&format!(
            "INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos) VALUES
                 ('user', 'alice', 'hour', 1000000000),
                 ('team', 'blue', 'week', 1000000000),
                 ('org', 'acme', 'day', 1000000000);
             {}{}{}{}",
            gateway_decision(1, HOUR + 10, Some("alice"), true),
            // Started in the previous hour, charged now.
            gateway_decision(2, HOUR - 5, Some("alice"), true),
            // An API key: a team and organization, no user.
            gateway_decision(3, HOUR + 20, None, true),
            gateway_decision(4, HOUR + 30, Some("alice"), false),
        ))
        .await;
    let batch = [
        report(1, 100),
        report(1, 100),
        report(2, 20),
        report(3, 3),
        // Refused at the gateway, and never seen: neither can be charged.
        report(4, 4_000),
        report(5, 5_000),
    ];
    let outcome = charge(&database.pool, &batch).await.expect("charges");
    assert_eq!(
        outcome,
        ChargeOutcome {
            charged: 3,
            duplicates: 1,
            unmatched: 2
        }
    );
    let week = companion::period::Period::Week.start(HOUR);
    let day = companion::period::Period::Day.start(HOUR);
    let expected = vec![
        (1, HOUR - 3_600, 20),
        (1, HOUR, 100),
        (2, week, 123),
        (3, day, 123),
    ];
    assert_eq!(usage(&database).await, expected);

    let again = charge(&database.pool, &batch).await.expect("charges");
    assert_eq!(
        again,
        ChargeOutcome {
            charged: 0,
            duplicates: 4,
            unmatched: 2
        }
    );
    assert_eq!(
        usage(&database).await,
        expected,
        "a repeated delivery charged again"
    );

    // A running total near the largest count stops there.
    database
        .execute(&format!(
            "UPDATE budget_usage SET spent_nanos = 9223372036854775800 WHERE budget_id = 1
                 AND period_start = to_timestamp({HOUR});
             {}",
            gateway_decision(6, HOUR + 40, Some("alice"), true)
        ))
        .await;
    charge(&database.pool, &[report(6, 1_000)])
        .await
        .expect("a huge total does not fail the batch");
    assert!(usage(&database).await.contains(&(1, HOUR, i64::MAX)));

    // Overlapping batches, each in its own order, charge every request once without
    // deadlocking.
    let mut setup = String::new();
    for index in 100..400 {
        setup.push_str(&gateway_decision(index, HOUR + 50, Some("bob"), true));
    }
    database.execute(&setup).await;
    let tasks: Vec<_> = (0..8_u32)
        .map(|task| {
            let pool = database.pool.clone();
            tokio::spawn(async move {
                let mut reports: Vec<Report> = (100 + task * 25..300 + task * 12)
                    .map(|index| report(index, 1))
                    .collect();
                if task % 2 == 1 {
                    reports.reverse();
                }
                charge(&pool, &reports)
                    .await
                    .map_err(|error| error.to_string())
            })
        })
        .collect();
    let mut charged = 0;
    for task in tasks {
        charged += task.await.expect("task").expect("no deadlock").charged;
    }
    let client = database.pool.get().await.expect("connection");
    let rows: i64 = client
        .query_one(
            "SELECT count(*) FROM charges WHERE request_id >= $1",
            &[&id(100)],
        )
        .await
        .expect("count")
        .get(0);
    assert_eq!(charged, rows as u64, "each request charged exactly once");
}

fn export(records: Vec<LogRecord>) -> ExportLogsServiceRequest {
    ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            scope_logs: vec![ScopeLogs {
                log_records: records,
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

/// The running service accepts a gzip-compressed export on its cost report port, charges it,
/// and counts it in its metrics; when charging fails, the receiver answers `UNAVAILABLE`, which
/// the OpenTelemetry Collector retries.
#[tokio::test(flavor = "multi_thread")]
async fn the_receiver_accepts_gzip_and_asks_for_a_retry_when_charging_fails() {
    let database = Database::migrated().await;
    database
        .execute(&gateway_decision(1, HOUR, Some("alice"), true))
        .await;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let started = companion::server::start(config(&database.url), async {
        let _ = stopped.await;
    })
    .await
    .expect("starts");
    let base = format!("http://127.0.0.1:{}", started.http.port());
    let client = http_client();
    let ready = poll_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let request = client.get(format!("{base}/readyz"));
        async move {
            request
                .send()
                .await
                .ok()?
                .status()
                .is_success()
                .then_some(())
        }
    })
    .await;
    assert!(ready.is_some(), "the service never became ready");

    let mut logs =
        LogsServiceClient::connect(format!("http://127.0.0.1:{}", started.cost_reports.port()))
            .await
            .expect("connect")
            .send_compressed(CompressionEncoding::Gzip);
    logs.export(export(vec![
        record(Some(&id(1)), Some("0.025")),
        record(None, Some("0.5")),
        record(Some(&id(2)), None),
    ]))
    .await
    .expect("a gzip export is accepted");
    let pool = database.pool.clone();
    let charged: i64 = pool
        .get()
        .await
        .expect("connection")
        .query_one(
            "SELECT cost_nanos FROM charges WHERE request_id = $1",
            &[&id(1)],
        )
        .await
        .expect("charged before the answer")
        .get(0);
    assert_eq!(charged, 25_000_000);
    let metrics = client
        .get(format!("{base}/metrics"))
        .send()
        .await
        .expect("metrics")
        .text()
        .await
        .expect("text");
    for line in [
        "companion_cost_report_records_total{outcome=\"charged\"} 1",
        "companion_cost_report_records_total{outcome=\"without_id\"} 1",
        "companion_cost_report_records_total{outcome=\"without_cost\"} 1",
    ] {
        assert!(metrics.contains(line), "{line} missing from\n{metrics}");
    }
    stop.send(()).expect("running");
    started
        .finished
        .await
        .expect("task")
        .expect("stopped cleanly");

    // A receiver whose database refuses the charge asks the sender to retry.
    database
        .execute("CREATE ROLE reader LOGIN; GRANT SELECT ON ALL TABLES IN SCHEMA public TO reader;")
        .await;
    let receiver = Receiver {
        pool: database.pool_as("reader"),
        metrics: Arc::new(Metrics::default()),
    };
    let status = receiver
        .export(tonic::Request::new(export(vec![record(
            Some(&id(1)),
            Some("0.1"),
        )])))
        .await
        .expect_err("refused");
    assert_eq!(status.code(), tonic::Code::Unavailable);
    assert_eq!(receiver.metrics.cost_exports_failed.get(), 1);
}

/// A stop lets an export already in progress finish: while its charge waits on a lock, the
/// service is told to stop, and the export still gets its acknowledgement and is charged before
/// the service finishes stopping.
#[tokio::test(flavor = "multi_thread")]
async fn an_export_in_progress_when_the_service_stops_is_still_charged_and_acknowledged() {
    let database = Database::migrated().await;
    database
        .execute(&gateway_decision(1, HOUR, Some("alice"), true))
        .await;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let started = companion::server::start(config(&database.url), async {
        let _ = stopped.await;
    })
    .await
    .expect("starts");
    let base = format!("http://127.0.0.1:{}", started.http.port());
    let client = http_client();
    let ready = poll_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let request = client.get(format!("{base}/readyz"));
        async move {
            request
                .send()
                .await
                .ok()?
                .status()
                .is_success()
                .then_some(())
        }
    })
    .await;
    assert!(ready.is_some(), "the service never became ready");

    // Hold a lock that the charge must wait for.
    let mut blocker = database.pool.get().await.expect("connection");
    let lock = blocker.transaction().await.expect("transaction");
    lock.batch_execute("LOCK TABLE charges IN EXCLUSIVE MODE")
        .await
        .expect("lock");

    let address = format!("http://127.0.0.1:{}", started.cost_reports.port());
    let export_task = tokio::spawn(async move {
        let mut logs = LogsServiceClient::connect(address).await.expect("connect");
        logs.export(export(vec![record(Some(&id(1)), Some("0.5"))]))
            .await
            .map(|_| ())
    });
    // Wait until the charge is waiting on the lock, so the export is truly in progress.
    let waiting = poll_until(Duration::from_secs(10), Duration::from_millis(50), || {
        let pool = database.pool.clone();
        async move {
            let client = pool.get().await.ok()?;
            let row = client
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE wait_event_type = 'Lock' AND query LIKE '%INSERT INTO charges%'",
                    &[],
                )
                .await
                .ok()?;
            (row.get::<_, i64>(0) > 0).then_some(())
        }
    })
    .await;
    assert!(waiting.is_some(), "the export never reached the charge");

    stop.send(()).expect("running");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !started.finished.is_finished(),
        "the service stopped with an export in progress"
    );
    lock.rollback().await.expect("release the lock");

    export_task
        .await
        .expect("task")
        .expect("the export in progress is acknowledged");
    started
        .finished
        .await
        .expect("task")
        .expect("stopped cleanly after the export");
    let charged: i64 = database
        .pool
        .get()
        .await
        .expect("connection")
        .query_one("SELECT count(*) FROM charges", &[])
        .await
        .expect("count")
        .get(0);
    assert_eq!(charged, 1);
}
