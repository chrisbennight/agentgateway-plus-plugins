//! Charging usage reports against Postgres, and the usage report receiver over gRPC.

use std::sync::Arc;
use std::time::Duration;

use behaviour_tests::gateway::http_client;
use behaviour_tests::wait::poll_until;
use companion::charging::{
    AUDIO_SECONDS_ATTRIBUTE, CACHE_READ_ATTRIBUTE, CACHE_WRITE_ATTRIBUTE, INPUT_AUDIO_ATTRIBUTE,
    INPUT_IMAGE_ATTRIBUTE, INPUT_TOKENS_ATTRIBUTE, OUTPUT_AUDIO_ATTRIBUTE, OUTPUT_TOKENS_ATTRIBUTE,
    REASONING_ATTRIBUTE, RESPONSE_MODEL_ATTRIBUTE, Receiver, SERVICE_TIER_ATTRIBUTE,
    STATUS_ATTRIBUTE, passthrough_record, record,
};
use companion::ledger::{Owners, Report, Usage, budgets_for, charge};
use companion::metrics::Metrics;
use companion::period::{Period, Zone};
use companion::prices::PriceCatalog;
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_client::LogsServiceClient;
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_server::LogsService;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use serde_json::json;
use tonic::codec::CompressionEncoding;

use crate::support::{Database, config};

/// The top of an hour, in seconds since the epoch: 2026-12-07T22:00:00Z.
pub(crate) const HOUR: i64 = 1_796_680_800;

pub(crate) fn id(index: u32) -> String {
    format!("{index:032x}")
}

/// A report of request `index` with `tokens` input tokens, which cost one nano-dollar each at
/// the price [`per_token`] saves.
fn report(index: u32, tokens: i64) -> Report {
    Report {
        request_id: id(index),
        usage: Usage {
            input_tokens: Some(tokens),
            status: Some(200),
            ..Usage::default()
        },
    }
}

