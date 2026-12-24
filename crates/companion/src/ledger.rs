//! The spend ledger in Postgres: reading the budgets that apply to a caller, the budget stage of
//! the check pipeline, and charging finished requests from their usage counts.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::SystemTime;

use deadpool_postgres::Pool;
use tokio_postgres::types::ToSql;

use crate::Error;
use crate::check::identity::Caller;
use crate::check::input::Point;
use crate::check::pipeline::{BudgetDecision, BudgetStage, Refusal, Target, Verdict};
use crate::money::format_dollars;
use crate::period::{Period, Zone};
use crate::prices::{PriceCatalog, prices_revision};
use crate::pricing::{self, PriceAt};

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

/// Page the members of this team, including those with no budget of their own. A person's team
/// comes from their token, so people are those seen in the team. A key's team is stored, so a key
/// is a member while it is in the team, before its first request and no longer once it moves. The
/// outer query exposes only whether a member has reached the warning threshold, and a key's state.
pub(crate) const TEAM_MEMBERS: &str = concat!(
    "WITH members AS (
        SELECT user_id FROM (
            SELECT user_id FROM audit_log
              WHERE team_id = $1 AND point IN ('gateway','mcp','mcp_list') AND user_id > $2
            UNION
            SELECT user_id FROM spend_rollups
              WHERE team_id = $1 AND level IN ('hour','day','week','month') AND user_id > $2
        ) seen
        WHERE NOT EXISTS (SELECT 1 FROM users u WHERE u.id = seen.user_id AND u.kind = 'key')
        UNION
        SELECT id FROM users WHERE kind = 'key' AND team_id = $1 AND id > $2
        ORDER BY user_id LIMIT $3
    ), personal AS (", budgets_with_usage!(),
    " WHERE b.owner_kind = 'user' AND b.owner_id IN (SELECT user_id FROM members))
    SELECT m.user_id,
           coalesce(bool_or(coalesce(spent_nanos,0)::numeric * 5 >= limit_nanos::numeric * 4),false),
           k.id IS NOT NULL, coalesce(k.blocked,false),
           to_char(k.expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
           to_char(k.revoked_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')
    FROM members m LEFT JOIN personal ON m.user_id = owner_id
    LEFT JOIN users k ON k.id = m.user_id AND k.kind = 'key'
    GROUP BY m.user_id, k.id ORDER BY m.user_id"
);

/// The admin interface's budget list: the budgets of owner kind `$1` (all kinds when empty) and
/// owner `$2` (all owners when empty), only of the teams `$10` when given, with id above `$3`, at
/// most `$9` of them, by id; each with its usage row for the current period (see
/// `budgets_with_usage`).
pub const BUDGET_LIST: &str = concat!(
    budgets_with_usage!(),
    "
 WHERE ($1::text IS NULL OR b.owner_kind = $1::text)
   AND ($2::text IS NULL OR b.owner_id = $2::text)
   AND ($10::text[] IS NULL OR (b.owner_kind = 'team' AND b.owner_id = ANY($10::text[])))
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
/// Prices play no part here: a model without a price is never refused (its usage is recorded as
/// unpriced when charged; see [`crate::pricing`]).
///
/// Budgets are checked first and charged after the response, from usage reports, so a caller can
/// go over by the cost of requests not yet charged when the budget ran out. The ids of the
/// budgets read are recorded with the server check's decision, and a charge goes to exactly
/// those budgets.
#[derive(Clone)]
pub struct LedgerBudgets {
    pub pool: Pool,
    pub zone: Zone,
}

impl BudgetStage for LedgerBudgets {
    async fn check(
        &self,
        caller: &Caller,
        target: &Target<'_>,
        now: SystemTime,
    ) -> Result<BudgetDecision, Error> {
        if *target.point == Point::Gateway {
            return Ok(BudgetDecision {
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

/// The usage one report gives for one request, as [`crate::charging`] reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: Option<i64>,
    /// Uncached input tokens with no reliable split between text, audio and images.
    pub unsplit_input: i64,
    pub cache_read: Option<i64>,
    pub cache_write: Option<i64>,
    pub input_audio: Option<i64>,
    pub input_image: Option<i64>,
    pub output_tokens: Option<i64>,
    pub reasoning: Option<i64>,
    pub output_audio: Option<i64>,
    /// Seconds of audio transcribed, in thousandths of a second.
    pub audio_millis: Option<i64>,
    /// The service tier the provider reports it served the request at.
    pub service_tier: Option<String>,
    /// The model that actually answered.
    pub served_model: Option<String>,
    /// The HTTP status answered to the caller.
    pub status: Option<i64>,
}

impl Usage {
    /// Whether the report gives any usage count.
    pub fn has_counts(&self) -> bool {
        [
            self.input_tokens,
            self.cache_read,
            self.cache_write,
            self.input_audio,
            self.input_image,
            self.output_tokens,
            self.reasoning,
            self.output_audio,
            self.audio_millis,
        ]
        .iter()
        .any(Option::is_some)
    }
}

/// A usage report for one request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub request_id: String,
    pub usage: Usage,
}

/// What happened to a batch of usage reports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChargeOutcome {
    /// Reports charged now.
    pub charged: u64,
    /// Reports for requests already charged, by an earlier batch or earlier in this one.
    pub duplicates: u64,
    /// Reports with usage counts that cannot be charged to anyone: no gateway allow in the audit
    /// log for their request id, no server allow (no server attempt was allowed, so no model
    /// could have answered), or a gateway allow that names nobody. They are counted for an alert.
    pub unmatched: u64,
    /// Reports with nothing to charge or record as unpriced: no usage counts, and no count from
    /// the gateway check or per request, such as a failed call or a KServe model's metadata. No
    /// charge is recorded for them.
    pub without_usage: u64,
    /// The requests charged now, for the spending metrics and the unpriced-usage warnings.
    pub requests: Vec<ChargedRequest>,
}

/// A request charged now: whom it is charged to, its model and server label, its cost, its
/// token counts, and its usage that could not be priced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChargedRequest {
    pub request_id: String,
    pub owners: Owners,
    pub model: Option<String>,
    pub server_label: String,
    pub cost_nanos: i64,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub unpriced: Vec<pricing::Unpriced>,
}

/// A charge for one request that was new in this batch: its cost, when it started, and the
/// budgets its last allowed server check recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
struct NewCharge {
    cost_nanos: i64,
    started_at: i64,
    budget_ids: Vec<i64>,
}

/// The charge's first statement: for request ids `$1`, each request's gateway allow (when it
/// was allowed, in microseconds and whole seconds since 1970, whom it is charged to, its model,
/// and the counts and service tier its gateway check read), its last allowed server check (the
/// server label and the budgets it read), the provider route of that model and label, whether
/// the request is already charged, its policy action, and the image size and quality its gateway
/// check read. A request without both allows is left out.
pub const CHARGE_READ: &str = "SELECT i.request_id,
            (extract(epoch FROM a.recorded_at) * 1000000)::bigint,
            floor(extract(epoch FROM a.recorded_at))::bigint,
            a.user_id, a.team_id, a.org_id, a.model, a.input_characters, a.image_count,
            a.service_tier, s.server_label, s.budget_ids, r.id,
            EXISTS (SELECT FROM charges c WHERE c.request_id = i.request_id), a.action,
            a.image_size, a.image_quality
     FROM unnest($1::text[]) AS i(request_id)
     JOIN audit_log a
       ON a.request_id = split_part(i.request_id, ':', 1) AND a.point = 'gateway' AND a.allowed
      -- Only response reports from the claimed socket can charge a live session.
      -- Its ordinary gateway access log has the bare session id.
      AND CASE WHEN a.action = 'realtime'
               THEN strpos(i.request_id, ':') > 0 AND EXISTS
                    (SELECT FROM realtime_sessions rs WHERE rs.request_id = a.request_id)
               ELSE i.request_id = a.request_id END
     -- The last attempt allowed is the one whose answer was reported. No allowed attempt means
     -- no model answered, so nothing can be charged.
     JOIN LATERAL (
         SELECT server_label, budget_ids FROM audit_log
         WHERE request_id = a.request_id AND point = 'server' AND allowed
         ORDER BY id DESC LIMIT 1
     ) s ON true
     LEFT JOIN provider_routes r ON r.model = a.model AND r.server_label = s.server_label";

/// Inserts the charges `$1` (request ids) with costs `$2`, routes `$3`, price versions `$4`,
/// served models `$5`, counts `$6` (JSON text) and the input, output, cache read and cache write
/// tokens their reports gave (`$7` to `$10`, compared by the reconciliation), each started when
/// its gateway check allowed it, unless already there; returns the request ids inserted now.
const CHARGE_INSERT: &str =
    "INSERT INTO charges (request_id, cost_nanos, started_at, price_source, route_id,
                          price_version_id, served_model, counts, reported_input_tokens,
                          reported_output_tokens, reported_cache_read_tokens,
                          reported_cache_write_tokens)
     SELECT t.request_id, t.cost_nanos, a.recorded_at, 'price_list', t.route_id, t.version_id,
            t.served_model, t.counts::jsonb, t.input, t.output, t.cache_read, t.cache_write
     FROM unnest($1::text[], $2::bigint[], $3::bigint[], $4::bigint[], $5::text[], $6::text[],
                 $7::bigint[], $8::bigint[], $9::bigint[], $10::bigint[])
          AS t(request_id, cost_nanos, route_id, version_id, served_model, counts, input, output,
               cache_read, cache_write)
     JOIN audit_log a
       ON a.request_id = split_part(t.request_id, ':', 1) AND a.point = 'gateway' AND a.allowed
     -- Overlapping batches insert in the same order, so they cannot deadlock.
     ORDER BY t.request_id
     ON CONFLICT (request_id) DO NOTHING
     RETURNING request_id";

/// A request read by [`CHARGE_READ`] and priced, not charged yet.
struct Pending<'a> {
    request_id: &'a str,
    report: &'a Report,
    owners: Owners,
    model: Option<String>,
    server_label: String,
    started_at: i64,
    budget_ids: Vec<i64>,
    route_id: Option<i64>,
    version_id: Option<i64>,
    priced: pricing::Priced,
}

/// Charges a batch of usage reports in one transaction.
///
/// Each request is priced from its usage counts at the price version of its provider route in
/// effect when its gateway check allowed it (see [`crate::pricing`]). The route is the request's
/// model and the server label of its last allowed server check, the attempt that answered. The
/// counts its gateway check read (images and speech characters) and its requested service tier
/// come from the gateway allow's audit record. The prices are those committed when the charge
/// starts: the catalog held is read again first if it is older.
///
/// Each request is charged once: its row in `charges` is inserted only if absent, and only
/// requests inserted now get items and unpriced-usage events and add to the budgets, so a
/// repeated report changes nothing. A request is charged only if the gateway check and at least
/// one server check allowed it. Its cost is added to exactly the budgets its last allowed server
/// check read, recorded with that check's decision, in the period (in `zone`) in which the
/// request started (the time of its gateway allow). A budget added after the check is not
/// charged, and a budget removed since is skipped. If the transaction fails, nothing is charged
/// and the whole batch can be sent again.
///
/// Running totals stop at the largest count rather than overflowing, a budget the code cannot
/// read is skipped (its owner's checks are refused on the same budget), and a report whose
/// request cannot be charged to anyone is counted as unmatched.
pub async fn charge(
    pool: &Pool,
    prices: &PriceCatalog,
    reports: &[Report],
    zone: &Zone,
) -> Result<ChargeOutcome, Error> {
    let (distinct, within_batch_duplicates) = distinct_reports(reports);
    let request_ids: Vec<&str> = distinct.keys().copied().collect();
    let mut client = pool.get().await?;
    let transaction = client.transaction().await?;
    let revision = prices_revision(&*transaction).await?;
    let catalog = prices.at_least(&*transaction, revision).await?;
    let read = transaction.prepare_cached(CHARGE_READ).await?;
    let rows = transaction.query(&read, &[&request_ids]).await?;
    let mut outcome = ChargeOutcome {
        duplicates: within_batch_duplicates,
        ..ChargeOutcome::default()
    };
    // A report the read left out has no gateway allow or no server allow. Without any usage
    // count (a model list, a health path, an attempt every server check refused) there was
    // nothing to charge; with usage it is unmatched: usage no one can be charged for.
    let read_ids: HashSet<&str> = rows
        .iter()
        .map(|row| row.try_get::<_, &str>(0))
        .collect::<Result<_, _>>()?;
    for (request_id, report) in &distinct {
        if !read_ids.contains(request_id) {
            if report.usage.has_counts() {
                outcome.unmatched += 1;
            } else {
                outcome.without_usage += 1;
            }
        }
    }
    let mut pending = Vec::with_capacity(rows.len());
    for row in &rows {
        if row.try_get::<_, bool>(13)? {
            outcome.duplicates += 1;
            continue;
        }
        let request_id: &str = row.try_get(0)?;
        let Some(report) = distinct.get(request_id).copied() else {
            continue;
        };
        let allowed_at: i64 = row.try_get(1)?;
        let route_id: Option<i64> = row.try_get(12)?;
        let usage = &report.usage;
        let requested_tier: Option<String> = row.try_get(9)?;
        let counts = pricing::Counts {
            input_tokens: usage.input_tokens,
            unsplit_input: usage.unsplit_input,
            cache_read: usage.cache_read,
            cache_write: usage.cache_write,
            input_audio: usage.input_audio,
            input_image: usage.input_image,
            output_tokens: usage.output_tokens,
            reasoning: usage.reasoning,
            output_audio: usage.output_audio,
            audio_millis: usage.audio_millis,
            images: row.try_get(8)?,
            characters: row.try_get(7)?,
            succeeded: usage
                .status
                .is_some_and(|status| (200..300).contains(&status)),
            // Reading a KServe model's metadata (`list`) uses no model.
            model_call: row.try_get::<_, Option<&str>>(14)? != Some("list"),
            service_tier: usage.service_tier.clone().or(requested_tier),
            image_size: row.try_get(15)?,
            image_quality: row.try_get(16)?,
        };
        let version = route_id.and_then(|route| catalog.in_effect(route, allowed_at));
        let price = match (route_id, version) {
            (None, _) => PriceAt::NoRoute,
            (Some(_), None) => PriceAt::NoPrice,
            (Some(_), Some(version)) => PriceAt::Version(version),
        };
        let priced = pricing::price(&counts, price);
        if priced.items.is_empty() && priced.unpriced.is_empty() {
            // Nothing to charge or record, such as a failed call or a KServe model's metadata.
            outcome.without_usage += 1;
            continue;
        }
        // A server check recorded before budgets were recorded with decisions has none.
        let budget_ids: Option<Vec<i64>> = row.try_get(11)?;
        pending.push(Pending {
            request_id,
            report,
            owners: Owners {
                user: row.try_get(3)?,
                team: row.try_get(4)?,
                org: row.try_get(5)?,
            },
            model: row.try_get(6)?,
            server_label: row.try_get(10)?,
            started_at: row.try_get(2)?,
            budget_ids: budget_ids.unwrap_or_default(),
            route_id,
            version_id: version.map(|version| version.id),
            priced,
        });
    }
    pending.sort_by_key(|request| request.request_id);

    // Another batch may charge the same requests at the same moment: only those this insert adds
    // are charged here.
    let insert = transaction.prepare_cached(CHARGE_INSERT).await?;
    let ids: Vec<&str> = pending.iter().map(|request| request.request_id).collect();
    let costs: Vec<i64> = pending
        .iter()
        .map(|request| request.priced.cost_nanos)
        .collect();
    let routes: Vec<Option<i64>> = pending.iter().map(|request| request.route_id).collect();
    let versions: Vec<Option<i64>> = pending.iter().map(|request| request.version_id).collect();
    let served: Vec<Option<&str>> = pending
        .iter()
        .map(|request| request.report.usage.served_model.as_deref())
        .collect();
    let counts: Vec<String> = pending
        .iter()
        .map(|request| request.priced.counts.to_string())
        .collect();
    let reported = |count: fn(&Usage) -> Option<i64>| -> Vec<Option<i64>> {
        pending
            .iter()
            .map(|request| count(&request.report.usage))
            .collect()
    };
    let input = reported(|usage| usage.input_tokens);
    let output = reported(|usage| usage.output_tokens);
    let cache_read = reported(|usage| usage.cache_read);
    let cache_write = reported(|usage| usage.cache_write);
    let parameters: [&(dyn ToSql + Sync); 10] = [
        &ids,
        &costs,
        &routes,
        &versions,
        &served,
        &counts,
        &input,
        &output,
        &cache_read,
        &cache_write,
    ];
    let inserted: BTreeSet<String> = transaction
        .query(&insert, &parameters)
        .await?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?;
    outcome.duplicates += (pending.len() - inserted.len()) as u64;
    pending.retain(|request| inserted.contains(request.request_id));
    // Ordinary charges inherit their reporting fields from the matching gateway decision
    // on insert. Voice responses share the session's decision. Copy its fields before the
    // transaction makes these charges visible to the roll-up worker.
    for id in inserted.iter().filter(|id| id.contains(':')) {
        let updated = transaction
            .execute(
                "UPDATE charges c SET user_id = a.user_id, team_id = a.team_id, org_id = a.org_id,
                                  model = a.model, model_group = a.model_group
             FROM audit_log a WHERE c.request_id = $1 AND a.request_id = split_part($1, ':', 1)
               AND a.point = 'gateway' AND a.allowed AND a.action = 'realtime'",
                &[id],
            )
            .await?;
        if updated != 1 {
            return Err("missing gateway approval for a live voice response".into());
        }
    }
    record_parts(&transaction, &pending).await?;

    let mut new_charges = Vec::with_capacity(pending.len());
    for request in pending {
        if request.owners.each().next().is_none() {
            // Checks never allow a request without an identity, so this is a fault in the audit
            // log. The request is recorded as charged, so it is not retried forever, but it adds
            // to no budget; it is counted as unmatched for the alert.
            outcome.unmatched += 1;
            continue;
        }
        new_charges.push(NewCharge {
            cost_nanos: request.priced.cost_nanos,
            started_at: request.started_at,
            budget_ids: request.budget_ids,
        });
        outcome.requests.push(ChargedRequest {
            request_id: request.request_id.to_owned(),
            owners: request.owners,
            model: request.model,
            server_label: request.server_label,
            cost_nanos: request.priced.cost_nanos,
            input_tokens: request.report.usage.input_tokens,
            output_tokens: request.report.usage.output_tokens,
            unpriced: request.priced.unpriced,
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

/// Writes the items and the unpriced-usage events of the requests charged now.
async fn record_parts(
    transaction: &deadpool_postgres::Transaction<'_>,
    charged: &[Pending<'_>],
) -> Result<(), Error> {
    let (mut ids, mut kinds, mut quantities, mut rates, mut conditions, mut amounts) = (
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    for request in charged {
        for item in &request.priced.items {
            ids.push(request.request_id);
            kinds.push(item.kind);
            quantities.push(pricing::quantity_text(item.quantity));
            rates.push(item.rate.as_str());
            conditions.push(item.condition.to_string());
            amounts.push(pricing::amount_text(item.amount));
        }
    }
    if !ids.is_empty() {
        let statement = transaction
            .prepare_cached(
                "INSERT INTO charge_items (request_id, part, quantity, rate, condition, amount)
                 SELECT request_id, part, quantity::numeric, rate::numeric, condition::jsonb,
                        amount::numeric
                 FROM unnest($1::text[], $2::text[], $3::text[], $4::text[], $5::text[],
                             $6::text[])
                      AS t(request_id, part, quantity, rate, condition, amount)",
            )
            .await?;
        let parameters: [&(dyn ToSql + Sync); 6] =
            [&ids, &kinds, &quantities, &rates, &conditions, &amounts];
        transaction.execute(&statement, &parameters).await?;
    }
    let (mut ids, mut models, mut labels, mut routes, mut kinds, mut quantities, mut reasons) = (
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    for request in charged {
        for part in &request.priced.unpriced {
            ids.push(request.request_id);
            models.push(request.model.as_deref());
            labels.push(request.server_label.as_str());
            routes.push(request.route_id);
            kinds.push(part.kind);
            quantities.push(pricing::quantity_text(part.quantity));
            reasons.push(part.reason.name());
        }
    }
    if !ids.is_empty() {
        let statement = transaction
            .prepare_cached(
                "INSERT INTO unpriced_usage
                     (request_id, model, server_label, route_id, usage_kind, quantity, reason)
                 SELECT request_id, model, server_label, route_id, usage_kind,
                        quantity::numeric, reason
                 FROM unnest($1::text[], $2::text[], $3::text[], $4::bigint[], $5::text[],
                             $6::text[], $7::text[])
                      AS t(request_id, model, server_label, route_id, usage_kind, quantity,
                           reason)",
            )
            .await?;
        let parameters: [&(dyn ToSql + Sync); 7] = [
            &ids,
            &models,
            &labels,
            &routes,
            &kinds,
            &quantities,
            &reasons,
        ];
        transaction.execute(&statement, &parameters).await?;
    }
    Ok(())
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

    fn report(id: &str, input_tokens: i64) -> Report {
        Report {
            request_id: id.to_owned(),
            usage: Usage {
                input_tokens: Some(input_tokens),
                ..Usage::default()
            },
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
                .map(|report| report.usage.input_tokens)
                .collect::<Vec<_>>(),
            [Some(5), Some(7), Some(3)]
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
