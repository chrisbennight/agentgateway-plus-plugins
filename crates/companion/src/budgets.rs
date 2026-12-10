//! Budgets from the settings file: the time zone their periods follow, the default budgets of
//! new users, teams, and organizations, and the initial budgets of named owners.
//!
//! At startup, after migrations, [`apply`] writes them to the database in one transaction:
//!
//! - **Defaults**, when the settings list them (even as an empty list), replace every row of
//!   `default_budgets`. A record created from then on receives them (see `callers.rs`); records
//!   that already exist keep the budgets they have. When the settings leave defaults out, the
//!   stored defaults are kept, so they can be managed elsewhere.
//! - **Initial budgets** are added for their named owner only if the owner has no budget with
//!   the same period yet (for a custom period: the same length and the same boundaries, whichever
//!   of its starts is named), so starting again adds nothing, and a budget changed in the database is
//!   never overwritten. The owner's record is created too if it does not exist, so an owner named
//!   here never receives the default budgets as well: its budgets are exactly the ones listed
//!   (plus any added in the database).
//!
//! Instances that start at the same time take turns through a Postgres advisory lock, so the
//! defaults are replaced whole by one instance at a time and an initial budget is added once.

use crate::Error;
use crate::config::{BudgetEntry, BudgetSettings};
use crate::ledger::OwnerKind;
use crate::money::parse_limit;
use crate::period::{MAX_CUSTOM_LENGTH, Period, Zone};

/// The longest owner id accepted, in bytes: the same limit as identity values in checks.
const MAX_ID_BYTES: usize = 512;

/// The key of the advisory lock held while the settings' budgets are written: any fixed number,
/// unique to this purpose within the database. It spells "agwbudg1" in ASCII.
pub const SETTINGS_LOCK: i64 = 0x6167_7762_7564_6731;

/// One budget from the settings, checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetSpec {
    pub owner_kind: OwnerKind,
    /// The owner, for an initial budget; `None` for a default.
    pub owner_id: Option<String>,
    pub period: Period,
    pub limit_nanos: i64,
}

/// The budget settings, checked.
#[derive(Clone, Debug, PartialEq)]
pub struct Budgets {
    pub zone: Zone,
    pub defaults: Option<Vec<BudgetSpec>>,
    pub initial: Vec<BudgetSpec>,
}

impl Budgets {
    /// Checks the settings. Errors name the setting, never a configured value.
    pub fn from_settings(settings: &BudgetSettings) -> Result<Self, Error> {
        let zone = Zone::named(&settings.time_zone)
            .map_err(|error| format!("budgets.time_zone: {error}"))?;
        let defaults = match &settings.defaults {
            None => None,
            Some(entries) => Some(parse_all(entries, &zone, "budgets.defaults", false)?),
        };
        let initial = parse_all(&settings.initial, &zone, "budgets.initial", true)?;
        Ok(Self {
            zone,
            defaults,
            initial,
        })
    }
}

fn parse_all(
    entries: &[BudgetEntry],
    zone: &Zone,
    list: &str,
    named: bool,
) -> Result<Vec<BudgetSpec>, Error> {
    let mut specs: Vec<BudgetSpec> = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let place = format!("{list}[{index}]");
        let spec = parse_entry(entry, zone, named).map_err(|error| format!("{place}: {error}"))?;
        // Two budgets of one owner with the same periods (custom starts a whole number of
        // lengths apart count as the same) would always be charged the same, so only the
        // smaller would matter; listing both is a mistake.
        if specs.iter().any(|other| {
            other.owner_kind == spec.owner_kind
                && other.owner_id == spec.owner_id
                && other.period.same_periods(spec.period)
        }) {
            return Err(format!("{place}: the same owner and period are listed twice").into());
        }
        specs.push(spec);
    }
    Ok(specs)
}

