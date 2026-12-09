//! The audit log, written with group commit.
//!
//! Every decision of the check service is recorded before it is returned, so the service never
//! answers an allow without a durable record. The record is the service's decision, not
//! necessarily what the caller received: if the gateway gives up waiting (its own timeout refuses
//! the request), the record still says what the service decided. What the caller received is in
//! agentgateway's access log, linked by the request id. Writing each record in its own transaction would make the audit log limit
//! throughput, because every commit waits for Postgres to flush its write-ahead log to disk. So
//! records are queued, and a few writer tasks each take everything queued so far and insert it in
//! one statement (one commit). Each check waits until the batch holding its record has committed,
//! so every reply still waits for its own record to be durable; the batches simply share the
//! flush. Under light load a batch holds one record and the delay is one commit; under heavy load
//! batches grow and the number of commits per second stays roughly constant. If Postgres refuses
//! a batch because of one record's data, the batch is written again record by record, so one bad
//! record refuses only its own check.
//!
//! This approach is meant to carry over to the companion service.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use deadpool_postgres::Pool;
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::Error;

/// The most records written in one statement.
const MAX_BATCH: usize = 2_000;

/// How many records may wait for a writer before checks wait to queue theirs. Checks give up
/// after their deadline anyway, so this only bounds memory.
const QUEUE_CAPACITY: usize = 20_000;

/// Batches slower than this are logged, to explain slow checks.
const SLOW_BATCH: Duration = Duration::from_millis(100);

/// Which check made a decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// The check before a backend is chosen; it hands out the request id.
    Route,
    /// The check before each server attempt.
    Backend,
}

impl Stage {
    pub fn name(self) -> &'static str {
        match self {
            Self::Route => "route",
            Self::Backend => "backend",
        }
    }
}

/// One decision.
#[derive(Clone, Debug)]
pub struct AuditRecord {
    pub recorded_at: SystemTime,
    pub request_id: String,
    pub stage: Stage,
    pub user: Option<String>,
    pub team: Option<String>,
    pub org: Option<String>,
    pub allowed: bool,
    pub reason: String,
    /// When the check read the budgets (see `store::BudgetRead`), if it did.
    pub budgets_read_from: Option<SystemTime>,
    pub budgets_read_until: Option<SystemTime>,
}

type Waiter = oneshot::Sender<Result<(), String>>;

/// The queue in front of the audit log writers.
#[derive(Clone)]
pub struct AuditLog {
    sender: mpsc::Sender<(AuditRecord, Waiter)>,
}

impl AuditLog {
    /// Starts `writers` writer tasks that insert queued records through `pool`.
    pub fn start(pool: Pool, writers: usize) -> Self {
        let (sender, receiver) = mpsc::channel(QUEUE_CAPACITY);
        let receiver = Arc::new(Mutex::new(receiver));
        for _ in 0..writers.max(1) {
            tokio::spawn(write_batches(pool.clone(), receiver.clone()));
        }
        Self { sender }
    }

    /// Queues `record` and returns once it is durable in Postgres. An error means the record may
    /// or may not have been written, and the decision must not be returned as an allow.
    pub async fn record(&self, record: AuditRecord) -> Result<(), Error> {
        let (waiter, done) = oneshot::channel();
        self.sender
            .send((record, waiter))
            .await
            .map_err(|_| "the audit log writers have stopped")?;
        match done.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error.into()),
            Err(_) => Err("an audit log writer stopped before reporting the outcome".into()),
        }
    }
}

/// Takes everything queued (up to [`MAX_BATCH`]), writes it in one statement, and tells each
/// waiting check the outcome. Runs until every sender is gone.
async fn write_batches(pool: Pool, receiver: Arc<Mutex<mpsc::Receiver<(AuditRecord, Waiter)>>>) {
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
        let records: Vec<&AuditRecord> = batch.iter().map(|(record, _)| record).collect();
        let outcomes = write(&pool, &records).await;
        if started.elapsed() > SLOW_BATCH {
            tracing::warn!(records = batch.len(), took = ?started.elapsed(), "slow audit batch");
        }
        for ((_, waiter), outcome) in batch.drain(..).zip(outcomes) {
            // The receiver is gone only if the gateway closed the call; the record stands as the
            // service's decision either way.
            let _ = waiter.send(outcome);
        }
    }
}

