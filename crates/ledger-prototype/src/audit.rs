//! The audit log, written with group commit.
//!
//! Every decision is recorded before it is returned, so a caller is never allowed without a
//! durable record. Writing each record in its own transaction would make the audit log limit
//! throughput, because every commit waits for Postgres to flush its write-ahead log to disk. So
//! records are queued, and a few writer tasks each take everything queued so far and insert it in
//! one statement (one commit). Each check waits until the batch holding its record has committed,
//! so every reply still waits for its own record to be durable; the batches simply share the
//! flush. Under light load a batch holds one record and the delay is one commit; under heavy load
//! batches grow and the number of commits per second stays roughly constant. If Postgres refuses
//! a batch because of one record's data, the batch is written again record by record, so one bad
//! record refuses only its own check.
//!
//! A check that gives up (it ran out of time or failed) answers 503 although it may already have
//! queued an allow record. Each queued record therefore carries a [`Ticket`]: if the check gives
//! up before a writer takes the record, the writer writes it as a refusal; if a writer already
//! took it, the check queues a refusal record for the same request that is retried until it is
//! written (see [`AuditLog::record_until_written`]). Either way the durable trail ends with the
//! refusal the caller received.
//!
//! This approach is meant to carry over to the companion service.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant, SystemTime};

use deadpool_postgres::Pool;
use tokio::sync::{Mutex, Semaphore, mpsc, oneshot};

use crate::Error;
use crate::health::Health;

/// The most records written in one statement.
const MAX_BATCH: usize = 2_000;

/// How many records may wait for a writer before checks wait to queue theirs. Checks give up
/// after their deadline anyway, so this only bounds memory.
const QUEUE_CAPACITY: usize = 20_000;

/// Batches slower than this are logged, to explain slow checks.
const SLOW_BATCH: Duration = Duration::from_millis(100);

/// How many refusal records may be waiting to be retried at once. More than this means Postgres
/// has been failing for a while; the service then stops being ready.
const MAX_PENDING_REFUSALS: usize = 10_000;

/// How long a refusal record is retried, and how long to wait between attempts.
const REFUSAL_RETRY_FOR: Duration = Duration::from_secs(600);
const REFUSAL_RETRY_EVERY: Duration = Duration::from_secs(1);

const UNQUEUED: u8 = 0;
const QUEUED: u8 = 1;
const TAKEN: u8 = 2;
const CANCELLED: u8 = 3;

/// Shared by a check and the audit writer: whether the check's record was taken for writing, or
/// the check gave up first.
#[derive(Clone, Debug, Default)]
pub struct Ticket(Arc<AtomicU8>);

/// What giving up on a check means for its record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cancelled {
    /// Nothing was queued, so nothing was written.
    NothingQueued,
    /// The record was queued but not yet taken; the writer will write it as a refusal.
    WillBeWrittenAsRefusal,
    /// A writer had already taken the record, which may be committed as it was decided. A
    /// refusal record must follow it.
    AlreadyTaken,
}

impl Ticket {
    fn mark_queued(&self) {
        let _ = self
            .0
            .compare_exchange(UNQUEUED, QUEUED, Ordering::SeqCst, Ordering::SeqCst);
    }

    /// Called by a writer before writing: true to write the record as decided, false if the
    /// check gave up first, so the record must be written as a refusal.
    fn take(&self) -> bool {
        match self
            .0
            .compare_exchange(QUEUED, TAKEN, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => true,
            // Records written without a ticket of their own are never cancelled.
            Err(state) => state != CANCELLED,
        }
    }

    /// Called by a check that answers with a refusal after all.
    pub fn cancel(&self) -> Cancelled {
        let mut state = self.0.load(Ordering::SeqCst);
        loop {
            let outcome = match state {
                UNQUEUED => Cancelled::NothingQueued,
                QUEUED => Cancelled::WillBeWrittenAsRefusal,
                CANCELLED => return Cancelled::NothingQueued,
                _ => return Cancelled::AlreadyTaken,
            };
            match self
                .0
                .compare_exchange(state, CANCELLED, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return outcome,
                Err(current) => state = current,
            }
        }
    }
}

/// The record a writer writes for a queued record: as decided, or as a refusal if its check gave
/// up before the record was taken.
fn as_written(record: &mut AuditRecord, ticket: &Ticket) {
    if !ticket.take() {
        record.allowed = false;
        record.reason = format!(
            "refused: the check gave up before this record was written (decided: {})",
            record.reason
        );
    }
}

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
type Queued = (AuditRecord, Ticket, Waiter);

/// The queue in front of the audit log writers.
#[derive(Clone)]
pub struct AuditLog {
    sender: mpsc::Sender<Queued>,
    pending_refusals: Arc<Semaphore>,
    health: Arc<Health>,
}

impl AuditLog {
    /// Starts `writers` writer tasks that insert queued records through `pool`.
    pub fn start(pool: Pool, writers: usize, health: Arc<Health>) -> Self {
        let (sender, receiver) = mpsc::channel(QUEUE_CAPACITY);
        let receiver = Arc::new(Mutex::new(receiver));
        for _ in 0..writers.max(1) {
            tokio::spawn(write_batches(pool.clone(), receiver.clone()));
        }
        Self {
            sender,
            pending_refusals: Arc::new(Semaphore::new(MAX_PENDING_REFUSALS)),
            health,
        }
    }

