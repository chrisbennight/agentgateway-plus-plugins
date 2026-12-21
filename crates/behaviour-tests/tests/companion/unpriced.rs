//! Models refused because agentgateway has no price for them, against Postgres: a report with
//! token counts but no cost refuses the model at every instance, and once an admin lifts the
//! refusal every instance serves the model again without a restart.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use companion::admin::store::{Actor, StoreError, lift_unpriced};
use companion::charging::{Receiver, record};
use companion::check::identity::{Caller, CallerKind};
use companion::check::input::Point;
use companion::check::pipeline::{BudgetStage, Target, Verdict};
use companion::ledger::LedgerBudgets;
use companion::metrics::Metrics;
use companion::period::Zone;
use companion::revisions::Watcher;
use companion::unpriced::Unpriced;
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
pub(crate) fn checked(index: u32, model: &str) -> String {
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

/// Lifts the refusal of `model` as the admin erin, as the admin API does.
async fn lift(database: &Database, model: &str) -> Result<serde_json::Value, StoreError> {
    let mut client = database.pool.get().await.expect("connection");
    let transaction = client.transaction().await.expect("transaction");
    let lifted = lift_unpriced(&transaction, &Actor::person("admin#erin"), model).await?;
    transaction.commit().await.expect("committed");
    Ok(lifted)
}

/// Polls until `holds` is true, for up to five seconds: every instance reads the revision of the
/// refusals twice a second.
async fn within_seconds(what: &str, mut holds: impl AsyncFnMut() -> bool) {
    for _ in 0..50 {
        if holds().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{what} did not happen within five seconds");
}

/// A report with token counts but no cost refuses the model at the receiving instance at once
/// and at every other instance within a second; a second delivery adds nothing. An admin lifts
/// it once agentgateway's configuration gives the model a price, and every instance serves the
/// model again within a second, without a restart.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_spreads_and_a_lift_serves_the_model_again_without_a_restart() {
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
    let (area, reload) = other.reload(&database.pool, &Arc::new(Metrics::default()));
    let refreshing = tokio::spawn(
        Watcher::new(database.pool.clone())
            .with(area, reload)
            .keep_polling(async {
                let _ = stopped.await;
            }),
    );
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
    let lifted = lift(&database, "model-a").await.expect("lifted");
    assert_eq!(lifted["model"], "model-a");
    assert!(
        lift(&database, "model-a").await.is_err(),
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

    stop.send(()).expect("running");
    refreshing.await.expect("stopped");
}
