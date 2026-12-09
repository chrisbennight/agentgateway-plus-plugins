//! The Postgres queries of the ledger: reading the budgets that apply to a request, and charging
//! the cost of finished requests.
//!
//! The schema and these queries are meant to carry over to the companion service.

use std::collections::{BTreeMap, HashMap};
use std::time::SystemTime;

use deadpool_postgres::Pool;
use tokio_postgres::types::ToSql;

use crate::Error;
use crate::period::Period;

/// The schema, applied at startup. Every statement is safe to run again.
pub const SCHEMA: &str = include_str!("schema.sql");

/// Who a request is charged to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    /// The caller, as `issuer#subject`.
    pub user: String,
    pub team: String,
    pub org: String,
}

/// The kind of owner a budget belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OwnerKind {
    User,
    Team,
    Org,
}

impl OwnerKind {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "user" => Some(Self::User),
            "team" => Some(Self::Team),
            "org" => Some(Self::Org),
            _ => None,
        }
    }

    /// The name stored in the database and shown to callers.
    pub fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Team => "team",
            Self::Org => "organization",
        }
    }
}

/// A budget and what has been spent against it in the current period.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetState {
    pub id: i64,
    pub owner_kind: OwnerKind,
    pub owner_id: String,
    pub period: Period,
    pub limit_nanos: i64,
    /// The start of the current period, in seconds since the epoch.
    pub period_start: i64,
    /// What has been charged so far in the current period.
    pub spent_nanos: i64,
}

impl BudgetState {
    /// True when nothing is left to spend in the current period.
    pub fn used_up(&self) -> bool {
        self.spent_nanos >= self.limit_nanos
    }

    /// When the current period ends and spending starts again from zero.
    pub fn resets_at(&self) -> i64 {
        self.period.end(self.period_start)
    }
}

/// Reads every budget of the user, their team, and their organization, with what has been spent
/// in the period that contains `now` (seconds since the epoch). One query.
///
/// For each budget it reads only the latest period row that starts no later than `now`. If that
/// row is for an earlier period, the current period has had no charges yet, so its spending is
/// zero; no period arithmetic is needed in SQL. Rows starting after `now` are ignored, so an
/// instance whose clock runs ahead and charges the next period early cannot hide this period's
/// spending.
pub async fn budgets_for(pool: &Pool, identity: &Identity, now: i64) -> Result<BudgetRead, Error> {
    let client = pool.get().await?;
    let statement = client
        .prepare_cached(
            "SELECT b.id, b.owner_kind, b.owner_id, b.period_kind, b.period_seconds,
                    floor(extract(epoch FROM b.period_anchor))::bigint, b.limit_nanos,
                    floor(extract(epoch FROM u.period_start))::bigint, u.spent_nanos,
                    statement_timestamp(), clock_timestamp()
             FROM budgets b
             LEFT JOIN LATERAL (
                 SELECT period_start, spent_nanos FROM budget_usage
                 WHERE budget_id = b.id AND period_start <= to_timestamp($4)
                 ORDER BY period_start DESC LIMIT 1
             ) u ON true
             WHERE (b.owner_kind = 'user' AND b.owner_id = $1)
                OR (b.owner_kind = 'team' AND b.owner_id = $2)
                OR (b.owner_kind = 'org' AND b.owner_id = $3)",
        )
        .await?;
    let rows = client
        .query(
            &statement,
            &[&identity.user, &identity.team, &identity.org, &(now as f64)],
        )
        .await?;
    let mut read = BudgetRead::default();
    for row in &rows {
        let definition = BudgetDefinition::from_columns(
            row.try_get(0)?,
            row.try_get(1)?,
            row.try_get(2)?,
            row.try_get(3)?,
            row.try_get(4)?,
            row.try_get(5)?,
            row.try_get(6)?,
        )?;
        let latest_start: Option<i64> = row.try_get(7)?;
        let latest_spent: Option<i64> = row.try_get(8)?;
        let read_from: SystemTime = row.try_get(9)?;
        let read_until: SystemTime = row.try_get(10)?;
        read.read_from = Some(read.read_from.map_or(read_from, |time| time.min(read_from)));
        read.read_until = Some(
            read.read_until
                .map_or(read_until, |time| time.max(read_until)),
        );
        let period_start = definition.period.start(now);
        let spent_nanos = match (latest_start, latest_spent) {
            (Some(start), Some(spent)) if start == period_start => spent,
            _ => 0,
        };
        read.budgets.push(BudgetState {
            id: definition.id,
            owner_kind: definition.owner_kind,
            owner_id: definition.owner_id,
            period: definition.period,
            limit_nanos: definition.limit_nanos,
            period_start,
            spent_nanos,
        });
    }
    Ok(read)
}

