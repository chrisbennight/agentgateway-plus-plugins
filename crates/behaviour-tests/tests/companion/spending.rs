//! Spending roll-ups, retention, spending reports with their CSV export, and the roles scoped to
//! teams or to the person, against a real Postgres:
//!
//! - the hour, day, week and month totals equal the ledger exactly, also when two instances add
//!   the same queue at once, and a usage report that arrives late counts in its request's period;
//! - reports and their CSV export hold exactly the ledger's totals;
//! - retention removes expired detail and roll-up rows and leaves every kept total unchanged;
//! - a charge shows in the spending report within 10 seconds;
//! - each scoped role reads only its scope and is refused (403) outside it.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use behaviour_tests::issuer::{ACCESS_TOKEN_TYPE, TokenIssuer};
use companion::charging::{STATUS_ATTRIBUTE, record};
use companion::ledger::{Report, Usage, charge};
use companion::period::Zone;
use companion::prices::PriceCatalog;
use companion::rollups::{RetentionSettings, apply_retention, roll_up};
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_client::LogsServiceClient;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::admin::admin_settings;
use crate::charging::{export, with_tokens};
use crate::foundations::Instance;
use crate::support::{Database, config_with};

/// Seconds since 1970 now.
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs() as i64
}

fn id(index: u32) -> String {
    format!("{index:032x}")
}

/// Records, for requests `first..first + count`, a gateway allow and a server allow through
/// `a-primary`, spread over the `span` seconds before `end`: user `u<i mod 50>` (or `users[i mod
/// len]` when given), team `t<i mod 7>`, organization `o<i mod 3>`, and model `model-a` (priced)
/// or, for every third request, `model-b` (no provider route).
async fn allow(database: &Database, first: i64, count: i64, end: i64, span: i64) {
    database
        .execute(&format!(
            "INSERT INTO audit_log (recorded_at, request_id, point, user_id, team_id, org_id,
                                    model, model_group, allowed, status, reason)
             SELECT to_timestamp({end} - (i * 7919) % {span}), lpad(to_hex(i), 32, '0'),
                    'gateway', 'u' || (i % 50), 't' || (i % 7), 'o' || (i % 3),
                    CASE WHEN i % 3 = 0 THEN 'model-b' ELSE 'model-a' END, 'group-a', true, 200,
                    'test'
             FROM generate_series({first}, {first} + {count} - 1) AS i;
             INSERT INTO audit_log (recorded_at, request_id, point, server_label, team_id,
                                    allowed, status, reason)
             SELECT to_timestamp({end} - (i * 7919) % {span}), lpad(to_hex(i), 32, '0'),
                    'server', 'a-primary', 't' || (i % 7), true, 200, 'test'
             FROM generate_series({first}, {first} + {count} - 1) AS i;"
        ))
        .await;
}

/// The report of request `index`: input tokens (priced for `model-a`) and output tokens (never
/// priced), both varying with the index.
fn report(index: u32) -> Report {
    Report {
        request_id: id(index),
        usage: Usage {
            input_tokens: Some(100 + i64::from(index % 37)),
            output_tokens: Some(1 + i64::from(index % 11)),
            status: Some(200),
            ..Usage::default()
        },
    }
}

/// Prices `model-a` through `a-primary` at 1.234567 dollars per million input tokens from long
/// ago, so costs have many digits.
async fn price(database: &Database) {
    database
        .price(
            "model-a",
            "a-primary",
            0,
            &[("input_text", json!({}), "1.234567")],
        )
        .await;
}

