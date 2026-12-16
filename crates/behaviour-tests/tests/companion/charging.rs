//! Charging cost reports against Postgres, and the cost report receiver over gRPC.

use std::sync::Arc;
use std::time::Duration;

use behaviour_tests::gateway::http_client;
use behaviour_tests::wait::poll_until;
use companion::charging::{
    INPUT_TOKENS_ATTRIBUTE, OUTPUT_TOKENS_ATTRIBUTE, Receiver, passthrough_record, record,
};
use companion::ledger::{Owners, Report, budgets_for, charge};
use companion::metrics::Metrics;
use companion::period::{Period, Zone};
use companion::prices::PriceKind;
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_client::LogsServiceClient;
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_server::LogsService;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use tonic::codec::CompressionEncoding;

use crate::support::{Database, config};

/// The top of an hour, in seconds since the epoch: 2026-12-07T22:00:00Z.
pub(crate) const HOUR: i64 = 1_796_680_800;

pub(crate) fn id(index: u32) -> String {
    format!("{index:032x}")
}

fn report(index: u32, cost_nanos: i64) -> Report {
    Report {
        request_id: id(index),
        cost_nanos,
        ..Report::default()
    }
}

/// Records a gateway-level decision for request `index` at `time`, by `user` (if any) in team
/// `blue` and organization `acme`, for model `model-a`.
fn gateway_decision(index: u32, time: i64, user: Option<&str>, allowed: bool) -> String {
    let user = user.map_or("NULL".to_owned(), |user| format!("'{user}'"));
    format!(
        "INSERT INTO audit_log (recorded_at, request_id, point, user_id, team_id, org_id, model,
                                allowed, status, reason)
         VALUES (to_timestamp({time}), '{}', 'gateway', {user}, 'blue', 'acme', 'model-a',
                 {allowed}, {}, 'test');",
        id(index),
        if allowed { 200 } else { 401 },
    )
}

/// Records a server check of request `index` that read the budgets `budgets` (a Postgres array
/// literal such as `{1,2}`, or `NULL`).
fn server_decision(index: u32, time: i64, budgets: &str, allowed: bool) -> String {
    format!(
        "INSERT INTO audit_log (recorded_at, request_id, point, server_label, team_id, allowed,
                                status, reason, budget_ids)
         VALUES (to_timestamp({time}), '{}', 'server', 'a-primary', 'blue', {allowed}, {}, 'test',
                 {});",
        id(index),
        if allowed { 200 } else { 429 },
        if budgets == "NULL" {
            "NULL".to_owned()
        } else {
            format!("'{budgets}'")
        },
    )
}