/// Prices `model-a` through the server label `a-primary` at one nano-dollar per input token,
/// from a day before [`HOUR`].
async fn per_token(database: &Database) {
    database
        .price(
            "model-a",
            "a-primary",
            HOUR - 86_400,
            &[("input_text", json!({}), "0.001")],
        )
        .await;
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
    per_token(&database).await;
    let prices = PriceCatalog::default();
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
    let outcome = charge(&database.pool, &prices, &batch, &utc)
        .await
        .expect("charges");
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

    let again = charge(&database.pool, &prices, &batch, &utc)
        .await
        .expect("charges");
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
    let old = charge(&database.pool, &prices, &[report(9, 9)], &utc)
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
    charge(&database.pool, &prices, &[report(6, 1_000)], &utc)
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
                charge(&pool, &PriceCatalog::default(), &reports, &Zone::utc())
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
    per_token(&database).await;
    charge(
        &database.pool,
        &PriceCatalog::default(),
        &[report(1, 5)],
        &india,
    )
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
    per_token(&database).await;
    let prices = PriceCatalog::default();
    let blue = Owners {
        user: None,
        team: Some("blue".to_owned()),
        org: None,
    };
    // Before the change: 400 in the UTC day.
    charge(&database.pool, &prices, &[report(1, 400)], &utc)
        .await
        .expect("charges");
    // After the change: 1,200 more, above the limit, in India's day.
    charge(&database.pool, &prices, &[report(2, 1_200)], &india)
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

/// The running service accepts a gzip-compressed export on its usage report port, charges it at
/// its own prices, and counts it in its metrics, but not the tokens of a request no server check
/// allowed; when charging fails, the receiver answers `UNAVAILABLE`, which the OpenTelemetry
/// Collector retries.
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
    // $0.025 for 11 input and 7 output tokens.
    database
        .price(
            "model-a",
            "a-primary",
            HOUR - 86_400,
            &[
                ("input_text", json!({}), "1000"),
                ("output", json!({}), "2000"),
            ],
        )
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
        with_tokens(record(Some(&id(1))), 11, 7),
        with_tokens(record(None), 5, 5),
        // No check recorded this request, and it used nothing: nothing to charge.
        record(Some(&id(2))),
        with_tokens(record(Some(&id(3))), 9, 4),
        // Never allowed by a server check: its tokens do not count.
        with_tokens(record(Some(&id(4))), 1_000, 1_000),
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
        "companion_cost_report_records_total{outcome=\"charged\"} 2",
        "companion_cost_report_records_total{outcome=\"without_id\"} 1",
        "companion_cost_report_records_total{outcome=\"unmatched\"} 1",
        "companion_cost_report_records_total{outcome=\"without_usage\"} 1",
        "companion_charged_requests_total{user=\"alice\",team=\"blue\",organization=\"acme\",model=\"model-a\"} 2",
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
        prices: Arc::new(PriceCatalog::default()),
        health: None,
    };
    let status = receiver
        .export(tonic::Request::new(export(vec![record(Some(&id(1)))])))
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
    per_token(&database).await;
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

    database.wait_until_indexes_are_built().await;
    // Hold a lock that the charge must wait for.
    let mut blocker = database.pool.get().await.expect("connection");
    let lock = blocker.transaction().await.expect("transaction");
    lock.batch_execute("LOCK TABLE charges IN EXCLUSIVE MODE")
        .await
        .expect("lock");

    let address = format!("http://127.0.0.1:{}", started.cost_reports.port());
    let export_task = tokio::spawn(async move {
        let mut logs = LogsServiceClient::connect(address).await.expect("connect");
        logs.export(export(vec![with_tokens(record(Some(&id(1))), 500, 0)]))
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
    per_token(&database).await;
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
        charge(
            &pool,
            &PriceCatalog::default(),
            &[report(1, 700)],
            &Zone::utc(),
        )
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

/// Records a gateway allow of request `index` by alice for `model` with the policy `action` and
/// the gateway check's values `gateway` (such as `image_count = 2`, comma separated), and, if
/// `server` is set, a server allow through `primary` that read budget 1.
fn checks_with(index: u32, model: &str, action: &str, server: bool, gateway: &str) -> String {
    let (columns, values): (Vec<&str>, Vec<&str>) = gateway
        .split(',')
        .filter(|pair| !pair.trim().is_empty())
        .map(|pair| pair.split_once('=').expect("column = value"))
        .map(|(column, value)| (column.trim(), value.trim()))
        .unzip();
    let extra = |items: &[&str]| {
        items
            .iter()
            .map(|item| format!(", {item}"))
            .collect::<String>()
    };
    let mut sql = format!(
        "INSERT INTO audit_log (recorded_at, request_id, point, user_id, team_id, org_id, model,
                                action, allowed, status, reason{})
         VALUES (to_timestamp({HOUR}), '{}', 'gateway', 'alice', 'blue', 'acme', '{model}',
                 '{action}', true, 200, 'test'{});",
        extra(&columns),
        id(index),
        extra(&values),
    );
    if server {
        sql.push_str(&format!(
            "INSERT INTO audit_log (recorded_at, request_id, point, server_label, team_id, model,
                                    action, allowed, status, reason, budget_ids)
             VALUES (to_timestamp({HOUR}), '{}', 'server', 'primary', 'blue', '{model}',
                     '{action}', true, 200, 'test', '{{1}}');",
            id(index),
        ));
    }
    sql
}

/// `record` with an attribute `key` holding `value`.
pub(crate) fn with(mut record: LogRecord, key: &str, value: any_value::Value) -> LogRecord {
    record.attributes.push(KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue { value: Some(value) }),
        ..Default::default()
    });
    record
}

/// A record of request `index` that answered with `status` and reports `counts`, each a usage
/// attribute and a whole number.
pub(crate) fn reported(index: u32, status: i64, counts: &[(&str, i64)]) -> LogRecord {
    let mut record = with(
        record(Some(&id(index))),
        STATUS_ATTRIBUTE,
        any_value::Value::IntValue(status),
    );
    for (key, count) in counts {
        record = with(record, key, any_value::Value::IntValue(*count));
    }
    record
}

