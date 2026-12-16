//! The spend ledger in Postgres: reading the budgets that apply to a caller, the budget stage of
//! the check pipeline, and charging the cost of finished requests.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::SystemTime;

use deadpool_postgres::Pool;
use tokio_postgres::types::ToSql;

use crate::Error;
use crate::check::identity::Caller;
use crate::check::input::Point;
use crate::check::pipeline::{BudgetDecision, BudgetStage, Refusal, Target, Verdict};
use crate::money::format_dollars;
use crate::period::{Period, Zone};
use crate::prices::{PriceKind, Prices};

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

    pub(crate) fn parse(text: &str) -> Option<Self> {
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
    /// When the current period ends and spending starts again from zero.
    pub period_end: i64,
    /// What has been charged so far in the current period.
    pub spent_nanos: i64,
}

impl BudgetState {
    /// True when nothing is left to spend in the current period.
    pub fn used_up(&self) -> bool {
        self.spent_nanos >= self.limit_nanos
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

/// The columns and joins that read budgets with their usage row for the period that contains
/// `$4`, found by the period's exact start: `$5` to `$8` are the starts of the current hour, day,
/// week, and month in the configured time zone, and a custom period's start is counted from its
/// anchor here, all in whole seconds since the epoch. A charge adds to the row of exactly the
/// start [`Period::start`] gives, so reads and charges always address the same row. The columns
/// are those [`BudgetDefinition::from_row`] reads, then the usage row's start and spending, then
/// the budget's version.
macro_rules! budgets_with_usage {
    () => {
        "SELECT b.id, b.owner_kind, b.owner_id, b.period_kind, b.period_seconds,
        floor(extract(epoch FROM b.period_anchor))::bigint, b.limit_nanos,
        floor(extract(epoch FROM u.period_start))::bigint, u.spent_nanos, b.version
 FROM budgets b
 LEFT JOIN budget_usage u
   ON u.budget_id = b.id
  AND u.period_start = to_timestamp(CASE b.period_kind
          WHEN 'hour' THEN $5::bigint
          WHEN 'day' THEN $6::bigint
          WHEN 'week' THEN $7::bigint
          WHEN 'month' THEN $8::bigint
          ELSE floor(extract(epoch FROM b.period_anchor))::bigint
               + floor((($4::bigint - floor(extract(epoch FROM b.period_anchor))::bigint)
                        / b.period_seconds::numeric))::bigint * b.period_seconds
      END)"
    };
}

/// The budget read: every budget of a user (`$1`), team (`$2`), and organization (`$3`), each
/// with its usage row for the current period (see `budgets_with_usage`).
pub const BUDGET_READ: &str = concat!(
    budgets_with_usage!(),
    "
 WHERE (b.owner_kind = 'user' AND b.owner_id = $1)
    OR (b.owner_kind = 'team' AND b.owner_id = $2)
    OR (b.owner_kind = 'org' AND b.owner_id = $3)"
);

/// The admin interface's budget list: the budgets of owner kind `$1` (all kinds when empty) and
/// owner `$2` (all owners when empty), with id above `$3`, at most `$9` of them, by id; each with
/// its usage row for the current period (see `budgets_with_usage`).
pub const BUDGET_LIST: &str = concat!(
    budgets_with_usage!(),
    "
 WHERE ($1::text IS NULL OR b.owner_kind = $1::text)
   AND ($2::text IS NULL OR b.owner_id = $2::text)
   AND b.id > $3::bigint
 ORDER BY b.id
 LIMIT $9::bigint"
);

/// The starts of the current hour, day, week, and month at `now` in `zone`, as the budget reads
/// take them.
pub fn current_starts(now: i64, zone: &Zone) -> Result<[i64; 4], Error> {
    let starts = [Period::Hour, Period::Day, Period::Week, Period::Month]
        .map(|period| period.start(now, zone));
    let [hour, day, week, month] = starts;
    Ok([hour?, day?, week?, month?])
}

/// A budget read by [`budgets_with_usage`], with what has been spent in the period that contains
/// `now` and its version.
pub fn budget_state(
    row: &tokio_postgres::Row,
    now: i64,
    zone: &Zone,
) -> Result<(BudgetState, i64), Error> {
    let definition = BudgetDefinition::from_row(row)?;
    let row_start: Option<i64> = row.try_get(7)?;
    let row_spent: Option<i64> = row.try_get(8)?;
    let version: i64 = row.try_get(9)?;
    let period_start = definition.period.start(now, zone)?;
    let spent_nanos = match (row_start, row_spent) {
        (Some(start), Some(spent)) if start == period_start => spent,
        (None, None) => 0,
        // The query and the code disagree on where the period starts; refusing is safer than
        // reading the budget as unspent.
        _ => {
            return Err(format!(
                "budget {} has a usage row for another period",
                definition.id
            )
            .into());
        }
    };
    Ok((
        BudgetState {
            id: definition.id,
            owner_kind: definition.owner_kind,
            owner_id: definition.owner_id,
            period: definition.period,
            limit_nanos: definition.limit_nanos,
            period_start,
            period_end: definition.period.end(period_start, zone)?,
            spent_nanos,
        },
        version,
    ))
}

/// Reads every budget of the owners, with what has been spent in the period that contains `now`
/// (seconds since the epoch) in `zone`. One query, sorted by budget id.
///
/// Each budget's usage row is looked up by the exact start of its current period, the same start
/// a charge writes to. Any other row (an earlier period, a later one written by an instance
/// whose clock runs ahead, or a row named by boundaries of a time zone used before) does not
/// count. Rows are keyed by the moment a period starts, so after a change of time zone a period
/// whose start moves begins again from zero, one whose start is the same moment in both zones
/// keeps its spending, and reads and charges
/// still agree.
///
/// A budget the code cannot read fails the whole read, so its owner's checks are refused rather
/// than allowed without it.
pub async fn budgets_for(
    pool: &Pool,
    owners: &Owners,
    now: i64,
    zone: &Zone,
) -> Result<Vec<BudgetState>, Error> {
    let [hour, day, week, month] = current_starts(now, zone)?;
    let client = pool.get().await?;
    let statement = client.prepare_cached(BUDGET_READ).await?;
    let rows = client
        .query(
            &statement,
            &[
                &owners.user,
                &owners.team,
                &owners.org,
                &now,
                &hour,
                &day,
                &week,
                &month,
            ],
        )
        .await?;
    let mut budgets = Vec::with_capacity(rows.len());
    for row in &rows {
        budgets.push(budget_state(row, now, zone)?.0);
    }
    budgets.sort_by_key(|budget| budget.id);
    Ok(budgets)
}

/// The budget stage: before each server attempt, every budget of the caller's user, team, and
/// organization must have money left. The gateway check reads no budgets; it chooses where the
/// request goes, and each attempt is checked on its own.
///
/// Both checks first refuse a model whose use cannot be charged with the kind of price the
/// request needs (per request for KServe paths, by tokens otherwise): one a report showed has no
/// such price, and one the configured price list does not price that way (see
/// [`crate::prices`]).
///
/// Budgets are checked first and charged after the response, from cost reports, so a caller can
/// go over by the cost of requests not yet charged when the budget ran out. The ids of the
/// budgets read are recorded with the server check's decision, and a charge goes to exactly
/// those budgets.
#[derive(Clone)]
pub struct LedgerBudgets {
    pub pool: Pool,
    pub zone: Zone,
    pub prices: Arc<Prices>,
}

impl BudgetStage for LedgerBudgets {
    async fn check(
        &self,
        caller: &Caller,
        target: &Target<'_>,
        now: SystemTime,
    ) -> Result<BudgetDecision, Error> {
        let kind = PriceKind::for_path(target.path);
        let mut image_rate_nanos = None;
        let refusal = target.model.and_then(|model| {
            if matches!(target.path, "/v1/images/generations" | "/v1/images/edits") {
                match self.prices.image_rate(model, target.image) {
                    Ok(price) => {
                        image_rate_nanos = price;
                        None
                    }
                    Err(reason) => Some(*reason),
                }
            } else {
                self.prices.refusal(model, kind)
            }
        });
        if let Some(refusal) = refusal {
            return Ok(BudgetDecision {
                audio_rate_nanos: None,
                image_rate_nanos,
                verdict: Verdict::Refuse(refusal),
                budget_ids: None,
            });
        }
        if *target.point == Point::Gateway {
            return Ok(BudgetDecision {
                audio_rate_nanos: None,
                image_rate_nanos,
                verdict: Verdict::Allow,
                budget_ids: None,
            });
        }
        let now = epoch_seconds(now);
        let budgets = budgets_for(&self.pool, &Owners::of(caller), now, &self.zone).await?;
        // When several budgets are used up, the caller must wait for the last of them to reset.
        let blocking = budgets
            .iter()
            .filter(|budget| budget.used_up())
            .max_by_key(|budget| budget.period_end);
        Ok(BudgetDecision {
            image_rate_nanos,
            audio_rate_nanos: target
                .model
                .and_then(|model| self.prices.audio_rate_nanos(model, kind)),
            verdict: match blocking {
                None => Verdict::Allow,
                Some(budget) => Verdict::Refuse(used_up(budget, now, &self.zone)),
            },
            budget_ids: Some(budgets.iter().map(|budget| budget.id).collect()),
        })
    }
}

/// The 429 refusal naming the budget that is used up, its period, and when it resets, in the
/// configured time zone. The owner's id is not shown: an API key's caller may not know their
/// team's name, and an organization's may be private.
pub fn used_up(budget: &BudgetState, now: i64, zone: &Zone) -> Refusal {
    let wait = (budget.period_end - now).max(1);
    let resets_at = zone.show(budget.period_end);
    let message = format!(
        "The {} budget of {} per {} is used up. It resets at {resets_at}.",
        budget.owner_kind.shown(),
        format_dollars(budget.limit_nanos),
        budget.period.describe(),
    );
    let mut refusal = Refusal::new(429, "budget_exceeded", &message, "");
    refusal.body["error"]["budget"] = serde_json::json!({
        "owner": budget.owner_kind.shown(),
        "period": budget.period.name(),
        "limit": format_dollars(budget.limit_nanos),
        "resets_at": resets_at,
    });
    if let (Some(length), _) = budget.period.custom_parts() {
        refusal.body["error"]["budget"]["period_seconds"] = length.into();
    }
    refusal.reason = format!("budget {} is used up", budget.id);
    refusal
        .headers
        .push(("retry-after".to_owned(), wait.to_string()));
    refusal
}

/// A cost report for one request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub request_id: String,
    pub cost_nanos: i64,
    /// The token counts the report gives, if any.
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    /// Where the cost comes from.
    pub source: PriceSource,
}

/// Where a charge's cost comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PriceSource {
    /// The cost agentgateway reported, which its cost metric also counts.
    #[default]
    CostReport,
    /// A positive cost reported for a successful transcription.
    Transcription,
    /// A successful image response with reported token usage.
    Image,
    /// A price per request from our price list, for a call agentgateway reports no cost for
    /// (KServe inference). agentgateway's cost metric does not count it, so the comparison with
    /// that metric leaves it out.
    PriceList,
}

