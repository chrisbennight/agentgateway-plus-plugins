//! Budget periods: where each period starts and ends.
//!
//! Every period starts at a fixed boundary in the configured time zone ([`Zone`], UTC by
//! default): the top of the hour, midnight, Monday at midnight, the first of the month, or, for a
//! custom length, a whole number of lengths after a chosen starting point. Spending resets when a
//! period ends. Times are whole seconds since the Unix epoch (1970-01-01T00:00:00Z); leap
//! seconds do not exist in that count.
//!
//! In a time zone with daylight saving time, local days, weeks, and months are as long as the
//! clocks make them: the day the clocks go forward is 23 hours long, and the day they go back is
//! 25. Custom periods are counted in real seconds from their starting point, whatever the time
//! zone, so every custom period has the same length.

use jiff::tz::TimeZone;
use jiff::{Span, Timestamp, ZonedDateTime};

use crate::Error;

const SECONDS_PER_HOUR: i64 = 3_600;
const SECONDS_PER_DAY: i64 = 86_400;
const QUARTER_HOUR: i64 = 900;

/// The longest custom period: 366 days. Longer periods are refused, which also keeps the
/// arithmetic on period starts and ends far from the limits of a 64-bit count.
pub const MAX_CUSTOM_LENGTH: i64 = 366 * SECONDS_PER_DAY;

/// The time zone in which hours, days, weeks, and months start. Every instance of the service
/// must use the same one: charges are added to the period row a boundary names, and checks read
/// the row of the current period.
#[derive(Clone, Debug, PartialEq)]
pub struct Zone {
    zone: TimeZone,
}

impl Default for Zone {
    fn default() -> Self {
        Self::utc()
    }
}

impl Zone {
    pub fn utc() -> Self {
        Self {
            zone: TimeZone::UTC,
        }
    }

    /// The time zone with this IANA name, such as `Europe/Berlin` or `UTC`, from the time zone
    /// database built into the service.
    pub fn named(name: &str) -> Result<Self, Error> {
        TimeZone::get(name)
            .map(|zone| Self { zone })
            .map_err(|_| "unknown time zone; use an IANA name such as UTC or Europe/Berlin".into())
    }

    /// The time zone's IANA name.
    pub fn name(&self) -> &str {
        self.zone.iana_name().unwrap_or("UTC")
    }

    /// `time` in this time zone.
    fn local(&self, time: i64) -> Result<ZonedDateTime, Error> {
        Ok(Timestamp::from_second(time)?.to_zoned_datetime(self.zone.clone()))
    }

    /// `time` written in RFC 3339 form with this time zone's offset at that moment, for example
    /// `2026-12-08T00:00:00+05:30`, or with `Z` where the offset is zero.
    pub fn show(&self, time: i64) -> String {
        let Ok(timestamp) = Timestamp::from_second(time) else {
            return time.to_string();
        };
        let offset = self.zone.to_offset(timestamp);
        if offset.seconds() == 0 {
            timestamp.to_string()
        } else {
            timestamp.display_with_offset(offset).to_string()
        }
    }

    /// `time` as a local date and time in this time zone without an offset, such as
    /// `2026-01-01T09:00:00`, the form [`Zone::local_to_epoch`] reads.
    pub fn local_text(&self, time: i64) -> Option<String> {
        let local = self.local(time).ok()?.datetime();
        Some(local.strftime("%Y-%m-%dT%H:%M:%S").to_string())
    }

    /// Seconds since the epoch of a local date and time in this time zone, such as
    /// `2026-01-01T09:00:00`. A time the clocks skip is moved forward by the gap; a time they
    /// repeat is the earlier of the two.
    pub fn local_to_epoch(&self, text: &str) -> Result<i64, Error> {
        let local: jiff::civil::DateTime = text.parse()?;
        Ok(local
            .to_zoned_datetime(self.zone.clone())?
            .timestamp()
            .as_second())
    }
}

/// How a budget's spending is divided into periods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Period {
    Hour,
    Day,
    Week,
    Month,
    /// Periods of `length` seconds; one of them starts at `anchor`.
    Custom {
        length: i64,
        anchor: i64,
    },
}

