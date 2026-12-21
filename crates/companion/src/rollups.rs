//! Spending roll-ups, and how long spending data is kept.
//!
//! # Roll-ups
//!
//! Every charge queues its request in `rollup_queue` in the charge's own transaction (see
//! [`crate::ledger::charge`]). Every instance runs [`roll_up`] every [`ROLL_UP_INTERVAL`]: in one
//! transaction it takes up to [`ROLL_UP_BATCH`] queued requests with `FOR UPDATE SKIP LOCKED`,
//! adds each request's cost, its count, and its priced and unpriced quantities by usage kind into
//! the hour, day, week and month rows of `spend_rollups` for the period in which the request
//! started, and removes them from the queue. So two instances share the work without either
//! adding a request twice, and a batch that fails (a stop, a lost connection) is rolled back
//! whole for the next run. Periods follow the budgets' time zone and the same rules as budget
//! periods ([`crate::period::Period::start`]), weeks starting on Monday. The period comes from
//! the time the gateway check allowed the request, so a usage report that arrives late still
//! counts in the period of its request.
//!
//! Every level is filled from the charges themselves, never from another level, and holds sums
//! and counts only, so each level's totals equal the ledger's exactly, and removing charges never
//! changes a roll-up.
//!
//! # Retention
//!
//! Every instance tries [`apply_retention`] every [`RETENTION_INTERVAL`]; only the one holding
//! [`RETENTION_LOCK`] for a batch removes it. It removes, in batches of [`RETENTION_BATCH`]:
//! request detail (charges with their items and unpriced usage) and hour rows older than the
//! detail window; day, week and month rows whose period ended longer ago than their level is
//! kept. A charge still queued for the roll-ups is never removed. Budget running totals and the
//! audit log keep their own rules.

use std::time::Duration;

use deadpool_postgres::Pool;
use serde::Deserialize;
use tokio_postgres::types::ToSql;

use crate::Error;
use crate::period::{Period, Zone};

/// How often each instance adds queued charges to the roll-ups.
pub const ROLL_UP_INTERVAL: Duration = Duration::from_secs(2);

/// The most queued charges one roll-up transaction takes.
pub const ROLL_UP_BATCH: i64 = 10_000;

/// How often each instance tries to remove expired spending data.
pub const RETENTION_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// The most rows of one kind one retention transaction removes.
pub const RETENTION_BATCH: i64 = 10_000;

/// The key of the transaction advisory lock held while removing expired spending data:
/// "agwplus4" in ASCII.
pub const RETENTION_LOCK: i64 = 0x6167_7770_6c75_7334;

/// The shortest request detail window accepted, in days: the detail must outlast the longest
/// delay of a usage report so users can inspect the requests behind recent totals.
pub const MIN_DETAIL_DAYS: u32 = 2;

/// The longest any level may be kept, in months (a hundred years), so every duration fits the
/// database's intervals.
const MAX_MONTHS: u32 = 1_200;

/// How long spending data is kept at each level of detail (`[retention]` in the settings).
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RetentionSettings {
    /// Request detail (charges, their items and unpriced usage) and hour totals, in days.
    #[serde(default = "default_detail_days")]
    pub detail_days: u32,
    /// Day totals, in months.
    #[serde(default = "default_daily_months")]
    pub daily_months: u32,
    /// Week totals, in months.
    #[serde(default = "default_weekly_months")]
    pub weekly_months: u32,
    /// Month totals, in months.
    #[serde(default = "default_monthly_months")]
    pub monthly_months: u32,
}

fn default_detail_days() -> u32 {
    7
}

fn default_daily_months() -> u32 {
    14
}

fn default_weekly_months() -> u32 {
    27
}

fn default_monthly_months() -> u32 {
    38
}

impl Default for RetentionSettings {
    fn default() -> Self {
        Self {
            detail_days: default_detail_days(),
            daily_months: default_daily_months(),
            weekly_months: default_weekly_months(),
            monthly_months: default_monthly_months(),
        }
    }
}