impl PriceSource {
    /// The name stored in `charges.price_source`.
    pub fn stored(self) -> &'static str {
        match self {
            Self::Image | Self::Transcription | Self::CostReport => "cost_report",
            Self::PriceList => "price_list",
        }
    }
}

/// What happened to a batch of cost reports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChargeOutcome {
    /// Reports charged now.
    pub charged: u64,
    /// Reports for requests already charged, by an earlier batch or earlier in this one.
    pub duplicates: u64,
    /// Reports that cannot be charged to anyone: no gateway allow in the audit log for their
    /// request id, no server allow (no server attempt was allowed, so no model could have
    /// answered), or a gateway allow that names nobody. They are counted for an alert.
    pub unmatched: u64,
    /// The requests charged now, for the spending metrics.
    pub requests: Vec<ChargedRequest>,
}

/// A request charged now: whom it is charged to, its model, its cost, and its token counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChargedRequest {
    pub owners: Owners,
    pub model: Option<String>,
    pub cost_nanos: i64,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
}

/// A charge for one request that was new in this batch: its cost, when it started, and the
/// budgets its last allowed server check recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
struct NewCharge {
    cost_nanos: i64,
    started_at: i64,
    budget_ids: Vec<i64>,
}

/// The charge's first statement: for request ids `$1` with costs `$2` from the price sources
/// `$3`, find each request's gateway allow and its last server allow, insert a `charges` row for
/// those not yet charged, using the gateway version for local images and the server version otherwise, and return
/// every matched request with whom it is charged to, its model, the budgets its server check
/// recorded, and whether it was charged now.
pub const CHARGE_INSERT: &str = "WITH input AS (
                 SELECT * FROM unnest($1::text[], $2::bigint[], $3::text[])
                     AS t(request_id, cost_nanos, price_source)
             ),
             matched AS (
                 SELECT i.request_id, i.cost_nanos,
                        CASE WHEN i.price_source IN ('transcription','image') THEN 'cost_report' ELSE i.price_source END AS price_source, a.recorded_at, a.user_id,
                        a.team_id, a.org_id, a.model, s.budget_ids, CASE WHEN a.image_rate_nanos IS NOT NULL AND i.price_source='price_list' THEN a.price_version ELSE s.price_version END AS price_version
                 FROM input i
                 JOIN audit_log a
                   ON a.request_id = split_part(i.request_id, ':', 1) AND a.point = 'gateway' AND a.allowed
                  AND CASE WHEN a.action = 'realtime'
                      THEN EXISTS (SELECT FROM realtime_sessions r WHERE r.request_id=a.request_id) AND i.price_source = 'price_list' AND strpos(i.request_id, ':') > 0
                      ELSE a.request_id = i.request_id END
                  AND CASE WHEN a.action = 'speech' THEN i.price_source = 'price_list'
                           WHEN a.action = 'transcribe' THEN i.price_source IN ('price_list','transcription')
                           WHEN a.action IN ('generate_image','edit_image') THEN i.price_source IN ('image','price_list')
                           ELSE i.price_source NOT IN ('transcription','image') END
                 -- The last attempt allowed is the one whose answer was reported. No allowed
                 -- attempt means no model answered, so nothing can be charged.
                 JOIN LATERAL (
                     SELECT budget_ids, price_version FROM audit_log
                     WHERE request_id = a.request_id AND point = 'server' AND allowed
                     ORDER BY id DESC LIMIT 1
                 ) s ON true
             ),
             inserted AS (
                 INSERT INTO charges (request_id, cost_nanos, started_at, price_version,
                                      price_source)
                 SELECT request_id, cost_nanos, recorded_at, price_version, price_source
                 FROM matched
                 -- Overlapping batches insert in the same order, so they cannot deadlock.
                 ORDER BY request_id
                 ON CONFLICT (request_id) DO NOTHING
                 RETURNING request_id
             )
             SELECT m.cost_nanos, floor(extract(epoch FROM m.recorded_at))::bigint,
                    m.user_id, m.team_id, m.org_id, ins.request_id IS NOT NULL, m.model,
                    m.budget_ids, m.request_id
             FROM matched m LEFT JOIN inserted ins USING (request_id)";

