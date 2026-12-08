//! Budget periods: where each period starts and ends.
//!
//! Every period starts at a fixed boundary in UTC: the top of the hour, midnight, Monday at
//! midnight, the first of the month, or, for a custom length, a whole number of lengths after a
//! chosen starting point. Spending resets when a period ends. Times are whole seconds since the
//! Unix epoch (1970-01-01T00:00:00Z); leap seconds do not exist in that count, so every day has
//! 86,400 seconds.
//!
//! This module is meant to carry over to the companion service. It does not handle time zones
//! other than UTC yet; the design allows a configured time zone.

const SECONDS_PER_HOUR: i64 = 3_600;
const SECONDS_PER_DAY: i64 = 86_400;
const SECONDS_PER_WEEK: i64 = 7 * SECONDS_PER_DAY;

/// 1970-01-05T00:00:00Z, the first Monday after the epoch (1970-01-01 was a Thursday). Weeks start
/// on Monday, as ISO 8601 weeks do.
const FIRST_MONDAY: i64 = 4 * SECONDS_PER_DAY;

/// The longest custom period: 366 days. Longer periods are refused, which also keeps the
/// arithmetic on period starts and ends far from the limits of a 64-bit count.
pub const MAX_CUSTOM_LENGTH: i64 = 366 * SECONDS_PER_DAY;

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

    /// The name stored in the database and shown to callers.
    pub fn name(self) -> &'static str {
        match self {
            Self::Hour => "hour",
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Custom { .. } => "custom",
        }
    }

    /// The start of the period that contains `time`.
    pub fn start(self, time: i64) -> i64 {
        match self {
            Self::Hour => floor_to(time, 0, SECONDS_PER_HOUR),
            Self::Day => floor_to(time, 0, SECONDS_PER_DAY),
            Self::Week => floor_to(time, FIRST_MONDAY, SECONDS_PER_WEEK),
            Self::Month => {
                let (year, month, _) = civil_from_days(time.div_euclid(SECONDS_PER_DAY));
                days_from_civil(year, month, 1) * SECONDS_PER_DAY
            }
            Self::Custom { length, anchor } => floor_to(time, anchor, length),
        }
    }

    /// The end of the period that starts at `start`, which is also the start of the next one.
    /// `start` must be a value returned by [`Period::start`].
    pub fn end(self, start: i64) -> i64 {
        match self {
            Self::Hour => start + SECONDS_PER_HOUR,
            Self::Day => start + SECONDS_PER_DAY,
            Self::Week => start + SECONDS_PER_WEEK,
            Self::Month => {
                let (year, month, _) = civil_from_days(start.div_euclid(SECONDS_PER_DAY));
                let (year, month) = if month == 12 {
                    (year + 1, 1)
                } else {
                    (year, month + 1)
                };
                days_from_civil(year, month, 1) * SECONDS_PER_DAY
            }
            Self::Custom { length, .. } => start + length,
        }
    }
}

/// The latest time at or before `time` that is a whole number of `length`s from `anchor`,
/// counting backwards from the anchor as well as forwards.
fn floor_to(time: i64, anchor: i64, length: i64) -> i64 {
    anchor + (time - anchor).div_euclid(length) * length
}

/// Days since 1970-01-01 of a date in the proleptic Gregorian calendar. `month` is 1 to 12.
///
/// Howard Hinnant's `days_from_civil` algorithm: it counts years from March so the leap day falls
/// at the end of the year, and works on 400-year cycles of exactly 146,097 days.
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let day_of_year =
        (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The date (year, month 1 to 12, day 1 to 31) of a day counted from 1970-01-01. The inverse of
/// [`days_from_civil`].
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    // `month` is 1 to 12 and `day` is 1 to 31 by construction.
    (year, month as u32, day as u32)
}