impl RetentionSettings {
    /// Refuses a detail window under [`MIN_DETAIL_DAYS`], and durations that are zero or longer
    /// than a hundred years.
    pub fn check(&self) -> Result<(), Error> {
        if !(MIN_DETAIL_DAYS..=MAX_MONTHS * 31).contains(&self.detail_days) {
            return Err(format!(
                "retention.detail_days must be at least {MIN_DETAIL_DAYS}, longer than the \
                 longest delay of a usage report, and at most {}",
                MAX_MONTHS * 31
            )
            .into());
        }
        for (name, months) in [
            ("daily_months", self.daily_months),
            ("weekly_months", self.weekly_months),
            ("monthly_months", self.monthly_months),
        ] {
            if !(1..=MAX_MONTHS).contains(&months) {
                return Err(format!("retention.{name} must be from 1 to {MAX_MONTHS}").into());
            }
        }
        Ok(())
    }
}

/// The periods each queued charge counts in: the start of its hour, day, week and month.
const LEVELS: [Period; 4] = [Period::Hour, Period::Day, Period::Week, Period::Month];

/// Adds the queued charges `$1`, whose periods start at `$2` (hours), `$3` (days), `$4` (weeks)
/// and `$5` (months), in seconds since 1970, to their roll-up rows. Rows are written in key
/// order, so two batches that add to the same rows lock them in the same order and cannot
/// deadlock.
const ROLL_UP_ADD: &str = "WITH batch AS (
         SELECT * FROM unnest($1::text[], $2::bigint[], $3::bigint[], $4::bigint[], $5::bigint[])
              AS b(request_id, hour, day, week, month)
     ), detail AS (
         SELECT b.hour, b.day, b.week, b.month, c.user_id, c.team_id, c.org_id, c.model,
                c.route_id, c.model_group, c.cost_nanos,
                coalesce((SELECT jsonb_object_agg(i.part, i.quantity) FROM charge_items i
                          WHERE i.request_id = c.request_id), '{}') AS priced,
                coalesce((SELECT jsonb_object_agg(u.usage_kind, u.quantity) FROM unpriced_usage u
                          WHERE u.request_id = c.request_id), '{}') AS unpriced
         FROM batch b JOIN charges c ON c.request_id = b.request_id
     ), leveled AS (
         SELECT l.level, to_timestamp(l.start) AS period_start, d.*
         FROM detail d
         CROSS JOIN LATERAL (VALUES ('hour', d.hour), ('day', d.day), ('week', d.week),
                                    ('month', d.month)) AS l(level, start)
     )
     INSERT INTO spend_rollups (level, period_start, team_id, user_id, org_id, model, route_id,
                                model_group, cost_nanos, requests, priced, unpriced)
     SELECT level, period_start, team_id, user_id, org_id, model, route_id, model_group,
            sum(cost_nanos)::bigint, count(*), spend_quantities_sum(priced),
            spend_quantities_sum(unpriced)
     FROM leveled
     GROUP BY level, period_start, team_id, user_id, org_id, model, route_id, model_group
     ORDER BY level, period_start, team_id, user_id, org_id, model, route_id, model_group
     ON CONFLICT ON CONSTRAINT spend_rollups_key DO UPDATE SET
         cost_nanos = spend_rollups.cost_nanos + excluded.cost_nanos,
         requests = spend_rollups.requests + excluded.requests,
         priced = spend_quantities_add(spend_rollups.priced, excluded.priced),
         unpriced = spend_quantities_add(spend_rollups.unpriced, excluded.unpriced)";