/// The budgets that apply to a request and when they were read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BudgetRead {
    pub budgets: Vec<BudgetState>,
    /// When the read began and ended on Postgres's clock; the snapshot it read was taken in
    /// between. Empty when no budget applies.
    pub read_from: Option<SystemTime>,
    pub read_until: Option<SystemTime>,
}

/// A budget as stored, without its spending.
#[derive(Clone, Debug, PartialEq, Eq)]
struct BudgetDefinition {
    id: i64,
    owner_kind: OwnerKind,
    owner_id: String,
    period: Period,
    limit_nanos: i64,
}

impl BudgetDefinition {
    fn from_columns(
        id: i64,
        owner_kind: &str,
        owner_id: String,
        period_kind: &str,
        period_seconds: Option<i64>,
        period_anchor: Option<i64>,
        limit_nanos: i64,
    ) -> Result<Self, Error> {
        Ok(Self {
            id,
            owner_kind: OwnerKind::parse(owner_kind)
                .ok_or_else(|| format!("budget {id} has an unknown owner kind {owner_kind:?}"))?,
            owner_id,
            period: Period::from_parts(period_kind, period_seconds, period_anchor)
                .ok_or_else(|| format!("budget {id} has an invalid period {period_kind:?}"))?,
            limit_nanos,
        })
    }

    fn applies_to(&self, identity: &Identity) -> bool {
        let owner = match self.owner_kind {
            OwnerKind::User => &identity.user,
            OwnerKind::Team => &identity.team,
            OwnerKind::Org => &identity.org,
        };
        *owner == self.owner_id
    }
}

/// A cost report for one request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub request_id: String,
    pub cost_nanos: i64,
}

/// What happened to a batch of cost reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChargeOutcome {
    /// Reports charged now.
    pub charged: u64,
    /// Reports for requests already charged, by an earlier batch or earlier in this one.
    pub duplicates: u64,
    /// Reports whose request id has no route-level audit record. They cannot be charged to
    /// anyone; the companion service must raise an alert for them.
    pub unmatched: u64,
}

/// A charge for one request that was new in this batch, with whom it is charged to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct NewCharge {
    cost_nanos: i64,
    started_at: i64,
    identity: Identity,
}

