//! Standard 5-field cron expression parser and timezone-aware next-fire calculator.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use anyhow::{Context as _, Result, bail};
use jiff::Timestamp;
use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;

/// Maximum number of calendar years to scan forward before concluding a cron expression has no
/// valid firing date (such as Feb 30 or Apr 31). Covers leap-year cycles including century skips.
const MAX_SEARCH_YEARS: i16 = 8;

/// Parsed standard 5-field cron expression (`minute hour dom month dow`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronExpr {
    raw: String,
    minutes: BTreeSet<u8>,
    hours: BTreeSet<u8>,
    days_of_month: BTreeSet<u8>,
    months: BTreeSet<u8>,
    weekdays: BTreeSet<u8>,
    day_of_month_wildcard: bool,
    weekday_wildcard: bool,
}

impl CronExpr {
    /// Parses a standard 5-field cron expression (`minute hour dom month dow`).
    ///
    /// Supports `*`, `*/step`, single values, ranges `a-b`, stepped ranges `a-b/step`, and comma
    /// lists. Weekday `7` is normalized to `0` (Sunday).
    pub fn parse(input: &str) -> Result<Self> {
        let fields: Vec<&str> = input.split_whitespace().collect();
        if fields.len() != 5 {
            bail!(
                "invalid cron expression `{input}`: expected 5 fields (minute hour dom month dow), got {}",
                fields.len()
            );
        }

        let (minutes, _) = parse_field(fields[0], 0, 59, false, "minute")?;
        let (hours, _) = parse_field(fields[1], 0, 23, false, "hour")?;
        let (days_of_month, day_of_month_wildcard) =
            parse_field(fields[2], 1, 31, false, "day-of-month")?;
        let (months, _) = parse_field(fields[3], 1, 12, false, "month")?;
        let (weekdays, weekday_wildcard) = parse_field(fields[4], 0, 7, true, "day-of-week")?;

        Ok(Self {
            raw: fields.join(" "),
            minutes,
            hours,
            days_of_month,
            months,
            weekdays,
            day_of_month_wildcard,
            weekday_wildcard,
        })
    }

    /// Returns the normalized 5-field cron expression string.
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Computes the earliest firing timestamp in Unix epoch milliseconds strictly after `after_ms`
    /// evaluated in `tz`, or `None` if no matching date exists within the bounded search horizon.
    pub fn next_fire_after(&self, after_ms: i64, tz: &TimeZone) -> Option<i64> {
        let start_ts = Timestamp::from_millisecond(after_ms).ok()?;
        let start_zoned = start_ts.to_zoned_datetime(tz.clone());
        let start_dt = start_zoned.datetime();
        let max_year = start_dt.year().saturating_add(MAX_SEARCH_YEARS);

        // Start at the next whole civil minute after `start_dt`.
        let mut cursor = advance_one_minute(
            DateTime::new(
                start_dt.year(),
                start_dt.month(),
                start_dt.day(),
                start_dt.hour(),
                start_dt.minute(),
                0,
                0,
            )
            .ok()?,
        )?;

        loop {
            if cursor.year() > max_year {
                return None;
            }

            let month = u8::try_from(cursor.month()).ok()?;
            if !self.months.contains(&month) {
                cursor = self.advance_to_next_month(cursor)?;
                continue;
            }

            let date = cursor.date();
            if !self.matches_day(date) {
                cursor = advance_to_next_day(date)?;
                continue;
            }

            let hour = u8::try_from(cursor.hour()).ok()?;
            if !self.hours.contains(&hour) {
                cursor = self.advance_to_next_hour(cursor)?;
                continue;
            }

            let minute = u8::try_from(cursor.minute()).ok()?;
            if !self.minutes.contains(&minute) {
                cursor = self.advance_to_next_minute(cursor)?;
                continue;
            }

            if let Ok(zoned) = tz.to_ambiguous_zoned_datetime(cursor).compatible() {
                let candidate_ms = zoned.timestamp().as_millisecond();
                if candidate_ms > after_ms {
                    return Some(candidate_ms);
                }
            }

            cursor = advance_one_minute(cursor)?;
        }
    }

    fn matches_day(&self, date: Date) -> bool {
        let Ok(day_of_month) = u8::try_from(date.day()) else {
            return false;
        };
        let Ok(weekday) = u8::try_from(date.weekday().to_sunday_zero_offset()) else {
            return false;
        };

        let day_of_month_match = self.days_of_month.contains(&day_of_month);
        let weekday_match = self.weekdays.contains(&weekday);

        match (self.day_of_month_wildcard, self.weekday_wildcard) {
            (true, true) => true,
            (true, false) => weekday_match,
            (false, true) => day_of_month_match,
            (false, false) => day_of_month_match || weekday_match,
        }
    }

    fn advance_to_next_month(&self, dt: DateTime) -> Option<DateTime> {
        let current_month = u8::try_from(dt.month()).ok()?;
        let (year, next_month) = if let Some(&m) = self.months.range((current_month + 1)..).next() {
            (dt.year(), m)
        } else {
            let first = *self.months.iter().next()?;
            (dt.year().checked_add(1)?, first)
        };
        DateTime::new(year, i8::try_from(next_month).ok()?, 1, 0, 0, 0, 0).ok()
    }

