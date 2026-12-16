//! Our price list in the companion service, against Postgres: a model reported without a price is
//! refused by every instance until the price list prices it, strict mode refuses models the list
//! does not name from their first request, and every decision and charge records the price list's
//! version.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use companion::audit::{AuditLog, writer_pool};
use companion::charging::{Receiver, record};
use companion::check::identity::{Caller, CallerKind};
use companion::check::input::Point;
use companion::check::pipeline::{AuditRecord, AuditStage, BudgetStage, Target, Verdict};
use companion::ledger::{LedgerBudgets, Report, charge};
use companion::metrics::Metrics;
use companion::period::Zone;
use companion::prices::Prices;
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_server::LogsService;
use price_list::PriceList;

use crate::charging::{HOUR, export, id, with_tokens};
use crate::support::Database;

fn list(text: &str) -> PriceList {
    PriceList::parse(text.as_bytes()).expect("a valid price list")
}

/// A price list that prices only `model` (under the provider `custom`).
fn pricing(models: &[&str]) -> PriceList {
    list(
        &models
            .iter()
            .map(|model| format!("[tokens.custom.{model}]\ninput = \"1\"\noutput = \"2\"\n"))
            .collect::<String>(),
    )
}

fn alice() -> Caller {
    Caller {
        kind: CallerKind::Token,
        user: Some("alice".to_owned()),
        team: Some("blue".to_owned()),
        org: Some("acme".to_owned()),
        roles: Vec::new(),
    }
}

/// What the budget stage of an instance with `prices` decides for alice's chat request for
/// `model` at `point`: `None` for an allow, or the refusal's type.
async fn decide(
    database: &Database,
    prices: &Arc<Prices>,
    point: &Point,
    model: &str,
) -> Option<String> {
    decide_on(database, prices, point, "/v1/chat/completions", model).await
}

/// Like [`decide`], for a request to `path`.
async fn decide_on(
    database: &Database,
    prices: &Arc<Prices>,
    point: &Point,
    path: &str,
    model: &str,
) -> Option<String> {
    let stage = LedgerBudgets {
        pool: database.pool.clone(),
        zone: Zone::utc(),
        prices: prices.clone(),
    };
    let target = Target {
        point,
        path,
        model: Some(model),
        group: Some("group-a"),
    };
    let decision = stage
        .check(&alice(), &target, SystemTime::now())
        .await
        .expect("the stage decides");
    match decision.verdict {
        Verdict::Allow => None,
        Verdict::Refuse(refusal) => {
            assert_eq!(refusal.status, 403, "{refusal:?}");
            assert_eq!(decision.budget_ids, None, "refused before budgets are read");
            Some(
                refusal.body["error"]["type"]
                    .as_str()
                    .expect("a type")
                    .to_owned(),
            )
        }
    }
}

const REFUSED: Option<&str> = Some("model_not_priced");

/// Refusals at both checks, as `Option<&str>` for comparison.
async fn both_checks(
    database: &Database,
    prices: &Arc<Prices>,
    model: &str,
) -> [Option<String>; 2] {
    let server = Point::Server {
        label: "a-primary".to_owned(),
    };
    [
        decide(database, prices, &Point::Gateway, model).await,
        decide(database, prices, &server, model).await,
    ]
}

fn refused() -> [Option<String>; 2] {
    [REFUSED.map(str::to_owned), REFUSED.map(str::to_owned)]
}

/// The gateway allow and server allow of alice's request `index` for `model-a`, the server
/// check recording the price list `version`.
fn checked_under(index: u32, version: Option<&str>) -> String {
    let version = version.map_or("NULL".to_owned(), |version| format!("'{version}'"));
    format!(
        "INSERT INTO audit_log (recorded_at, request_id, point, user_id, team_id, org_id, model,
                                allowed, status, reason, price_version)
         VALUES (to_timestamp({HOUR}), '{id}', 'gateway', 'alice', 'blue', 'acme', 'model-a',
                 true, 200, 'test', {version});
         INSERT INTO audit_log (recorded_at, request_id, point, server_label, team_id, allowed,
                                status, reason, budget_ids, price_version)
         VALUES (to_timestamp({HOUR}), '{id}', 'server', 'a-primary', 'blue', true, 200, 'test',
                 '{{}}', {version});",
        id = id(index),
    )
}