/// Charges a batch of cost reports in one transaction.
///
/// Each request is charged once: its row in `charges` is inserted only if absent, and only
/// requests inserted now add to the budgets. Each new charge adds its cost to every budget of its
/// user, team, and organization, in the period in which the request started (the time of its
/// route-level audit record). If the transaction fails, nothing is charged and the whole batch can
/// be sent again.
///
/// Nothing in one report can make the whole batch fail: costs are capped per request when they
/// are parsed, running totals stop at the largest count rather than overflowing, and a report
/// whose request cannot be charged to anyone is counted as unmatched.
///
/// With `record_times`, the batch also gets a `charge_batches` row with the times just before and
/// just after its commit, which the overspend measurement needs; this costs three small
/// statements per batch and is off in normal use.
pub async fn charge(
    pool: &Pool,
    reports: &[Report],
    record_times: bool,
) -> Result<ChargeOutcome, Error> {
    let (request_ids, costs, within_batch_duplicates) = distinct_reports(reports);
    let mut client = pool.get().await?;
    let transaction = client.transaction().await?;
    let batch_id: Option<i64> = if record_times {
        Some(
            transaction
                .query_one(
                    "INSERT INTO charge_batches DEFAULT VALUES RETURNING id",
                    &[],
                )
                .await?
                .get(0),
        )
    } else {
        None
    };
    let insert = transaction
        .prepare_cached(
            "WITH input AS (
                 SELECT * FROM unnest($1::text[], $2::bigint[]) AS t(request_id, cost_nanos)
             ),
             matched AS (
                 SELECT i.request_id, i.cost_nanos, a.recorded_at, a.user_id, a.team_id, a.org_id
                 FROM input i
                 JOIN audit_log a
                   ON a.request_id = i.request_id AND a.stage = 'route' AND a.allowed
             ),
             inserted AS (
                 INSERT INTO charges (request_id, cost_nanos, started_at, batch_id)
                 SELECT request_id, cost_nanos, recorded_at, $3 FROM matched
                 -- Overlapping batches insert in the same order, so they cannot deadlock.
                 ORDER BY request_id
                 ON CONFLICT (request_id) DO NOTHING
                 RETURNING request_id
             )
             SELECT m.cost_nanos, floor(extract(epoch FROM m.recorded_at))::bigint,
                    m.user_id, m.team_id, m.org_id, ins.request_id IS NOT NULL
             FROM matched m LEFT JOIN inserted ins USING (request_id)",
        )
        .await?;
    let rows = transaction
        .query(&insert, &[&request_ids, &costs, &batch_id])
        .await?;
    let mut new_charges = Vec::new();
    let mut duplicates = within_batch_duplicates;
    let mut without_identity = 0_u64;
    for row in &rows {
        if !row.try_get::<_, bool>(5)? {
            duplicates += 1;
            continue;
        }
        let user: Option<String> = row.try_get(2)?;
        let team: Option<String> = row.try_get(3)?;
        let org: Option<String> = row.try_get(4)?;
        let (Some(user), Some(team), Some(org)) = (user, team, org) else {
            // Checks never allow a request without an identity, so this is a fault in the audit
            // log. The request is recorded as charged, so it is not retried forever, but it adds
            // to no budget; it is counted as unmatched for the alert.
            without_identity += 1;
            continue;
        };
        new_charges.push(NewCharge {
            cost_nanos: row.try_get(0)?,
            started_at: row.try_get(1)?,
            identity: Identity { user, team, org },
        });
    }
    let outcome = ChargeOutcome {
        charged: new_charges.len() as u64,
        duplicates,
        unmatched: (request_ids.len() - rows.len()) as u64 + without_identity,
    };
    if new_charges.is_empty() {
        commit_batch(transaction, batch_id).await?;
        record_commit(&client, batch_id).await;
        return Ok(outcome);
    }

    let mut owner_kinds = Vec::new();
    let mut owner_ids = Vec::new();
    for charge in &new_charges {
        for (kind, id) in [
            ("user", &charge.identity.user),
            ("team", &charge.identity.team),
            ("org", &charge.identity.org),
        ] {
            owner_kinds.push(kind);
            owner_ids.push(id.as_str());
        }
    }
    let budgets_statement = transaction
        .prepare_cached(
            "SELECT id, owner_kind, owner_id, period_kind, period_seconds,
                    floor(extract(epoch FROM period_anchor))::bigint, limit_nanos
             FROM budgets
             WHERE (owner_kind, owner_id) IN (SELECT * FROM unnest($1::text[], $2::text[]))",
        )
        .await?;
    let budget_rows = transaction
        .query(&budgets_statement, &[&owner_kinds, &owner_ids])
        .await?;
    let mut budgets = Vec::with_capacity(budget_rows.len());
    for row in &budget_rows {
        let definition = BudgetDefinition::from_columns(
            row.try_get(0)?,
            row.try_get(1)?,
            row.try_get(2)?,
            row.try_get(3)?,
            row.try_get(4)?,
            row.try_get(5)?,
            row.try_get(6)?,
        );
        match definition {
            Ok(definition) => budgets.push(definition),
            // A budget the code cannot read is not charged, so it cannot hold up the charges of
            // everyone else in the batch. Its owner's checks fail on the same budget and refuse,
            // so the owner cannot spend while it is broken.
            Err(error) => tracing::error!(%error, "skipping a budget that cannot be read"),
        }
    }

    let additions = usage_additions(&budgets, &new_charges);
    let (budget_ids, period_starts, amounts) = additions.into_iter().fold(
        (Vec::new(), Vec::new(), Vec::new()),
        |(mut ids, mut starts, mut amounts), ((id, start), amount)| {
            ids.push(id);
            starts.push(start);
            amounts.push(amount);
            (ids, starts, amounts)
        },
    );
    // Rows are added to in key order, so two batches touching the same budgets lock their rows in
    // the same order and cannot deadlock.
    let upsert = transaction
        .prepare_cached(
            "INSERT INTO budget_usage (budget_id, period_start, spent_nanos)
             SELECT id, to_timestamp(start), amount
             FROM unnest($1::bigint[], $2::bigint[], $3::bigint[]) AS t(id, start, amount)
             ON CONFLICT (budget_id, period_start)
             -- A total stops at the largest bigint instead of failing the batch; a budget there
             -- is used up either way.
             DO UPDATE SET spent_nanos = LEAST(
                 budget_usage.spent_nanos::numeric + excluded.spent_nanos,
                 9223372036854775807
             )::bigint",
        )
        .await?;
    let parameters: [&(dyn ToSql + Sync); 3] = [&budget_ids, &period_starts, &amounts];
    transaction.execute(&upsert, &parameters).await?;
    commit_batch(transaction, batch_id).await?;
    record_commit(&client, batch_id).await;
    Ok(outcome)
}

