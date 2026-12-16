//! The audit log, written with group commit: the audit stage of the check pipeline.
//!
//! Every decision is recorded before it is returned, so the service never answers an allow
//! without a durable record. The record is the service's decision, not necessarily what the
//! caller received: if the gateway gives up waiting (its own timeout refuses the request), the
//! record still says what the service decided. What the caller received is in agentgateway's
//! access log, linked by the request id.
//!
//! Writing each record in its own transaction would make the audit log limit throughput, because
//! every commit waits for Postgres to flush its write-ahead log to disk. So records are queued,
//! and a few writer tasks each take everything queued so far and insert it in one statement (one
//! commit). Each check waits until the batch holding its record has committed, so every answer
//! still waits for its own record to be durable; the batches share the flush. Under light load a
//! batch holds one record; under heavy load batches grow and the number of commits per second
//! stays roughly constant.
//!
//! When Postgres refuses a batch, what happens depends on why (see [`crate::db::is_data_error`]):
//!
//! - **A failure of the whole batch** (a lost connection, missing permission, a full disk, a
//!   server shutting down, or a statement that ran past its time limit): every check in the
//!   batch is refused at once, and readiness reports not ready until a write succeeds. Writing the records
//!   again one way or another would not help, and the checks are waiting.
//! - **A record's data** (a value Postgres cannot store or that breaks a constraint): the batch is
//!   split in two and each half written again, at the same time, splitting further only the
//!   halves that are refused. One bad record in a batch of `n` costs about `log2(n)` extra
//!   rounds of statements, and refuses only its own check.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use deadpool_postgres::Pool;
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::Error;
use crate::check::pipeline::{AuditRecord, AuditStage};
use crate::metrics::{AuditOutcome, Metrics};

/// The most records written in one statement.
pub const MAX_BATCH: usize = 2_000;

/// How many records may wait for a writer before checks wait to queue theirs. This only bounds
/// memory; the gateway's own timeout refuses checks that wait too long.
const QUEUE_CAPACITY: usize = 20_000;

/// Batches slower than this are logged, to explain slow checks.
const SLOW_BATCH: Duration = Duration::from_millis(100);

/// Where a check waits for its record's outcome.
pub type Waiter = oneshot::Sender<Result<(), String>>;

/// The outcome of each record of a batch, in order.
type Outcomes = Vec<Result<(), String>>;

/// A boxed future, so the splitting can call itself.
type Splitting<'a> = Pin<Box<dyn Future<Output = Outcomes> + Send + 'a>>;

/// The longest one audit statement may run, set as `statement_timeout` on the writers'
/// connections: far beyond a normal batch (milliseconds), and short enough that a stuck lock
/// refuses the waiting checks rather than letting them pile up past the gateway's timeout.
pub const STATEMENT_TIMEOUT_MILLISECONDS: u32 = 3_000;

/// Opens the pool the audit writers use: `writers` writers, each of which may run two statements
/// at once while it splits a batch, with [`STATEMENT_TIMEOUT_MILLISECONDS`] on every statement.
pub fn writer_pool(config: tokio_postgres::Config, writers: usize) -> Result<Pool, Error> {
    crate::db::pool_with_settings(
        config,
        writers.max(1) * 2,
        &[&format!(
            "statement_timeout={STATEMENT_TIMEOUT_MILLISECONDS}"
        )],
    )
}

/// Whether the audit writers can write: they fail while a whole batch fails (for example because
/// a statement ran into its time limit behind a lock), and recover once a write succeeds.
pub struct AuditHealth {
    pool: Pool,
    failing: AtomicBool,
}

impl AuditHealth {
    pub fn new(pool: Pool) -> Self {
        Self {
            pool,
            failing: AtomicBool::new(false),
        }
    }

    fn record(&self, written: bool) {
        self.failing.store(!written, Ordering::SeqCst);
    }

    /// `Ok` unless the last write failed as a whole. Then a trial insert, rolled back and given
    /// half a second, decides: without it, a service no longer sent checks (because it reports
    /// not ready) would never find out that writing works again.
    pub async fn check(&self) -> Result<(), &'static str> {
        if !self.failing.load(Ordering::SeqCst) {
            return Ok(());
        }
        let trial = async {
            let mut client = self.pool.get().await?;
            let transaction = client.transaction().await?;
            transaction
                .batch_execute(
                    "SET LOCAL statement_timeout = 500;
                     INSERT INTO audit_log (recorded_at, point, allowed, status, reason)
                     VALUES (now(), 'gateway', false, 0, 'readiness trial, rolled back')",
                )
                .await?;
            transaction.rollback().await?;
            Ok::<(), Error>(())
        };
        match trial.await {
            Ok(()) => {
                self.record(true);
                Ok(())
            }
            Err(_) => Err("audit records cannot be written"),
        }
    }
}