/// Adds one batch of queued charges to the roll-ups (see the module documentation); returns how
/// many charges it added. Charges another instance is adding at the same moment are skipped, not
/// waited for.
pub async fn roll_up(pool: &Pool, zone: &Zone) -> Result<u64, Error> {
    let mut client = pool.get().await?;
    let transaction = client.transaction().await?;
    let take = transaction
        .prepare_cached(
            "SELECT q.request_id, floor(extract(epoch FROM c.started_at))::bigint
             FROM rollup_queue q JOIN charges c ON c.request_id = q.request_id
             ORDER BY q.request_id
             LIMIT $1
             FOR UPDATE OF q SKIP LOCKED",
        )
        .await?;
    let rows = transaction.query(&take, &[&ROLL_UP_BATCH]).await?;
    if rows.is_empty() {
        return Ok(0);
    }
    let mut ids = Vec::with_capacity(rows.len());
    let mut starts: [Vec<i64>; 4] = Default::default();
    for row in &rows {
        let started: i64 = row.try_get(1)?;
        ids.push(row.try_get::<_, String>(0)?);
        for (level, period) in LEVELS.into_iter().enumerate() {
            starts[level].push(period.start(started, zone)?);
        }
    }
    let add = transaction.prepare_cached(ROLL_UP_ADD).await?;
    let [hours, days, weeks, months] = &starts;
    let parameters: [&(dyn ToSql + Sync); 5] = [&ids, hours, days, weeks, months];
    transaction.execute(&add, &parameters).await?;
    transaction
        .execute(
            "DELETE FROM rollup_queue WHERE request_id = ANY($1::text[])",
            &[&ids],
        )
        .await?;
    transaction.commit().await?;
    Ok(ids.len() as u64)
}

/// Adds queued charges to the roll-ups every [`ROLL_UP_INTERVAL`] until `stop`, batch after
/// batch while full batches remain. A failed batch is logged and tried again at the next run.
pub async fn keep_rolling_up(pool: Pool, zone: Zone, stop: impl std::future::Future<Output = ()>) {
    let mut ticks = tokio::time::interval(ROLL_UP_INTERVAL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tokio::pin!(stop);
    loop {
        tokio::select! {
            biased;
            () = &mut stop => return,
            _ = ticks.tick() => {}
        }
        loop {
            match roll_up(&pool, &zone).await {
                Ok(added) if added as i64 == ROLL_UP_BATCH => continue,
                Ok(_) => break,
                Err(error) => {
                    tracing::warn!(
                        error = %crate::db::describe_any(&error),
                        "could not add charges to the spending roll-ups this time; they stay \
                         queued for the next run"
                    );
                    break;
                }
            }
        }
    }
}

/// What one [`apply_retention`] removed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Removed {
    /// Charges removed, with their items and unpriced usage.
    pub charges: u64,
    /// Roll-up rows removed, of every level.
    pub rollups: u64,
    /// Whether another instance held [`RETENTION_LOCK`], so this one stopped.
    pub left_to_another_instance: bool,
}

/// Removes the charges older than the detail window that are no longer queued, at most `limit`
/// of them, with their items and unpriced usage, in `transaction`. Returns how many it removed.
async fn remove_detail(
    transaction: &deadpool_postgres::Transaction<'_>,
    detail_days: i32,
    limit: i64,
) -> Result<u64, Error> {
    let ids: Vec<String> = transaction
        .query(
            "SELECT c.request_id FROM charges c
             WHERE c.started_at < now() - make_interval(days => $1)
               AND NOT EXISTS (SELECT FROM rollup_queue q WHERE q.request_id = c.request_id)
             ORDER BY c.started_at
             LIMIT $2
             FOR UPDATE OF c SKIP LOCKED",
            &[&detail_days, &limit],
        )
        .await?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?;
    if ids.is_empty() {
        return Ok(0);
    }
    for statement in [
        // Charges already present when this version started predate the insert trigger.
        "INSERT INTO charged_allows SELECT id FROM audit_log
         WHERE request_id = ANY($1::text[]) AND point = 'gateway' AND allowed
         ON CONFLICT DO NOTHING",
        "DELETE FROM charge_items WHERE request_id = ANY($1::text[])",
        "DELETE FROM unpriced_usage WHERE request_id = ANY($1::text[])",
        "DELETE FROM charges WHERE request_id = ANY($1::text[])",
    ] {
        transaction.execute(statement, &[&ids]).await?;
    }
    Ok(ids.len() as u64)
}