/// Commits, first writing the time just before the commit if the batch's times are recorded.
async fn commit_batch(
    transaction: deadpool_postgres::Transaction<'_>,
    batch_id: Option<i64>,
) -> Result<(), Error> {
    if let Some(batch_id) = batch_id {
        transaction
            .execute(
                "UPDATE charge_batches SET commit_after = clock_timestamp() WHERE id = $1",
                &[&batch_id],
            )
            .await?;
    }
    transaction.commit().await?;
    Ok(())
}

/// Writes the time just after a batch committed. The charge itself is already durable, so a
/// failure here is only logged; the batch then has no upper bound on its commit time.
async fn record_commit(client: &tokio_postgres::Client, batch_id: Option<i64>) {
    let Some(batch_id) = batch_id else {
        return;
    };
    let written = client
        .execute(
            "UPDATE charge_batches SET committed_by = clock_timestamp() WHERE id = $1",
            &[&batch_id],
        )
        .await;
    if let Err(error) = written {
        tracing::warn!(%error, batch_id, "could not record when a charge batch committed");
    }
}

/// The distinct request ids of a batch, sorted, with their costs, and how many reports repeated
/// an id already in the batch. The first report of an id wins; a repeat is a duplicate delivery of
/// the same report. Sorting makes overlapping batches lock their `charges` rows in the same order.
fn distinct_reports(reports: &[Report]) -> (Vec<String>, Vec<i64>, u64) {
    let mut first: BTreeMap<&str, i64> = BTreeMap::new();
    let mut duplicates = 0;
    for report in reports {
        if first.contains_key(report.request_id.as_str()) {
            duplicates += 1;
        } else {
            first.insert(&report.request_id, report.cost_nanos);
        }
    }
    let ids = first.keys().map(|id| (*id).to_owned()).collect();
    let costs = first.into_values().collect();
    (ids, costs, duplicates)
}

/// How much to add to each (budget, period start) row: each charge counts toward every budget
/// that applies to its identity, in the period in which its request started. Sorted by key.
fn usage_additions(
    budgets: &[BudgetDefinition],
    charges: &[NewCharge],
) -> BTreeMap<(i64, i64), i64> {
    let mut by_owner: HashMap<(OwnerKind, &str), Vec<&BudgetDefinition>> = HashMap::new();
    for budget in budgets {
        by_owner
            .entry((budget.owner_kind, budget.owner_id.as_str()))
            .or_default()
            .push(budget);
    }
    let mut additions = BTreeMap::new();
    for charge in charges {
        for owner in [
            (OwnerKind::User, charge.identity.user.as_str()),
            (OwnerKind::Team, charge.identity.team.as_str()),
            (OwnerKind::Org, charge.identity.org.as_str()),
        ] {
            for budget in by_owner.get(&owner).into_iter().flatten() {
                debug_assert!(budget.applies_to(&charge.identity));
                let total = additions
                    .entry((budget.id, budget.period.start(charge.started_at)))
                    .or_insert(0_i64);
                // Stops at the largest count rather than wrapping around to a negative total; a
                // budget there is used up either way.
                *total = total.checked_add(charge.cost_nanos).unwrap_or(i64::MAX);
            }
        }
    }
    additions
}

/// Applies [`SCHEMA`].
pub async fn apply_schema(pool: &Pool) -> Result<(), Error> {
    let client = pool.get().await?;
    client.batch_execute(SCHEMA).await?;
    Ok(())
}