    fn advance_to_next_hour(&self, dt: DateTime) -> Option<DateTime> {
        let current_hour = u8::try_from(dt.hour()).ok()?;
        if let Some(&h) = self.hours.range((current_hour + 1)..).next() {
            let first_min = *self.minutes.iter().next()?;
            return DateTime::new(
                dt.year(),
                dt.month(),
                dt.day(),
                i8::try_from(h).ok()?,
                i8::try_from(first_min).ok()?,
                0,
                0,
            )
            .ok();
        }
        advance_to_next_day(dt.date())
    }

    fn advance_to_next_minute(&self, dt: DateTime) -> Option<DateTime> {
        let current_min = u8::try_from(dt.minute()).ok()?;
        if let Some(&m) = self.minutes.range((current_min + 1)..).next() {
            return DateTime::new(
                dt.year(),
                dt.month(),
                dt.day(),
                dt.hour(),
                i8::try_from(m).ok()?,
                0,
                0,
            )
            .ok();
        }
        self.advance_to_next_hour(dt)
    }
}

impl fmt::Display for CronExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

impl FromStr for CronExpr {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

/// Resolves an IANA timezone name into a [`TimeZone`], falling back to the system timezone when
/// `tz` is `None`.
pub fn resolve_timezone(tz: Option<&str>) -> Result<(TimeZone, String)> {
    if let Some(name) = tz.map(str::trim).filter(|name| !name.is_empty()) {
        let zone =
            TimeZone::get(name).with_context(|| format!("unknown IANA timezone `{name}`"))?;
        Ok((zone, name.to_owned()))
    } else {
        let zone = TimeZone::system();
        let name = zone.iana_name().unwrap_or("UTC").to_owned();
        Ok((zone, name))
    }
}

fn advance_to_next_day(date: Date) -> Option<DateTime> {
    let next = date.tomorrow().ok()?;
    DateTime::new(next.year(), next.month(), next.day(), 0, 0, 0, 0).ok()
}

fn advance_one_minute(dt: DateTime) -> Option<DateTime> {
    if dt.minute() < 59 {
        return DateTime::new(
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute() + 1,
            0,
            0,
        )
        .ok();
    }
    if dt.hour() < 23 {
        return DateTime::new(dt.year(), dt.month(), dt.day(), dt.hour() + 1, 0, 0, 0).ok();
    }
    advance_to_next_day(dt.date())
}

fn parse_field(
    raw: &str,
    min: u8,
    max: u8,
    normalize_sunday: bool,
    label: &str,
) -> Result<(BTreeSet<u8>, bool)> {
    if raw.is_empty() {
        bail!("empty {label} field");
    }

    let is_wildcard = raw == "*";
    let mut values = BTreeSet::new();

    for part in raw.split(',') {
        if part.is_empty() {
            bail!("empty list item in {label} field `{raw}`");
        }

        let (base, step) = match part.split_once('/') {
            Some((lhs, rhs)) => {
                let step: u8 = rhs
                    .parse()
                    .with_context(|| format!("invalid step `{rhs}` in {label} field `{part}`"))?;
                if step == 0 {
                    bail!("step must be >= 1 in {label} field `{part}`");
                }
                (lhs, step)
            }
            None => (part, 1),
        };

        let (range_start, range_end) = if base == "*" {
            (min, if normalize_sunday { 6 } else { max })
        } else if let Some((start_s, end_s)) = base.split_once('-') {
            let start = parse_bound(start_s, min, max, label)?;
            let end = parse_bound(end_s, min, max, label)?;
            if start > end {
                bail!("range start {start} exceeds end {end} in {label} field `{part}`");
            }
            (start, end)
        } else {
            if part.contains('/') {
                bail!(
                    "stepped single value `{part}` is not supported in {label} field; use `*` or `a-b/step`"
                );
            }
            let val = parse_bound(base, min, max, label)?;
            (val, val)
        };

        let mut current = range_start;
        while current <= range_end {
            let normalized = if normalize_sunday && current == 7 {
                0
            } else {
                current
            };
            _ = values.insert(normalized);
            match current.checked_add(step) {
                Some(next) => current = next,
                None => break,
            }
        }
    }

    if values.is_empty() {
        bail!("{label} field `{raw}` matched no values");
    }

    Ok((values, is_wildcard))
}

fn parse_bound(token: &str, min: u8, max: u8, label: &str) -> Result<u8> {
    let val: u8 = token
        .parse()
        .with_context(|| format!("invalid {label} value `{token}`"))?;
    if val < min || val > max {
        bail!("{label} value {val} out of bounds ({min}..={max})");
    }
    Ok(val)
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;
    use jiff::tz::TimeZone;

    use super::{CronExpr, resolve_timezone};

    fn ts_ms(iso: &str) -> i64 {
        iso.parse::<Timestamp>()
            .expect("valid timestamp")
            .as_millisecond()
    }

    #[test]
    fn parses_wildcards_steps_ranges_lists_and_sunday_7() {
        let expr = CronExpr::parse("*/15 9-17/2 1,15 1-6 0,5-7").expect("parse valid cron");
        assert_eq!(expr.as_str(), "*/15 9-17/2 1,15 1-6 0,5-7");

        let sun_zero = CronExpr::parse("0 12 * * 0").expect("parse sun 0");
        let sun_seven = CronExpr::parse("0 12 * * 7").expect("parse sun 7");
        let utc = TimeZone::UTC;
        let base = ts_ms("2026-01-03T12:00:00Z"); // Saturday
        assert_eq!(
            sun_zero.next_fire_after(base, &utc),
            sun_seven.next_fire_after(base, &utc)
        );
        assert_eq!(
            sun_seven.next_fire_after(base, &utc),
            Some(ts_ms("2026-01-04T12:00:00Z"))
        );
    }

    #[test]
    fn rejects_invalid_cron_expressions() {
        for bad in [
            "",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * 32 * *",
            "* * * 0 *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "5-2 * * * *",
            "1,,2 * * * *",
            "5/2 * * * *",
            "abc * * * *",
        ] {
            let err = CronExpr::parse(bad).expect_err(&format!("expected error for `{bad}`"));
            assert_ne!(err.to_string(), "");
        }
    }

    #[test]
    fn impossible_dates_terminate_with_none() {
        let feb30 = CronExpr::parse("0 0 30 2 *").expect("parse feb 30");
        assert_eq!(
            feb30.next_fire_after(ts_ms("2026-01-01T00:00:00Z"), &TimeZone::UTC),
            None
        );

        let apr31 = CronExpr::parse("0 0 31 4 *").expect("parse apr 31");
        assert_eq!(
            apr31.next_fire_after(ts_ms("2026-01-01T00:00:00Z"), &TimeZone::UTC),
            None
        );
    }

    #[test]
    fn next_fire_handles_midnight_rollover_and_leap_day() {
        let utc = TimeZone::UTC;
        let midnight = CronExpr::parse("0 0 * * *").expect("parse midnight");
        assert_eq!(
            midnight.next_fire_after(ts_ms("2026-12-31T23:59:30Z"), &utc),
            Some(ts_ms("2027-01-01T00:00:00Z"))
        );

        let leap_day = CronExpr::parse("0 9 29 2 *").expect("parse leap day");
        assert_eq!(
            leap_day.next_fire_after(ts_ms("2026-03-01T00:00:00Z"), &utc),
            Some(ts_ms("2028-02-29T09:00:00Z"))
        );
    }

    #[test]
    fn next_fire_respects_iana_timezone_and_dst_transitions() {
        let (ny, name) = resolve_timezone(Some("America/New_York")).expect("resolve NY tz");
        assert_eq!(name, "America/New_York");

        // 2026-03-08 is US spring-forward day (02:00 EST -> 03:00 EDT).
        // 09:00 America/New_York on 2026-03-07 is 14:00Z (EST, UTC-5);
        // 09:00 America/New_York on 2026-03-08 is 13:00Z (EDT, UTC-4).
        let daily_9am = CronExpr::parse("0 9 * * *").expect("parse daily 9am");
        let after_sat = ts_ms("2026-03-07T14:00:00Z");
        assert_eq!(
            daily_9am.next_fire_after(after_sat, &ny),
            Some(ts_ms("2026-03-08T13:00:00Z"))
        );

        // 02:30 during spring-forward gap shifts compatibly to 03:30 EDT (07:30Z) and stays
        // strictly after `after_ms`.
        let gap_job = CronExpr::parse("30 2 * * *").expect("parse 2:30");
        let before_gap = ts_ms("2026-03-08T06:59:00Z"); // 01:59 EST
        assert_eq!(
            gap_job.next_fire_after(before_gap, &ny),
            Some(ts_ms("2026-03-08T07:30:00Z"))
        );

        // 2026-11-01 is US fall-back day (02:00 EDT -> 01:00 EST).
        // 09:00 America/New_York on 2026-11-01 is 14:00Z (EST, UTC-5).
        let before_fallback = ts_ms("2026-10-31T13:00:00Z"); // 09:00 EDT
        assert_eq!(
            daily_9am.next_fire_after(before_fallback, &ny),
            Some(ts_ms("2026-11-01T14:00:00Z"))
        );
    }

    #[test]
    fn dom_and_dow_use_union_semantics_when_both_restricted() {
        let utc = TimeZone::UTC;
        // 15th of month OR Monday at 10:00.
        let expr = CronExpr::parse("0 10 15 * 1").expect("parse union");
        // 2026-06-14 is Sunday; next day is Monday 2026-06-15.
        assert_eq!(
            expr.next_fire_after(ts_ms("2026-06-14T12:00:00Z"), &utc),
            Some(ts_ms("2026-06-15T10:00:00Z"))
        );
        // After Monday 2026-06-15, next match is Monday 2026-06-22.
        assert_eq!(
            expr.next_fire_after(ts_ms("2026-06-15T10:00:00Z"), &utc),
            Some(ts_ms("2026-06-22T10:00:00Z"))
        );
    }
}