/// A time written in RFC 3339 form in UTC, for example `2026-12-07T23:00:00Z`.
pub fn rfc3339(time: i64) -> String {
    let (year, month, day) = civil_from_days(time.div_euclid(SECONDS_PER_DAY));
    let second_of_day = time.rem_euclid(SECONDS_PER_DAY);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        second_of_day / SECONDS_PER_HOUR,
        second_of_day % SECONDS_PER_HOUR / 60,
        second_of_day % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Seconds since the epoch of a UTC date and time.
    fn at(year: i64, month: u32, day: u32, hour: i64, minute: i64, second: i64) -> i64 {
        days_from_civil(year, month, day) * SECONDS_PER_DAY
            + hour * SECONDS_PER_HOUR
            + minute * 60
            + second
    }

    #[test]
    fn civil_dates_round_trip_across_leap_years_and_centuries() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        for days in -800_000..800_000 {
            let (year, month, day) = civil_from_days(days);
            assert_eq!(
                days_from_civil(year, month, day),
                days,
                "{year}-{month}-{day}"
            );
        }
        // 2100 is not a leap year, 2000 and 2024 are.
        assert_eq!(
            civil_from_days(days_from_civil(2100, 2, 28) + 1),
            (2100, 3, 1)
        );
        assert_eq!(
            civil_from_days(days_from_civil(2000, 2, 28) + 1),
            (2000, 2, 29)
        );
        assert_eq!(
            civil_from_days(days_from_civil(2024, 2, 28) + 1),
            (2024, 2, 29)
        );
    }

    #[test]
    fn hour_and_day_periods_start_on_the_boundary() {
        let time = at(2026, 12, 7, 22, 14, 59);
        assert_eq!(Period::Hour.start(time), at(2026, 12, 7, 22, 0, 0));
        assert_eq!(
            Period::Hour.end(at(2026, 12, 7, 22, 0, 0)),
            at(2026, 12, 7, 23, 0, 0)
        );
        assert_eq!(Period::Day.start(time), at(2026, 12, 7, 0, 0, 0));
        assert_eq!(
            Period::Day.end(at(2026, 12, 31, 0, 0, 0)),
            at(2027, 1, 1, 0, 0, 0)
        );
        // The boundary itself belongs to the period it starts.
        let boundary = at(2026, 12, 7, 23, 0, 0);
        assert_eq!(Period::Hour.start(boundary), boundary);
        assert_eq!(Period::Hour.start(boundary - 1), at(2026, 12, 7, 22, 0, 0));
    }

    #[test]
    fn weeks_start_on_monday_at_midnight() {
        // 2026-12-07 is a Monday.
        let monday = at(2026, 12, 7, 0, 0, 0);
        assert_eq!(Period::Week.start(monday), monday);
        assert_eq!(Period::Week.start(at(2026, 12, 13, 23, 59, 59)), monday);
        assert_eq!(
            Period::Week.start(at(2026, 12, 14, 0, 0, 0)),
            at(2026, 12, 14, 0, 0, 0)
        );
        assert_eq!(Period::Week.end(monday), at(2026, 12, 14, 0, 0, 0));
        // Before the epoch: 1969-12-31 (a Wednesday) is in the week of Monday 1969-12-29.
        assert_eq!(
            Period::Week.start(at(1969, 12, 31, 12, 0, 0)),
            at(1969, 12, 29, 0, 0, 0)
        );
    }

    #[test]
    fn months_start_on_the_first_and_have_their_own_lengths() {
        assert_eq!(
            Period::Month.start(at(2026, 12, 31, 23, 59, 59)),
            at(2026, 12, 1, 0, 0, 0)
        );
        assert_eq!(
            Period::Month.end(at(2026, 12, 1, 0, 0, 0)),
            at(2027, 1, 1, 0, 0, 0)
        );
        assert_eq!(
            Period::Month.end(at(2028, 2, 1, 0, 0, 0)),
            at(2028, 3, 1, 0, 0, 0)
        );
        assert_eq!(
            Period::Month.end(at(2028, 2, 1, 0, 0, 0)) - at(2028, 2, 1, 0, 0, 0),
            29 * SECONDS_PER_DAY
        );
        assert_eq!(
            Period::Month.start(at(2027, 3, 1, 0, 0, 0)),
            at(2027, 3, 1, 0, 0, 0)
        );
    }

    #[test]
    fn custom_periods_count_from_their_anchor_in_both_directions() {
        let anchor = at(2026, 1, 1, 9, 0, 0);
        let ninety_minutes = Period::Custom {
            length: 5_400,
            anchor,
        };
        assert_eq!(ninety_minutes.start(anchor), anchor);
        assert_eq!(ninety_minutes.start(anchor + 5_399), anchor);
        assert_eq!(ninety_minutes.start(anchor + 5_400), anchor + 5_400);
        assert_eq!(ninety_minutes.start(anchor - 1), anchor - 5_400);
        assert_eq!(ninety_minutes.end(anchor), anchor + 5_400);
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
        let mut time = at(2023, 12, 25, 0, 0, 0);
        while time < at(2025, 3, 1, 0, 0, 0) {
            for period in periods {
                let start = period.start(time);
                assert!(
                    start <= time && time < period.end(start),
                    "{period:?} {time}"
                );
                assert_eq!(period.start(start), start, "{period:?} start is stable");
            }
            time += 3_607;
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
    fn times_are_written_in_rfc3339() {
        assert_eq!(rfc3339(at(2026, 12, 7, 23, 0, 0)), "2026-12-07T23:00:00Z");
        assert_eq!(rfc3339(-1), "1969-12-31T23:59:59Z");
    }
}