/// Seconds since the epoch, rounded down.
pub fn epoch_seconds(time: SystemTime) -> i64 {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX),
        Err(before) => {
            let before = before.duration();
            let whole = i64::try_from(before.as_secs()).unwrap_or(i64::MAX);
            if before.subsec_nanos() == 0 {
                -whole
            } else {
                -whole - 1
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(user: &str, team: &str, org: &str) -> Identity {
        Identity {
            user: user.to_owned(),
            team: team.to_owned(),
            org: org.to_owned(),
        }
    }

    fn budget(id: i64, owner_kind: OwnerKind, owner_id: &str, period: Period) -> BudgetDefinition {
        BudgetDefinition {
            id,
            owner_kind,
            owner_id: owner_id.to_owned(),
            period,
            limit_nanos: 1_000,
        }
    }

    fn report(id: &str, cost: i64) -> Report {
        Report {
            request_id: id.to_owned(),
            cost_nanos: cost,
        }
    }

    #[test]
    fn a_repeated_report_in_one_batch_is_counted_once() {
        let (ids, costs, duplicates) = distinct_reports(&[
            report("a", 5),
            report("b", 7),
            report("a", 5),
            report("a", 9),
        ]);
        assert_eq!(ids, vec!["a".to_owned(), "b".to_owned()]);
        assert_eq!(costs, vec![5, 7]);
        assert_eq!(duplicates, 2);
    }

    #[test]
    fn a_batch_is_charged_in_request_id_order() {
        let (ids, costs, _) = distinct_reports(&[report("c", 3), report("a", 1), report("b", 2)]);
        assert_eq!(ids, vec!["a".to_owned(), "b".to_owned(), "c".to_owned()]);
        assert_eq!(costs, vec![1, 2, 3]);
    }

    #[test]
    fn running_additions_stop_at_the_largest_count_instead_of_wrapping() {
        let budgets = [budget(1, OwnerKind::User, "alice", Period::Hour)];
        let huge = NewCharge {
            cost_nanos: i64::MAX - 10,
            started_at: 0,
            identity: identity("alice", "blue", "acme"),
        };
        let small = NewCharge {
            cost_nanos: 100,
            ..huge.clone()
        };
        let additions = usage_additions(&budgets, &[huge, small]);
        assert_eq!(additions, BTreeMap::from([((1, 0), i64::MAX)]));
    }

    #[test]
    fn each_charge_counts_toward_every_budget_of_its_user_team_and_org() {
        let hour = 1_765_148_400; // The top of an hour.
        let budgets = [
            budget(1, OwnerKind::User, "alice", Period::Hour),
            budget(2, OwnerKind::User, "alice", Period::Week),
            budget(3, OwnerKind::Team, "blue", Period::Hour),
            budget(4, OwnerKind::Org, "acme", Period::Month),
            budget(5, OwnerKind::User, "bob", Period::Hour),
        ];
        let charges = [
            NewCharge {
                cost_nanos: 100,
                started_at: hour + 10,
                identity: identity("alice", "blue", "acme"),
            },
            NewCharge {
                cost_nanos: 30,
                started_at: hour + 20,
                identity: identity("bob", "blue", "acme"),
            },
            // Started in the previous hour; it counts there even though it is charged now.
            NewCharge {
                cost_nanos: 1,
                started_at: hour - 1,
                identity: identity("alice", "blue", "acme"),
            },
        ];
        let additions = usage_additions(&budgets, &charges);
        let week = Period::Week.start(hour);
        let month = Period::Month.start(hour);
        let expected = BTreeMap::from([
            ((1, hour), 100),
            ((1, hour - 3_600), 1),
            ((2, week), 101),
            ((3, hour), 130),
            ((3, hour - 3_600), 1),
            ((4, month), 131),
            ((5, hour), 30),
        ]);
        assert_eq!(additions, expected);
    }

    #[test]
    fn budgets_of_other_owners_with_the_same_name_do_not_apply() {
        // A team named like a user must not be charged for that user.
        let budgets = [budget(1, OwnerKind::Team, "alice", Period::Hour)];
        let charges = [NewCharge {
            cost_nanos: 100,
            started_at: 0,
            identity: identity("alice", "blue", "acme"),
        }];
        assert!(usage_additions(&budgets, &charges).is_empty());
    }

    #[test]
    fn used_up_means_nothing_left_and_reset_is_the_period_end() {
        let state = BudgetState {
            id: 1,
            owner_kind: OwnerKind::User,
            owner_id: "alice".to_owned(),
            period: Period::Hour,
            limit_nanos: 100,
            period_start: 3_600,
            spent_nanos: 100,
        };
        assert!(state.used_up());
        assert_eq!(state.resets_at(), 7_200);
        assert!(
            !BudgetState {
                spent_nanos: 99,
                ..state
            }
            .used_up()
        );
    }

    #[test]
    fn epoch_seconds_round_down_on_both_sides_of_the_epoch() {
        use std::time::Duration;
        let epoch = SystemTime::UNIX_EPOCH;
        assert_eq!(epoch_seconds(epoch + Duration::from_millis(1_999)), 1);
        assert_eq!(epoch_seconds(epoch - Duration::from_millis(1)), -1);
        assert_eq!(epoch_seconds(epoch - Duration::from_secs(2)), -2);
    }
}
