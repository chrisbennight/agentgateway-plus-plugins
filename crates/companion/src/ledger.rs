//! The spend ledger in Postgres: reading the budgets that apply to a caller, the budget stage of
//! the check pipeline, and charging the cost of finished requests.

use std::collections::{BTreeMap, HashMap};
use std::time::SystemTime;

use deadpool_postgres::Pool;
use tokio_postgres::types::ToSql;

use crate::Error;
use crate::check::identity::Caller;
use crate::check::input::Point;
use crate::check::pipeline::{BudgetStage, Refusal, Target, Verdict};
use crate::money::format_dollars;
use crate::period::{Period, rfc3339};

/// Whom spending counts toward: a user, a team, and an organization, each optional.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Owners {
    pub user: Option<String>,
    pub team: Option<String>,
    pub org: Option<String>,
}

impl Owners {
    pub fn of(caller: &Caller) -> Self {
        Self {
            user: caller.user.clone(),
            team: caller.team.clone(),
            org: caller.org.clone(),
        }
    }

    fn get(&self, kind: OwnerKind) -> Option<&str> {
        match kind {
            OwnerKind::User => self.user.as_deref(),
            OwnerKind::Team => self.team.as_deref(),
            OwnerKind::Org => self.org.as_deref(),
        }
    }
}

/// The kind of owner a budget belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OwnerKind {
    User,
    Team,
    Org,
}

impl OwnerKind {
    pub const ALL: [Self; 3] = [Self::User, Self::Team, Self::Org];

    fn parse(text: &str) -> Option<Self> {
        match text {
            "user" => Some(Self::User),
            "team" => Some(Self::Team),
            "org" => Some(Self::Org),
            _ => None,
        }
    }

    /// The name stored in the database.
    pub fn stored(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Team => "team",
            Self::Org => "org",
        }
    }

    /// The name shown to callers.
    pub fn shown(self) -> &'static str {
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

/// A budget as stored, without its spending.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BudgetDefinition {
    pub(crate) id: i64,
    pub(crate) owner_kind: OwnerKind,
    pub(crate) owner_id: String,
    pub(crate) period: Period,
    pub(crate) limit_nanos: i64,
}

impl BudgetDefinition {
    /// Reads the first seven columns of `row`: id, owner kind, owner id, period kind, period
    /// length, period anchor (seconds since the epoch), and limit.
    pub(crate) fn from_row(row: &tokio_postgres::Row) -> Result<Self, Error> {
        let id: i64 = row.try_get(0)?;
        let owner_kind: &str = row.try_get(1)?;
        let period_kind: &str = row.try_get(3)?;
        Ok(Self {
            id,
            owner_kind: OwnerKind::parse(owner_kind)
                .ok_or_else(|| format!("budget {id} has an unknown owner kind"))?,
            owner_id: row.try_get(2)?,
            period: Period::from_parts(period_kind, row.try_get(4)?, row.try_get(5)?)
                .ok_or_else(|| format!("budget {id} has an invalid period"))?,
            limit_nanos: row.try_get(6)?,
        })
    }
}

/// The budget read: every budget of a user (`$1`), team (`$2`), and organization (`$3`), each
/// with its latest usage row starting no later than `$4` (seconds since the epoch).
pub const BUDGET_READ: &str =
    "SELECT b.id, b.owner_kind, b.owner_id, b.period_kind, b.period_seconds,
        floor(extract(epoch FROM b.period_anchor))::bigint, b.limit_nanos,
        floor(extract(epoch FROM u.period_start))::bigint, u.spent_nanos
 FROM budgets b
 LEFT JOIN LATERAL (
     SELECT period_start, spent_nanos FROM budget_usage
     WHERE budget_id = b.id AND period_start <= to_timestamp($4)
     ORDER BY period_start DESC LIMIT 1
 ) u ON true
 WHERE (b.owner_kind = 'user' AND b.owner_id = $1)
    OR (b.owner_kind = 'team' AND b.owner_id = $2)
    OR (b.owner_kind = 'org' AND b.owner_id = $3)";