/// A gateway allow and a server allow that read `budgets`.
pub(crate) fn allowed(index: u32, time: i64, user: Option<&str>, budgets: &str) -> String {
    format!(
        "{}{}",
        gateway_decision(index, time, user, true),
        server_decision(index, time, budgets, true)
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

/// A batch is charged once, to exactly the budgets the request's last allowed server check
/// recorded, in the period in which the request started; repeats in the batch or in a later
/// delivery charge nothing; reports without a gateway allow or without a server allow are
/// unmatched; a running total stops at the largest count instead of failing; and overlapping
/// batches in different orders do not deadlock.
#[tokio::test(flavor = "multi_thread")]
async fn charging_is_idempotent_and_goes_to_the_budgets_the_checks_recorded() {
    let database = Database::migrated().await;
    let utc = Zone::utc();
    database
        .execute(&format!(
            "INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos) VALUES
                 ('user', 'alice', 'hour', 1000000000),
                 ('team', 'blue', 'week', 1000000000),
                 ('org', 'acme', 'day', 1000000000),
                 -- No check below read it, as if it were added after them: never charged.
                 ('team', 'blue', 'month', 1000000000);
             {}{}{}{}{}{}{}{}{}",
            allowed(1, HOUR + 10, Some("alice"), "{1,2,3}"),
            // Started in the previous hour, charged now.
            allowed(2, HOUR - 5, Some("alice"), "{1,2,3}"),
            // An API key: a team and organization, no user.
            allowed(3, HOUR + 20, None, "{2,3}"),
            gateway_decision(4, HOUR + 30, Some("alice"), false),
            // Allowed at the gateway, refused at its only server attempt: no model answered.
            gateway_decision(7, HOUR + 30, Some("alice"), true),
            server_decision(7, HOUR + 30, "{1,2,3}", false),
            // A retry: the first attempt read budget 1 only, the last allowed one read 2 and a
            // budget removed since.
            gateway_decision(8, HOUR + 40, Some("alice"), true),
            server_decision(8, HOUR + 40, "{1}", true),
            server_decision(8, HOUR + 41, "{2,99}", true),
        ))
        .await;
    let batch = [
        report(1, 100),
        report(1, 100),
        report(2, 20),
        report(3, 3),
        // Refused at the gateway, never seen, and refused at the server: none can be charged.
        report(4, 4_000),
        report(5, 5_000),
        report(7, 7_000),
        report(8, 8),
    ];
    let outcome = charge(&database.pool, &batch, &utc).await.expect("charges");
    assert_eq!(
        (outcome.charged, outcome.duplicates, outcome.unmatched),
        (4, 1, 3)
    );
    let mut charged_models: Vec<_> = outcome
        .requests
        .iter()
        .map(|request| (request.cost_nanos, request.model.as_deref()))
        .collect();
    charged_models.sort_unstable();
    assert_eq!(
        charged_models,
        [
            (3, Some("model-a")),
            (8, Some("model-a")),
            (20, Some("model-a")),
            (100, Some("model-a"))
        ]
    );
    let week = Period::Week.start(HOUR, &utc).expect("week");
    let day = Period::Day.start(HOUR, &utc).expect("day");
    let expected = vec![
        (1, HOUR - 3_600, 20),
        (1, HOUR, 100),
        (2, week, 131),
        (3, day, 123),
    ];
    assert_eq!(usage(&database).await, expected);

    let again = charge(&database.pool, &batch, &utc).await.expect("charges");
    assert_eq!(
        (again.charged, again.duplicates, again.unmatched),
        (0, 5, 3)
    );
    assert!(again.requests.is_empty());
    assert_eq!(
        usage(&database).await,
        expected,
        "a repeated delivery charged again"
    );

    // A server check recorded before budget ids were recorded charges no budget, but the
    // request still counts as charged.
    database
        .execute(&allowed(9, HOUR + 45, Some("alice"), "NULL"))
        .await;
    let old = charge(&database.pool, &[report(9, 9)], &utc)
        .await
        .expect("charges");
    assert_eq!(old.charged, 1);
    assert_eq!(usage(&database).await, expected);

    // A running total near the largest count stops there.
    database
        .execute(&format!(
            "UPDATE budget_usage SET spent_nanos = 9223372036854775800 WHERE budget_id = 1
                 AND period_start = to_timestamp({HOUR});
             {}",
            allowed(6, HOUR + 40, Some("alice"), "{1}")
        ))
        .await;
    charge(&database.pool, &[report(6, 1_000)], &utc)
        .await
        .expect("a huge total does not fail the batch");
    assert!(usage(&database).await.contains(&(1, HOUR, i64::MAX)));

    // Overlapping batches, each in its own order, charge every request once without
    // deadlocking.
    let mut setup = String::new();
    for index in 100..400 {
        setup.push_str(&allowed(index, HOUR + 50, Some("bob"), "{2,3}"));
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
                charge(&pool, &reports, &Zone::utc())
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

/// Charges count in the periods of the configured time zone: a request that started at 19:00
/// UTC is in the next day in India, where days start at 18:30 UTC.
#[tokio::test(flavor = "multi_thread")]
async fn charges_count_in_the_periods_of_the_time_zone() {
    let database = Database::migrated().await;
    let india = Zone::named("Asia/Kolkata").expect("zone");
    // 2026-12-07T19:00:00Z is 2026-12-08T00:30 in India.
    let started = HOUR - 3 * 3_600;
    database
        .execute(&format!(
            "INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos) VALUES
                 ('team', 'blue', 'day', 1000), ('team', 'blue', 'hour', 1000);
             {}",
            allowed(1, started, None, "{1,2}")
        ))
        .await;
    charge(&database.pool, &[report(1, 5)], &india)
        .await
        .expect("charges");
    let local_midnight = started - 30 * 60;
    assert_eq!(
        usage(&database).await,
        [(1, local_midnight, 5), (2, started - 30 * 60, 5)]
    );
    let budgets = budgets_for(
        &database.pool,
        &Owners {
            user: None,
            team: Some("blue".to_owned()),
            org: None,
        },
        started + 60,
        &india,
    )
    .await
    .expect("read");
    assert_eq!(budgets[0].spent_nanos, 5);
    assert_eq!(budgets[0].period_end, local_midnight + 86_400);
}

/// The time zone changes in the middle of a UTC day, from UTC to India, where that day began at
/// 18:30 UTC the day before. Charges after the change go to the new zone's period row, and the
/// budget read finds exactly that row, so charges above the limit refuse at once, even though a
/// row for the same UTC day exists and starts later.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_of_time_zone_mid_day_keeps_reads_and_charges_on_one_row() {
    let database = Database::migrated().await;
    let utc = Zone::utc();
    let india = Zone::named("Asia/Kolkata").expect("zone");
    // 2026-12-07T12:00:00Z: noon in UTC, 17:30 in India.
    let noon = HOUR - 10 * 3_600;
    database
        .execute(&format!(
            "INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos)
                 VALUES ('team', 'blue', 'day', 1000);
             {}{}",
            allowed(1, noon, None, "{1}"),
            allowed(2, noon + 60, None, "{1}")
        ))
        .await;
    let blue = Owners {
        user: None,
        team: Some("blue".to_owned()),
        org: None,
    };
    // Before the change: 400 in the UTC day.
    charge(&database.pool, &[report(1, 400)], &utc)
        .await
        .expect("charges");
    // After the change: 1,200 more, above the limit, in India's day.
    charge(&database.pool, &[report(2, 1_200)], &india)
        .await
        .expect("charges");
    let utc_day = Period::Day.start(noon, &utc).expect("day");
    let india_day = Period::Day.start(noon, &india).expect("day");
    assert!(india_day < utc_day);
    assert_eq!(
        usage(&database).await,
        [(1, india_day, 1_200), (1, utc_day, 400)]
    );
    let budgets = budgets_for(&database.pool, &blue, noon + 120, &india)
        .await
        .expect("read");
    assert_eq!(budgets[0].period_start, india_day);
    assert_eq!(budgets[0].spent_nanos, 1_200);
    assert!(budgets[0].used_up(), "the charges above the limit refuse");
}

pub(crate) fn export(records: Vec<LogRecord>) -> ExportLogsServiceRequest {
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

/// `record` with its input and output token counts.
pub(crate) fn with_tokens(mut record: LogRecord, input: i64, output: i64) -> LogRecord {
    for (key, count) in [
        (INPUT_TOKENS_ATTRIBUTE, input),
        (OUTPUT_TOKENS_ATTRIBUTE, output),
    ] {
        record.attributes.push(KeyValue {
            key: key.to_owned(),
            value: Some(AnyValue {
                value: Some(any_value::Value::IntValue(count)),
            }),
            ..Default::default()
        });
    }
    record
}

/// The running service accepts a gzip-compressed export on its cost report port, charges it,
/// and counts it in its metrics, including the tokens of an allowed request reported without a
/// cost (which is not charged) but not those of a request no server check allowed; when charging
/// fails, the receiver answers `UNAVAILABLE`, which the OpenTelemetry Collector retries.
#[tokio::test(flavor = "multi_thread")]
async fn the_receiver_accepts_gzip_and_asks_for_a_retry_when_charging_fails() {
    let database = Database::migrated().await;
    database
        .execute(&format!(
            "{}{}{}",
            allowed(1, HOUR, Some("alice"), "{}"),
            allowed(3, HOUR, Some("alice"), "{}"),
            gateway_decision(4, HOUR, Some("alice"), true)
        ))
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
        with_tokens(record(Some(&id(1)), Some("0.025")), 11, 7),
        record(None, Some("0.5")),
        record(Some(&id(2)), None),
        // Allowed, but without a price: its tokens count, nothing is charged.
        with_tokens(record(Some(&id(3)), None), 9, 4),
        // Never allowed by a server check: its tokens do not count.
        with_tokens(record(Some(&id(4)), None), 1_000, 1_000),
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
        "companion_cost_report_records_total{outcome=\"without_cost\"} 3",
        "companion_charged_requests_total{user=\"alice\",team=\"blue\",organization=\"acme\",model=\"model-a\"} 1",
        "companion_tokens_total{user=\"alice\",team=\"blue\",organization=\"acme\",model=\"model-a\",kind=\"input\"} 20",
        "companion_tokens_total{user=\"alice\",team=\"blue\",organization=\"acme\",model=\"model-a\",kind=\"output\"} 11",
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
        zone: Zone::utc(),
        prices: Arc::new(companion::prices::Prices::none()),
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
        .execute(&allowed(1, HOUR, Some("alice"), "{}"))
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
    // Wait until the charge is waiting on the lock, so the export is truly in progress. The
    // charge is the only statement here that can wait on a lock. Its text is not matched:
    // Postgres shows only the first kilobyte of a statement, and the charge's is longer.
    let waiting = poll_until(Duration::from_secs(10), Duration::from_millis(50), || {
        let pool = database.pool.clone();
        async move {
            let client = pool.get().await.ok()?;
            let row = client
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE wait_event_type = 'Lock' AND state = 'active'
                       AND datname = current_database()",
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

/// A budget removed while a batch is being charged does not fail the batch: the charge waits for
/// the removal in progress, skips the removed budget, and charges the others. Without the wait,
/// the charge would read the budget, the removal would commit, and the charge's usage row would
/// then break its reference to the budget and roll back every charge of the batch.
#[tokio::test(flavor = "multi_thread")]
async fn a_budget_removed_during_a_charge_is_skipped_without_failing_the_batch() {
    let database = Database::migrated().await;
    let utc = Zone::utc();
    database
        .execute(&format!(
            "INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos) VALUES
                 ('user', 'alice', 'hour', 1000000000),
                 ('team', 'blue', 'hour', 1000000000);
             {}",
            allowed(1, HOUR + 10, Some("alice"), "{1,2}"),
        ))
        .await;
    // An admin's removal of budget 1, in progress: it holds the budget's row.
    let mut remover = database.pool.get().await.expect("connection");
    let removal = remover.transaction().await.expect("transaction");
    removal
        .execute("SELECT id FROM budgets WHERE id = 1 FOR UPDATE", &[])
        .await
        .expect("locked");
    removal
        .execute("DELETE FROM budgets WHERE id = 1", &[])
        .await
        .expect("removed");

    let pool = database.pool.clone();
    let charging = tokio::spawn(async move {
        charge(&pool, &[report(1, 700)], &Zone::utc())
            .await
            .map_err(|error| error.to_string())
    });
    // The charge waits for the removal's lock.
    let waiting = poll_until(Duration::from_secs(10), Duration::from_millis(50), || {
        let pool = database.pool.clone();
        async move {
            let client = pool.get().await.ok()?;
            let row = client
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock'",
                    &[],
                )
                .await
                .ok()?;
            (row.get::<_, i64>(0) > 0).then_some(())
        }
    })
    .await;
    assert!(waiting.is_some(), "the charge waits for the removal");
    removal.commit().await.expect("the removal commits");

    let outcome = charging
        .await
        .expect("task")
        .expect("the batch is charged, not failed");
    assert_eq!(outcome.charged, 1);
    let start = Period::Hour.start(HOUR + 10, &utc).expect("start");
    assert_eq!(
        usage(&database).await,
        [(2, start, 700)],
        "only the remaining budget is charged"
    );
}

/// The price list of the KServe charging test.
const KSERVE_PRICES: &[u8] = b"[inference.model-k]\nper_request = \"0.0001\"\n\
    [tokens.custom.model-x]\ninput = \"1\"\noutput = \"2\"\n";

/// Records a gateway allow of request `index` by alice for `model` with the policy `action`, and,
/// if `server` is set, a server allow that read budget 1 under [`KSERVE_PRICES`].
fn kserve_checks(index: u32, model: &str, action: &str, server: bool) -> String {
    let mut sql = format!(
        "INSERT INTO audit_log (recorded_at, request_id, point, user_id, team_id, org_id, model,
                                action, allowed, status, reason)
         VALUES (to_timestamp({HOUR}), '{}', 'gateway', 'alice', 'blue', 'acme', '{model}',
                 '{action}', true, 200, 'test');",
        id(index),
    );
    if server {
        sql.push_str(&format!(
            "INSERT INTO audit_log (recorded_at, request_id, point, server_label, team_id, model,
                                    action, allowed, status, reason, budget_ids, price_version)
             VALUES (to_timestamp({HOUR}), '{}', 'server', 'k-primary', 'blue', '{model}',
                     '{action}', true, 200, 'test', '{{1}}', '{}');",
            id(index),
            price_list::version_of(KSERVE_PRICES),
        ));
    }
    sql
}

/// KServe inference calls are reported without a cost. A call a model server answered with a 2xx
/// status is charged its model's price per request from the price list, once however often its
/// record is delivered, to the budgets its server check read, marked as priced from the list,
/// and counted in the spending metrics. Metadata and readiness calls, failed calls, and calls no
/// server check allowed are not charged; a successful call of a model with no price per request
/// is not charged and the model is refused from then on.
#[tokio::test(flavor = "multi_thread")]
async fn kserve_inference_is_charged_its_price_per_request_once() {
    let database = Database::migrated().await;
    database
        .execute(&format!(
            "INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos)
                 VALUES ('user', 'alice', 'hour', 1000000000);
             {}{}{}{}{}",
            kserve_checks(1, "model-k", "infer", true),
            kserve_checks(2, "model-k", "list", true),
            kserve_checks(3, "model-k", "infer", true),
            kserve_checks(4, "model-x", "infer", true),
            kserve_checks(5, "model-k", "infer", false),
        ))
        .await;
    let prices =
        companion::prices::Prices::new(price_list::PriceList::parse(KSERVE_PRICES).expect("valid"));
    let receiver = Receiver {
        pool: database.pool.clone(),
        metrics: Arc::new(Metrics::default()),
        zone: Zone::utc(),
        prices: Arc::new(prices),
    };
    let infer = "/v2/models/model-k/infer";
    let records = vec![
        passthrough_record(&id(1), infer, 200),
        passthrough_record(&id(1), infer, 200),
        passthrough_record(&id(2), "/v2/models/model-k", 200),
        passthrough_record(&id(3), infer, 503),
        passthrough_record(&id(4), "/v2/models/model-x/infer", 200),
        passthrough_record(&id(5), infer, 200),
    ];
    for delivery in 0..2 {
        receiver
            .export(tonic::Request::new(export(records.clone())))
            .await
            .unwrap_or_else(|status| panic!("delivery {delivery} refused: {status}"));
    }

    let client = database.pool.get().await.expect("connection");
    let charges: Vec<(String, i64, String)> = client
        .query(
            "SELECT request_id, cost_nanos, price_source FROM charges ORDER BY request_id",
            &[],
        )
        .await
        .expect("charges")
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    assert_eq!(charges, [(id(1), 100_000, "price_list".to_owned())]);
    assert_eq!(usage(&database).await, [(1, HOUR, 100_000)]);
    let unpriced: Vec<(String, String)> = client
        .query("SELECT model, price_kind FROM unpriced_models", &[])
        .await
        .expect("unpriced")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(unpriced, [("model-x".to_owned(), "per_request".to_owned())]);
    // model-x is refused for inference, which needs a price per request, and not for the token
    // APIs, whose price it was not found to lack.
    // The list alone would also refuse inference. Check that the receiver applied the report.
    assert_eq!(
        receiver
            .prices
            .refusal("model-x", PriceKind::PerRequest)
            .expect("refused")
            .reason,
        "a successful inference call showed the model has no price per request"
    );
    assert!(
        receiver
            .prices
            .refusal("model-x", PriceKind::Tokens)
            .is_none()
    );
    assert!(
        receiver
            .prices
            .refusal("model-k", PriceKind::PerRequest)
            .is_none()
    );

    let metrics = receiver.metrics.encode().expect("metrics");
    for line in [
        // The first delivery charged request 1 once, the rest of both deliveries are duplicates.
        "companion_cost_report_records_total{outcome=\"charged\"} 1",
        "companion_cost_report_records_total{outcome=\"duplicate\"} 3",
        "companion_cost_report_records_total{outcome=\"unmatched\"} 2",
        "companion_spend_dollars_total{user=\"alice\",team=\"blue\",organization=\"acme\",model=\"model-k\"} 0.0001",
        "companion_charged_requests_total{user=\"alice\",team=\"blue\",organization=\"acme\",model=\"model-k\"} 1",
    ] {
        assert!(metrics.contains(line), "{line} missing from\n{metrics}");
    }
}

fn from_provider(mut report: LogRecord, provider: &str) -> LogRecord {
    report.attributes.push(KeyValue {
        key: "gen_ai.provider.name".into(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(provider.into())),
        }),
        ..Default::default()
    });
    report
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_audio_reports_use_completion_rates_and_match_the_provider() {
    let database = Database::migrated().await;
    let client = database.pool.get().await.expect("connection");
    for (index, action, rate) in [
        (1, "speech", 1_i64),
        (2, "transcribe", 1),
        (3, "chat", 0),
        (4, "transcribe", 1),
        (5, "transcribe", 1),
        (6, "transcribe", 1),
        (7, "transcribe", 1),
    ] {
        client.execute("INSERT INTO audit_log
            (recorded_at, request_id, point, server_label, user_id, model, action, allowed, status, reason, input_characters, audio_rate_nanos)
            VALUES (now(), $1, 'gateway', NULL, 'alice', 'voice', $2, true, 200, 'test', CASE WHEN $2 = 'speech' THEN 10000001 END, NULL),
                   (now(), $1, 'server', 'primary', 'alice', 'voice', $2, true, 200, 'test', NULL, NULLIF($3::bigint,0))",
            &[&id(index), &action, &rate]).await.expect("record approvals");
    }
    drop(client);
    let receiver = Receiver {
        pool: database.pool.clone(),
        metrics: Arc::new(Metrics::default()),
        zone: Zone::utc(),
        prices: Arc::new(companion::prices::Prices::new(
            price_list::PriceList::parse(
                br#"
[speech.voice]
per_character = "0.001"
[tokens.custom.voice]
input = "0"
output = "0"
per_audio_minute = "0.006"
[tokens.openai.voice]
input = "0"
output = "0"
per_audio_minute = "100"
"#,
            )
            .expect("prices"),
        )),
    };
    receiver
        .export(tonic::Request::new(export(vec![
            record(Some(&id(1)), Some("0")),
            record(Some(&id(2)), Some("0.01")),
        ])))
        .await
        .expect("ignore incomplete audio reports");
    receiver
        .export(tonic::Request::new(export(vec![with_tokens(
            passthrough_record(&id(3), "/v1/audio/transcriptions", 200),
            99,
            99,
        )])))
        .await
        .expect("ignore unrelated audio tokens");
    let mut wrong_path = passthrough_record(&id(3), "/v1/audio/transcriptions", 200);
    wrong_path
        .attributes
        .extend(record(None, Some("0.1")).attributes);
    receiver
        .export(tonic::Request::new(export(vec![
            record(Some(&id(3)), Some("0.005")),
            wrong_path,
        ])))
        .await
        .expect("match the approved action before deduplication");
    let transcription = |index, seconds| {
        let mut transcription = passthrough_record(&id(index), "/v1/audio/transcriptions", 200);
        transcription
            .attributes
            .extend(record(None, Some("0")).attributes);
        transcription.attributes.push(KeyValue {
            key: "gen_ai.usage.audio_seconds".into(),
            value: Some(AnyValue {
                value: Some(any_value::Value::DoubleValue(seconds)),
            }),
            ..Default::default()
        });
        transcription
    };
    let positive = |index| {
        let mut report = passthrough_record(&id(index), "/v1/audio/transcriptions", 200);
        report
            .attributes
            .extend(record(None, Some("0.123")).attributes);
        report
    };
    receiver
        .export(tonic::Request::new(export(vec![with_tokens(
            transcription(5, 12.5),
            7,
            11,
        )])))
        .await
        .expect("count tokens without guessing a price");
    for _ in 0..2 {
        receiver
            .export(tonic::Request::new(export(vec![
                record(Some(&id(1)), Some("0")),
                record(Some(&id(2)), Some("0")),
                with_tokens(record(Some(&id(2)), None), 1, 2),
                with_tokens(
                    passthrough_record(&id(2), "/v1/audio/transcriptions", 200),
                    3,
                    4,
                ),
                passthrough_record(&id(1), "/v1/audio/speech", 200),
                with_tokens(from_provider(transcription(2, 12.5), "custom"), 3, 5),
                from_provider(transcription(4, 6060.0), "openai"),
                from_provider(transcription(6, 60.0), "custom"),
                positive(6),
                positive(7),
                from_provider(transcription(7, 60.0), "custom"),
            ])))
            .await
            .expect("charge audio");
    }
    let client = database.pool.get().await.expect("connection");
    let costs: Vec<i64> = client
        .query("SELECT cost_nanos FROM charges ORDER BY request_id", &[])
        .await
        .expect("charges")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        costs,
        [
            10_000_001_000_000,
            1_250_000,
            5_000_000,
            10_100_000_000_000,
            123_000_000,
            123_000_000
        ]
    );
    let local = client
        .query(
            "SELECT price_version FROM charges WHERE price_source='price_list'",
            &[],
        )
        .await
        .expect("versions");
    assert_eq!(local.len(), 3);
    for row in local {
        assert_eq!(row.get::<_, Option<&str>>(0), receiver.prices.version());
    }
    let metrics = receiver.metrics.encode().expect("metrics");
    for value in [
        r#"model="voice",kind="input"} 10"#,
        r#"model="voice",kind="output"} 16"#,
    ] {
        assert!(metrics.contains(value), "{value} missing from {metrics}");
    }
    assert!(
        client
            .query("SELECT model FROM unpriced_models", &[])
            .await
            .expect("missing prices")
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn image_reports_match_the_action_and_do_not_poison_token_prices() {
    let database = Database::migrated().await;
    let client = database.pool.get().await.expect("connection");
    let prices = Arc::new(companion::prices::Prices::new(
        price_list::PriceList::parse(
            br#"
[tokens.custom.art]
input = "1"
output = "1"
[images.local.large]
high = "0.04"
"#,
        )
        .expect("prices"),
    ));
    for index in 1..=8 {
        client.execute("INSERT INTO audit_log
            (recorded_at, request_id, point, server_label, user_id, model, action, allowed, status, reason, image_count, image_rate_nanos,price_version,image_size,image_quality)
            VALUES (now(), $1, 'gateway', NULL, 'alice', $3, 'edit_image', true, 200, 'test', 2, $2,'gateway-version',$5,$6),
                   (now(), $1, 'server', 'primary', 'alice', $3, 'edit_image', true, 200, 'test', NULL, NULL,CASE WHEN $2::bigint IS NULL AND $5::text IS NULL THEN $4 ELSE 'server-version' END,NULL,NULL)",
            &[&id(index), &(index<=2 || index==6).then_some(100_i64),&if index==7 {"local"} else {"art"}, &prices.version(), &(index==7).then_some("large"), &(index==7).then_some("high")]).await.expect("allow");
    }
    drop(client);
    let receiver = Receiver {
        pool: database.pool.clone(),
        metrics: Arc::new(Metrics::default()),
        zone: Zone::utc(),
        prices,
    };
    let edit = |index, cost| {
        let mut result = passthrough_record(&id(index), "/v1/images/edits", 200);
        result.attributes.extend(record(None, cost).attributes);
        result
    };
    for _ in 0..2 {
        receiver
            .export(tonic::Request::new(export(vec![
                passthrough_record(&id(1), "/v1/images/generations", 200),
                passthrough_record(&id(1), "/v1/images/edits", 500),
                edit(2, None),
                with_tokens(edit(2, Some("0.002")), 1, 2),
                edit(3, None),
                from_provider(with_tokens(edit(3, None), 1, 2), "custom"),
                edit(7, None),
                with_tokens(edit(4, Some("invalid")), 1, 2),
                edit(5, Some("0.003")),
                edit(6, None),
            ])))
            .await
            .expect("export");
    }
    let client = database.pool.get().await.expect("connection");
    let rows = client
        .query(
            "SELECT request_id,cost_nanos,price_source,price_version FROM charges ORDER BY request_id",
            &[],
        )
        .await
        .expect("charges");
    let costs: Vec<(String, i64, String)> = rows
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    assert_eq!(
        costs,
        [
            (id(2), 2_000_000, "cost_report".into()),
            (id(5), 3_000_000, "cost_report".into()),
            (id(6), 200, "price_list".into()),
            (id(7), 80_000_000, "price_list".into())
        ]
    );
    assert_eq!(rows[0].get::<_, String>(3), "server-version");
    assert_eq!(rows[2].get::<_, String>(3), "gateway-version");
    assert_eq!(rows[3].get::<_, Option<&str>>(3), receiver.prices.version());
    assert!(receiver.prices.refusal("art", PriceKind::Images).is_none());
    receiver
        .export(tonic::Request::new(export(vec![from_provider(
            with_tokens(edit(8, None), 1, 2),
            "openai",
        )])))
        .await
        .expect("wrong provider");
    let rows = client
        .query(
            "SELECT price_kind,model,request_id FROM unpriced_models",
            &[],
        )
        .await
        .expect("missing prices");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, String>(0), "images");
    assert_eq!(rows[0].get::<_, String>(1), "art");
    assert_eq!(rows[0].get::<_, String>(2), id(8));
    assert!(
        receiver
            .prices
            .refusal("art", companion::prices::PriceKind::Tokens)
            .is_none()
    );
    assert!(
        receiver
            .prices
            .refusal("art", companion::prices::PriceKind::Images)
            .is_some()
    );
}