/// The queue in front of the audit log writers.
#[derive(Clone)]
pub struct AuditLog {
    sender: mpsc::Sender<(AuditRecord, Waiter)>,
    health: Arc<AuditHealth>,
    pool: Pool,
    metrics: Arc<Metrics>,
    /// The version of the price list in force, written into every record that does not name one.
    price_version: Option<Arc<str>>,
}

impl AuditLog {
    /// Starts `writers` writer tasks that insert queued records through `pool`, which should come
    /// from [`writer_pool`].
    pub fn start(pool: Pool, writers: usize, metrics: Arc<Metrics>) -> Self {
        let (sender, receiver) = mpsc::channel(QUEUE_CAPACITY);
        let receiver = Arc::new(Mutex::new(receiver));
        let health = Arc::new(AuditHealth::new(pool.clone()));
        for _ in 0..writers.max(1) {
            tokio::spawn(write_batches(
                pool.clone(),
                receiver.clone(),
                metrics.clone(),
                health.clone(),
            ));
        }
        Self {
            sender,
            health,
            pool,
            metrics,
            price_version: None,
        }
    }

    /// Writes `version`, the version of the price list in force, into every record that does not
    /// name one, so each decision can be traced to the prices that applied when it was made.
    pub fn with_price_version(mut self, version: Option<&str>) -> Self {
        self.price_version = version.map(Arc::from);
        self
    }

    /// `record` with the price list's version, unless it names one already.
    fn stamped(&self, mut record: AuditRecord) -> AuditRecord {
        if record.price_version.is_none() {
            record.price_version = self.price_version.as_deref().map(str::to_owned);
        }
        record
    }

    /// Whether the writers can write, for readiness.
    pub fn health(&self) -> Arc<AuditHealth> {
        self.health.clone()
    }
}

impl AuditLog {
    /// Writes `records` in one statement, so either all of them are durable or none is: for
    /// decisions that stand or fall together, such as the records of one model list. They skip
    /// the queue; such groups are rare, so they gain little from sharing a commit.
    pub async fn record_together(&self, records: &[AuditRecord]) -> Result<(), Error> {
        self.metrics.audit_statements.inc();
        let records: Vec<AuditRecord> = records
            .iter()
            .map(|record| self.stamped(record.clone()))
            .collect();
        let written = insert(&self.pool, &records).await;
        let count = records.len() as u64;
        match &written {
            Ok(()) => {
                self.health.record(true);
                self.metrics.count_audit(AuditOutcome::Written, count);
            }
            Err(error) => {
                if !crate::db::is_data_error(error) {
                    self.health.record(false);
                }
                self.metrics.count_audit(AuditOutcome::Failed, count);
            }
        }
        written
    }
}

impl AuditStage for AuditLog {
    /// Queues `record` and returns once it is durable in Postgres.
    async fn record(&self, record: AuditRecord) -> Result<(), Error> {
        let (waiter, done) = oneshot::channel();
        self.sender
            .send((self.stamped(record), waiter))
            .await
            .map_err(|_| "the audit log writers have stopped")?;
        match done.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error.into()),
            Err(_) => Err("an audit log writer stopped before reporting the outcome".into()),
        }
    }
}

/// Takes everything queued (up to [`MAX_BATCH`]), writes it, and tells each waiting check the
/// outcome. Runs until every sender is gone.
async fn write_batches(
    pool: Pool,
    receiver: Arc<Mutex<mpsc::Receiver<(AuditRecord, Waiter)>>>,
    metrics: Arc<Metrics>,
    health: Arc<AuditHealth>,
) {
    let mut batch = Vec::with_capacity(MAX_BATCH);
    loop {
        {
            // Only the writer holding the lock collects a batch; the others are writing theirs,
            // so a new batch forms while earlier ones commit.
            let mut receiver = receiver.lock().await;
            if receiver.recv_many(&mut batch, MAX_BATCH).await == 0 {
                return;
            }
        }
        let started = Instant::now();
        let (records, mut waiters): (Vec<AuditRecord>, Vec<Option<Waiter>>) = batch
            .drain(..)
            .map(|(record, waiter)| (record, Some(waiter)))
            .unzip();
        write_batch(&pool, &records, &mut waiters, &metrics, &health).await;
        let elapsed = started.elapsed();
        metrics.audit_batch_seconds.observe(elapsed.as_secs_f64());
        if elapsed > SLOW_BATCH {
            tracing::warn!(records = records.len(), took = ?elapsed, "slow audit batch");
        }
    }
}