/// Removes at most `limit` roll-up rows of `level` whose period ended more than `months` and
/// `days` ago, in `transaction`. Returns how many it removed.
async fn remove_rollups(
    transaction: &deadpool_postgres::Transaction<'_>,
    level: &str,
    months: i32,
    days: i32,
    zone: &Zone,
    limit: i64,
) -> Result<u64, Error> {
    Ok(transaction
        .execute(
            "DELETE FROM spend_rollups WHERE ctid = ANY(ARRAY(
                 SELECT ctid FROM spend_rollups
                 WHERE level = $1
                   AND period_start < CASE $1 WHEN 'hour'
                       THEN now() - make_interval(days => $3) - interval '1 hour'
                       ELSE date_trunc($1, (now() AT TIME ZONE $5) - make_interval(months => $2))
                            AT TIME ZONE $5 END
                 LIMIT $4
             ))",
            &[&level, &months, &days, &limit, &zone.name()],
        )
        .await?)
}

/// Removes expired spending data (see the module documentation), batch after batch, each batch
/// in a transaction of its own that first tries [`RETENTION_LOCK`]; stops when nothing expired is
/// left, or when another instance holds the lock.
pub async fn apply_retention(
    pool: &Pool,
    settings: &RetentionSettings,
    zone: &Zone,
) -> Result<Removed, Error> {
    let detail_days = i32::try_from(settings.detail_days)?;
    let levels = [
        ("hour", 0, detail_days),
        ("day", i32::try_from(settings.daily_months)?, 0),
        ("week", i32::try_from(settings.weekly_months)?, 0),
        ("month", i32::try_from(settings.monthly_months)?, 0),
    ];
    let mut removed = Removed::default();
    let mut client = pool.get().await?;
    // Detail first, then each level of roll-ups.
    for step in 0..=levels.len() {
        loop {
            let transaction = client.transaction().await?;
            let locked: bool = transaction
                .query_one("SELECT pg_try_advisory_xact_lock($1)", &[&RETENTION_LOCK])
                .await?
                .try_get(0)?;
            if !locked {
                removed.left_to_another_instance = true;
                return Ok(removed);
            }
            let count = match step {
                0 => {
                    let count = remove_detail(&transaction, detail_days, RETENTION_BATCH).await?;
                    removed.charges += count;
                    count
                }
                _ => {
                    let (level, months, days) = levels[step - 1];
                    let count =
                        remove_rollups(&transaction, level, months, days, zone, RETENTION_BATCH)
                            .await?;
                    removed.rollups += count;
                    count
                }
            };
            transaction.commit().await?;
            if (count as i64) < RETENTION_BATCH {
                break;
            }
        }
    }
    Ok(removed)
}

/// Removes expired spending data every [`RETENTION_INTERVAL`] until `stop`, starting a minute
/// after startup. A failed run is logged and tried again at the next one.
pub async fn keep_applying_retention(
    pool: Pool,
    settings: RetentionSettings,
    zone: Zone,
    stop: impl std::future::Future<Output = ()>,
) {
    let start = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut ticks = tokio::time::interval_at(start, RETENTION_INTERVAL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tokio::pin!(stop);
    loop {
        tokio::select! {
            biased;
            () = &mut stop => return,
            _ = ticks.tick() => {}
        }
        match apply_retention(&pool, &settings, &zone).await {
            Ok(removed) if removed.charges > 0 || removed.rollups > 0 => tracing::info!(
                charges = removed.charges,
                rollup_rows = removed.rollups,
                "removed spending data past its retention"
            ),
            Ok(_) => {}
            Err(error) => tracing::warn!(
                error = %crate::db::describe_any(&error),
                "could not remove spending data past its retention this time"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_follow_the_specification_and_short_windows_are_refused() {
        let defaults = RetentionSettings::default();
        assert_eq!(
            (
                defaults.detail_days,
                defaults.daily_months,
                defaults.weekly_months,
                defaults.monthly_months
            ),
            (7, 14, 27, 38)
        );
        defaults.check().expect("the defaults are valid");
        let with = |detail_days, daily_months| RetentionSettings {
            detail_days,
            daily_months,
            ..defaults
        };
        assert!(with(1, 14).check().is_err());
        assert!(with(2, 14).check().is_ok());
        assert!(with(7, 0).check().is_err());
        assert!(with(7, MAX_MONTHS + 1).check().is_err());
    }
}
