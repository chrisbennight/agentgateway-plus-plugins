//! Models refused because agentgateway has no price for them, against Postgres: a report with
//! usage but no cost refuses the model at every instance; an admin lifts the refusal, and every
//! instance serves the model again without a restart; and a report still queued from before the
//! lift cannot refuse the model again, while one of a request checked after the lift can.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use companion::admin::store::lift_unpriced;
use companion::charging::{Receiver, record};
use companion::check::identity::{Caller, CallerKind};
use companion::check::input::Point;
use companion::check::pipeline::{BudgetStage, Target, Verdict};
use companion::ledger::LedgerBudgets;
use companion::metrics::Metrics;
use companion::period::Zone;
use companion::unpriced::{Unpriced, UnpricedReport, lock_models};
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_server::LogsService;

use crate::charging::{HOUR, export, id, with_tokens};
use crate::support::Database;

fn alice() -> Caller {
    Caller {
        kind: CallerKind::Token,
        user: Some("alice".to_owned()),
        team: Some("blue".to_owned()),
        org: Some("acme".to_owned()),
        roles: Vec::new(),
    }
}

/// Whether the budget stage of an instance holding `unpriced` refuses alice's chat request for
/// `model`, at both checks: `[gateway, server]`, true for a `model_not_priced` refusal.
async fn refused(database: &Database, unpriced: &Arc<Unpriced>, model: &str) -> [bool; 2] {
    let stage = LedgerBudgets {
        pool: database.pool.clone(),
        zone: Zone::utc(),
        unpriced: unpriced.clone(),
    };
    let server = Point::Server {
        label: "a-primary".to_owned(),
    };
    let mut answers = [false; 2];
    for (answer, point) in answers.iter_mut().zip([&Point::Gateway, &server]) {
        let target = Target {
            image: None,
            point,
            path: "/v1/chat/completions",
            model: Some(model),
            group: Some("group-a"),
        };
        let decision = stage
            .check(&alice(), &target, SystemTime::now())
            .await
            .expect("the stage decides");
        *answer = match decision.verdict {
            Verdict::Allow => false,
            Verdict::Refuse(refusal) => {
                assert_eq!(refusal.status, 403, "{refusal:?}");
                assert_eq!(refusal.body["error"]["type"], "model_not_priced");
                true
            }
        };
    }
    answers
}

/// The gateway allow and server allow of alice's request `index` for `model`.
fn checked(index: u32, model: &str) -> String {
    format!(
        "INSERT INTO audit_log (recorded_at, request_id, point, user_id, team_id, org_id, model,
                                action, allowed, status, reason)
         VALUES (to_timestamp({HOUR}), '{id}', 'gateway', 'alice', 'blue', 'acme', '{model}',
                 'chat', true, 200, 'test');
         INSERT INTO audit_log (recorded_at, request_id, point, server_label, team_id, model,
                                allowed, status, reason, budget_ids)
         VALUES (to_timestamp({HOUR}), '{id}', 'server', 'a-primary', 'blue', '{model}', true,
                 200, 'test', '{{}}');",
        id = id(index),
    )
}