fn parse_entry(entry: &BudgetEntry, zone: &Zone, named: bool) -> Result<BudgetSpec, Error> {
    let owner_kind = match entry.owner.as_str() {
        "user" => OwnerKind::User,
        "team" => OwnerKind::Team,
        "organization" => OwnerKind::Org,
        _ => return Err("owner must be user, team, or organization".into()),
    };
    let owner_id = match (&entry.id, named) {
        (Some(id), true) => {
            if id.is_empty() || id.len() > MAX_ID_BYTES || id.contains('\0') {
                return Err(
                    format!("id must be 1 to {MAX_ID_BYTES} bytes without NUL characters").into(),
                );
            }
            Some(id.clone())
        }
        (None, true) => return Err("id is missing: an initial budget names its owner".into()),
        (Some(_), false) => {
            return Err("id is not allowed: a default applies to every new owner".into());
        }
        (None, false) => None,
    };
    let period = match (entry.period.as_str(), &entry.length, &entry.start) {
        ("custom", Some(length), Some(start)) => Period::Custom {
            length: parse_length(length)?,
            anchor: zone
                .local_to_epoch(start)
                .map_err(|_| "start must be a local date and time such as 2026-01-01T09:00:00")?,
        },
        ("custom", _, _) => return Err("a custom period needs both length and start".into()),
        (kind @ ("hour" | "day" | "week" | "month"), None, None) => {
            Period::from_parts(kind, None, None).ok_or("period is not valid")?
        }
        ("hour" | "day" | "week" | "month", _, _) => {
            return Err("length and start are only for a custom period".into());
        }
        _ => return Err("period must be hour, day, week, month, or custom".into()),
    };
    let limit_nanos = parse_limit(&entry.limit)
        .map_err(|_| "limit must be dollars as text, such as \"5.00\", up to one billion")?;
    Ok(BudgetSpec {
        owner_kind,
        owner_id,
        period,
        limit_nanos,
    })
}

/// A custom period's length, such as `6h`, `90m`, or `1h 30m`: whole seconds from one second to
/// 366 days.
fn parse_length(text: &str) -> Result<i64, Error> {
    let message = "length must be a duration such as \"6h\" or \"90m\", in whole seconds, from 1 \
                   second to 366 days";
    let duration: jiff::SignedDuration = text.parse().map_err(|_| message)?;
    if duration.subsec_nanos() != 0 || !(1..=MAX_CUSTOM_LENGTH).contains(&duration.as_secs()) {
        return Err(message.into());
    }
    Ok(duration.as_secs())
}

/// What [`apply`] changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    /// How many default budgets are stored now, if the settings replaced them.
    pub defaults: Option<usize>,
    /// How many initial budgets were added now.
    pub initial_added: usize,
}