    /// Queues `record` and returns once it is durable in Postgres. An error means the record may
    /// or may not have been written, and the decision must not be returned as an allow.
    pub async fn record(&self, record: AuditRecord) -> Result<(), Error> {
        self.record_with(record, &Ticket::default()).await
    }

    /// Like [`AuditLog::record`], with a ticket through which the check can give up later.
    pub async fn record_with(&self, record: AuditRecord, ticket: &Ticket) -> Result<(), Error> {
        let (waiter, done) = oneshot::channel();
        ticket.mark_queued();
        self.sender
            .send((record, ticket.clone(), waiter))
            .await
            .map_err(|_| "the audit log writers have stopped")?;
        match done.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error.into()),
            Err(_) => Err("an audit log writer stopped before reporting the outcome".into()),
        }
    }

    /// Writes `record` in the background, retrying until it is written. Used for the refusal that
    /// must follow an allow record already taken for writing. If too many are waiting, or one
    /// cannot be written for [`REFUSAL_RETRY_FOR`], the service stops being ready.
    pub fn record_until_written(&self, record: AuditRecord) {
        let Ok(permit) = self.pending_refusals.clone().try_acquire_owned() else {
            self.health.mark_failed(format!(
                "too many refusal records waiting to be written; lost one for request {}",
                record.request_id
            ));
            return;
        };
        let audit = self.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let started = Instant::now();
            loop {
                match audit.record(record.clone()).await {
                    Ok(()) => return,
                    Err(error) if started.elapsed() >= REFUSAL_RETRY_FOR => {
                        audit.health.mark_failed(format!(
                            "could not record the refusal of request {}: {error}",
                            record.request_id
                        ));
                        return;
                    }
                    Err(error) => {
                        tracing::warn!(%error, request_id = %record.request_id, "retrying a refusal record");
                        tokio::time::sleep(REFUSAL_RETRY_EVERY).await;
                    }
                }
            }
        });
    }
}

/// Takes everything queued (up to [`MAX_BATCH`]), writes it in one statement, and tells each
/// waiting check the outcome. Runs until every sender is gone.
async fn write_batches(pool: Pool, receiver: Arc<Mutex<mpsc::Receiver<Queued>>>) {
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
        for (record, ticket, _) in &mut batch {
            as_written(record, ticket);
        }
        let records: Vec<&AuditRecord> = batch.iter().map(|(record, _, _)| record).collect();
        let outcomes = write(&pool, &records).await;
        if started.elapsed() > SLOW_BATCH {
            tracing::warn!(records = batch.len(), took = ?started.elapsed(), "slow audit batch");
        }
        for ((_, _, waiter), outcome) in batch.drain(..).zip(outcomes) {
            // A check that gave up waiting has dropped its receiver; its record's fate no longer
            // changes its answer, which was a refusal.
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

    fn allow() -> AuditRecord {
        AuditRecord {
            recorded_at: SystemTime::UNIX_EPOCH,
            request_id: "0123456789abcdef0123456789abcdef".to_owned(),
            stage: Stage::Backend,
            user: Some("alice".to_owned()),
            team: Some("blue".to_owned()),
            org: Some("acme".to_owned()),
            allowed: true,
            reason: "6 budgets have money left".to_owned(),
            budgets_read_from: None,
            budgets_read_until: None,
        }
    }

    #[test]
    fn a_check_that_gives_up_before_its_record_is_taken_gets_a_refusal_written() {
        let ticket = Ticket::default();
        ticket.mark_queued();
        assert_eq!(ticket.cancel(), Cancelled::WillBeWrittenAsRefusal);
        let mut record = allow();
        as_written(&mut record, &ticket);
        assert!(!record.allowed);
        assert!(record.reason.starts_with("refused"), "{}", record.reason);
    }

    #[test]
    fn a_check_that_gives_up_after_its_record_is_taken_needs_a_follow_up_refusal() {
        let ticket = Ticket::default();
        ticket.mark_queued();
        let mut record = allow();
        as_written(&mut record, &ticket);
        assert!(record.allowed, "written as decided");
        assert_eq!(ticket.cancel(), Cancelled::AlreadyTaken);
    }

    #[test]
    fn giving_up_before_anything_was_queued_leaves_nothing_to_write() {
        let ticket = Ticket::default();
        assert_eq!(ticket.cancel(), Cancelled::NothingQueued);
        // A record queued later with the same ticket (which a check does not do) is still never
        // written as an allow.
        let mut record = allow();
        as_written(&mut record, &ticket);
        assert!(!record.allowed);
    }

    #[test]
    fn records_without_a_ticket_of_their_own_are_written_as_decided() {
        let ticket = Ticket::default();
        ticket.mark_queued();
        let mut record = allow();
        as_written(&mut record, &ticket);
        assert!(record.allowed);
    }

    #[test]
    fn only_errors_reported_by_postgres_cause_a_record_by_record_retry() {
        let lost: Error = "connection closed".into();
        assert!(!refused_for_its_data(&lost));
    }
}