/// Charges a batch of cost reports in one transaction.
///
/// Each request is charged once: its row in `charges` is inserted only if absent, and only
/// requests inserted now add to the budgets. A request is charged only if the gateway check and
/// at least one server check allowed it. Its cost is added to exactly the budgets its last
/// allowed server check read, recorded with that check's decision, in the period (in `zone`) in
/// which the request started (the time of its gateway allow), and records the price list version
/// of the gateway check for local images or the last allowed server check otherwise. A budget added after the check is not charged, and a budget removed since
/// is skipped. If the transaction fails, nothing is
/// charged and the whole batch can be sent again.
///
/// Nothing in one report can make the whole batch fail: costs are capped per request when they
/// are parsed, running totals stop at the largest count rather than overflowing, a budget the
/// code cannot read is skipped (its owner's checks are refused on the same budget), and a report
/// whose request cannot be charged to anyone is counted as unmatched.
pub async fn charge(pool: &Pool, reports: &[Report], zone: &Zone) -> Result<ChargeOutcome, Error> {
    let (distinct, within_batch_duplicates) = distinct_reports(reports);
    let request_ids: Vec<&str> = distinct.keys().copied().collect();
    let costs: Vec<i64> = distinct.values().map(|report| report.cost_nanos).collect();
    let sources: Vec<&str> = distinct
        .values()
        .map(|report| match report.source {
            PriceSource::Transcription => "transcription",
            PriceSource::Image => "image",
            source => source.stored(),
        })
        .collect();
    let mut client = pool.get().await?;
    let transaction = client.transaction().await?;
    let insert = transaction.prepare_cached(CHARGE_INSERT).await?;
    let rows = transaction
        .query(&insert, &[&request_ids, &costs, &sources])
        .await?;
    let mut new_charges = Vec::new();
    let mut outcome = ChargeOutcome {
        duplicates: within_batch_duplicates,
        unmatched: (request_ids.len() - rows.len()) as u64,
        ..ChargeOutcome::default()
    };
    for row in &rows {
        if !row.try_get::<_, bool>(5)? {
            outcome.duplicates += 1;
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
            outcome.unmatched += 1;
            continue;
        }
        let cost_nanos: i64 = row.try_get(0)?;
        let request_id: &str = row.try_get(8)?;
        let report = distinct.get(request_id);
        outcome.requests.push(ChargedRequest {
            owners,
            model: row.try_get(6)?,
            cost_nanos,
            input_tokens: report.and_then(|report| report.input_tokens),
            output_tokens: report.and_then(|report| report.output_tokens),
        });
        // A server check recorded before budgets were recorded with decisions has none.
        let budget_ids: Option<Vec<i64>> = row.try_get(7)?;
        new_charges.push(NewCharge {
            cost_nanos,
            started_at: row.try_get(1)?,
            budget_ids: budget_ids.unwrap_or_default(),
        });
    }
    outcome.charged = new_charges.len() as u64;
    let budget_ids: Vec<i64> = new_charges
        .iter()
        .flat_map(|charge| charge.budget_ids.iter().copied())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if budget_ids.is_empty() {
        transaction.commit().await?;
        return Ok(outcome);
    }

    // The budgets are locked against removal until the charge commits, in id order so that
    // batches cannot deadlock. A budget being removed is waited for and then skipped, so its
    // removal can never make the usage rows below break their reference and fail the whole
    // batch. Limit changes take a lock that does not conflict with this one.
    let budgets_statement = transaction
        .prepare_cached(
            "SELECT id, owner_kind, owner_id, period_kind, period_seconds,
                    floor(extract(epoch FROM period_anchor))::bigint, limit_nanos
             FROM budgets WHERE id = ANY($1::bigint[])
             ORDER BY id
             FOR KEY SHARE",
        )
        .await?;
    let budget_rows = transaction
        .query(&budgets_statement, &[&budget_ids])
        .await?;
    let mut budgets = HashMap::with_capacity(budget_rows.len());
    for row in &budget_rows {
        match BudgetDefinition::from_row(row) {
            Ok(definition) => {
                budgets.insert(definition.id, definition);
            }
            // A budget the code cannot read is not charged, so it cannot hold up the charges of
            // everyone else in the batch. Its owner's checks fail on the same budget and refuse,
            // so the owner cannot spend while it is broken.
            Err(error) => tracing::error!(%error, "skipping a budget that cannot be read"),
        }
    }

    let additions = usage_additions(&budgets, &new_charges, zone)?;
    let mut ids = Vec::with_capacity(additions.len());
    let mut period_starts = Vec::with_capacity(additions.len());
    let mut amounts = Vec::with_capacity(additions.len());
    for ((id, start), amount) in additions {
        ids.push(id);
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
    let parameters: [&(dyn ToSql + Sync); 3] = [&ids, &period_starts, &amounts];
    transaction.execute(&upsert, &parameters).await?;
    transaction.commit().await?;
    Ok(outcome)
}

/// The distinct reports of a batch by request id, sorted, and how many reports repeated an id
/// already in the batch. The first report of an id wins; a repeat is a duplicate delivery of the
/// same report. Sorting makes overlapping batches lock their `charges` rows in the same order.
fn distinct_reports(reports: &[Report]) -> (BTreeMap<&str, &Report>, u64) {
    let mut first: BTreeMap<&str, &Report> = BTreeMap::new();
    let mut duplicates = 0;
    for report in reports {
        if first.contains_key(report.request_id.as_str()) {
            duplicates += 1;
        } else {
            first.insert(&report.request_id, report);
        }
    }
    (first, duplicates)
}

/// How much to add to each (budget, period start) row: each charge counts toward every budget
/// its server check recorded that still exists, in the period in which its request started.
/// Sorted by key.
fn usage_additions(
    budgets: &HashMap<i64, BudgetDefinition>,
    charges: &[NewCharge],
    zone: &Zone,
) -> Result<BTreeMap<(i64, i64), i64>, Error> {
    let mut additions = BTreeMap::new();
    for charge in charges {
        for id in &charge.budget_ids {
            let Some(budget) = budgets.get(id) else {
                continue;
            };
            let total = additions
                .entry((budget.id, budget.period.start(charge.started_at, zone)?))
                .or_insert(0_i64);
            // Stops at the largest count rather than wrapping around to a negative total; a
            // budget there is used up either way.
            *total = total.checked_add(charge.cost_nanos).unwrap_or(i64::MAX);
        }
    }
    Ok(additions)
}

/// The caller, model, and action of each request id in `$1` that the gateway check and a server
/// check allowed, and the price list version its last allowed server check recorded.
pub const CALLERS_OF: &str = "SELECT a.request_id, a.user_id, a.team_id, a.org_id, a.model,
            s.price_version, a.action, a.input_characters, s.audio_rate_nanos, a.image_rate_nanos, a.image_count,
            EXISTS (SELECT FROM charges c WHERE c.request_id = a.request_id) AS charged
     FROM audit_log a
     JOIN LATERAL (
         SELECT price_version, audio_rate_nanos FROM audit_log
         WHERE request_id = a.request_id AND point = 'server' AND allowed
         ORDER BY id DESC LIMIT 1
     ) s ON true
     WHERE a.request_id = ANY($1::text[]) AND a.point = 'gateway' AND a.allowed";

/// Who made a request, for which model, and what it asked to do (its policy action), as its
/// gateway allow recorded them, and the price list version its last allowed server check
/// recorded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestCaller {
    pub image_rate_nanos: Option<i64>,
    pub image_count: Option<i64>,
    pub charged: bool,
    pub audio_rate_nanos: Option<i64>,
    pub input_characters: Option<i64>,
    pub owners: Owners,
    pub model: Option<String>,
    pub action: Option<String>,
    pub price_version: Option<String>,
}