/// Adds every queued charge to the roll-ups, from `workers` tasks at once, as several instances
/// do.
async fn roll_up_all(database: &Database, workers: usize) {
    let tasks: Vec<_> = (0..workers)
        .map(|_| {
            let pool = database.pool.clone();
            tokio::spawn(async move {
                loop {
                    let added = roll_up(&pool, &Zone::utc()).await.expect("rolled up");
                    if added == 0 {
                        return;
                    }
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.expect("the roll-up task ends");
    }
    let client = database.pool.get().await.expect("connection");
    let queued: i64 = client
        .query_one("SELECT count(*) FROM rollup_queue", &[])
        .await
        .expect("count")
        .get(0);
    assert_eq!(queued, 0, "every charge is rolled up");
}

/// The totals of one level, by period and every key: from the roll-ups, and from the ledger
/// (charges, items and unpriced usage) in the same periods, in UTC. Quantities are exact decimal
/// text.
const ROLLUP_TOTALS: &str = "
    SELECT floor(extract(epoch FROM period_start))::bigint, coalesce(user_id, ''),
           coalesce(team_id, ''), coalesce(org_id, ''), coalesce(model, ''),
           coalesce(route_id, 0), coalesce(model_group, ''), cost_nanos, requests,
           (SELECT coalesce(string_agg(k || '=' || (v::numeric)::text, ',' ORDER BY k), '')
            FROM jsonb_each_text(priced) AS e(k, v)),
           (SELECT coalesce(string_agg(k || '=' || (v::numeric)::text, ',' ORDER BY k), '')
            FROM jsonb_each_text(unpriced) AS e(k, v))
    FROM spend_rollups WHERE level = $1 ORDER BY 1, 2, 3, 4, 5, 6, 7";

const LEDGER_TOTALS: &str = "
    WITH detail AS (
        SELECT floor(extract(epoch FROM date_trunc($1, c.started_at AT TIME ZONE 'UTC')
                                        AT TIME ZONE 'UTC'))::bigint AS period,
               coalesce(c.user_id, '') AS u, coalesce(c.team_id, '') AS t,
               coalesce(c.org_id, '') AS o, coalesce(c.model, '') AS m,
               coalesce(c.route_id, 0) AS r, coalesce(c.model_group, '') AS g, c.*
        FROM charges c
    ), items AS (
        SELECT period, u, t, o, m, r, g, i.part, sum(i.quantity) AS quantity
        FROM detail d JOIN charge_items i USING (request_id)
        GROUP BY period, u, t, o, m, r, g, i.part
    ), item_text AS (
        SELECT period, u, t, o, m, r, g,
               string_agg(part || '=' || quantity::text, ',' ORDER BY part) AS text
        FROM items GROUP BY period, u, t, o, m, r, g
    ), unpriced AS (
        SELECT period, u, t, o, m, r, g, x.usage_kind, sum(x.quantity) AS quantity
        FROM detail d JOIN unpriced_usage x USING (request_id)
        GROUP BY period, u, t, o, m, r, g, x.usage_kind
    ), unpriced_text AS (
        SELECT period, u, t, o, m, r, g,
               string_agg(usage_kind || '=' || quantity::text, ',' ORDER BY usage_kind) AS text
        FROM unpriced GROUP BY period, u, t, o, m, r, g
    ), sums AS (
        SELECT period, u, t, o, m, r, g, sum(cost_nanos)::bigint AS cost, count(*) AS requests
        FROM detail GROUP BY period, u, t, o, m, r, g
    )
    SELECT s.period, s.u, s.t, s.o, s.m, s.r, s.g, s.cost, s.requests,
           coalesce(i.text, ''), coalesce(x.text, '')
    FROM sums s
    LEFT JOIN item_text i USING (period, u, t, o, m, r, g)
    LEFT JOIN unpriced_text x USING (period, u, t, o, m, r, g)
    ORDER BY 1, 2, 3, 4, 5, 6, 7";

type Totals = Vec<(
    i64,
    String,
    String,
    String,
    String,
    i64,
    String,
    i64,
    i64,
    String,
    String,
)>;

async fn totals(database: &Database, statement: &str, level: &str) -> Totals {
    let client = database.pool.get().await.expect("connection");
    client
        .query(statement, &[&level])
        .await
        .expect("totals")
        .iter()
        .map(|row| {
            (
                row.get(0),
                row.get(1),
                row.get(2),
                row.get(3),
                row.get(4),
                row.get(5),
                row.get(6),
                row.get(7),
                row.get(8),
                // Trailing zeros of a decimal do not change its value.
                normalized(row.get(9)),
                normalized(row.get(10)),
            )
        })
        .collect()
}

/// `kind=quantity` pairs with each quantity's trailing fractional zeros removed.
fn normalized(text: String) -> String {
    text.split(',')
        .map(|pair| match pair.split_once('=') {
            Some((kind, quantity)) if quantity.contains('.') => {
                let quantity = quantity.trim_end_matches('0').trim_end_matches('.');
                format!("{kind}={quantity}")
            }
            _ => pair.to_owned(),
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// A time after every charge of a test: 2100-01-01.
const FOREVER: i64 = 4_102_444_800;

/// The sum of the ledger's charges started from `from` to before `to`, and their count.
async fn ledger_sum(database: &Database, from: i64, to: i64) -> (i64, i64) {
    let client = database.pool.get().await.expect("connection");
    let row = client
        .query_one(
            "SELECT coalesce(sum(cost_nanos), 0)::bigint, count(*) FROM charges
             WHERE started_at >= to_timestamp($1::bigint) AND started_at < to_timestamp($2::bigint)",
            &[&from, &to],
        )
        .await
        .expect("sum");
    (row.get(0), row.get(1))
}

/// Twenty-five thousand requests over a hundred days, charged and then added to the roll-ups by
/// three workers at once (each batch holds at most ten thousand, so they share the queue); one
/// request whose usage report arrives after the others were rolled up. Every level's totals,
/// with their quantities by usage kind, equal the ledger's in every period and for every
/// combination of keys; the late request counts in the hour, day, week and month in which it
/// started. The admin API's reports, every page of them, and their CSV export hold exactly the
/// ledger's totals.
#[tokio::test(flavor = "multi_thread")]
async fn rollups_and_reports_match_the_ledger_exactly_and_late_reports_land_in_their_period() {
    let database = Database::migrated().await;
    price(&database).await;
    let end = now() - 3_600;
    let span = 100 * 86_400;
    allow(&database, 1, 25_000, end, span).await;
    // The late request started 60 days ago, and is charged and rolled up last.
    let late_start = end - 60 * 86_400 + 17;
    database
        .execute(&format!(
            "INSERT INTO audit_log (recorded_at, request_id, point, user_id, team_id, org_id,
                                    model, model_group, allowed, status, reason)
             VALUES (to_timestamp({late_start}), '{late}', 'gateway', 'late-user', 't1', 'o1',
                     'model-a', 'group-a', true, 200, 'test');
             INSERT INTO audit_log (recorded_at, request_id, point, server_label, allowed,
                                    status, reason)
             VALUES (to_timestamp({late_start}), '{late}', 'server', 'a-primary', true, 200,
                     'test');",
            late = id(30_000),
        ))
        .await;
    let prices = PriceCatalog::default();
    let reports: Vec<Report> = (1..=25_000).map(report).collect();
    for batch in reports.chunks(5_000) {
        let outcome = charge(&database.pool, &prices, batch, &Zone::utc())
            .await
            .expect("charged");
        assert_eq!(outcome.charged, batch.len() as u64);
    }
    roll_up_all(&database, 3).await;
    let before_late = totals(&database, ROLLUP_TOTALS, "day").await;
    charge(&database.pool, &prices, &[report(30_000)], &Zone::utc())
        .await
        .expect("the late report is charged");
    roll_up_all(&database, 2).await;

    for level in ["hour", "day", "week", "month"] {
        let rolled = totals(&database, ROLLUP_TOTALS, level).await;
        let ledger = totals(&database, LEDGER_TOTALS, level).await;
        assert!(!rolled.is_empty());
        assert_eq!(rolled.len(), ledger.len(), "{level}");
        for (rolled, ledger) in rolled.iter().zip(&ledger) {
            assert_eq!(rolled, ledger, "{level}");
        }
        // Unpriced output tokens and the unrouted model are there, not only priced input.
        assert!(rolled.iter().any(|row| row.10.contains("output=")));
        assert!(rolled.iter().any(|row| row.4 == "model-b" && row.7 == 0));
    }
    // The late request is in the day it started, not in the day it was charged.
    let late_day = late_start - late_start.rem_euclid(86_400);
    let after_late = totals(&database, ROLLUP_TOTALS, "day").await;
    let late_rows: Vec<_> = after_late
        .iter()
        .filter(|row| row.1 == "late-user")
        .collect();
    assert_eq!(late_rows.len(), 1, "{late_rows:?}");
    assert_eq!(late_rows[0].0, late_day);
    assert_eq!(late_rows[0].8, 1);
    assert_eq!(after_late.len(), before_late.len() + 1);

    // The admin API, at an instance that reads these roll-ups.
    let issuer = TokenIssuer::start().await.expect("issuer");
    // Keep the full hundred-day ledger while paging through reports and checking drill-down.
    let mut config = config_with(&database.url, &admin_settings(&issuer));
    config.retention.detail_days = 110;
    let instance = Instance::start(config, &[]).await;
    let token = viewer(&issuer);
    let from = end - end.rem_euclid(86_400) - span - 40 * 86_400;
    let to = end + 86_400;
    let (all_cost, all_requests) = ledger_sum(&database, 0, FOREVER).await;
    for (period, by) in [
        ("month", "team,organization"),
        ("week", "model,route"),
        ("day", "user"),
        ("day", ""),
    ] {
        let mut seen_cost = 0;
        let mut seen_requests = 0;
        let mut after: Option<String> = None;
        let mut pages = 0;
        loop {
            let mut path = format!(
                "/spending?period={period}&by={by}&from={}&to={}&limit=200&usage=true",
                rfc3339(from),
                rfc3339(to)
            );
            if let Some(after) = &after {
                path.push_str(&format!("&after={after}"));
            }
            let (status, page) = get(&instance, &token, &path).await;
            assert_eq!(status, StatusCode::OK, "{page}");
            assert_eq!(
                page["totals"]["cost_nanos"],
                json!(all_cost),
                "{period} {by}"
            );
            assert_eq!(
                page["totals"]["requests"],
                json!(all_requests),
                "{period} {by}"
            );
            for item in page["items"].as_array().expect("items") {
                seen_cost += item["cost_nanos"].as_i64().expect("cost");
                seen_requests += item["requests"].as_i64().expect("requests");
            }
            pages += 1;
            match page["next_after"].as_str() {
                Some(next) => after = Some(next.to_owned()),
                None => break,
            }
        }
        assert_eq!(
            (seen_cost, seen_requests),
            (all_cost, all_requests),
            "{period} {by}"
        );
        if by == "user" {
            assert!(pages > 1, "paged");
        }
        // The CSV export of the same report holds the same rows and totals.
        let (status, csv) = get_text(
            &instance,
            &token,
            &format!(
                "/spending/export?period={period}&by={by}&from={}&to={}&usage=true",
                rfc3339(from),
                rfc3339(to)
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{csv}");
        let mut lines = csv.lines();
        let header: Vec<&str> = lines.next().expect("a header").split(',').collect();
        let cost_column = header
            .iter()
            .position(|name| *name == "cost_nanos")
            .expect("cost");
        let requests_column = header
            .iter()
            .position(|name| *name == "requests")
            .expect("requests");
        assert!(header.contains(&"unpriced_output"), "{header:?}");
        let (mut csv_cost, mut csv_requests) = (0_i64, 0_i64);
        for line in lines {
            let fields: Vec<&str> = line.split(',').collect();
            csv_cost += fields[cost_column].parse::<i64>().expect("a cost");
            csv_requests += fields[requests_column].parse::<i64>().expect("a count");
        }
        assert_eq!(
            (csv_cost, csv_requests),
            (all_cost, all_requests),
            "{period} {by}"
        );
    }
    // Older months can only be reported whole once daily totals have expired.
    let old = companion::period::Period::Month
        .start(end - 600 * 86_400, &Zone::utc())
        .expect("a month");
    for endpoint in ["/spending", "/spending/export"] {
        let path = format!(
            "{endpoint}?period=month&from={}&to={}",
            rfc3339(old),
            rfc3339(old + 12 * 86_400)
        );
        let (status, message) = get_text(&instance, &token, &path).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
        assert!(message.contains("Align to"), "{message}");
        let path = format!("{endpoint}?period=month&from={}", rfc3339(old));
        assert_eq!(get_text(&instance, &token, &path).await.0, StatusCode::OK);
    }
    // A partial hour must exclude later requests in the same hour.
    let hour = end - end.rem_euclid(3600) - 3600;
    let (cost, count) = ledger_sum(&database, hour, hour + 1800).await;
    let path = format!(
        "/spending?period=hour&from={}&to={}&usage=true",
        rfc3339(hour),
        rfc3339(hour + 1800)
    );
    let (status, partial) = get(&instance, &token, &path).await;
    assert_eq!(status, StatusCode::OK, "{partial}");
    assert_eq!(partial["totals"]["cost_nanos"], json!(cost));
    assert_eq!(partial["totals"]["requests"], json!(count));

    // One month's figure, opened to the requests behind it, in the detail window.
    let month_start = companion::period::Period::Month
        .start(end, &Zone::utc())
        .expect("a month");
    let (month_cost, month_requests) = ledger_sum(&database, month_start, to).await;
    let (status, page) = get(
        &instance,
        &token,
        &format!(
            "/spending?period=month&from={}&to={}",
            rfc3339(month_start),
            rfc3339(to)
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["totals"]["cost_nanos"], json!(month_cost));
    let mut listed = 0;
    let mut listed_cost = 0;
    let mut before: Option<String> = None;
    loop {
        let mut path = format!(
            "/spending/requests?from={}&to={}&limit=500",
            rfc3339(month_start),
            rfc3339(to)
        );
        if let Some(before) = &before {
            path.push_str(&format!("&before={before}"));
        }
        let (status, page) = get(&instance, &token, &path).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        for item in page["items"].as_array().expect("items") {
            listed += 1;
            listed_cost += item["cost_nanos"].as_i64().expect("cost");
        }
        match page["next_before"].as_str() {
            Some(next) => before = Some(next.to_owned()),
            None => break,
        }
    }
    assert_eq!((listed_cost, listed), (month_cost, month_requests));
}

/// A time in seconds since 1970 as RFC 3339 in UTC, for a query string.
fn rfc3339(time: i64) -> String {
    // Days since 1970 to a civil date (Howard Hinnant's algorithm).
    let (days, seconds) = (time.div_euclid(86_400), time.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        seconds / 3_600,
        seconds % 3_600 / 60,
        seconds % 60
    )
}

fn viewer(issuer: &TokenIssuer) -> String {
    token(issuer, "vic", json!({"roles": ["gateway-viewer"]}))
}

/// An access token of `subject` with `extra` claims.
fn token(issuer: &TokenIssuer, subject: &str, extra: Value) -> String {
    let mut claims = issuer.standard_claims(subject);
    for (name, value) in extra.as_object().expect("claims") {
        claims[name] = value.clone();
    }
    issuer
        .mint(Some(ACCESS_TOKEN_TYPE), &claims)
        .expect("token")
}

async fn get(instance: &Instance, token: &str, path: &str) -> (StatusCode, Value) {
    let (status, text) = get_text(instance, token, path).await;
    let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, body)
}

async fn get_text(instance: &Instance, token: &str, path: &str) -> (StatusCode, String) {
    let response = reqwest::Client::new()
        .get(format!(
            "{}{}{path}",
            instance.admin(),
            companion::admin::API
        ))
        .bearer_auth(token)
        .send()
        .await
        .expect("the admin API answers");
    let status = response.status();
    (status, response.text().await.expect("a body"))
}

/// Charges older than the detail window are removed with their items and unpriced usage, unless
/// still queued; hour rows older than the detail window, day rows older than 14 months, week
/// rows older than 27 months and month rows older than 38 months are removed; every other
/// roll-up row is kept exactly as it was, so the totals of removed detail stay. A detail window
/// under two days is refused.
#[tokio::test(flavor = "multi_thread")]
async fn retention_removes_expired_data_and_keeps_every_kept_total() {
    let database = Database::migrated().await;
    price(&database).await;
    let now = now();
    // Old requests (ten days ago) and recent ones (yesterday), charged and rolled up.
    allow(&database, 1, 300, now - 10 * 86_400, 3_600).await;
    allow(&database, 1_001, 300, now - 86_400, 3_600).await;
    let prices = PriceCatalog::default();
    let reports: Vec<Report> = (1..=300).chain(1_001..=1_300).map(report).collect();
    charge(&database.pool, &prices, &reports, &Zone::utc())
        .await
        .expect("charged");
    roll_up_all(&database, 1).await;
    // An old request charged but not yet rolled up stays until it is.
    allow(&database, 2_001, 1, now - 10 * 86_400, 1).await;
    charge(&database.pool, &prices, &[report(2_001)], &Zone::utc())
        .await
        .expect("charged");
    // Roll-up rows of periods long past, as earlier years left them.
    database
        .execute(&format!(
            "INSERT INTO spend_rollups (level, period_start, team_id, cost_nanos, requests) VALUES
                 ('day', to_timestamp({now}) - interval '15 months', 'old', 1, 1),
                 ('day', to_timestamp({now}) - interval '13 months', 'kept', 2, 1),
                 ('week', to_timestamp({now}) - interval '28 months', 'old', 3, 1),
                 ('week', to_timestamp({now}) - interval '26 months', 'kept', 4, 1),
                 ('month', to_timestamp({now}) - interval '40 months', 'old', 5, 1),
                 ('month', to_timestamp({now}) - interval '37 months', 'kept', 6, 1);"
        ))
        .await;
    let kept_before = rollup_rows(&database).await;

    let removed = apply_retention(&database.pool, &RetentionSettings::default(), &Zone::utc())
        .await
        .expect("retention runs");
    assert_eq!(removed.charges, 300);
    assert!(!removed.left_to_another_instance);
    let client = database.pool.get().await.expect("connection");
    let count = |sql: &'static str| {
        let client = &client;
        async move {
            client
                .query_one(sql, &[])
                .await
                .expect("count")
                .get::<_, i64>(0)
        }
    };
    charge(&database.pool, &prices, &[report(1)], &Zone::utc())
        .await
        .expect("a retry after retention");
    assert_eq!(count("SELECT count(*) FROM charges").await, 301);
    assert_eq!(
        count(
            "SELECT count(*) FROM charges WHERE started_at < now() - interval '7 days'
               AND request_id NOT IN (SELECT request_id FROM rollup_queue)"
        )
        .await,
        0
    );
    assert_eq!(
        count("SELECT count(*) FROM spend_rollups WHERE team_id = 'old'").await,
        0
    );
    assert_eq!(
        count(
            "SELECT count(*) FROM spend_rollups
             WHERE level = 'hour' AND period_start < now() - interval '7 days 1 hour'"
        )
        .await,
        0
    );
    // Every row that was not expired is kept exactly as it was: the old requests' day, week and
    // month totals remain after their detail is gone.
    let kept_after = rollup_rows(&database).await;
    let expected: Vec<_> = kept_before
        .into_iter()
        .filter(|row| row.2 != "old" && !(row.0 == "hour" && row.1 < now - 7 * 86_400 - 3_600))
        .collect();
    assert_eq!(kept_after, expected);
    assert!(
        kept_after
            .iter()
            .any(|row| row.0 == "day" && row.1 < now - 9 * 86_400)
    );

    // Retention again finds nothing more to remove, except the queued charge once rolled up.
    roll_up_all(&database, 1).await;
    let again = apply_retention(&database.pool, &RetentionSettings::default(), &Zone::utc())
        .await
        .expect("retention runs");
    assert_eq!(again.charges, 1);

    let short = RetentionSettings {
        detail_days: 1,
        ..RetentionSettings::default()
    };
    assert!(short.check().is_err());
}

/// Every roll-up row: level, period start, team, user, cost, requests, quantities.
async fn rollup_rows(database: &Database) -> Vec<(String, i64, String, String, i64, i64, String)> {
    let client = database.pool.get().await.expect("connection");
    client
        .query(
            "SELECT level, floor(extract(epoch FROM period_start))::bigint, coalesce(team_id, ''),
                    coalesce(user_id, ''), cost_nanos, requests, priced::text || unpriced::text
             FROM spend_rollups
             ORDER BY 1, 2, 3, 4, coalesce(org_id, ''), coalesce(model, ''), 5",
            &[],
        )
        .await
        .expect("rows")
        .iter()
        .map(|row| {
            (
                row.get(0),
                row.get(1),
                row.get(2),
                row.get(3),
                row.get(4),
                row.get(5),
                row.get(6),
            )
        })
        .collect()
}

/// A request checked now and reported through the usage report receiver shows in the spending
/// report, read from the roll-ups the instance's own job fills, within 10 seconds of its report.
#[tokio::test(flavor = "multi_thread")]
async fn a_charge_shows_in_the_spending_report_within_ten_seconds() {
    let database = Database::migrated().await;
    price(&database).await;
    let issuer = TokenIssuer::start().await.expect("issuer");
    let instance = Instance::start(config_with(&database.url, &admin_settings(&issuer)), &[]).await;
    let token = viewer(&issuer);
    let started = now();
    database
        .execute(&format!(
            "INSERT INTO audit_log (recorded_at, request_id, point, user_id, team_id, model,
                                    allowed, status, reason)
             VALUES (to_timestamp({started}), '{request}', 'gateway', 'alice', 'blue', 'model-a',
                     true, 200, 'test');
             INSERT INTO audit_log (recorded_at, request_id, point, server_label, allowed,
                                    status, reason)
             VALUES (to_timestamp({started}), '{request}', 'server', 'a-primary', true, 200,
                     'test');",
            request = id(7),
        ))
        .await;
    let mut reported = with_tokens(record(Some(&id(7))), 1_000_000, 5);
    reported.attributes.push(KeyValue {
        key: STATUS_ATTRIBUTE.to_owned(),
        value: Some(AnyValue {
            value: Some(any_value::Value::IntValue(200)),
        }),
        ..Default::default()
    });
    let mut receiver =
        LogsServiceClient::connect(format!("http://127.0.0.1:{}", instance.cost_reports_port()))
            .await
            .expect("connect to the usage report receiver");
    let sent = Instant::now();
    receiver
        .export(export(vec![reported]))
        .await
        .expect("the report is accepted");
    let path = format!(
        "/spending?period=hour&by=user&from={}",
        rfc3339(started - 3_600)
    );
    loop {
        let (status, page) = get(&instance, &token, &path).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(
            sent.elapsed() < Duration::from_secs(10),
            "the charge did not show within 10 seconds: {page}"
        );
        if page["totals"]["requests"] == json!(1) {
            let (cost, _) = ledger_sum(&database, 0, FOREVER).await;
            assert!(cost > 0);
            assert_eq!(page["totals"]["cost_nanos"], json!(cost));
            assert_eq!(page["items"][0]["user"], "alice");
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    eprintln!(
        "a charge showed in the spending report after {:?}",
        sent.elapsed()
    );
}

/// Spending is reported by individual, whether a person or an API key, and by team. In the export
/// an individual without a team is "Personal", never merged with a team that is called that. The
/// decisions are stored as the gateway's checks would store them.
#[tokio::test(flavor = "multi_thread")]
async fn spending_names_each_individual_and_the_export_labels_no_team_personal() {
    let database = Database::migrated().await;
    price(&database).await;
    let issuer = TokenIssuer::start().await.expect("issuer");
    let person = "https://issuer.example#pat";
    for (index, user, team) in [
        (1, "key:solo", "NULL"),
        (2, "key:ci", "'Personal'"),
        (3, person, "NULL"),
    ] {
        database
            .execute(&format!(
                "INSERT INTO audit_log (recorded_at, request_id, point, user_id, team_id, model,
                                        model_group, allowed, status, reason)
                 VALUES (now() - interval '1 minute', '{request}', 'gateway', '{user}', {team},
                         'model-a', 'group-a', true, 200, 'test');
                 INSERT INTO audit_log (recorded_at, request_id, point, server_label, team_id,
                                        allowed, status, reason)
                 VALUES (now() - interval '1 minute', '{request}', 'server', 'a-primary', {team},
                         true, 200, 'test')",
                request = id(index)
            ))
            .await;
    }
    let reports: Vec<Report> = (1..=3).map(report).collect();
    charge(
        &database.pool,
        &PriceCatalog::default(),
        &reports,
        &Zone::utc(),
    )
    .await
    .expect("charged");
    roll_up_all(&database, 1).await;
    let instance =
        Instance::start(config_with(&database.url, &scoped_settings(&issuer)), &[]).await;
    let admin = token(&issuer, "ada", json!({"roles": ["gateway-admin"]}));
    let window = format!("from={}", rfc3339(now() - 2 * 86_400));
    let column = |report: &Value, name: &str| {
        let mut values: Vec<Value> = report["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|item| item[name].clone())
            .collect();
        values.sort_by_key(Value::to_string);
        values
    };

    let (status, report) = get(&instance, &admin, &format!("/spending?by=user&{window}")).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(
        column(&report, "user"),
        [json!(person), json!("key:ci"), json!("key:solo")]
    );
    // The API says there is no team; the label is only for people reading.
    let (status, report) = get(&instance, &admin, &format!("/spending?by=team&{window}")).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(column(&report, "team"), [json!("Personal"), Value::Null]);

    for path in ["/spending/export?by=team", "/spending/export?by=user,team"] {
        let (status, csv) = get_text(&instance, &admin, &format!("{path}&{window}")).await;
        assert_eq!(status, StatusCode::OK, "{csv}");
        let mut lines = csv.lines();
        let team = lines
            .next()
            .expect("a header")
            .split(',')
            .position(|name| name == "team")
            .expect("a team column");
        let mut rows: Vec<(&str, &str)> = lines
            .map(|line| {
                let fields: Vec<&str> = line.split(',').collect();
                (if team == 2 { fields[1] } else { "" }, fields[team])
            })
            .collect();
        rows.sort_unstable();
        if team == 2 {
            assert_eq!(
                rows,
                [
                    (person, "Personal"),
                    ("key:ci", "Personal (team)"),
                    ("key:solo", "Personal")
                ]
            );
        } else {
            assert_eq!(rows, [("", "Personal"), ("", "Personal (team)")]);
        }
    }
}

/// The admin interface's settings with the scoped roles: a team lead of the named team `t1`, a
/// team lead of the teams in the person's `team` claim, a finance viewer and a developer.
fn scoped_settings(issuer: &TokenIssuer) -> String {
    let name = issuer.issuer();
    format!(
        r#"{}
        [[sign_in.admin_claims]]
        issuer = "{name}"
        claim = "roles"
        value = "lead-t1"
        role = "team_lead"
        teams = ["t1"]

        [[sign_in.admin_claims]]
        issuer = "{name}"
        claim = "roles"
        value = "own-team-lead"
        role = "team_lead"
        team_claim = "team"

        [[sign_in.admin_claims]]
        issuer = "{name}"
        claim = "roles"
        value = "finance"
        role = "finance_viewer"

        [[sign_in.admin_claims]]
        issuer = "{name}"
        claim = "roles"
        value = "dev"
        role = "developer"
        "#,
        admin_settings(issuer)
    )
}

/// Each role is computed from the token's claims through the role mappings, which are data, and
/// reads only its scope:
///
/// - a team lead reads the spending, the requests behind it, the budgets, the requests and the
///   refusals of its teams only, and is refused (403) when it names another team, a request of
///   another team, or anything not limited to teams (prices, users, changes);
/// - a team lead whose teams come from its claim reads those teams;
/// - a finance viewer reads spending of every team, its export and prices, and nothing else;
/// - a developer reads their own spending, requests and budgets, and nothing else;
/// - a person holding two roles holds both.
#[tokio::test(flavor = "multi_thread")]
async fn each_scoped_role_reads_only_its_scope_and_is_refused_outside_it() {
    let database = Database::migrated().await;
    price(&database).await;
    let issuer = TokenIssuer::start().await.expect("issuer");
    let developer_id = format!("{}#dee", issuer.issuer());
    // Requests of teams t0 to t6, and three of the developer, in team t2.
    allow(&database, 1, 140, now() - 600, 3_000).await;
    database
        .execute(&format!(
            "INSERT INTO audit_log (recorded_at, request_id, point, user_id, team_id, org_id,
                                    model, model_group, allowed, status, reason)
             SELECT now() - i * interval '1 minute', lpad(to_hex(i), 32, '0'), 'gateway',
                    '{developer_id}', 't2', 'o1', 'model-a', 'group-a', true, 200, 'test'
             FROM generate_series(201, 203) AS i;
             INSERT INTO audit_log (recorded_at, request_id, point, server_label, team_id,
                                    allowed, status, reason)
             SELECT now() - i * interval '1 minute', lpad(to_hex(i), 32, '0'), 'server',
                    'a-primary', 't2', true, 200, 'test'
             FROM generate_series(201, 203) AS i;
             INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos) VALUES
                 ('team', 't1', 'month', 1000000000),
                 ('team', 't2', 'month', 1000000000),
                 ('user', '{developer_id}', 'day', 5000000000),
                 ('user', 'u1', 'day', 5000000000);"
        ))
        .await;
    let prices = PriceCatalog::default();
    let reports: Vec<Report> = (1..=140).chain(201..=203).map(report).collect();
    charge(&database.pool, &prices, &reports, &Zone::utc())
        .await
        .expect("charged");
    roll_up_all(&database, 1).await;
    let instance =
        Instance::start(config_with(&database.url, &scoped_settings(&issuer)), &[]).await;
    let lead = token(&issuer, "lee", json!({"roles": ["lead-t1"]}));
    let own_lead = token(
        &issuer,
        "owen",
        json!({"roles": ["own-team-lead"], "team": ["t3", "t4"]}),
    );
    let finance = token(&issuer, "fin", json!({"roles": ["finance"]}));
    let developer = token(&issuer, "dee", json!({"roles": ["dev"]}));
    let lead_and_finance = token(&issuer, "lf", json!({"roles": ["lead-t1", "finance"]}));
    let window = format!("from={}", rfc3339(now() - 2 * 86_400));

    // The roles each person holds, and a team lead's teams.
    let (status, me) = get(&instance, &lead, "/me").await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["roles"], json!(["team_lead"]));
    assert_eq!(me["teams"], json!(["t1"]));
    let (_, me) = get(&instance, &own_lead, "/me").await;
    assert_eq!(me["teams"], json!(["t3", "t4"]));
    let (_, me) = get(&instance, &lead_and_finance, "/me").await;
    assert_eq!(me["roles"], json!(["finance_viewer", "team_lead"]));
    let (status, me) = get(&instance, &developer, "/me").await;
    assert_eq!(
        (status, me["roles"].clone()),
        (StatusCode::OK, json!(["developer"]))
    );

    // The team lead reads its team only.
    let (status, report) = get(
        &instance,
        &lead,
        &format!("/spending?by=team,user&{window}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{report}");
    let teams: Vec<&str> = report["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["team"].as_str().expect("a team"))
        .collect();
    assert!(
        !teams.is_empty() && teams.iter().all(|team| *team == "t1"),
        "{teams:?}"
    );
    let (team_cost, _) = team_sum(&database, "t1").await;
    assert_eq!(report["totals"]["cost_nanos"], json!(team_cost));
    for path in [
        format!("/spending?team=t1&{window}"),
        format!("/spending/export?team=t1&{window}"),
        "/spending/requests?team=t1".to_owned(),
        "/spending/requests".to_owned(),
        "/budgets".to_owned(),
        "/budgets?owner=team&owner_id=t1".to_owned(),
        "/requests?team=t1".to_owned(),
        "/requests?user=u1".to_owned(),
        "/decisions?team=t1".to_owned(),
        format!("/decisions?request_id={}", id(1)),
    ] {
        let (status, body) = get(&instance, &lead, &path).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    let (_, requests) = get(&instance, &lead, "/spending/requests").await;
    assert!(
        requests["items"]
            .as_array()
            .expect("items")
            .iter()
            .all(|item| item["team"] == "t1"),
        "{requests}"
    );
    let (_, budgets) = get(&instance, &lead, "/budgets").await;
    assert_eq!(
        budgets["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|item| (item["owner"].clone(), item["owner_id"].clone()))
            .collect::<Vec<_>>(),
        [(json!("team"), json!("t1"))],
        "{budgets}"
    );
    let (_, users_requests) = get(&instance, &lead, "/requests?user=u1").await;
    assert!(
        users_requests["items"]
            .as_array()
            .expect("items")
            .iter()
            .all(|item| item["team"] == "t1"),
        "{users_requests}"
    );
    for path in [
        format!("/my/spending?{window}"),
        format!("/spending?team=t2&{window}"),
        format!("/spending/export?team=t2&{window}"),
        "/spending/requests?team=t2".to_owned(),
        "/budgets?owner=team&owner_id=t2".to_owned(),
        "/budgets?owner=user".to_owned(),
        "/requests?team=t2".to_owned(),
        format!(
            "/requests?user={}",
            form_urlencoded::byte_serialize(developer_id.as_bytes()).collect::<String>()
        ),
        "/decisions?team=t2".to_owned(),
        format!("/decisions?request_id={}", id(2)),
        "/prices".to_owned(),
        "/users".to_owned(),
        "/changes".to_owned(),
        "/role-mappings".to_owned(),
    ] {
        let (status, body) = get(&instance, &lead, &path).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
    }

    // A team lead's teams from its claim.
    let (status, report) = get(&instance, &own_lead, &format!("/spending?by=team&{window}")).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    let mut teams: Vec<&str> = report["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["team"].as_str().expect("a team"))
        .collect();
    teams.sort_unstable();
    teams.dedup();
    assert_eq!(teams, ["t3", "t4"]);
    let (status, _) = get(&instance, &own_lead, &format!("/spending?team=t1&{window}")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // The finance viewer reads spending of everything, its export and prices; nothing else.
    let (all_cost, _) = ledger_sum(&database, 0, FOREVER).await;
    let (status, report) = get(&instance, &finance, &format!("/spending?by=team&{window}")).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["totals"]["cost_nanos"], json!(all_cost));
    for path in [
        format!("/spending?team=t2&{window}"),
        format!("/spending/export?{window}"),
        "/spending/requests?team=t5".to_owned(),
        "/price-sources".to_owned(),
        "/price-source-runs".to_owned(),
        "/prices".to_owned(),
        "/rate-kinds".to_owned(),
        "/scheduled-prices".to_owned(),
    ] {
        let (status, body) = get(&instance, &finance, &path).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    for path in [
        "/my/spending",
        "/budgets",
        "/requests?team=t1",
        "/users",
        "/models",
        "/changes",
    ] {
        let (status, body) = get(&instance, &finance, path).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
    }
    // Two roles: the finance viewer's reach, and the team lead's own usage.
    let (status, _) = get(
        &instance,
        &lead_and_finance,
        &format!("/spending?team=t2&{window}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // The developer reads their own usage only.
    let (status, mine) = get(
        &instance,
        &developer,
        &format!("/my/spending?by=user&{window}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{mine}");
    let (own_cost, own_requests) = user_sum(&database, &developer_id).await;
    assert_eq!(mine["totals"]["cost_nanos"], json!(own_cost));
    assert_eq!(mine["totals"]["requests"], json!(own_requests));
    assert_eq!(own_requests, 3);
    assert!(
        mine["items"]
            .as_array()
            .expect("items")
            .iter()
            .all(|item| item["user"] == developer_id.as_str()),
        "{mine}"
    );
    let (status, csv) = get_text(
        &instance,
        &developer,
        &format!("/my/spending/export?{window}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{csv}");
    let (status, budgets) = get(&instance, &developer, "/my/budgets").await;
    assert_eq!(status, StatusCode::OK, "{budgets}");
    assert_eq!(budgets["items"].as_array().expect("items").len(), 1);
    assert_eq!(budgets["items"][0]["owner_id"], developer_id.as_str());
    let (status, requests) = get(&instance, &developer, "/my/requests").await;
    assert_eq!(status, StatusCode::OK, "{requests}");
    assert_eq!(requests["items"].as_array().expect("items").len(), 3);
    // Naming someone else in the "my" reports is not possible, and every other read is refused.
    let (status, _) = get(
        &instance,
        &developer,
        &format!("/my/spending?user=u1&{window}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    for path in [
        format!("/spending?{window}"),
        format!("/spending?user={developer_id}&{window}"),
        "/spending/requests".to_owned(),
        "/budgets".to_owned(),
        "/prices".to_owned(),
        "/requests?team=t2".to_owned(),
        format!(
            "/requests?user={}",
            form_urlencoded::byte_serialize(developer_id.as_bytes()).collect::<String>()
        ),
    ] {
        let (status, body) = get(&instance, &developer, &path).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
    }

    // The role mappings are data: an admin maps a team lead of t5, which applies to a token at
    // once; a team lead mapping without its teams is refused.
    let admin = token(&issuer, "ada", json!({"roles": ["gateway-admin"]}));
    let client = reqwest::Client::new();
    let base = format!("{}{}", instance.admin(), companion::admin::API);
    let refused = client
        .post(format!("{base}/role-mappings"))
        .bearer_auth(&admin)
        .json(
            &json!({"issuer": issuer.issuer(), "claim": "roles", "value": "lead-t5",
                      "role": "team_lead"}),
        )
        .send()
        .await
        .expect("answered");
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let created = client
        .post(format!("{base}/role-mappings"))
        .bearer_auth(&admin)
        .json(
            &json!({"issuer": issuer.issuer(), "claim": "roles", "value": "lead-t5",
                      "role": "team_lead", "teams": ["t5"]}),
        )
        .send()
        .await
        .expect("answered");
    assert_eq!(created.status(), StatusCode::CREATED);
    let created: Value = created.json().await.expect("a mapping");
    assert_eq!(created["teams"], json!(["t5"]));
    let lead_t5 = token(&issuer, "lena", json!({"roles": ["lead-t5"]}));
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let (status, _) = get(&instance, &lead_t5, &format!("/spending?team=t5&{window}")).await;
        if status == StatusCode::OK {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the new mapping applies within 2 seconds"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (status, _) = get(&instance, &lead_t5, &format!("/spending?team=t1&{window}")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

async fn team_sum(database: &Database, team: &str) -> (i64, i64) {
    let client = database.pool.get().await.expect("connection");
    let row = client
        .query_one(
            "SELECT coalesce(sum(cost_nanos), 0)::bigint, count(*) FROM charges WHERE team_id = $1",
            &[&team],
        )
        .await
        .expect("sum");
    (row.get(0), row.get(1))
}

async fn user_sum(database: &Database, user: &str) -> (i64, i64) {
    let client = database.pool.get().await.expect("connection");
    let row = client
        .query_one(
            "SELECT coalesce(sum(cost_nanos), 0)::bigint, count(*) FROM charges WHERE user_id = $1",
            &[&user],
        )
        .await
        .expect("sum");
    (row.get(0), row.get(1))
}

/// The size of a generated data set.
struct Shape {
    users: i64,
    teams: i64,
    models: i64,
    requests_per_week: i64,
}

/// The data set of the design's performance target (NFR-15): 10 million requests a week and
/// 10,000 users, with full retention: seven days of request detail (10 million charges) and the
/// roll-ups of 7 days of hours, 14 months of days, 27 months of weeks and 38 months of months.
/// Each user uses two of 30 models in each period, in one of 500 teams, of 20 organizations.
/// `SPENDING_SCALE` (a fraction, 1 by default) shrinks the data set for a quick local run.
///
/// Each report a screen or an export needs is asked for twenty times; 95% of answers must come
/// within 2 seconds. The time of each is printed.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds a data set of tens of millions of rows; run in its own CI job"]
async fn spending_reports_answer_within_two_seconds_on_the_generated_data_set() {
    let scale: f64 = std::env::var("SPENDING_SCALE")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(1.0);
    let shape = Shape {
        users: (10_000.0 * scale).max(100.0) as i64,
        teams: (500.0 * scale).max(10.0) as i64,
        models: 30,
        requests_per_week: (10_000_000.0 * scale) as i64,
    };
    let database = Database::migrated().await;
    let built = Instant::now();
    generate(&database, &shape).await;
    let client = database.pool.get().await.expect("connection");
    let counts = client
        .query(
            "SELECT level, count(*) FROM spend_rollups GROUP BY level ORDER BY level",
            &[],
        )
        .await
        .expect("counts");
    let charges: i64 = client
        .query_one("SELECT count(*) FROM charges", &[])
        .await
        .expect("count")
        .get(0);
    eprintln!(
        "generated in {:?}: {charges} charges; roll-up rows {:?}",
        built.elapsed(),
        counts
            .iter()
            .map(|row| (row.get::<_, String>(0), row.get::<_, i64>(1)))
            .collect::<Vec<_>>()
    );
    drop(client);

    let issuer = TokenIssuer::start().await.expect("issuer");
    let instance = Instance::start(config_with(&database.url, &admin_settings(&issuer)), &[]).await;
    let token = viewer(&issuer);
    let now = now();
    let month = companion::period::Period::Month
        .start(now, &Zone::utc())
        .expect("a month");
    let day = now - now.rem_euclid(86_400);
    let at = |seconds: i64| rfc3339(seconds);
    let reports: Vec<(&str, String)> = vec![
        // Overview and Spending: this month by team, by model, by member of one team (TL-1).
        (
            "this month by team",
            format!("/spending?period=month&by=team&from={}", at(month)),
        ),
        (
            "this month by model",
            format!("/spending?period=month&by=model&from={}", at(month)),
        ),
        (
            "this month, one team by member and model",
            format!(
                "/spending?period=month&by=user,model&team=t7&from={}",
                at(month)
            ),
        ),
        (
            "30 days by day and team",
            format!(
                "/spending?period=day&by=team&from={}",
                at(day - 30 * 86_400)
            ),
        ),
        (
            "one team, 14 months by day",
            format!(
                "/spending?period=day&team=t7&from={}",
                at(day - 425 * 86_400)
            ),
        ),
        (
            "one user, 14 months by day",
            format!(
                "/spending?period=day&user=u42&from={}",
                at(day - 425 * 86_400)
            ),
        ),
        // Finance: any month kept, by team and organization (FV-1), and its export.
        (
            "38 months by month and organization",
            format!(
                "/spending?period=month&by=organization&from={}",
                at(month - 38 * 31 * 86_400)
            ),
        ),
        (
            "a month a year ago by team",
            format!(
                "/spending?period=month&by=team&from={}&to={}",
                at(month - 365 * 86_400),
                at(month - 335 * 86_400)
            ),
        ),
        (
            "export of this month by team and organization",
            format!(
                "/spending/export?period=month&by=team,organization&from={}",
                at(month)
            ),
        ),
        (
            "27 months by week and model",
            format!(
                "/spending?period=week&by=model&from={}",
                at(now - 27 * 31 * 86_400)
            ),
        ),
        (
            "the last day by hour and model",
            format!("/spending?period=hour&by=model&from={}", at(now - 86_400)),
        ),
        (
            "this month by team with usage",
            format!(
                "/spending?period=month&by=team&usage=true&from={}",
                at(month)
            ),
        ),
        // Drill-down: the requests behind one team's figure today, and one user's.
        (
            "one team's requests today",
            format!("/spending/requests?team=t7&from={}&limit=50", at(day)),
        ),
        (
            "one user's requests this week",
            format!(
                "/spending/requests?user=u42&from={}&limit=50",
                at(now - 7 * 86_400)
            ),
        ),
        (
            "all requests of the last hour",
            format!("/spending/requests?from={}&limit=50", at(now - 3_600)),
        ),
    ];
    let mut all = Vec::new();
    let mut failures = Vec::new();
    for (name, path) in &reports {
        let mut times = Vec::new();
        for _ in 0..20 {
            let started = Instant::now();
            let (status, body) = get_text(&instance, &token, path).await;
            let took = started.elapsed();
            assert_eq!(status, StatusCode::OK, "{name}: {body}");
            times.push(took);
        }
        times.sort();
        let p95 = times[18];
        eprintln!(
            "{name}: median {:?}, 95th percentile {:?}, slowest {:?}",
            times[10], p95, times[19]
        );
        if p95 > Duration::from_secs(2) {
            failures.push(format!("{name}: {p95:?}"));
        }
        all.extend(times);
    }
    all.sort();
    let p95 = all[all.len() * 95 / 100];
    eprintln!(
        "every report: 95th percentile {p95:?}, slowest {:?}",
        all[all.len() - 1]
    );
    assert!(
        failures.is_empty(),
        "reports slower than 2 seconds at the 95th percentile: {failures:?}"
    );
}

/// Builds the data set of `shape` directly in the tables, as the charging and roll-up jobs would
/// have left them: the charges of the last seven days, and every roll-up level for its full
/// retention.
async fn generate(database: &Database, shape: &Shape) {
    let Shape {
        users,
        teams,
        models,
        requests_per_week,
    } = shape;
    let per_hour = requests_per_week / 168;
    // Charges: one row per request of the last seven days, spread evenly.
    database
        .execute(&format!(
            "SET maintenance_work_mem = '512MB';
             -- This fixture inserts the completed roll-ups separately, without audit records.
             ALTER TABLE charges DISABLE TRIGGER claim_charge;
             ALTER TABLE charges DISABLE TRIGGER queue_charges;

             INSERT INTO charges (request_id, cost_nanos, started_at, price_source, route_id,
                                  user_id, team_id, org_id, model, model_group)
             SELECT lpad(to_hex(i), 32, '0'), 1000 + (i * 7919) % 100000,
                    now() - (i * interval '1 second') * (604800.0 / {requests_per_week}),
                    'price_list', 1 + (i % {models}), 'u' || (i % {users}),
                    't' || ((i % {users}) % {teams}), 'o' || ((i % {users}) % 20),
                    'model-' || (i % {models}), 'group-' || (i % {models}) % 5
             FROM generate_series(1::bigint, {requests_per_week}) AS i;
             ALTER TABLE charges ENABLE TRIGGER claim_charge;
             ALTER TABLE charges ENABLE TRIGGER queue_charges;
             CREATE INDEX charges_by_start ON charges (started_at);
             CREATE INDEX charges_by_team ON charges (team_id, started_at);
             CREATE INDEX charges_by_user ON charges (user_id, started_at);"
        ))
        .await;
    // Roll-ups: per period, each user with two models.
    let level = |level: &str, step: &str, periods: i64, requests: i64| {
        format!(
            "INSERT INTO spend_rollups (level, period_start, user_id, team_id, org_id, model,
                                        route_id, model_group, cost_nanos, requests, priced,
                                        unpriced)
             SELECT '{level}', date_trunc('{level}', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'
                               - p * interval '{step}',
                    'u' || u, 't' || (u % {teams}), 'o' || (u % 20),
                    'model-' || ((u + p + m) % {models}), 1 + (u + p + m) % {models},
                    'group-' || ((u + p + m) % {models}) % 5,
                    {requests} * 2000, {requests},
                    jsonb_build_object('input_text', {requests} * 900, 'output_text',
                                       {requests} * 120),
                    '{{}}'::jsonb
             FROM generate_series(0, {periods} - 1) AS p,
                  generate_series(0, {users} - 1) AS u,
                  generate_series(0, 1) AS m;"
        )
    };
    let per_user_hour = (per_hour / users / 2).max(1);
    let statements = [
        level("hour", "1 hour", 7 * 24, per_user_hour),
        level("day", "1 day", 14 * 31, per_user_hour * 24),
        level("week", "7 days", 27 * 31 / 7 + 1, per_user_hour * 168),
        level("month", "1 month", 38, per_user_hour * 720),
    ];
    database
        .execute(
            "ALTER TABLE spend_rollups DROP CONSTRAINT spend_rollups_key;
             DROP INDEX spend_rollups_by_team, spend_rollups_by_user;",
        )
        .await;
    for statement in statements {
        database.execute(&statement).await;
    }
    database
        .execute(
            "SET maintenance_work_mem = '512MB';
             ALTER TABLE spend_rollups ADD CONSTRAINT spend_rollups_key UNIQUE NULLS NOT DISTINCT
                 (level, period_start, team_id, user_id, org_id, model, route_id, model_group)
                 INCLUDE (cost_nanos, requests);
             CREATE INDEX spend_rollups_by_team ON spend_rollups (level, team_id, period_start);
             CREATE INDEX spend_rollups_by_user ON spend_rollups (level, user_id, period_start);",
        )
        .await;
    // Each on its own: VACUUM cannot run within the transaction of several statements.
    database.execute("VACUUM ANALYZE charges").await;
    database.execute("VACUUM ANALYZE spend_rollups").await;
}