/// Every rate kind the gateway or its checks can count is charged from the counts, at the rate
/// of the route's price in effect when the request was allowed, with conditions on the service
/// tier (the reported one, else the one requested) and the input tokens; each charge records its
/// route, price version, served model and split counts, and each priced part its quantity, rate
/// and amount. Usage without a route, price or rate, and counts that contradict each other, are
/// recorded as unpriced and counted, never refuse, and are not charged later when a price is
/// added. A report delivered again charges nothing.
#[tokio::test(flavor = "multi_thread")]
async fn every_rate_kind_and_tier_is_charged_from_the_counts_and_the_rest_is_unpriced() {
    let models = [
        "chat",
        "voice",
        "painter",
        "whisper",
        "model-k",
        "model-k2",
        "unpriced-chat",
    ];
    let database = Database::migrated_with_models(&models.map(|model| ("group-a", model))).await;
    let since = HOUR - 86_400;
    let tokens = |kind: &'static str, rate: &'static str| (kind, json!({}), rate);
    let chat_version = database
        .price(
            "chat",
            "primary",
            since,
            &[
                tokens("input_text", "1"),
                ("input_text", json!({"service_tier": "priority"}), "2"),
                tokens("cache_read", "0.1"),
                tokens("cache_write", "1.25"),
                tokens("input_audio", "40"),
                tokens("input_image", "10"),
                tokens("output", "4"),
                ("output", json!({"min_input_tokens": 1000}), "6"),
                tokens("reasoning", "8"),
                tokens("output_audio", "80"),
            ],
        )
        .await;
    database
        .price(
            "voice",
            "primary",
            since,
            &[("characters", json!({}), "0.000015")],
        )
        .await;
    database
        .price(
            "painter",
            "primary",
            since,
            &[
                ("images", json!({}), "0.04"),
                tokens("input_text", "5"),
                tokens("input_image", "10"),
                tokens("output", "40"),
            ],
        )
        .await;
    database
        .price(
            "whisper",
            "primary",
            since,
            &[("audio_seconds", json!({}), "0.0001")],
        )
        .await;
    database
        .price(
            "model-k",
            "primary",
            since,
            &[("requests", json!({}), "0.002")],
        )
        .await;
    database
        .price("model-k2", "primary", since, &[tokens("input_text", "1")])
        .await;
    let mut setup = String::from(
        "INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos)
             VALUES ('user', 'alice', 'hour', 1000000000);
         INSERT INTO provider_routes (model, server_label, upstream_provider, upstream_model)
             VALUES ('unpriced-chat', 'primary', 'custom', 'unpriced-chat');",
    );
    for (index, model, action, gateway) in [
        (1, "chat", "chat", ""),
        (2, "chat", "chat", "service_tier = 'priority'"),
        (3, "voice", "speech", "input_characters = 1000"),
        (
            4,
            "painter",
            "generate_image",
            "image_count = 2, image_size = '1024x1024'",
        ),
        (5, "whisper", "transcribe", ""),
        (6, "model-k", "infer", ""),
        (7, "missing-chat", "chat", ""),
        (8, "unpriced-chat", "chat", ""),
        (9, "model-k2", "infer", ""),
        (10, "chat", "chat", ""),
        (11, "painter", "generate_image", "image_count = 2"),
    ] {
        setup.push_str(&checks_with(index, model, action, true, gateway));
    }
    database.execute(&setup).await;
    let receiver = Receiver {
        pool: database.pool.clone(),
        metrics: Arc::new(Metrics::default()),
        zone: Zone::utc(),
        prices: Arc::new(PriceCatalog::default()),
        health: None,
    };
    let text = |value: &str| any_value::Value::StringValue(value.to_owned());
    let records = vec![
        with(
            with(
                reported(
                    1,
                    200,
                    &[
                        (INPUT_TOKENS_ATTRIBUTE, 1_043),
                        (CACHE_READ_ATTRIBUTE, 300),
                        (CACHE_WRITE_ATTRIBUTE, 40),
                        (INPUT_AUDIO_ATTRIBUTE, 7),
                        (INPUT_IMAGE_ATTRIBUTE, 3),
                        (OUTPUT_TOKENS_ATTRIBUTE, 200),
                        (REASONING_ATTRIBUTE, 50),
                        (OUTPUT_AUDIO_ATTRIBUTE, 9),
                    ],
                ),
                SERVICE_TIER_ATTRIBUTE,
                text("priority"),
            ),
            RESPONSE_MODEL_ATTRIBUTE,
            text("chat-2026-12-01"),
        ),
        reported(
            2,
            200,
            &[(INPUT_TOKENS_ATTRIBUTE, 100), (OUTPUT_TOKENS_ATTRIBUTE, 10)],
        ),
        reported(3, 200, &[]),
        reported(
            4,
            200,
            &[
                (INPUT_TOKENS_ATTRIBUTE, 50),
                (INPUT_IMAGE_ATTRIBUTE, 10),
                (OUTPUT_TOKENS_ATTRIBUTE, 4_160),
            ],
        ),
        with(
            reported(5, 200, &[]),
            AUDIO_SECONDS_ATTRIBUTE,
            any_value::Value::DoubleValue(60.5),
        ),
        passthrough_record(&id(6), "/v2/models/model-k/infer", 200),
        reported(
            7,
            200,
            &[(INPUT_TOKENS_ATTRIBUTE, 10), (OUTPUT_TOKENS_ATTRIBUTE, 20)],
        ),
        reported(
            8,
            200,
            &[(INPUT_TOKENS_ATTRIBUTE, 10), (OUTPUT_TOKENS_ATTRIBUTE, 20)],
        ),
        passthrough_record(&id(9), "/v2/models/model-k2/infer", 200),
        reported(
            10,
            200,
            &[(INPUT_TOKENS_ATTRIBUTE, 100), (CACHE_READ_ATTRIBUTE, 150)],
        ),
        // A failed request: what its gateway check counted is not charged, and with no usage
        // either, no charge is recorded.
        reported(11, 500, &[]),
    ];
    for delivery in 0..2 {
        receiver
            .export(tonic::Request::new(export(records.clone())))
            .await
            .unwrap_or_else(|status| panic!("delivery {delivery} refused: {status}"));
    }

    let client = database.pool.get().await.expect("connection");
    let charges: Vec<(String, i64)> = client
        .query(
            "SELECT request_id, cost_nanos FROM charges ORDER BY request_id",
            &[],
        )
        .await
        .expect("charges")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let expected = [
        // $1 and $2 per million input text tokens, at the priority tier; output at $6 from 1,000
        // input tokens; every other part at its own rate.
        (1, 3_742_000),
        // The tier the request asked for, as the report gives none.
        (2, 240_000),
        (3, 15_000_000),
        (4, 246_700_000),
        (5, 6_050_000),
        (6, 2_000_000),
        (7, 0),
        (8, 0),
        (9, 0),
        (10, 15_000),
    ]
    .map(|(index, nanos)| (id(index), nanos));
    assert_eq!(charges, expected);
    assert_eq!(usage(&database).await, [(1, HOUR, 273_747_000)]);

    let route: i64 = client
        .query_one(
            "SELECT id FROM provider_routes WHERE model = 'chat' AND server_label = 'primary'",
            &[],
        )
        .await
        .expect("route")
        .get(0);
    let explained = client
        .query_one(
            "SELECT route_id, price_version_id, served_model, counts::text, price_source
             FROM charges WHERE request_id = $1",
            &[&id(1)],
        )
        .await
        .expect("charge");
    assert_eq!(explained.get::<_, Option<i64>>(0), Some(route));
    assert_eq!(explained.get::<_, Option<i64>>(1), Some(chat_version));
    assert_eq!(explained.get::<_, Option<&str>>(2), Some("chat-2026-12-01"));
    let counts: serde_json::Value =
        serde_json::from_str(explained.get::<_, &str>(3)).expect("counts");
    assert_eq!(
        counts,
        json!({
            "parts": {
                "input_text": "693", "cache_read": "300", "cache_write": "40",
                "input_audio": "7", "input_image": "3", "output": "141", "reasoning": "50",
                "output_audio": "9", "requests": "1",
            },
            "input_tokens": 1_043,
            "service_tier": "priority",
        })
    );
    assert_eq!(explained.get::<_, &str>(4), "price_list");
    let items: Vec<(String, String, String, String, String)> = client
        .query(
            "SELECT part, quantity::text, rate::text, condition::text, amount::text
             FROM charge_items WHERE request_id = $1 ORDER BY part",
            &[&id(1)],
        )
        .await
        .expect("items")
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)))
        .collect();
    let item = |part: &str, quantity: &str, rate: &str, condition: &str, amount: &str| {
        (
            part.to_owned(),
            quantity.to_owned(),
            rate.to_owned(),
            condition.to_owned(),
            amount.to_owned(),
        )
    };
    assert_eq!(
        items,
        [
            item("cache_read", "300", "0.1", "{}", "0.00003"),
            item("cache_write", "40", "1.25", "{}", "0.00005"),
            item("input_audio", "7", "40", "{}", "0.00028"),
            item("input_image", "3", "10", "{}", "0.00003"),
            item(
                "input_text",
                "693",
                "2",
                "{\"service_tier\": \"priority\"}",
                "0.001386"
            ),
            item(
                "output",
                "141",
                "6",
                "{\"min_input_tokens\": 1000}",
                "0.000846"
            ),
            item("output_audio", "9", "80", "{}", "0.00072"),
            item("reasoning", "50", "8", "{}", "0.0004"),
        ]
    );
    let unpriced_rows = async || -> Vec<(String, String, String, String)> {
        client
            .query(
                "SELECT request_id, usage_kind, quantity::text, reason FROM unpriced_usage
                 ORDER BY request_id, usage_kind",
                &[],
            )
            .await
            .expect("unpriced")
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
            .collect()
    };
    let unpriced = |index: u32, kind: &str, quantity: &str, reason: &str| {
        (
            id(index),
            kind.to_owned(),
            quantity.to_owned(),
            reason.to_owned(),
        )
    };
    let expected_unpriced = [
        unpriced(7, "input_text", "10", "no_route"),
        unpriced(7, "output", "20", "no_route"),
        unpriced(8, "input_text", "10", "no_price"),
        unpriced(8, "output", "20", "no_price"),
        unpriced(9, "requests", "1", "no_rate"),
        unpriced(10, "input_text", "50", "inconsistent_counts"),
    ];
    assert_eq!(unpriced_rows().await, expected_unpriced);
    let metrics = receiver.metrics.encode().expect("metrics");
    for line in [
        "companion_cost_report_records_total{outcome=\"charged\"} 10",
        "companion_cost_report_records_total{outcome=\"duplicate\"} 10",
        "companion_cost_report_records_total{outcome=\"without_usage\"} 2",
        "companion_unpriced_usage_total{usage_kind=\"input_text\",reason=\"no_route\"} 1",
        "companion_unpriced_usage_total{usage_kind=\"output\",reason=\"no_price\"} 1",
        "companion_unpriced_usage_total{usage_kind=\"requests\",reason=\"no_rate\"} 1",
        "companion_unpriced_usage_total{usage_kind=\"input_text\",reason=\"inconsistent_counts\"} 1",
    ] {
        assert!(metrics.contains(line), "{line} missing from\n{metrics}");
    }

    // A price added for the route afterwards, even one that would have applied, does not charge
    // the unpriced usage when its report is delivered again.
    database
        .price(
            "unpriced-chat",
            "primary",
            since,
            &[tokens("input_text", "1"), tokens("output", "1")],
        )
        .await;
    receiver
        .export(tonic::Request::new(export(records.clone())))
        .await
        .expect("delivered again");
    let charged_later: i64 = client
        .query_one(
            "SELECT cost_nanos FROM charges WHERE request_id = $1",
            &[&id(8)],
        )
        .await
        .expect("charge")
        .get(0);
    assert_eq!(charged_later, 0);
    assert_eq!(unpriced_rows().await, expected_unpriced);
    assert_eq!(usage(&database).await, [(1, HOUR, 273_747_000)]);
}