/// Polls until `holds` is true, for up to five seconds: every instance reads the refusals every
/// second.
async fn within_seconds(what: &str, mut holds: impl AsyncFnMut() -> bool) {
    for _ in 0..50 {
        if holds().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{what} did not happen within five seconds");
}

/// The whole life of a refusal: a report with usage but no cost refuses the model at the
/// receiving instance at once and at every other instance within a second; a second delivery adds
/// nothing. An admin lifts it once agentgateway's configuration gives the model a price, and
/// every instance serves the model again within a second, without a restart. The report queued
/// from before the lift is delivered again afterwards and refuses nothing, while a report of a
/// request checked after the lift, which agentgateway still answered without a price, refuses the
/// model again.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_spreads_is_lifted_everywhere_and_a_queued_report_cannot_bring_it_back() {
    let database = Database::migrated().await;
    database
        .execute(&format!(
            "{}{}",
            checked(1, "model-a"),
            checked(2, "model-b")
        ))
        .await;
    let receiving = Arc::new(Unpriced::new());
    let other = Arc::new(Unpriced::new());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let refreshing = tokio::spawn(other.clone().keep_refreshed(
        database.pool.clone(),
        Arc::new(Metrics::default()),
        async {
            let _ = stopped.await;
        },
    ));
    let metrics = Arc::new(Metrics::default());
    let receiver = Receiver {
        pool: database.pool.clone(),
        metrics: metrics.clone(),
        zone: Zone::utc(),
        unpriced: receiving.clone(),
    };
    assert_eq!(refused(&database, &receiving, "model-a").await, [false; 2]);

    // Request 1 (model-a) is reported with tokens and no cost; request 2 with a cost.
    let reports = || {
        export(vec![
            with_tokens(record(Some(&id(1)), None), 11, 7),
            record(Some(&id(2)), Some("0.001")),
        ])
    };
    for _ in 0..2 {
        receiver
            .export(tonic::Request::new(reports()))
            .await
            .expect("acknowledged");
    }
    let client = database.pool.get().await.expect("connection");
    let rows: Vec<(String, String, String)> = client
        .query(
            "SELECT model, request_id, price_kind FROM unpriced_models",
            &[],
        )
        .await
        .expect("read")
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    assert_eq!(rows, [("model-a".to_owned(), id(1), "tokens".to_owned())]);
    let text = metrics.encode().expect("metrics");
    for line in [
        "companion_unpriced_model_reports_total{model=\"model-a\"} 2",
        "companion_unpriced_models 1",
    ] {
        assert!(text.contains(line), "{line} missing from\n{text}");
    }
    assert_eq!(refused(&database, &receiving, "model-a").await, [true; 2]);
    within_seconds("the other instance refusing model-a", async || {
        refused(&database, &other, "model-a").await == [true; 2]
    })
    .await;
    assert_eq!(refused(&database, &other, "model-b").await, [false; 2]);

    // agentgateway's configuration now prices model-a; an admin lifts the refusal.
    let lifted = lift_unpriced(&database.pool, "admin#erin", "model-a", &id(1))
        .await
        .expect("lifted");
    assert_eq!(lifted["model"], "model-a");
    assert!(
        lift_unpriced(&database.pool, "admin#erin", "model-a", &id(1))
            .await
            .is_err(),
        "nothing is left to lift"
    );
    within_seconds("the other instance serving model-a again", async || {
        refused(&database, &other, "model-a").await == [false; 2]
    })
    .await;
    receiving
        .refresh(&database.pool, &Metrics::default())
        .await
        .expect("refreshed");
    assert_eq!(refused(&database, &receiving, "model-a").await, [false; 2]);
    let change: (String, String) = {
        let row = client
            .query_one(
                "SELECT action, target_kind FROM admin_changes WHERE target_id = 'model-a'",
                &[],
            )
            .await
            .expect("the lift is recorded");
        (row.get(0), row.get(1))
    };
    assert_eq!(
        change,
        (
            "unpriced_model.lift".to_owned(),
            "unpriced_model".to_owned()
        )
    );

    // The collector delivers the queued report again after the lift: nothing is refused.
    receiver
        .export(tonic::Request::new(reports()))
        .await
        .expect("acknowledged");
    let count: i64 = client
        .query_one("SELECT count(*) FROM unpriced_models", &[])
        .await
        .expect("count")
        .get(0);
    assert_eq!(count, 0, "the queued report refused the model again");
    assert_eq!(refused(&database, &receiving, "model-a").await, [false; 2]);

    // A request checked after the lift, still answered without a price, refuses it again.
    database.execute(&checked(3, "model-a")).await;
    receiver
        .export(tonic::Request::new(export(vec![with_tokens(
            record(Some(&id(3)), None),
            5,
            5,
        )])))
        .await
        .expect("acknowledged");
    assert_eq!(refused(&database, &receiving, "model-a").await, [true; 2]);
    within_seconds("the other instance refusing model-a again", async || {
        refused(&database, &other, "model-a").await == [true; 2]
    })
    .await;
    // A lift of the refusal as first read, sent late, does not lift the refusal found since.
    assert!(matches!(
        lift_unpriced(&database.pool, "admin#frank", "model-a", &id(1)).await,
        Err(companion::admin::store::StoreError::Conflict(..))
    ));
    assert_eq!(refused(&database, &receiving, "model-a").await, [true; 2]);
    stop.send(()).expect("running");
    refreshing.await.expect("stopped");
}

/// Recording a refusal and lifting it take the same per-model lock, so a report that was read
/// before a lift committed cannot insert its refusal after the lift: it waits for the lift, then
/// sees it.
#[tokio::test(flavor = "multi_thread")]
async fn a_report_waits_for_a_lift_in_progress_and_then_refuses_nothing() {
    let database = Database::migrated().await;
    database
        .execute(&format!(
            "{}INSERT INTO unpriced_models (model, request_id) VALUES ('model-a', '{}');",
            checked(1, "model-a"),
            id(1)
        ))
        .await;
    let audit_id: i64 = database
        .pool
        .get()
        .await
        .expect("connection")
        .query_one(
            "SELECT id FROM audit_log WHERE request_id = $1 AND point = 'gateway'",
            &[&id(1)],
        )
        .await
        .expect("the gateway allow")
        .get(0);

    // A lift in progress: it holds the model's lock and has removed the refusal, but has not yet
    // recorded the lift or committed.
    let mut lifting = database.pool.get().await.expect("connection");
    let lift = lifting.transaction().await.expect("transaction");
    lock_models(&lift, &["model-a"].into_iter().collect())
        .await
        .expect("locked");
    lift.execute("DELETE FROM unpriced_models WHERE model = 'model-a'", &[])
        .await
        .expect("deleted");

    let unpriced = Arc::new(Unpriced::new());
    let recording = tokio::spawn({
        let unpriced = unpriced.clone();
        let pool = database.pool.clone();
        async move {
            unpriced
                .record(
                    &pool,
                    &[UnpricedReport {
                        model: "model-a".to_owned(),
                        request_id: id(1),
                        audit_id,
                    }],
                    &Metrics::default(),
                )
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!recording.is_finished(), "the report waits for the lift");
    lift.execute(
        "INSERT INTO unpriced_model_lifts (model, last_audit_id)
         VALUES ('model-a', (SELECT max(id) FROM audit_log))",
        &[],
    )
    .await
    .expect("lift recorded");
    lift.commit().await.expect("committed");
    recording
        .await
        .expect("task")
        .expect("the report is handled");
    let count: i64 = database
        .pool
        .get()
        .await
        .expect("connection")
        .query_one("SELECT count(*) FROM unpriced_models", &[])
        .await
        .expect("count")
        .get(0);
    assert_eq!(
        count, 0,
        "the report refused the model again after the lift"
    );
    assert!(unpriced.refusal("model-a").is_none());
}
