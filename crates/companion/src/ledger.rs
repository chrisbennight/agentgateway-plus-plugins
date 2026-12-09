//! The spend ledger in Postgres: reading the budgets that apply to a caller, and the budget stage
//! of the check pipeline.

use std::time::SystemTime;

use deadpool_postgres::Pool;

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
    let statement = client
        .prepare_cached(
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
                OR (b.owner_kind = 'org' AND b.owner_id = $3)",
        )
        .await?;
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

    #[test]
    fn epoch_seconds_round_down_on_both_sides_of_the_epoch() {
        use std::time::Duration;
        let epoch = SystemTime::UNIX_EPOCH;
        assert_eq!(epoch_seconds(epoch + Duration::from_millis(1_999)), 1);
        assert_eq!(epoch_seconds(epoch - Duration::from_millis(1)), -1);
        assert_eq!(epoch_seconds(epoch - Duration::from_secs(2)), -2);
    }
}