/// A cost report with token counts but no cost shows agentgateway has no price for the model:
/// the model is recorded with the request and price version, counted in the metrics, and refused
/// at once by the instance that received the report, and by every other instance once it reads
/// the table. A second delivery of the report adds nothing. An instance that starts with a price
/// list pricing the model lifts the refusal.
#[tokio::test(flavor = "multi_thread")]
async fn a_model_reported_without_a_price_is_refused_by_every_instance_until_it_is_priced() {
    let database = Database::migrated().await;
    let without = pricing(&["model-b"]);
    database
        .execute(&format!(
            "{}{}",
            checked_under(1, Some(without.version())),
            checked_under(2, Some(without.version()))
        ))
        .await;
    let receiving = Arc::new(Prices::new(without.clone(), false));
    let other = Arc::new(Prices::new(without.clone(), false));
    let metrics = Arc::new(Metrics::default());
    let receiver = Receiver {
        pool: database.pool.clone(),
        metrics: metrics.clone(),
        zone: Zone::utc(),
        prices: receiving.clone(),
    };
    assert_eq!(
        both_checks(&database, &receiving, "model-a").await,
        [None, None]
    );

    // Request 1 (model-a) is reported with tokens and no cost; request 2 with a cost.
    let reports = || {
        export(vec![
            with_tokens(record(Some(&id(1)), None), 11, 7),
            record(Some(&id(2)), Some("0.001")),
        ])
    };
    receiver
        .export(tonic::Request::new(reports()))
        .await
        .expect("acknowledged");
    let client = database.pool.get().await.expect("connection");
    let rows: Vec<(String, String, Option<String>)> = client
        .query(
            "SELECT model, request_id, price_version FROM unpriced_models",
            &[],
        )
        .await
        .expect("read")
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    assert_eq!(
        rows,
        vec![(
            "model-a".to_owned(),
            id(1),
            Some(without.version().to_owned())
        )]
    );
    let text = metrics.encode().expect("metrics");
    for line in [
        "companion_unpriced_model_reports_total{model=\"model-a\"} 1",
        "companion_unpriced_models 1",
    ] {
        assert!(text.contains(line), "{line} missing from\n{text}");
    }

    // The receiving instance refuses at once; the other once it reads the table.
    assert_eq!(
        both_checks(&database, &receiving, "model-a").await,
        refused()
    );
    assert_eq!(
        both_checks(&database, &other, "model-a").await,
        [None, None]
    );
    other
        .refresh(&database.pool, &Metrics::default())
        .await
        .expect("refreshed");
    assert_eq!(both_checks(&database, &other, "model-a").await, refused());
    // Another model is not affected.
    assert_eq!(
        both_checks(&database, &other, "model-b").await,
        [None, None]
    );
    // A refresh that keeps running reads it as well.
    let running = Arc::new(Prices::new(without.clone(), false));
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(running.clone().keep_refreshed(
        database.pool.clone(),
        Arc::new(Metrics::default()),
        async {
            let _ = stopped.await;
        },
    ));
    let mut seen = false;
    for _ in 0..50 {
        if both_checks(&database, &running, "model-a").await == refused() {
            seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(seen, "a running instance reads the refusal");
    stop.send(()).expect("running");
    task.await.expect("stops");

    // The same reports again: nothing new, and the charge stays single.
    receiver
        .export(tonic::Request::new(reports()))
        .await
        .expect("acknowledged");
    let counts: (i64, i64) = {
        let row = client
            .query_one(
                "SELECT (SELECT count(*) FROM unpriced_models), (SELECT count(*) FROM charges)",
                &[],
            )
            .await
            .expect("count");
        (row.get(0), row.get(1))
    };
    assert_eq!(counts, (1, 1));

    // Starting with a price list that prices model-a lifts the refusal.
    let with = Prices::new(pricing(&["model-a", "model-b"]), false);
    assert_eq!(
        with.lift_priced(&database.pool).await.expect("lifted"),
        vec!["model-a".to_owned()]
    );
    let with = Arc::new(with);
    with.refresh(&database.pool, &Metrics::default())
        .await
        .expect("refreshed");
    assert_eq!(both_checks(&database, &with, "model-a").await, [None, None]);
    // A list that does not price it lifts nothing.
    assert!(
        Prices::new(without, false)
            .lift_priced(&database.pool)
            .await
            .expect("nothing to lift")
            .is_empty()
    );
}

async fn unpriced_count(database: &Database) -> i64 {
    database
        .pool
        .get()
        .await
        .expect("connection")
        .query_one("SELECT count(*) FROM unpriced_models", &[])
        .await
        .expect("count")
        .get(0)
}

/// A report without a cost for a request checked under another price list, such as one queued
/// before the model was priced and delivered after its refusal was lifted, is counted but refuses
/// nothing; the same report for a request checked under the list in force refuses the model, and
/// only a changed list lifts that refusal.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_report_checked_under_an_earlier_price_list_refuses_nothing() {
    let database = Database::migrated().await;
    let earlier = pricing(&["model-b"]);
    let current = pricing(&["model-a", "model-b"]);
    database
        .execute(&format!(
            "{}{}",
            checked_under(1, Some(earlier.version())),
            checked_under(2, Some(current.version()))
        ))
        .await;
    let prices = Arc::new(Prices::new(current.clone(), false));
    let metrics = Arc::new(Metrics::default());
    let receiver = Receiver {
        pool: database.pool.clone(),
        metrics: metrics.clone(),
        zone: Zone::utc(),
        prices: prices.clone(),
    };
    receiver
        .export(tonic::Request::new(export(vec![with_tokens(
            record(Some(&id(1)), None),
            11,
            7,
        )])))
        .await
        .expect("acknowledged");
    assert_eq!(unpriced_count(&database).await, 0, "nothing recorded");
    assert_eq!(
        both_checks(&database, &prices, "model-a").await,
        [None, None]
    );
    let text = metrics.encode().expect("metrics");
    assert!(
        text.contains("companion_unpriced_model_reports_total{model=\"model-a\"} 1"),
        "counted: {text}"
    );

    // Under the list in force, the same kind of report refuses the model.
    receiver
        .export(tonic::Request::new(export(vec![with_tokens(
            record(Some(&id(2)), None),
            11,
            7,
        )])))
        .await
        .expect("acknowledged");
    assert_eq!(unpriced_count(&database).await, 1);
    assert_eq!(both_checks(&database, &prices, "model-a").await, refused());

    // This list names model-a, yet agentgateway had no price for it under this very list (as
    // when the list names it under another provider), so starting again with the same list
    // lifts nothing; a changed list that prices it does.
    let restarted = Arc::new(Prices::new(current, false));
    assert!(
        restarted
            .lift_priced(&database.pool)
            .await
            .expect("nothing to lift")
            .is_empty()
    );
    restarted
        .refresh(&database.pool, &Metrics::default())
        .await
        .expect("refreshed");
    assert_eq!(
        both_checks(&database, &restarted, "model-a").await,
        refused()
    );
    let changed = Prices::new(pricing(&["model-a", "model-c"]), false);
    assert_eq!(
        changed.lift_priced(&database.pool).await.expect("lifted"),
        vec!["model-a".to_owned()]
    );
}

/// In strict mode, a model the price list does not name is refused at both checks from its first
/// request; a model it names is allowed.
#[tokio::test(flavor = "multi_thread")]
async fn strict_mode_refuses_models_the_price_list_does_not_name_from_the_first_request() {
    let database = Database::migrated().await;
    let strict = Arc::new(Prices::new(pricing(&["model-a"]), true));
    assert_eq!(
        both_checks(&database, &strict, "model-a").await,
        [None, None]
    );
    assert_eq!(both_checks(&database, &strict, "model-b").await, refused());
    let lenient = Arc::new(Prices::new(pricing(&["model-a"]), false));
    assert_eq!(
        both_checks(&database, &lenient, "model-b").await,
        [None, None]
    );

    // The kind of price matters: model-a has token prices only, model-k a price per request
    // only. A KServe call needs a price per request, so model-a is refused on a KServe path,
    // where its inference could not be charged, and model-k on a chat path.
    let mixed = Arc::new(Prices::new(
        list(
            "[tokens.custom.model-a]\ninput = \"1\"\noutput = \"2\"\n\
              [inference.model-k]\nper_request = \"0.001\"\n",
        ),
        true,
    ));
    let server = Point::Server {
        label: "k-primary".to_owned(),
    };
    for point in [&Point::Gateway, &server] {
        for (path, model, expected) in [
            ("/v2/models/model-k/infer", "model-k", None),
            ("/v2/models/model-k/ready", "model-k", None),
            ("/v1/chat/completions", "model-a", None),
            ("/v2/models/model-a/infer", "model-a", REFUSED),
            ("/v1/chat/completions", "model-k", REFUSED),
        ] {
            assert_eq!(
                decide_on(&database, &mixed, point, path, model)
                    .await
                    .as_deref(),
                expected,
                "{point:?} {path} {model}"
            );
        }
    }
}

/// A transcription needs a per-audio-minute rate: a model without one is refused at both checks
/// from its first request, also without strict mode, because agentgateway reports a cost of zero
/// rather than no cost for audio it has no minute rate for. The same model's chat requests,
/// priced by tokens, are allowed.
#[tokio::test(flavor = "multi_thread")]
async fn a_transcription_without_a_minute_rate_is_refused_from_the_first_request() {
    let database = Database::migrated().await;
    let prices = Arc::new(Prices::new(
        list(
            "[tokens.custom.model-a]\ninput = \"1\"\noutput = \"2\"\n\
              [tokens.openai.whisper-1]\ninput = \"0\"\noutput = \"0\"\n\
              per_audio_minute = \"0.006\"\n",
        ),
        false,
    ));
    let server = Point::Server {
        label: "a-primary".to_owned(),
    };
    for point in [&Point::Gateway, &server] {
        for (path, model, expected) in [
            ("/v1/audio/transcriptions", "whisper-1", None),
            ("/v1/audio/transcriptions", "model-a", REFUSED),
            ("/v1/audio/transcriptions", "model-unknown", REFUSED),
            ("/v1/chat/completions", "model-a", None),
        ] {
            assert_eq!(
                decide_on(&database, &prices, point, path, model)
                    .await
                    .as_deref(),
                expected,
                "{point:?} {path} {model}"
            );
        }
    }
}

/// A model found without a price per request (a successful inference call) stays refused at
/// startup under a price list that gives it only token prices, and is lifted under one that
/// gives it a price per request; one found without a token price likewise needs a token price.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_is_lifted_only_by_the_kind_of_price_it_lacked() {
    let database = Database::migrated().await;
    database
        .execute(&format!(
            "INSERT INTO unpriced_models (model, price_kind, request_id, price_version) VALUES
                 ('model-k', 'per_request', '{}', 'sha256:old'),
                 ('model-a', 'tokens', '{}', 'sha256:old');",
            id(1),
            id(2),
        ))
        .await;
    let tokens_only = Prices::new(pricing(&["model-k"]), false);
    assert!(
        tokens_only
            .lift_priced(&database.pool)
            .await
            .expect("lifted")
            .is_empty()
    );
    let per_request = Prices::new(
        list("[inference.model-a]\nper_request = \"0.001\"\n"),
        false,
    );
    assert!(
        per_request
            .lift_priced(&database.pool)
            .await
            .expect("lifted")
            .is_empty()
    );
    let both = Prices::new(
        list(
            "[tokens.custom.model-a]\ninput = \"1\"\noutput = \"2\"\n\
              [inference.model-k]\nper_request = \"0.001\"\n",
        ),
        false,
    );
    assert_eq!(
        both.lift_priced(&database.pool).await.expect("lifted"),
        ["model-a", "model-k"]
    );
}