/// The caller of each request, by request id; only for requests a server check allowed, as for
/// charges.
pub async fn callers_of(
    pool: &Pool,
    request_ids: &[&str],
) -> Result<HashMap<String, RequestCaller>, Error> {
    let client = pool.get().await?;
    let statement = client.prepare_cached(CALLERS_OF).await?;
    let rows = client.query(&statement, &[&request_ids]).await?;
    let mut callers = HashMap::with_capacity(rows.len());
    for row in &rows {
        let caller = RequestCaller {
            charged: row.try_get("charged")?,
            owners: Owners {
                user: row.try_get(1)?,
                team: row.try_get(2)?,
                org: row.try_get(3)?,
            },
            model: row.try_get(4)?,
            price_version: row.try_get(5)?,
            action: row.try_get(6)?,
            input_characters: row.try_get(7)?,
            audio_rate_nanos: row.try_get(8)?,
            image_rate_nanos: row.try_get(9)?,
            image_count: row.try_get(10)?,
        };
        callers.insert(row.try_get::<_, String>(0)?, caller);
    }
    Ok(callers)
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
            period_end: 7_200,
            spent_nanos: spent,
        }
    }

    #[test]
    fn used_up_means_nothing_left() {
        assert!(state(100).used_up());
        assert!(!state(99).used_up());
    }

    #[test]
    fn the_refusal_names_the_budget_and_when_it_resets_without_the_owner() {
        let refusal = used_up(&state(100), 7_000, &Zone::utc());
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
        assert_eq!(
            refusal.body["error"]["message"],
            "The team budget of $0.0000001 per hour is used up. It resets at \
             1970-01-01T02:00:00Z."
        );
        assert!(!refusal.body.to_string().contains("blue"));
        assert_eq!(refusal.reason, "budget 7 is used up");
        // At the very end of a period the caller still waits at least a second.
        assert_eq!(used_up(&state(100), 7_200, &Zone::utc()).headers[0].1, "1");
    }

    #[test]
    fn the_refusal_shows_the_reset_in_the_zone_and_a_custom_length() {
        let custom = BudgetState {
            owner_kind: OwnerKind::Org,
            period: Period::Custom {
                length: 6 * 3_600,
                anchor: 0,
            },
            limit_nanos: 2_000_000_000,
            period_end: 1_796_668_200,
            ..state(2_000_000_000)
        };
        let india = Zone::named("Asia/Kolkata").expect("zone");
        let refusal = used_up(&custom, 1_796_660_000, &india);
        assert_eq!(
            refusal.body["error"]["message"],
            "The organization budget of $2.00 per 6 hours is used up. It resets at \
             2026-12-08T00:00:00+05:30."
        );
        assert_eq!(refusal.body["error"]["budget"]["period"], "custom");
        assert_eq!(refusal.body["error"]["budget"]["period_seconds"], 21_600);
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

    fn budget(id: i64, period: Period) -> (i64, BudgetDefinition) {
        (
            id,
            BudgetDefinition {
                id,
                owner_kind: OwnerKind::User,
                owner_id: "alice".to_owned(),
                period,
                limit_nanos: 1_000,
            },
        )
    }

    fn report(id: &str, cost: i64) -> Report {
        Report {
            request_id: id.to_owned(),
            cost_nanos: cost,
            ..Report::default()
        }
    }

    #[test]
    fn a_repeated_report_in_one_batch_is_counted_once_and_ids_are_sorted() {
        let reports = [
            report("c", 3),
            report("a", 5),
            report("b", 7),
            report("a", 5),
            report("a", 9),
        ];
        let (distinct, duplicates) = distinct_reports(&reports);
        assert_eq!(
            distinct.keys().copied().collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert_eq!(
            distinct
                .values()
                .map(|report| report.cost_nanos)
                .collect::<Vec<_>>(),
            [5, 7, 3]
        );
        assert_eq!(duplicates, 2);
    }

    #[test]
    fn running_additions_stop_at_the_largest_count_instead_of_wrapping() {
        let budgets = HashMap::from([budget(1, Period::Hour)]);
        let huge = NewCharge {
            cost_nanos: i64::MAX - 10,
            started_at: 0,
            budget_ids: vec![1],
        };
        let small = NewCharge {
            cost_nanos: 100,
            ..huge.clone()
        };
        let additions = usage_additions(&budgets, &[huge, small], &Zone::utc()).expect("adds");
        assert_eq!(additions, BTreeMap::from([((1, 0), i64::MAX)]));
    }

    #[test]
    fn each_charge_counts_toward_its_recorded_budgets_in_its_starting_period() {
        let utc = Zone::utc();
        let hour = 1_765_148_400; // The top of an hour.
        let budgets = HashMap::from([
            budget(1, Period::Hour),
            budget(2, Period::Week),
            budget(3, Period::Hour),
            budget(4, Period::Month),
        ]);
        let charges = [
            NewCharge {
                cost_nanos: 100,
                started_at: hour + 10,
                budget_ids: vec![1, 2, 3, 4],
            },
            // Its check read only two of the budgets.
            NewCharge {
                cost_nanos: 30,
                started_at: hour + 20,
                budget_ids: vec![3, 4],
            },
            // Started in the previous hour; it counts there even though it is charged now. Its
            // check also read a budget removed since, which is skipped.
            NewCharge {
                cost_nanos: 1,
                started_at: hour - 1,
                budget_ids: vec![1, 2, 3, 4, 99],
            },
            // Its check read no budgets.
            NewCharge {
                cost_nanos: 5,
                started_at: hour,
                budget_ids: Vec::new(),
            },
        ];
        let additions = usage_additions(&budgets, &charges, &utc).expect("adds");
        let week = Period::Week.start(hour, &utc).expect("week");
        let month = Period::Month.start(hour, &utc).expect("month");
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