/// Reads every budget of the owners, with what has been spent in the period that contains `now`
/// (seconds since the epoch). One query.
///
/// For each budget it reads only the latest period row that starts no later than `now`. If that
/// row is for an earlier period, the current period has had no charges yet, so its spending is
/// zero; no period arithmetic is needed in SQL. Rows starting after `now` are ignored, so an
/// instance whose clock runs ahead and charges the next period early cannot hide this period's
/// spending.
///
/// A budget the code cannot read fails the whole read, so its owner's checks are refused rather
/// than allowed without it.
pub async fn budgets_for(
    pool: &Pool,
    owners: &Owners,
    now: i64,
) -> Result<Vec<BudgetState>, Error> {
    let client = pool.get().await?;
    let statement = client.prepare_cached(BUDGET_READ).await?;
    let rows = client
        .query(
            &statement,
            &[&owners.user, &owners.team, &owners.org, &(now as f64)],
        )
        .await?;
    let mut budgets = Vec::with_capacity(rows.len());
    for row in &rows {
        let definition = BudgetDefinition::from_row(row)?;
        let latest_start: Option<i64> = row.try_get(7)?;
        let latest_spent: Option<i64> = row.try_get(8)?;
        let period_start = definition.period.start(now);
        let spent_nanos = match (latest_start, latest_spent) {
            (Some(start), Some(spent)) if start == period_start => spent,
            _ => 0,
        };
        budgets.push(BudgetState {
            id: definition.id,
            owner_kind: definition.owner_kind,
            owner_id: definition.owner_id,
            period: definition.period,
            limit_nanos: definition.limit_nanos,
            period_start,
            spent_nanos,
        });
    }
    Ok(budgets)
}

/// The budget stage: before each server attempt, every budget of the caller's user, team, and
/// organization must have money left. The gateway check reads no budgets; it chooses where the
/// request goes, and each attempt is checked on its own.
///
/// Budgets are checked first and charged after the response, from cost reports, so a caller can
/// go over by the cost of requests not yet charged when the budget ran out.
#[derive(Clone)]
pub struct LedgerBudgets {
    pub pool: Pool,
}

impl BudgetStage for LedgerBudgets {
    async fn check(
        &self,
        caller: &Caller,
        target: &Target<'_>,
        now: SystemTime,
    ) -> Result<Verdict, Error> {
        if *target.point == Point::Gateway {
            return Ok(Verdict::Allow);
        }
        let now = epoch_seconds(now);
        let budgets = budgets_for(&self.pool, &Owners::of(caller), now).await?;
        // When several budgets are used up, the caller must wait for the last of them to reset.
        let blocking = budgets
            .iter()
            .filter(|budget| budget.used_up())
            .max_by_key(|budget| budget.resets_at());
        Ok(match blocking {
            None => Verdict::Allow,
            Some(budget) => Verdict::Refuse(used_up(budget, now)),
        })
    }
}

/// The 429 refusal naming the budget that is used up, its period, and when it resets.
pub fn used_up(budget: &BudgetState, now: i64) -> Refusal {
    let resets_at = budget.resets_at();
    let wait = (resets_at - now).max(1);
    let message = format!(
        "The {} budget of {} per {} is used up. It resets at {}.",
        budget.owner_kind.shown(),
        format_dollars(budget.limit_nanos),
        budget.period.name(),
        rfc3339(resets_at),
    );
    let mut refusal = Refusal::new(429, "budget_exceeded", &message, "");
    refusal.body["error"]["budget"] = serde_json::json!({
        "owner": budget.owner_kind.shown(),
        "period": budget.period.name(),
        "limit": format_dollars(budget.limit_nanos),
        "resets_at": rfc3339(resets_at),
    });
    refusal.reason = format!("budget {} is used up", budget.id);
    refusal
        .headers
        .push(("retry-after".to_owned(), wait.to_string()));
    refusal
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
    /// Reports whose request id has no gateway allow in the audit log, or whose allow names
    /// nobody to charge. They are charged to no one and counted for an alert.
    pub unmatched: u64,
}

/// A charge for one request that was new in this batch, with whom it is charged to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct NewCharge {
    cost_nanos: i64,
    started_at: i64,
    owners: Owners,
}

/// The charge's first statement: for request ids `$1` with costs `$2`, find each request's
/// gateway allow, insert a `charges` row for those not yet charged, and return every matched
/// request with whom it is charged to and whether it was charged now.
pub const CHARGE_INSERT: &str = "WITH input AS (
                 SELECT * FROM unnest($1::text[], $2::bigint[]) AS t(request_id, cost_nanos)
             ),
             matched AS (
                 SELECT i.request_id, i.cost_nanos, a.recorded_at, a.user_id, a.team_id, a.org_id
                 FROM input i
                 JOIN audit_log a
                   ON a.request_id = i.request_id AND a.point = 'gateway' AND a.allowed
             ),
             inserted AS (
                 INSERT INTO charges (request_id, cost_nanos, started_at)
                 SELECT request_id, cost_nanos, recorded_at FROM matched
                 -- Overlapping batches insert in the same order, so they cannot deadlock.
                 ORDER BY request_id
                 ON CONFLICT (request_id) DO NOTHING
                 RETURNING request_id
             )
             SELECT m.cost_nanos, floor(extract(epoch FROM m.recorded_at))::bigint,
                    m.user_id, m.team_id, m.org_id, ins.request_id IS NOT NULL
             FROM matched m LEFT JOIN inserted ins USING (request_id)";