/// Writes `records` in one statement and returns each record's outcome.
///
/// If Postgres refuses the statement because of its data (for example a value it cannot store),
/// the records are written again one at a time, so only the checks whose own record is refused
/// are refused. Any other failure, such as a lost connection, refuses every check in the batch:
/// writing records one by one would not help, and the checks are waiting.
async fn write(pool: &Pool, records: &[&AuditRecord]) -> Vec<Result<(), String>> {
    match insert(pool, records).await {
        Ok(()) => vec![Ok(()); records.len()],
        Err(error) if records.len() > 1 && refused_for_its_data(&error) => {
            tracing::warn!(records = records.len(), %error, "audit batch refused; writing its records one by one");
            let mut outcomes = Vec::with_capacity(records.len());
            for record in records {
                let outcome = insert(pool, std::slice::from_ref(record)).await;
                if let Err(error) = &outcome {
                    tracing::warn!(%error, request_id = %record.request_id, "could not write an audit record");
                }
                outcomes.push(outcome.map_err(|error| error.to_string()));
            }
            outcomes
        }
        Err(error) => {
            tracing::warn!(records = records.len(), %error, "could not write audit records");
            vec![Err(error.to_string()); records.len()]
        }
    }
}

/// True when Postgres itself answered with an error, which for this insert means the data was
/// refused; false for connection and pool failures.
fn refused_for_its_data(error: &Error) -> bool {
    error
        .downcast_ref::<tokio_postgres::Error>()
        .is_some_and(|error| error.as_db_error().is_some())
}

async fn insert(pool: &Pool, batch: &[&AuditRecord]) -> Result<(), Error> {
    let mut recorded_at = Vec::with_capacity(batch.len());
    let mut request_ids = Vec::with_capacity(batch.len());
    let mut stages = Vec::with_capacity(batch.len());
    let mut users = Vec::with_capacity(batch.len());
    let mut teams = Vec::with_capacity(batch.len());
    let mut orgs = Vec::with_capacity(batch.len());
    let mut allowed = Vec::with_capacity(batch.len());
    let mut reasons = Vec::with_capacity(batch.len());
    let mut read_from = Vec::with_capacity(batch.len());
    let mut read_until = Vec::with_capacity(batch.len());
    for record in batch {
        read_from.push(record.budgets_read_from);
        read_until.push(record.budgets_read_until);
        recorded_at.push(record.recorded_at);
        request_ids.push(record.request_id.as_str());
        stages.push(record.stage.name());
        users.push(record.user.as_deref());
        teams.push(record.team.as_deref());
        orgs.push(record.org.as_deref());
        allowed.push(record.allowed);
        reasons.push(record.reason.as_str());
    }
    let client = pool.get().await?;
    let statement = client
        .prepare_cached(
            "INSERT INTO audit_log
                 (recorded_at, request_id, stage, user_id, team_id, org_id, allowed, reason,
                  budgets_read_from, budgets_read_until)
             SELECT * FROM unnest($1::timestamptz[], $2::text[], $3::text[], $4::text[],
                                  $5::text[], $6::text[], $7::bool[], $8::text[],
                                  $9::timestamptz[], $10::timestamptz[])",
        )
        .await?;
    client
        .execute(
            &statement,
            &[
                &recorded_at,
                &request_ids,
                &stages,
                &users,
                &teams,
                &orgs,
                &allowed,
                &reasons,
                &read_from,
                &read_until,
            ],
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_errors_reported_by_postgres_cause_a_record_by_record_retry() {
        let lost: Error = "connection closed".into();
        assert!(!refused_for_its_data(&lost));
    }
}