impl Period {
    /// Reads a period from the names stored in the database. `length` and `anchor` are used only
    /// for custom periods, whose length must be positive and at most [`MAX_CUSTOM_LENGTH`].
    pub fn from_parts(kind: &str, length: Option<i64>, anchor: Option<i64>) -> Option<Self> {
        match kind {
            "hour" => Some(Self::Hour),
            "day" => Some(Self::Day),
            "week" => Some(Self::Week),
            "month" => Some(Self::Month),
            "custom" => match (length, anchor) {
                (Some(length), Some(anchor)) if (1..=MAX_CUSTOM_LENGTH).contains(&length) => {
                    Some(Self::Custom { length, anchor })
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// The name stored in the database.
    pub fn name(self) -> &'static str {
        match self {
            Self::Hour => "hour",
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Custom { .. } => "custom",
        }
    }

    /// The custom length in seconds, and the starting point, if this is a custom period.
    pub fn custom_parts(self) -> (Option<i64>, Option<i64>) {
        match self {
            Self::Custom { length, anchor } => (Some(length), Some(anchor)),
            _ => (None, None),
        }
    }

    /// True when both divide time into the same periods: the same kind, and for custom periods
    /// the same length with starts a whole number of lengths apart.
    pub fn same_periods(self, other: Self) -> bool {
        match (self, other) {
            (
                Self::Custom { length, anchor },
                Self::Custom {
                    length: other_length,
                    anchor: other_anchor,
                },
            ) => length == other_length && (anchor - other_anchor).rem_euclid(length) == 0,
            _ => self == other,
        }
    }

    /// The period as shown to callers, after "per": `hour`, `day`, `week`, `month`, or a custom
    /// length such as `6 hours` or `90 minutes`.
    pub fn describe(self) -> String {
        let Self::Custom { length, .. } = self else {
            return self.name().to_owned();
        };
        let (count, unit) = if length % SECONDS_PER_DAY == 0 {
            (length / SECONDS_PER_DAY, "day")
        } else if length % SECONDS_PER_HOUR == 0 {
            (length / SECONDS_PER_HOUR, "hour")
        } else if length % 60 == 0 {
            (length / 60, "minute")
        } else {
            (length, "second")
        };
        if count == 1 {
            unit.to_owned()
        } else {
            format!("{count} {unit}s")
        }
    }

    /// The start of the period that contains `time`, in `zone`.
    pub fn start(self, time: i64, zone: &Zone) -> Result<i64, Error> {
        Ok(match self {
            // The local time with its minutes and seconds set to zero, at the offset in force at
            // `time` where that time exists with it. So the hour the clocks repeat is two hours,
            // each with its own offset.
            Self::Hour => zone
                .local(time)?
                .with()
                .minute(0)
                .second(0)
                .subsec_nanosecond(0)
                .build()?
                .timestamp()
                .as_second(),
            Self::Day => zone.local(time)?.start_of_day()?.timestamp().as_second(),
            Self::Week => {
                let date = zone.local(time)?.date();
                let back = i64::from(date.weekday().to_monday_zero_offset());
                let monday = date.checked_sub(Span::new().days(back))?;
                midnight(monday, zone)?
            }
            Self::Month => midnight(zone.local(time)?.date().first_of_month(), zone)?,
            Self::Custom { length, anchor } => anchor + (time - anchor).div_euclid(length) * length,
        })
    }

    /// The end of the period that starts at `start`, which is also the start of the next one.
    /// `start` must be a value returned by [`Period::start`] for the same zone.
    pub fn end(self, start: i64, zone: &Zone) -> Result<i64, Error> {
        Ok(match self {
            // Normally an hour later. Where the clocks move by half an hour, one local hour can
            // be shorter or longer. Every offset in use is a whole number of quarter hours, so
            // each boundary is on a quarter hour in UTC, and the next is found by stepping.
            Self::Hour => {
                let usual = start + SECONDS_PER_HOUR;
                if Self::Hour.start(usual - 1, zone)? == start
                    && Self::Hour.start(usual, zone)? == usual
                {
                    usual
                } else {
                    let mut next = start + QUARTER_HOUR;
                    while next < start + 2 * SECONDS_PER_HOUR
                        && Self::Hour.start(next, zone)? == start
                    {
                        next += QUARTER_HOUR;
                    }
                    next
                }
            }
            Self::Day => midnight(zone.local(start)?.date().tomorrow()?, zone)?,
            Self::Week => midnight(
                zone.local(start)?.date().checked_add(Span::new().days(7))?,
                zone,
            )?,
            Self::Month => midnight(zone.local(start)?.date().last_of_month().tomorrow()?, zone)?,
            Self::Custom { length, .. } => start + length,
        })
    }
}

/// The first moment of `date` in `zone`: midnight, or the end of the gap where the clocks skip
/// midnight.
fn midnight(date: jiff::civil::Date, zone: &Zone) -> Result<i64, Error> {
    Ok(date
        .to_zoned_datetime(zone.zone.clone())?
        .start_of_day()?
        .timestamp()
        .as_second())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(name: &str) -> Zone {
        Zone::named(name).expect("a known zone")
    }

    /// Seconds since the epoch of a local date and time in `zone`.
    fn at(zone: &Zone, text: &str) -> i64 {
        zone.local_to_epoch(text).expect("a valid local time")
    }

    fn start(period: Period, time: i64, zone: &Zone) -> i64 {
        period.start(time, zone).expect("start")
    }

    fn end(period: Period, start: i64, zone: &Zone) -> i64 {
        period.end(start, zone).expect("end")
    }

    #[test]
    fn hour_and_day_periods_start_on_the_boundary_in_utc() {
        let utc = Zone::utc();
        let time = at(&utc, "2026-12-07T22:14:59");
        assert_eq!(
            start(Period::Hour, time, &utc),
            at(&utc, "2026-12-07T22:00:00")
        );
        assert_eq!(
            end(Period::Hour, at(&utc, "2026-12-07T22:00:00"), &utc),
            at(&utc, "2026-12-07T23:00:00")
        );
        assert_eq!(
            start(Period::Day, time, &utc),
            at(&utc, "2026-12-07T00:00:00")
        );
        assert_eq!(
            end(Period::Day, at(&utc, "2026-12-31T00:00:00"), &utc),
            at(&utc, "2027-01-01T00:00:00")
        );
        // The boundary itself belongs to the period it starts.
        let boundary = at(&utc, "2026-12-07T23:00:00");
        assert_eq!(start(Period::Hour, boundary, &utc), boundary);
        assert_eq!(
            start(Period::Hour, boundary - 1, &utc),
            at(&utc, "2026-12-07T22:00:00")
        );
    }

    #[test]
    fn hours_and_days_follow_the_zones_offset() {
        // India is five and a half hours ahead of UTC, so its hours start at half past in UTC
        // and its days at 18:30 UTC the day before.
        let india = zone("Asia/Kolkata");
        let utc = Zone::utc();
        let time = at(&utc, "2026-12-07T22:14:59");
        assert_eq!(
            start(Period::Hour, time, &india),
            at(&utc, "2026-12-07T21:30:00")
        );
        assert_eq!(
            end(Period::Hour, at(&utc, "2026-12-07T21:30:00"), &india),
            at(&utc, "2026-12-07T22:30:00")
        );
        assert_eq!(
            start(Period::Day, time, &india),
            at(&utc, "2026-12-07T18:30:00")
        );
        assert_eq!(
            end(Period::Day, at(&utc, "2026-12-07T18:30:00"), &india),
            at(&utc, "2026-12-08T18:30:00")
        );
        // Nepal is 5:45 ahead: its hours start at a quarter past in UTC. 22:14:59 UTC is
        // 03:59:59 there, in the hour that started at 21:15 UTC.
        let nepal = zone("Asia/Kathmandu");
        assert_eq!(
            start(Period::Hour, time, &nepal),
            at(&utc, "2026-12-07T21:15:00")
        );
    }

    #[test]
    fn days_are_as_long_as_the_clocks_make_them() {
        let new_york = zone("America/New_York");
        // The clocks go forward on 2026-03-08 and back on 2026-11-01.
        let forward = at(&new_york, "2026-03-08T12:00:00");
        let day = start(Period::Day, forward, &new_york);
        assert_eq!(day, at(&new_york, "2026-03-08T00:00:00"));
        assert_eq!(
            end(Period::Day, day, &new_york) - day,
            23 * SECONDS_PER_HOUR
        );
        let back = at(&new_york, "2026-11-01T12:00:00");
        let day = start(Period::Day, back, &new_york);
        assert_eq!(
            end(Period::Day, day, &new_york) - day,
            25 * SECONDS_PER_HOUR
        );
        // The hour the clocks repeat is two hours, one after the other.
        let first = at(&new_york, "2026-11-01T01:30:00");
        let first_hour = start(Period::Hour, first, &new_york);
        let second_hour = end(Period::Hour, first_hour, &new_york);
        assert_eq!(second_hour - first_hour, SECONDS_PER_HOUR);
        assert_eq!(
            start(Period::Hour, second_hour + 1_800, &new_york),
            second_hour
        );
    }

    #[test]
    fn weeks_start_on_monday_at_local_midnight() {
        let utc = Zone::utc();
        // 2026-12-07 is a Monday.
        let monday = at(&utc, "2026-12-07T00:00:00");
        assert_eq!(start(Period::Week, monday, &utc), monday);
        assert_eq!(
            start(Period::Week, at(&utc, "2026-12-13T23:59:59"), &utc),
            monday
        );
        assert_eq!(
            start(Period::Week, at(&utc, "2026-12-14T00:00:00"), &utc),
            at(&utc, "2026-12-14T00:00:00")
        );
        assert_eq!(
            end(Period::Week, monday, &utc),
            at(&utc, "2026-12-14T00:00:00")
        );
        // Before the epoch: 1969-12-31 (a Wednesday) is in the week of Monday 1969-12-29.
        assert_eq!(
            start(Period::Week, at(&utc, "1969-12-31T12:00:00"), &utc),
            at(&utc, "1969-12-29T00:00:00")
        );
        // Sunday evening in UTC is already Monday in Tokyo.
        let tokyo = zone("Asia/Tokyo");
        let sunday_evening = at(&utc, "2026-12-13T20:00:00");
        assert_eq!(
            start(Period::Week, sunday_evening, &tokyo),
            at(&tokyo, "2026-12-14T00:00:00")
        );
    }

    #[test]
    fn months_start_on_the_first_and_have_their_own_lengths() {
        let utc = Zone::utc();
        assert_eq!(
            start(Period::Month, at(&utc, "2026-12-31T23:59:59"), &utc),
            at(&utc, "2026-12-01T00:00:00")
        );
        assert_eq!(
            end(Period::Month, at(&utc, "2026-12-01T00:00:00"), &utc),
            at(&utc, "2027-01-01T00:00:00")
        );
        assert_eq!(
            end(Period::Month, at(&utc, "2028-02-01T00:00:00"), &utc)
                - at(&utc, "2028-02-01T00:00:00"),
            29 * SECONDS_PER_DAY
        );
        let berlin = zone("Europe/Berlin");
        assert_eq!(
            start(Period::Month, at(&utc, "2026-11-30T23:30:00"), &berlin),
            at(&berlin, "2026-12-01T00:00:00")
        );
    }

    #[test]
    fn custom_periods_count_real_seconds_from_their_anchor_in_any_zone() {
        let anchor = at(&Zone::utc(), "2026-01-01T09:00:00");
        let ninety_minutes = Period::Custom {
            length: 5_400,
            anchor,
        };
        for zone in [Zone::utc(), zone("America/New_York")] {
            assert_eq!(start(ninety_minutes, anchor, &zone), anchor);
            assert_eq!(start(ninety_minutes, anchor + 5_399, &zone), anchor);
            assert_eq!(start(ninety_minutes, anchor + 5_400, &zone), anchor + 5_400);
            assert_eq!(start(ninety_minutes, anchor - 1, &zone), anchor - 5_400);
            assert_eq!(end(ninety_minutes, anchor, &zone), anchor + 5_400);
        }
    }

    #[test]
    fn every_time_falls_inside_its_period() {
        let periods = [
            Period::Hour,
            Period::Day,
            Period::Week,
            Period::Month,
            Period::Custom {
                length: 7_777,
                anchor: 123,
            },
        ];
        for zone in [
            Zone::utc(),
            zone("Asia/Kolkata"),
            zone("America/New_York"),
            zone("Australia/Lord_Howe"),
        ] {
            let mut time = at(&Zone::utc(), "2025-12-25T00:00:00");
            let last = at(&Zone::utc(), "2027-03-01T00:00:00");
            while time < last {
                for period in periods {
                    let first = start(period, time, &zone);
                    let next = end(period, first, &zone);
                    assert!(
                        first <= time && time < next,
                        "{period:?} {time} in {}",
                        zone.name()
                    );
                    assert_eq!(
                        start(period, first, &zone),
                        first,
                        "{period:?} start is stable"
                    );
                    assert_eq!(
                        start(period, next, &zone),
                        next,
                        "{period:?} end starts the next"
                    );
                }
                time += 1_807;
            }
        }
    }

    #[test]
    fn names_round_trip_and_bad_custom_periods_are_refused() {
        for period in [Period::Hour, Period::Day, Period::Week, Period::Month] {
            assert_eq!(Period::from_parts(period.name(), None, None), Some(period));
        }
        assert_eq!(
            Period::from_parts("custom", Some(60), Some(0)),
            Some(Period::Custom {
                length: 60,
                anchor: 0
            })
        );
        assert_eq!(Period::from_parts("custom", Some(0), Some(0)), None);
        assert!(Period::from_parts("custom", Some(MAX_CUSTOM_LENGTH), Some(0)).is_some());
        assert_eq!(
            Period::from_parts("custom", Some(MAX_CUSTOM_LENGTH + 1), Some(0)),
            None
        );
        assert_eq!(Period::from_parts("custom", Some(i64::MAX), Some(0)), None);
        assert_eq!(Period::from_parts("custom", None, Some(0)), None);
        assert_eq!(Period::from_parts("fortnight", None, None), None);
    }

    #[test]
    fn custom_periods_with_starts_whole_lengths_apart_are_the_same() {
        let custom = |length, anchor| Period::Custom { length, anchor };
        assert!(custom(30, 0).same_periods(custom(30, 90)));
        assert!(custom(30, 90).same_periods(custom(30, -30)));
        assert!(!custom(30, 0).same_periods(custom(30, 10)));
        assert!(!custom(30, 0).same_periods(custom(60, 0)));
        assert!(Period::Day.same_periods(Period::Day));
        assert!(!Period::Day.same_periods(custom(86_400, 0)));
    }

    #[test]
    fn custom_lengths_are_described_in_the_largest_whole_unit() {
        let custom = |length| Period::Custom { length, anchor: 0 }.describe();
        assert_eq!(custom(6 * 3_600), "6 hours");
        assert_eq!(custom(5_400), "90 minutes");
        assert_eq!(custom(20), "20 seconds");
        assert_eq!(custom(2 * 86_400), "2 days");
        assert_eq!(custom(3_600), "hour");
        assert_eq!(Period::Week.describe(), "week");
    }

    #[test]
    fn times_are_shown_with_the_zones_offset() {
        let utc = Zone::utc();
        assert_eq!(
            utc.show(at(&utc, "2026-12-07T23:00:00")),
            "2026-12-07T23:00:00Z"
        );
        assert_eq!(utc.show(-1), "1969-12-31T23:59:59Z");
        let india = zone("Asia/Kolkata");
        assert_eq!(
            india.show(at(&utc, "2026-12-07T18:30:00")),
            "2026-12-08T00:00:00+05:30"
        );
        assert_eq!(india.name(), "Asia/Kolkata");
        assert!(Zone::named("Mars/Olympus_Mons").is_err());
    }
}