/// Every decision written through the audit log records the price list's version, alone or
/// together with others, unless it names one itself; and a charge records the version of its
/// request's last allowed server check.
#[tokio::test(flavor = "multi_thread")]
async fn decisions_and_charges_record_the_price_version() {
    let database = Database::migrated().await;
    let version = pricing(&["model-a"]).version().to_owned();
    let audit = AuditLog::start(
        writer_pool(database.url.parse().expect("url"), 1).expect("pool"),
        1,
        Arc::new(Metrics::default()),
    )
    .with_price_version(Some(&version));
    let decision = |point: &'static str| {
        let mut record = AuditRecord::new(SystemTime::now(), point, "/v1/chat/completions");
        record.request_id = Some(id(5));
        record.caller_kind = Some("token");
        record.user = Some("alice".to_owned());
        record.model = Some("model-a".to_owned());
        record.allowed = true;
        record.status = 200;
        record.reason = "allowed".to_owned();
        record
    };
    audit
        .record(decision("gateway"))
        .await
        .expect("gateway record written");
    let mut server = decision("server");
    server.server_label = Some("a-primary".to_owned());
    server.budget_ids = Some(Vec::new());
    audit
        .record_together(&[server])
        .await
        .expect("server record written");
    // A record that names a version keeps it.
    let mut named = decision("server");
    named.allowed = false;
    named.status = 429;
    named.price_version = Some("sha256:other".to_owned());
    audit.record(named).await.expect("written");

    let outcome = charge(
        &database.pool,
        &[Report {
            request_id: id(5),
            cost_nanos: 1_000,
            ..Report::default()
        }],
        &Zone::utc(),
    )
    .await
    .expect("charged");
    assert_eq!(outcome.charged, 1);
    let client = database.pool.get().await.expect("connection");
    let recorded: Vec<(String, Option<String>)> = client
        .query(
            "SELECT point, price_version FROM audit_log WHERE request_id = $1 ORDER BY id",
            &[&id(5)],
        )
        .await
        .expect("read")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(
        recorded,
        vec![
            ("gateway".to_owned(), Some(version.clone())),
            ("server".to_owned(), Some(version.clone())),
            ("server".to_owned(), Some("sha256:other".to_owned())),
        ]
    );
    let charged: Option<String> = client
        .query_one(
            "SELECT price_version FROM charges WHERE request_id = $1",
            &[&id(5)],
        )
        .await
        .expect("charged")
        .get(0);
    assert_eq!(charged, Some(version));
}