/// Writes `records` as described in the module documentation, and returns each record's
/// outcome, in order.
///
/// Each record's outcome is also sent to its waiter, at the position of the same index in
/// `waiters`, as soon as it is known: when a batch is split, the records of a half that is
/// written do not wait for the rest of the splitting.
pub async fn write_batch(
    pool: &Pool,
    records: &[AuditRecord],
    waiters: &mut [Option<Waiter>],
    metrics: &Metrics,
    health: &AuditHealth,
) -> Outcomes {
    debug_assert!(waiters.is_empty() || waiters.len() == records.len());
    let outcomes = write_splitting(pool, records, waiters, metrics, health).await;
    let failed = outcomes.iter().filter(|outcome| outcome.is_err()).count() as u64;
    metrics.count_audit(AuditOutcome::Written, records.len() as u64 - failed);
    metrics.count_audit(AuditOutcome::Failed, failed);
    outcomes
}

/// Sends each outcome to its waiter, if there is one.
fn notify(waiters: &mut [Option<Waiter>], outcomes: &[Result<(), String>]) {
    for (waiter, outcome) in waiters.iter_mut().zip(outcomes) {
        if let Some(waiter) = waiter.take() {
            // The receiver is gone only if the gateway closed the call; the record stands as
            // the service's decision either way.
            let _ = waiter.send(outcome.clone());
        }
    }
}

fn write_splitting<'a>(
    pool: &'a Pool,
    records: &'a [AuditRecord],
    waiters: &'a mut [Option<Waiter>],
    metrics: &'a Metrics,
    health: &'a AuditHealth,
) -> Splitting<'a> {
    Box::pin(async move {
        metrics.audit_statements.inc();
        match insert(pool, records).await {
            Ok(()) => {
                health.record(true);
                let outcomes = vec![Ok(()); records.len()];
                notify(waiters, &outcomes);
                outcomes
            }
            Err(error) if crate::db::is_data_error(&error) && records.len() > 1 => {
                let middle = records.len() / 2;
                let (left, right) = records.split_at(middle);
                let (left_waiters, right_waiters) = if waiters.is_empty() {
                    (&mut [][..], &mut [][..])
                } else {
                    waiters.split_at_mut(middle)
                };
                let (mut left, right) = tokio::join!(
                    write_splitting(pool, left, left_waiters, metrics, health),
                    write_splitting(pool, right, right_waiters, metrics, health)
                );
                left.extend(right);
                left
            }
            Err(error) => {
                let description = crate::db::describe_any(&error);
                if crate::db::is_data_error(&error) {
                    tracing::warn!(
                        error = %description,
                        request_id = records[0].request_id.as_deref().unwrap_or("none"),
                        "Postgres refused an audit record's data"
                    );
                } else {
                    health.record(false);
                    tracing::warn!(
                        records = records.len(),
                        error = %description,
                        "could not write an audit batch"
                    );
                }
                let outcomes = vec![Err(description); records.len()];
                notify(waiters, &outcomes);
                outcomes
            }
        }
    })
}