/// Charges a batch of cost reports in one transaction.
///
/// Each request is charged once: its row in `charges` is inserted only if absent, and only
/// requests inserted now add to the budgets. Each new charge adds its cost to every budget of its
/// user, team, and organization, in the period in which the request started (the time of its
/// gateway allow in the audit log). If the transaction fails, nothing is charged and the whole
/// batch can be sent again.
///
/// Nothing in one report can make the whole batch fail: costs are capped per request when they
/// are parsed, running totals stop at the largest count rather than overflowing, a budget the
/// code cannot read is skipped (its owner's checks are refused on the same budget), and a report
/// whose request cannot be charged to anyone is counted as unmatched.
///
/// Two questions are left to the budget work: whether a charge should go to the budgets that
/// applied when the request was checked rather than those that exist when the report arrives,
/// and whether a charge should require a server allow and not only a gateway allow. This function
/// is where either rule would be applied.
pub async fn charge(pool: &Pool, reports: &[Report]) -> Result<ChargeOutcome, Error> {
    let (request_ids, costs, within_batch_duplicates) = distinct_reports(reports);
    let mut client = pool.get().await?;
    let transaction = client.transaction().await?;
    let insert = transaction.prepare_cached(CHARGE_INSERT).await?;
    let rows = transaction.query(&insert, &[&request_ids, &costs]).await?;
    let mut new_charges = Vec::new();
    let mut duplicates = within_batch_duplicates;
    let mut without_owner = 0_u64;
    for row in &rows {
        if !row.try_get::<_, bool>(5)? {
            duplicates += 1;
            continue;
        }
        let owners = Owners {
            user: row.try_get(2)?,
            team: row.try_get(3)?,
            org: row.try_get(4)?,
        };
        if owners.each().next().is_none() {
            // Checks never allow a request without an identity, so this is a fault in the audit
            // log. The request is recorded as charged, so it is not retried forever, but it adds
            // to no budget; it is counted as unmatched for the alert.
            without_owner += 1;
            continue;
        }
        new_charges.push(NewCharge {
            cost_nanos: row.try_get(0)?,
            started_at: row.try_get(1)?,
            owners,
        });
    }
    let outcome = ChargeOutcome {
        charged: new_charges.len() as u64,
        duplicates,
        unmatched: (request_ids.len() - rows.len()) as u64 + without_owner,
    };
    if new_charges.is_empty() {
        transaction.commit().await?;
        return Ok(outcome);
    }

    let mut owner_kinds = Vec::new();
    let mut owner_ids = Vec::new();
    for charge in &new_charges {
        for (kind, id) in charge.owners.each() {
            owner_kinds.push(kind.stored());
            owner_ids.push(id);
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
        match BudgetDefinition::from_row(row) {
            Ok(definition) => budgets.push(definition),
            // A budget the code cannot read is not charged, so it cannot hold up the charges of
            // everyone else in the batch. Its owner's checks fail on the same budget and refuse,
            // so the owner cannot spend while it is broken.
            Err(error) => tracing::error!(%error, "skipping a budget that cannot be read"),
        }
    }

    let additions = usage_additions(&budgets, &new_charges);
    let mut budget_ids = Vec::with_capacity(additions.len());
    let mut period_starts = Vec::with_capacity(additions.len());
    let mut amounts = Vec::with_capacity(additions.len());
    for ((id, start), amount) in additions {
        budget_ids.push(id);
        period_starts.push(start);
        amounts.push(amount);
    }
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
    transaction.commit().await?;
    Ok(outcome)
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
/// that applies to its owners, in the period in which its request started. Sorted by key.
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
        for owner in charge.owners.each() {
            for budget in by_owner.get(&owner).into_iter().flatten() {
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

impl Owners {
    /// Each owner that is set, with its kind.
    pub fn each(&self) -> impl Iterator<Item = (OwnerKind, &str)> {
        OwnerKind::ALL
            .into_iter()
            .filter_map(|kind| self.get(kind).map(|id| (kind, id)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(spent: i64) -> BudgetState {
        BudgetState {
            id: 7,
            owner_kind: OwnerKind::Team,
            owner_id: "blue".to_owned(),
            period: Period::Hour,
            limit_nanos: 100,
            period_start: 3_600,
            spent_nanos: spent,
        }
    }

    #[test]
    fn used_up_means_nothing_left_and_reset_is_the_period_end() {
        assert!(state(100).used_up());
        assert!(!state(99).used_up());
        assert_eq!(state(100).resets_at(), 7_200);
    }

    #[test]
    fn the_refusal_names_the_budget_and_when_it_resets_without_the_owner() {
        let refusal = used_up(&state(100), 7_000);
        assert_eq!(refusal.status, 429);
        assert_eq!(
            refusal.headers,
            vec![("retry-after".to_owned(), "200".to_owned())]
        );
        assert_eq!(refusal.body["error"]["type"], "budget_exceeded");
        assert_eq!(refusal.body["error"]["budget"]["owner"], "team");
        assert_eq!(
            refusal.body["error"]["budget"]["resets_at"],
            "1970-01-01T02:00:00Z"
        );
        assert!(!refusal.body.to_string().contains("blue"));
        assert_eq!(refusal.reason, "budget 7 is used up");
        // At the very end of a period the caller still waits at least a second.
        assert_eq!(used_up(&state(100), 7_200).headers[0].1, "1");
    }

    #[test]
    fn only_the_owners_that_are_set_are_listed() {
        let owners = Owners {
            user: None,
            team: Some("blue".to_owned()),
            org: Some("acme".to_owned()),
        };
        assert_eq!(
            owners.each().collect::<Vec<_>>(),
            vec![(OwnerKind::Team, "blue"), (OwnerKind::Org, "acme")]
        );
    }

    fn owners(user: Option<&str>, team: &str, org: &str) -> Owners {
        Owners {
            user: user.map(str::to_owned),
            team: Some(team.to_owned()),
            org: Some(org.to_owned()),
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
    fn a_repeated_report_in_one_batch_is_counted_once_and_ids_are_sorted() {
        let (ids, costs, duplicates) = distinct_reports(&[
            report("c", 3),
            report("a", 5),
            report("b", 7),
            report("a", 5),
            report("a", 9),
        ]);
        assert_eq!(ids, vec!["a".to_owned(), "b".to_owned(), "c".to_owned()]);
        assert_eq!(costs, vec![5, 7, 3]);
        assert_eq!(duplicates, 2);
    }

    #[test]
    fn running_additions_stop_at_the_largest_count_instead_of_wrapping() {
        let budgets = [budget(1, OwnerKind::User, "alice", Period::Hour)];
        let huge = NewCharge {
            cost_nanos: i64::MAX - 10,
            started_at: 0,
            owners: owners(Some("alice"), "blue", "acme"),
        };
        let small = NewCharge {
            cost_nanos: 100,
            ..huge.clone()
        };
        let additions = usage_additions(&budgets, &[huge, small]);
        assert_eq!(additions, BTreeMap::from([((1, 0), i64::MAX)]));
    }

    #[test]
    fn each_charge_counts_toward_every_budget_of_its_owners_in_its_starting_period() {
        let hour = 1_765_148_400; // The top of an hour.
        let budgets = [
            budget(1, OwnerKind::User, "alice", Period::Hour),
            budget(2, OwnerKind::User, "alice", Period::Week),
            budget(3, OwnerKind::Team, "blue", Period::Hour),
            budget(4, OwnerKind::Org, "acme", Period::Month),
            budget(5, OwnerKind::User, "bob", Period::Hour),
            // A team named like a user is not charged for that user.
            budget(6, OwnerKind::Team, "alice", Period::Hour),
        ];
        let charges = [
            NewCharge {
                cost_nanos: 100,
                started_at: hour + 10,
                owners: owners(Some("alice"), "blue", "acme"),
            },
            // An API key: a team and an organization, no user.
            NewCharge {
                cost_nanos: 30,
                started_at: hour + 20,
                owners: owners(None, "blue", "acme"),
            },
            // Started in the previous hour; it counts there even though it is charged now.
            NewCharge {
                cost_nanos: 1,
                started_at: hour - 1,
                owners: owners(Some("alice"), "blue", "acme"),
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
        ]);
        assert_eq!(additions, expected);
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
