//! The budget read against Postgres.

use companion::ledger::{Owners, budgets_for};
use companion::period::{Period, Zone};

use crate::support::Database;

/// The top of an hour, in seconds since the epoch: 2026-12-07T22:00:00Z.
const HOUR: i64 = 1_796_680_800;

fn alice() -> Owners {
    Owners {
        user: Some("https://issuer#alice".to_owned()),
        team: Some("blue".to_owned()),
        org: None,
    }
}

/// The read returns every budget of the user and team (and none of other owners with the same
/// name), with spending only from the current period's row: an earlier period's row counts as
/// nothing spent, and a row for a later period, written by an instance whose clock runs ahead,
/// does not hide the current period's spending.
#[tokio::test(flavor = "multi_thread")]
async fn the_budget_read_sees_only_the_current_period_even_with_a_clock_ahead() {
    let database = Database::migrated().await;
    database
        .execute(&format!(
            "INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos) VALUES
                 ('user', 'https://issuer#alice', 'hour', 100),
                 ('team', 'blue', 'day', 1000),
                 ('team', 'https://issuer#alice', 'hour', 5),
                 ('user', 'blue', 'hour', 5),
                 ('org', 'acme', 'hour', 5);
             INSERT INTO budgets (owner_kind, owner_id, period_kind, period_seconds, period_anchor,
                                  limit_nanos)
                 VALUES ('user', 'https://issuer#alice', 'custom', 5400, to_timestamp(0), 7);
             INSERT INTO budget_usage (budget_id, period_start, spent_nanos) VALUES
                 (1, to_timestamp({current}), 60),
                 (1, to_timestamp({next}), 999),
                 (2, to_timestamp({yesterday}), 900);",
            current = HOUR,
            next = HOUR + 3_600,
            yesterday = Period::Day.start(HOUR, &Zone::utc()).expect("day") - 86_400,
        ))
        .await;
    let budgets = budgets_for(&database.pool, &alice(), HOUR + 10, &Zone::utc())
        .await
        .expect("read");
    let summary: Vec<_> = budgets
        .iter()
        .map(|budget| {
            (
                budget.id,
                budget.period,
                budget.spent_nanos,
                budget.used_up(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (1, Period::Hour, 60, false),
            (2, Period::Day, 0, false),
            (
                6,
                Period::Custom {
                    length: 5_400,
                    anchor: 0
                },
                0,
                false
            ),
        ]
    );
    assert_eq!(budgets[0].period_start, HOUR);
    assert_eq!(budgets[0].period_end, HOUR + 3_600);

    // In the next hour the row the fast clock wrote counts.
    let next = budgets_for(&database.pool, &alice(), HOUR + 3_600, &Zone::utc())
        .await
        .expect("read");
    assert_eq!(
        next.iter()
            .find(|budget| budget.id == 1)
            .expect("budget 1")
            .spent_nanos,
        999
    );
    assert!(
        next.iter()
            .find(|budget| budget.id == 1)
            .expect("budget 1")
            .used_up()
    );

    // An API key caller has a team but no user.
    let team_only = Owners {
        user: None,
        ..alice()
    };
    let budgets = budgets_for(&database.pool, &team_only, HOUR, &Zone::utc())
        .await
        .expect("read");
    assert_eq!(
        budgets.iter().map(|budget| budget.id).collect::<Vec<_>>(),
        vec![2]
    );
}

/// On a filled ledger, the budget read looks up each owner's budgets and each budget's latest
/// usage row by index, rather than scanning the tables, so its cost does not grow with the
/// ledger.
#[tokio::test(flavor = "multi_thread")]
async fn the_budget_read_uses_indexes_on_a_filled_ledger() {
    let database = Database::migrated().await;
    database
        .execute(&format!(
            "INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos)
             SELECT 'user', 'user-' || i, period, 1000
             FROM generate_series(1, 20000) AS i
             CROSS JOIN (VALUES ('hour'), ('week')) AS p (period);
             INSERT INTO budget_usage (budget_id, period_start, spent_nanos)
             SELECT id, to_timestamp({HOUR} - hours * 3600), 1
             FROM budgets CROSS JOIN generate_series(0, 9) AS hours;
             ANALYZE budgets; ANALYZE budget_usage;"
        ))
        .await;
    let client = database.pool.get().await.expect("connection");
    let plan: Vec<String> = client
        .query(
            &format!("EXPLAIN {}", companion::ledger::BUDGET_READ),
            &[
                &Some("user-7"),
                &Some("blue"),
                &None::<&str>,
                &HOUR,
                &HOUR,
                &(HOUR - 22 * 3_600),
                &(HOUR - 22 * 3_600),
                &(HOUR - 22 * 3_600 - 6 * 86_400),
            ],
        )
        .await
        .expect("plan")
        .iter()
        .map(|row| row.get(0))
        .collect();
    let plan = plan.join("\n");
    assert!(
        !plan.contains("Seq Scan"),
        "the budget read scans a table:\n{plan}"
    );
    assert!(plan.contains("budgets_by_owner"), "{plan}");
    assert!(plan.contains("budget_usage_pkey"), "{plan}");
}

/// On a filled ledger, the charge finds each reported request's gateway allow and last server
/// allow through the partial indexes on allows, rather than scanning the audit log, so its cost
/// does not grow with the audit log.
#[tokio::test(flavor = "multi_thread")]
async fn the_charge_finds_gateway_allows_by_index_on_a_filled_ledger() {
    let database = Database::migrated().await;
    database
        .execute(&format!(
            "INSERT INTO audit_log (recorded_at, request_id, point, server_label, user_id, team_id,
                                    allowed, status, reason)
             SELECT to_timestamp({HOUR}), lpad(to_hex(i), 32, '0'), point,
                    CASE WHEN point = 'server' THEN 'a-primary' END, 'user-' || (i % 1000),
                    'blue', true, 200, 'allowed'
             FROM generate_series(1, 100000) AS i
             CROSS JOIN (VALUES ('gateway'), ('server')) AS p (point);
             INSERT INTO charges (request_id, cost_nanos, started_at)
             SELECT lpad(to_hex(i), 32, '0'), 1, to_timestamp({HOUR})
             FROM generate_series(1, 50000) AS i;
             ANALYZE audit_log; ANALYZE charges;"
        ))
        .await;
    let ids: Vec<String> = (60_000..60_200).map(|i: u32| format!("{i:032x}")).collect();
    let costs: Vec<i64> = vec![1; ids.len()];
    let sources: Vec<&str> = vec!["cost_report"; ids.len()];
    let client = database.pool.get().await.expect("connection");
    let plan: Vec<String> = client
        .query(
            &format!("EXPLAIN {}", companion::ledger::CHARGE_INSERT),
            &[&ids, &costs, &sources, &None::<&str>],
        )
        .await
        .expect("plan")
        .iter()
        .map(|row| row.get(0))
        .collect();
    let plan = plan.join("\n");
    assert!(
        !plan.contains("Seq Scan"),
        "the charge scans a table:\n{plan}"
    );
    assert!(plan.contains("audit_log_gateway_allow"), "{plan}");
    assert!(plan.contains("audit_log_server_allow"), "{plan}");
}