async fn insert(pool: &Pool, batch: &[AuditRecord]) -> Result<(), Error> {
    let mut recorded_at = Vec::with_capacity(batch.len());
    let mut request_ids = Vec::with_capacity(batch.len());
    let mut points = Vec::with_capacity(batch.len());
    let mut labels = Vec::with_capacity(batch.len());
    let mut kinds = Vec::with_capacity(batch.len());
    let mut users = Vec::with_capacity(batch.len());
    let mut teams = Vec::with_capacity(batch.len());
    let mut orgs = Vec::with_capacity(batch.len());
    let mut models = Vec::with_capacity(batch.len());
    let mut image_rates = Vec::with_capacity(batch.len());
    let mut image_counts = Vec::with_capacity(batch.len());
    let mut audio_rates = Vec::with_capacity(batch.len());
    let mut characters = Vec::with_capacity(batch.len());
    let mut groups = Vec::with_capacity(batch.len());
    let mut allowed = Vec::with_capacity(batch.len());
    let mut statuses = Vec::with_capacity(batch.len());
    let mut reasons = Vec::with_capacity(batch.len());
    let mut policy_versions = Vec::with_capacity(batch.len());
    let mut policy_reasons = Vec::with_capacity(batch.len());
    let mut actions = Vec::with_capacity(batch.len());
    let mut roles = Vec::with_capacity(batch.len());
    let mut price_versions = Vec::with_capacity(batch.len());
    let mut budget_ids = Vec::with_capacity(batch.len());
    let mut tools = Vec::with_capacity(batch.len());
    for record in batch {
        tools.push(record.tool.as_deref());
        recorded_at.push(record.recorded_at);
        request_ids.push(record.request_id.as_deref());
        points.push(record.point);
        labels.push(record.server_label.as_deref());
        kinds.push(record.caller_kind);
        users.push(record.user.as_deref());
        teams.push(record.team.as_deref());
        orgs.push(record.org.as_deref());
        models.push(record.model.as_deref());
        characters.push(record.input_characters);
        audio_rates.push(record.audio_rate_nanos);
        image_rates.push(record.image_rate_nanos);
        image_counts.push(record.image_count);
        groups.push(record.model_group.as_deref());
        allowed.push(record.allowed);
        statuses.push(record.status);
        reasons.push(record.reason.as_str());
        policy_versions.push(record.policy_version.as_deref());
        policy_reasons.push(record.policy_reason.as_deref());
        actions.push(record.action);
        // Each record's roles go as one JSON text, because an array of arrays cannot be
        // unnested one record at a time.
        roles.push(
            record
                .roles
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
        );
        price_versions.push(record.price_version.as_deref());
        // Each record's budget ids go as one Postgres array literal, such as {3,5}, because an
        // array of arrays cannot be unnested one record at a time.
        budget_ids.push(record.budget_ids.as_ref().map(|ids| {
            let ids: Vec<String> = ids.iter().map(i64::to_string).collect();
            format!("{{{}}}", ids.join(","))
        }));
    }
    let client = pool.get().await?;
    let statement = client
        .prepare_cached(
            "INSERT INTO audit_log
                 (recorded_at, request_id, point, server_label, caller_kind, user_id, team_id,
                  org_id, model, model_group, allowed, status, reason, policy_version,
                  policy_reason, action, roles, price_version, budget_ids, tool, input_characters, audio_rate_nanos, image_rate_nanos, image_count)
             SELECT recorded_at, request_id, point, server_label, caller_kind, user_id, team_id,
                    org_id, model, model_group, allowed, status, reason, policy_version,
                    policy_reason, action, roles::jsonb, price_version, budget_ids::bigint[],
                    tool, input_characters, audio_rate_nanos, image_rate_nanos, image_count
             FROM unnest($1::timestamptz[], $2::text[], $3::text[], $4::text[],
                         $5::text[], $6::text[], $7::text[], $8::text[], $9::text[],
                         $10::text[], $11::bool[], $12::int2[], $13::text[],
                         $14::text[], $15::text[], $16::text[], $17::text[], $18::text[],
                         $19::text[], $20::text[], $21::bigint[], $22::bigint[], $23::bigint[], $24::bigint[])
                  AS batch (recorded_at, request_id, point, server_label, caller_kind, user_id,
                            team_id, org_id, model, model_group, allowed, status, reason,
                            policy_version, policy_reason, action, roles, price_version,
                            budget_ids, tool, input_characters, audio_rate_nanos, image_rate_nanos, image_count)",
        )
        .await?;
    client
        .execute(
            &statement,
            &[
                &recorded_at,
                &request_ids,
                &points,
                &labels,
                &kinds,
                &users,
                &teams,
                &orgs,
                &models,
                &groups,
                &allowed,
                &statuses,
                &reasons,
                &policy_versions,
                &policy_reasons,
                &actions,
                &roles,
                &price_versions,
                &budget_ids,
                &tools,
                &characters,
                &audio_rates,
                &image_rates,
                &image_counts,
            ],
        )
        .await?;
    Ok(())
}