/// Writes the settings' default and initial budgets (see the module documentation).
pub async fn apply(
    client: &mut tokio_postgres::Client,
    budgets: &Budgets,
) -> Result<Applied, Error> {
    let transaction = client.transaction().await?;
    // Read committed, whatever the database's default, so after waiting for the lock each
    // statement sees what the instance that held it committed.
    transaction
        .batch_execute("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .await?;
    transaction
        .execute("SELECT pg_advisory_xact_lock($1)", &[&SETTINGS_LOCK])
        .await?;
    let mut applied = Applied::default();

    if let Some(defaults) = &budgets.defaults {
        transaction
            .execute("DELETE FROM default_budgets", &[])
            .await?;
        let mut kinds = Vec::new();
        let mut periods = Vec::new();
        let mut lengths = Vec::new();
        let mut anchors = Vec::new();
        let mut limits = Vec::new();
        for spec in defaults {
            let (length, anchor) = spec.period.custom_parts();
            kinds.push(spec.owner_kind.stored());
            periods.push(spec.period.name());
            lengths.push(length);
            anchors.push(anchor);
            limits.push(spec.limit_nanos);
        }
        // Rows are numbered in the order listed, which is the order new records receive them.
        transaction
            .execute(
                "INSERT INTO default_budgets (owner_kind, period_kind, period_seconds,
                                              period_anchor, limit_nanos)
                 SELECT kind, period, length, to_timestamp(anchor), amount
                 FROM unnest($1::text[], $2::text[], $3::bigint[], $4::bigint[], $5::bigint[])
                      WITH ORDINALITY AS t(kind, period, length, anchor, amount, position)
                 ORDER BY position",
                &[&kinds, &periods, &lengths, &anchors, &limits],
            )
            .await?;
        applied.defaults = Some(defaults.len());
    }

    for spec in &budgets.initial {
        let Some(owner) = &spec.owner_id else {
            continue;
        };
        let create_owner = match spec.owner_kind {
            OwnerKind::User => "INSERT INTO users (id) VALUES ($1) ON CONFLICT (id) DO NOTHING",
            OwnerKind::Team => "INSERT INTO teams (id) VALUES ($1) ON CONFLICT (id) DO NOTHING",
            OwnerKind::Org => {
                "INSERT INTO organizations (id) VALUES ($1) ON CONFLICT (id) DO NOTHING"
            }
        };
        transaction.execute(create_owner, &[owner]).await?;
        let (length, anchor) = spec.period.custom_parts();
        let added = transaction
            .execute(
                "INSERT INTO budgets (owner_kind, owner_id, period_kind, period_seconds,
                                      period_anchor, limit_nanos)
                 SELECT $1::text, $2::text, $3::text, $4::bigint, to_timestamp($5::bigint),
                        $6::bigint
                 WHERE NOT EXISTS (
                     SELECT 1 FROM budgets
                     WHERE owner_kind = $1::text AND owner_id = $2::text
                       AND period_kind = $3::text
                       AND period_seconds IS NOT DISTINCT FROM $4::bigint
                       -- Custom periods whose starts are a whole number of lengths apart have
                       -- the same boundaries, so they are the same period. The start is read
                       -- in whole seconds, as the ledger reads it.
                       AND ($4::bigint IS NULL OR mod(
                           floor(extract(epoch FROM period_anchor))::bigint - $5::bigint,
                           $4::bigint
                       ) = 0)
                 )",
                &[
                    &spec.owner_kind.stored(),
                    owner,
                    &spec.period.name(),
                    &length,
                    &anchor,
                    &spec.limit_nanos,
                ],
            )
            .await?;
        applied.initial_added += added as usize;
    }
    transaction.commit().await?;
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(owner: &str, id: Option<&str>, period: &str, limit: &str) -> BudgetEntry {
        BudgetEntry {
            owner: owner.to_owned(),
            id: id.map(str::to_owned),
            period: period.to_owned(),
            limit: limit.to_owned(),
            length: None,
            start: None,
        }
    }

    fn settings(defaults: Option<Vec<BudgetEntry>>, initial: Vec<BudgetEntry>) -> BudgetSettings {
        BudgetSettings {
            time_zone: "Asia/Kolkata".to_owned(),
            defaults,
            initial,
        }
    }

    #[test]
    fn settings_become_checked_budgets() {
        let custom = BudgetEntry {
            length: Some("6h".to_owned()),
            start: Some("2026-01-01T00:00:00".to_owned()),
            ..entry("team", Some("ml-platform"), "custom", "2")
        };
        let budgets = Budgets::from_settings(&settings(
            Some(vec![
                entry("user", None, "hour", "0.50"),
                entry("user", None, "week", "10"),
            ]),
            vec![entry("organization", Some("acme"), "month", "1000"), custom],
        ))
        .expect("valid");
        assert_eq!(budgets.zone.name(), "Asia/Kolkata");
        let defaults = budgets.defaults.expect("defaults");
        assert_eq!(defaults[0].owner_kind, OwnerKind::User);
        assert_eq!(defaults[0].owner_id, None);
        assert_eq!(defaults[0].limit_nanos, 500_000_000);
        assert_eq!(defaults[1].period, Period::Week);
        assert_eq!(budgets.initial[0].owner_kind, OwnerKind::Org);
        // Midnight in India is 18:30 UTC the day before.
        assert_eq!(
            budgets.initial[1].period,
            Period::Custom {
                length: 6 * 3_600,
                anchor: 1_767_205_800
            }
        );
        assert_eq!(
            Budgets::from_settings(&settings(None, Vec::new()))
                .expect("valid")
                .defaults,
            None,
            "defaults left out keep the stored ones"
        );
    }

    #[test]
    fn mistakes_are_refused_by_place_without_repeating_values() {
        let custom = |length: Option<&str>, start: Option<&str>| BudgetEntry {
            length: length.map(str::to_owned),
            start: start.map(str::to_owned),
            ..entry("team", Some("blue"), "custom", "1")
        };
        let cases = [
            (
                settings(Some(vec![entry("group", None, "day", "1")]), vec![]),
                "budgets.defaults[0]",
            ),
            (
                settings(Some(vec![entry("user", Some("x"), "day", "1")]), vec![]),
                "budgets.defaults[0]",
            ),
            (
                settings(None, vec![entry("team", None, "day", "1")]),
                "budgets.initial[0]",
            ),
            (
                settings(None, vec![entry("team", Some(""), "day", "1")]),
                "budgets.initial[0]",
            ),
            (
                settings(None, vec![entry("team", Some("b"), "fortnight", "1")]),
                "budgets.initial[0]",
            ),
            (
                settings(None, vec![entry("team", Some("b"), "day", "-1")]),
                "budgets.initial[0]",
            ),
            (
                settings(None, vec![entry("team", Some("b"), "day", "SecretValue9")]),
                "budgets.initial[0]",
            ),
            (
                settings(None, vec![custom(Some("6h"), None)]),
                "budgets.initial[0]",
            ),
            (
                settings(
                    None,
                    vec![custom(Some("1.5s"), Some("2026-01-01T00:00:00"))],
                ),
                "budgets.initial[0]",
            ),
            (
                settings(
                    None,
                    vec![custom(Some("367d"), Some("2026-01-01T00:00:00"))],
                ),
                "budgets.initial[0]",
            ),
            (
                settings(None, vec![custom(Some("6h"), Some("SecretValue9"))]),
                "budgets.initial[0]",
            ),
            (
                settings(
                    None,
                    vec![BudgetEntry {
                        length: Some("6h".to_owned()),
                        ..entry("team", Some("b"), "day", "1")
                    }],
                ),
                "budgets.initial[0]",
            ),
            (
                settings(
                    None,
                    vec![
                        entry("team", Some("b"), "day", "1"),
                        entry("team", Some("b"), "day", "2"),
                    ],
                ),
                "budgets.initial[1]",
            ),
            // Starts six hours apart, six hours long: the same periods.
            (
                settings(
                    None,
                    vec![
                        custom(Some("6h"), Some("2026-01-01T00:00:00")),
                        custom(Some("6h"), Some("2026-01-01T06:00:00")),
                    ],
                ),
                "budgets.initial[1]",
            ),
        ];
        for (settings, place) in cases {
            let error = Budgets::from_settings(&settings)
                .expect_err(place)
                .to_string();
            assert!(error.starts_with(place), "{error}");
            assert!(!error.contains("SecretValue9"), "{error}");
        }
        let unknown_zone = BudgetSettings {
            time_zone: "SecretValue9/Nowhere".to_owned(),
            ..BudgetSettings::default()
        };
        let error = Budgets::from_settings(&unknown_zone)
            .expect_err("unknown zone")
            .to_string();
        assert!(error.starts_with("budgets.time_zone"), "{error}");
        assert!(!error.contains("SecretValue9"), "{error}");
    }

    #[test]
    fn the_same_period_for_different_owners_is_fine() {
        Budgets::from_settings(&settings(
            None,
            vec![
                entry("team", Some("blue"), "day", "1"),
                entry("organization", Some("blue"), "day", "1"),
                entry("team", Some("blue"), "week", "1"),
            ],
        ))
        .expect("valid");
    }
}
