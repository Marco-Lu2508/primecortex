//! Cron expression parsing and next-run computation.
//!
//! Dialect: classic 5-field cron (`minute hour day-of-month month
//! day-of-week`) with an optional leading seconds field (6 fields total).
//! Supported per field: `*`, `*/n`, `a-b`, `a-b/n`, `a/n` (= `a-max/n`),
//! single values, comma lists, and `JAN`..`DEC` / `SUN`..`SAT` names
//! (case-insensitive, also inside ranges/lists). Day-of-week `0` and `7`
//! both mean Sunday. The `@daily`-style macro aliases are rejected — they
//! hide intent; callers should spell the fields out.
//!
//! Day matching follows Vixie cron: when both day-of-month and
//! day-of-week are restricted (neither is `*`), a day matches if *either*
//! matches. When one of them is `*`, only the restricted one gates.
//!
//! Next-run search steps in local wall-clock time inside the requested
//! IANA zone and resolves DST gaps/folds explicitly: ambiguous local
//! times (fall-back fold) resolve to the earliest occurrence, nonexistent
//! local times (spring-forward gap) are skipped — neither is silently
//! shifted. Search is bounded (see [`MAX_SEARCH_DAYS`]) so impossible
//! expressions such as `0 0 31 2 *` fail fast instead of looping forever.

use super::error::{ScheduleError, ScheduleResult};
use chrono::{Datelike, LocalResult, TimeZone, Utc};
use chrono_tz::Tz;
use std::collections::BTreeSet;
use std::str::FromStr;

/// Upper bound on the next-run search, in days. Covers a full leap-year
/// cycle plus margin; impossible schedules fail with
/// [`ScheduleError::NoNextRun`] instead of hanging a scheduler tick.
pub const MAX_SEARCH_DAYS: i64 = 1_500;

/// Canonical field order in the 6-field form (leading seconds). The
/// 5-field form is this list without the first entry; parsing works on
/// the canonical 6-slot layout and only differs in the seconds default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldKind {
    Seconds,
    Minutes,
    Hours,
    DayOfMonth,
    Month,
    DayOfWeek,
}

impl FieldKind {
    const fn range(self) -> (u32, u32) {
        match self {
            Self::Seconds | Self::Minutes => (0, 59),
            Self::Hours => (0, 23),
            Self::DayOfMonth => (1, 31),
            Self::Month => (1, 12),
            // 7 is accepted as Sunday and folded to 0 after parsing.
            Self::DayOfWeek => (0, 7),
        }
    }

    const fn names(self) -> Option<&'static [(&'static str, u32)]> {
        match self {
            Self::Month => Some(&MONTH_NAMES),
            Self::DayOfWeek => Some(&DOW_NAMES),
            _ => None,
        }
    }
}

const MONTH_NAMES: [(&str, u32); 12] = [
    ("JAN", 1),
    ("FEB", 2),
    ("MAR", 3),
    ("APR", 4),
    ("MAY", 5),
    ("JUN", 6),
    ("JUL", 7),
    ("AUG", 8),
    ("SEP", 9),
    ("OCT", 10),
    ("NOV", 11),
    ("DEC", 12),
];

const DOW_NAMES: [(&str, u32); 7] = [
    ("SUN", 0),
    ("MON", 1),
    ("TUE", 2),
    ("WED", 3),
    ("THU", 4),
    ("FRI", 5),
    ("SAT", 6),
];

/// A parsed cron schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronSchedule {
    original: String,
    seconds: BTreeSet<u32>,
    minutes: BTreeSet<u32>,
    hours: BTreeSet<u32>,
    dom: BTreeSet<u32>,
    months: BTreeSet<u32>,
    dow: BTreeSet<u32>,
    /// `true` when the day-of-month field was literally `*`.
    dom_star: bool,
    /// `true` when the day-of-week field was literally `*`.
    dow_star: bool,
    /// `true` when the expression carried an explicit seconds field.
    has_seconds_field: bool,
}

impl CronSchedule {
    /// Parse a 5- or 6-field cron expression.
    ///
    /// # Errors
    ///
    /// Returns [`ScheduleError::InvalidCron`] for wrong field counts,
    /// out-of-range values, empty list items, zero steps, reversed
    /// ranges, unknown names, `@` macros, or `?`/`L`/`W`/`#` extensions.
    pub fn parse(expr: &str) -> ScheduleResult<Self> {
        let trimmed = expr.trim();
        if trimmed.is_empty() {
            return Err(ScheduleError::invalid_cron(expr, "empty expression"));
        }
        if trimmed.starts_with('@') {
            return Err(ScheduleError::invalid_cron(
                expr,
                "@macro aliases are not supported; spell out the fields",
            ));
        }
        let fields: Vec<&str> = trimmed.split_whitespace().collect();
        // Canonical slot order; the 5-field form skips the seconds slot.
        let (has_seconds, kinds): (bool, &[FieldKind]) = match fields.len() {
            5 => (
                false,
                &[
                    FieldKind::Minutes,
                    FieldKind::Hours,
                    FieldKind::DayOfMonth,
                    FieldKind::Month,
                    FieldKind::DayOfWeek,
                ],
            ),
            6 => (
                true,
                &[
                    FieldKind::Seconds,
                    FieldKind::Minutes,
                    FieldKind::Hours,
                    FieldKind::DayOfMonth,
                    FieldKind::Month,
                    FieldKind::DayOfWeek,
                ],
            ),
            n => {
                return Err(ScheduleError::invalid_cron(
                    expr,
                    format!("expected 5 or 6 fields, found {n}"),
                ));
            }
        };
        let mut parsed: Vec<(FieldKind, &str, BTreeSet<u32>)> = Vec::with_capacity(kinds.len());
        for (idx, kind) in kinds.iter().enumerate() {
            let text = fields[idx];
            let (min, max) = kind.range();
            let mut set = parse_field_values(text, min, max, kind.names(), expr)?;
            if *kind == FieldKind::DayOfWeek {
                // Day-of-week accepts 7 as Sunday; fold it to 0.
                set = set
                    .into_iter()
                    .map(|v| if v == 7 { 0 } else { v })
                    .collect();
            }
            parsed.push((*kind, text, set));
        }
        let take = |kind: FieldKind| -> BTreeSet<u32> {
            parsed
                .iter()
                .find(|(k, _, _)| *k == kind)
                .map(|(_, _, set)| set.clone())
                .unwrap_or_default()
        };
        let take_text = |kind: FieldKind| -> &str {
            parsed
                .iter()
                .find(|(k, _, _)| *k == kind)
                .map(|(_, text, _)| *text)
                .unwrap_or("")
        };
        let seconds = if has_seconds {
            take(FieldKind::Seconds)
        } else {
            BTreeSet::from([0])
        };
        let minutes = take(FieldKind::Minutes);
        let hours = take(FieldKind::Hours);
        let dom = take(FieldKind::DayOfMonth);
        let months = take(FieldKind::Month);
        let dow = take(FieldKind::DayOfWeek);
        let dom_field = take_text(FieldKind::DayOfMonth);
        let dow_field = take_text(FieldKind::DayOfWeek);
        Ok(Self {
            original: trimmed.to_owned(),
            seconds,
            minutes,
            hours,
            dom,
            months,
            dow,
            dom_star: dom_field == "*",
            dow_star: dow_field == "*",
            has_seconds_field: has_seconds,
        })
    }

    /// The expression this schedule was parsed from (trimmed).
    #[must_use]
    pub fn expression(&self) -> &str {
        &self.original
    }

    /// Whether the schedule carries an explicit seconds field.
    #[must_use]
    pub fn has_seconds(&self) -> bool {
        self.has_seconds_field
    }

    /// Next run strictly after `after`, evaluated in `zone`.
    ///
    /// `after` may be in any zone; the result is expressed in `zone`.
    /// Ambiguous local times resolve to their earliest occurrence;
    /// nonexistent local times are skipped.
    ///
    /// # Errors
    ///
    /// [`ScheduleError::NoNextRun`] when nothing matches within
    /// [`MAX_SEARCH_DAYS`].
    pub fn next_after(
        &self,
        after: chrono::DateTime<Utc>,
        zone: Tz,
    ) -> ScheduleResult<chrono::DateTime<Tz>> {
        let after_local = after.with_timezone(&zone);
        let start_date = after_local.date_naive();
        for day_offset in 0..=MAX_SEARCH_DAYS {
            let Some(date) = start_date.checked_add_signed(chrono::Duration::days(day_offset))
            else {
                break;
            };
            if !self.date_matches(date) {
                continue;
            }
            for &hour in &self.hours {
                for &minute in &self.minutes {
                    for &second in &self.seconds {
                        let Some(naive) = date.and_hms_opt(hour, minute, second) else {
                            continue;
                        };
                        let resolved = match zone.from_local_datetime(&naive) {
                            LocalResult::Single(dt) => Some(dt),
                            LocalResult::Ambiguous(earliest, _latest) => Some(earliest),
                            LocalResult::None => None,
                        };
                        let Some(dt) = resolved else { continue };
                        if dt > after_local {
                            return Ok(dt);
                        }
                    }
                }
            }
        }
        Err(ScheduleError::NoNextRun {
            expr: self.original.clone(),
        })
    }

    /// Next `count` runs strictly after `after` (empty when none exist
    /// within the horizon of the last found run).
    #[must_use]
    pub fn next_n(
        &self,
        after: chrono::DateTime<Utc>,
        zone: Tz,
        count: usize,
    ) -> Vec<chrono::DateTime<Tz>> {
        let mut out = Vec::new();
        let mut cursor = after;
        for _ in 0..count {
            match self.next_after(cursor, zone) {
                Ok(dt) => {
                    cursor = dt.with_timezone(&Utc);
                    out.push(dt);
                }
                Err(_) => break,
            }
        }
        out
    }

    fn date_matches(&self, date: chrono::NaiveDate) -> bool {
        if !self.months.contains(&date.month()) {
            return false;
        }
        let dom_ok = self.dom.contains(&date.day());
        let dow_ok = self.dow.contains(&date.weekday().num_days_from_sunday());
        match (self.dom_star, self.dow_star) {
            (true, true) => true,
            (true, false) => dow_ok,
            (false, true) => dom_ok,
            (false, false) => dom_ok || dow_ok,
        }
    }
}

/// Parse one field into its value set.
fn parse_field_values(
    text: &str,
    min: u32,
    max: u32,
    names: Option<&[(&str, u32)]>,
    expr: &str,
) -> ScheduleResult<BTreeSet<u32>> {
    if text.is_empty() {
        return Err(ScheduleError::invalid_cron(expr, "empty field"));
    }
    let mut out = BTreeSet::new();
    for item in text.split(',') {
        if item.is_empty() {
            return Err(ScheduleError::invalid_cron(
                expr,
                format!("empty list item in field {text:?}"),
            ));
        }
        let (base, step) = match item.split_once('/') {
            Some((b, s)) => {
                if s.contains('/') {
                    return Err(ScheduleError::invalid_cron(
                        expr,
                        format!("multiple '/' in {item:?}"),
                    ));
                }
                let step: u32 = s.parse().map_err(|_| {
                    ScheduleError::invalid_cron(expr, format!("invalid step in {item:?}"))
                })?;
                if step == 0 {
                    return Err(ScheduleError::invalid_cron(
                        expr,
                        format!("step must be >= 1 in {item:?}"),
                    ));
                }
                (b, step)
            }
            None => (item, 1u32),
        };
        let (lo, hi) = if base == "*" {
            (min, max)
        } else if let Some((a, b)) = base.split_once('-') {
            let lo = parse_atom(a, names, min, max, expr)?;
            let hi = parse_atom(b, names, min, max, expr)?;
            if lo > hi {
                return Err(ScheduleError::invalid_cron(
                    expr,
                    format!("reversed range {a}-{b}"),
                ));
            }
            (lo, hi)
        } else {
            let v = parse_atom(base, names, min, max, expr)?;
            // `a/n` means `a-max/n`; plain `a` is the singleton.
            if item.contains('/') { (v, max) } else { (v, v) }
        };
        let mut v = lo;
        loop {
            out.insert(v);
            match v.checked_add(step) {
                Some(next) if next <= hi => v = next,
                _ => break,
            }
        }
    }
    if out.is_empty() {
        return Err(ScheduleError::invalid_cron(
            expr,
            format!("no values in field {text:?}"),
        ));
    }
    Ok(out)
}

/// Parse a single atom: number or known name, range-checked.
fn parse_atom(
    text: &str,
    names: Option<&[(&str, u32)]>,
    min: u32,
    max: u32,
    expr: &str,
) -> ScheduleResult<u32> {
    if let Ok(n) = text.parse::<u32>() {
        if (min..=max).contains(&n) {
            return Ok(n);
        }
        return Err(ScheduleError::invalid_cron(
            expr,
            format!("value {n} outside {min}-{max}"),
        ));
    }
    if let Some(table) = names {
        let upper = text.to_ascii_uppercase();
        for (name, value) in table {
            if *name == upper {
                return Ok(*value);
            }
        }
    }
    Err(ScheduleError::invalid_cron(
        expr,
        format!("unknown value {text:?}"),
    ))
}

/// Resolve an IANA zone name to its [`Tz`].
///
/// Accepts any zone bundled with `chrono-tz` (e.g. `Europe/Berlin`,
/// `UTC`, `America/New_York`). Matching is exact (case-sensitive), the
/// canonical IANA spelling.
///
/// # Errors
///
/// [`ScheduleError::UnknownZone`] for unknown names.
pub fn parse_zone(name: &str) -> ScheduleResult<Tz> {
    Tz::from_str(name.trim()).map_err(|_| ScheduleError::UnknownZone {
        zone: name.to_owned(),
    })
}

/// Convenience: parse `expr`, resolve `zone`, find the next run after `after`.
///
/// # Errors
///
/// Propagates parse/zone errors and [`ScheduleError::NoNextRun`].
pub fn next_run(
    expr: &str,
    zone: &str,
    after: chrono::DateTime<Utc>,
) -> ScheduleResult<chrono::DateTime<Tz>> {
    let schedule = CronSchedule::parse(expr)?;
    let tz = parse_zone(zone)?;
    schedule.next_after(after, tz)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(y: i32, m: u32, d: u32, h: u32, mi: u32, s: u32) -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, mi, s)
            .single()
            .expect("test time")
    }

    fn berlin() -> Tz {
        parse_zone("Europe/Berlin").expect("berlin")
    }

    #[test]
    fn every_minute_next_is_next_minute() {
        let s = CronSchedule::parse("* * * * *").expect("cron");
        let n = s
            .next_after(utc(2026, 1, 15, 10, 0, 0), berlin())
            .expect("next");
        // Berlin is UTC+1 in January; 10:00 UTC = 11:00 Berlin.
        assert_eq!(n.to_rfc3339(), "2026-01-15T11:01:00+01:00");
    }

    #[test]
    fn daily_at_nine_in_berlin() {
        let s = CronSchedule::parse("0 9 * * *").expect("cron");
        // After 07:00 UTC (=08:00 Berlin) the same morning 09:00 Berlin wins.
        let n = s
            .next_after(utc(2026, 6, 15, 6, 0, 0), berlin())
            .expect("next");
        assert_eq!(n.to_rfc3339(), "2026-06-15T09:00:00+02:00");
        // After 09:00 Berlin it rolls to tomorrow.
        let n2 = s
            .next_after(utc(2026, 6, 15, 7, 0, 0), berlin())
            .expect("next");
        assert_eq!(n2.to_rfc3339(), "2026-06-16T09:00:00+02:00");
    }

    #[test]
    fn weekday_monday_nine() {
        // 2026-01-15 is a Thursday; next Monday is 2026-01-19.
        let s = CronSchedule::parse("0 9 * * MON").expect("cron");
        let n = s
            .next_after(utc(2026, 1, 15, 10, 0, 0), berlin())
            .expect("next");
        assert_eq!(n.to_rfc3339(), "2026-01-19T09:00:00+01:00");
    }

    #[test]
    fn dom_dow_or_semantics() {
        // `0 0 13 * FRI`: 13th OR Friday (Vixie). 2026-01-13 is a Tuesday,
        // 2026-01-16 is a Friday. From Jan 12 the 13th wins; from Jan 14
        // the Friday (16th) wins.
        let s = CronSchedule::parse("0 0 13 * FRI").expect("cron");
        let a = s
            .next_after(utc(2026, 1, 11, 23, 30, 0), berlin())
            .expect("next");
        assert_eq!(a.to_rfc3339(), "2026-01-13T00:00:00+01:00");
        let b = s
            .next_after(utc(2026, 1, 13, 23, 30, 0), berlin())
            .expect("next");
        assert_eq!(b.to_rfc3339(), "2026-01-16T00:00:00+01:00");
    }

    #[test]
    fn dom_only_when_dow_star() {
        let s = CronSchedule::parse("0 0 13 * *").expect("cron");
        let n = s
            .next_after(utc(2026, 1, 13, 23, 30, 0), berlin())
            .expect("next");
        assert_eq!(n.to_rfc3339(), "2026-02-13T00:00:00+01:00");
    }

    #[test]
    fn steps_ranges_and_lists() {
        let s = CronSchedule::parse("*/15 9-17/2 1,15 JAN,JUN *").expect("cron");
        let n = s
            .next_after(utc(2026, 1, 1, 7, 59, 0), berlin())
            .expect("next");
        // 2026-01-01 09:00 Berlin (UTC+1).
        assert_eq!(n.to_rfc3339(), "2026-01-01T09:00:00+01:00");
        let n2 = s
            .next_after(utc(2026, 1, 1, 8, 0, 0), berlin())
            .expect("next");
        assert_eq!(n2.to_rfc3339(), "2026-01-01T09:15:00+01:00");
    }

    #[test]
    fn seconds_field_variant() {
        let s = CronSchedule::parse("30 0 9 * * *").expect("cron");
        let n = s
            .next_after(utc(2026, 6, 15, 6, 59, 0), berlin())
            .expect("next");
        assert_eq!(n.to_rfc3339(), "2026-06-15T09:00:30+02:00");
    }

    #[test]
    fn sunday_zero_and_seven_agree() {
        // 2026-01-18 is a Sunday.
        for expr in ["0 12 * * 0", "0 12 * * 7", "0 12 * * SUN"] {
            let s = CronSchedule::parse(expr).expect("cron");
            let n = s
                .next_after(utc(2026, 1, 15, 10, 0, 0), berlin())
                .expect("next");
            assert_eq!(n.to_rfc3339(), "2026-01-18T12:00:00+01:00", "expr {expr}");
        }
    }

    #[test]
    fn leap_day() {
        let s = CronSchedule::parse("0 0 29 2 *").expect("cron");
        let n = s
            .next_after(utc(2026, 3, 1, 0, 0, 0), berlin())
            .expect("next");
        assert_eq!(n.to_rfc3339(), "2028-02-29T00:00:00+01:00");
    }

    #[test]
    fn impossible_date_fails_within_horizon() {
        let s = CronSchedule::parse("0 0 31 2 *").expect("cron");
        let e = s
            .next_after(utc(2026, 1, 1, 0, 0, 0), berlin())
            .expect_err("feb 31 never");
        assert!(matches!(e, ScheduleError::NoNextRun { .. }));
    }

    #[test]
    fn dst_gap_is_skipped() {
        // Europe/Berlin spring forward 2026-03-29: 02:00 -> 03:00.
        // `30 2 * * *` does not exist that day; next run is Mar 30 02:30.
        let s = CronSchedule::parse("30 2 * * *").expect("cron");
        let n = s
            .next_after(utc(2026, 3, 28, 12, 0, 0), berlin())
            .expect("next");
        assert_eq!(n.to_rfc3339(), "2026-03-30T02:30:00+02:00");
    }

    #[test]
    fn dst_fold_resolves_to_earliest() {
        // Europe/Berlin fall back 2026-10-25: 03:00 -> 02:00.
        // 02:30 occurs twice; earliest is the +02:00 occurrence.
        let s = CronSchedule::parse("30 2 * * *").expect("cron");
        let n = s
            .next_after(utc(2026, 10, 24, 12, 0, 0), berlin())
            .expect("next");
        assert_eq!(n.to_rfc3339(), "2026-10-25T02:30:00+02:00");
    }

    #[test]
    fn names_are_case_insensitive() {
        let s = CronSchedule::parse("0 9 * jan mon").expect("cron");
        let n = s
            .next_after(utc(2026, 1, 15, 10, 0, 0), berlin())
            .expect("next");
        // Mondays in January at 09:00: next is 2026-01-19.
        assert_eq!(n.to_rfc3339(), "2026-01-19T09:00:00+01:00");
    }

    #[test]
    fn a_slash_n_means_a_to_max() {
        // `5/20` in minutes = 5, 25, 45.
        let s = CronSchedule::parse("5/20 * * * *").expect("cron");
        let n = s
            .next_after(utc(2026, 1, 15, 10, 5, 0), berlin())
            .expect("next");
        assert_eq!(n.to_rfc3339(), "2026-01-15T11:25:00+01:00");
    }

    #[test]
    fn invalid_expressions_are_rejected() {
        for expr in [
            "",
            "* * * *",
            "* * * * * * *",
            "@daily",
            "60 * * * *",
            "* 24 * * *",
            "0 0 0 * *",
            "0 0 32 * *",
            "0 0 * 13 *",
            "0 0 * * 8",
            "*/0 * * * *",
            "5-1 * * * *",
            "JANUARY * * * *",
            "0 0 * * FUNDAY",
            "1,,2 * * * *",
            "1/ * * * *",
            "0 0 ? * *",
            "0 0 L * *",
            "0 0 15W * *",
            "0 0 * * 5#3",
            "a-b * * * *",
            "-5 * * * *",
            "5- * * * *",
        ] {
            assert!(CronSchedule::parse(expr).is_err(), "must reject {expr:?}");
        }
    }

    #[test]
    fn unknown_zone_is_an_error_not_a_panic() {
        let e = parse_zone("Mars/Olympus").expect_err("unknown");
        assert!(matches!(e, ScheduleError::UnknownZone { .. }));
        let e2 =
            next_run("0 9 * * *", "Nowhere/Special", utc(2026, 1, 1, 0, 0, 0)).expect_err("zone");
        assert!(matches!(e2, ScheduleError::UnknownZone { .. }));
    }

    #[test]
    fn next_n_walks_forward() {
        let s = CronSchedule::parse("0 9 * * *").expect("cron");
        let out = s.next_n(utc(2026, 6, 15, 6, 0, 0), berlin(), 3);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].to_rfc3339(), "2026-06-15T09:00:00+02:00");
        assert_eq!(out[2].to_rfc3339(), "2026-06-17T09:00:00+02:00");
    }

    #[test]
    fn convenience_next_run() {
        let n = next_run("0 9 * * *", "Europe/Berlin", utc(2026, 1, 15, 10, 0, 0)).expect("next");
        assert_eq!(n.to_rfc3339(), "2026-01-16T09:00:00+01:00");
    }

    #[test]
    fn boundary_times_do_not_drift() {
        // Seconds matter: strictly-after semantics.
        let s = CronSchedule::parse("0 9 * * *").expect("cron");
        let exact = utc(2026, 1, 15, 8, 0, 0); // 09:00 Berlin exactly
        let n = s.next_after(exact, berlin()).expect("next");
        assert_eq!(n.to_rfc3339(), "2026-01-16T09:00:00+01:00");
        // One minute before the boundary still hits today.
        let before = utc(2026, 1, 15, 7, 59, 0);
        let n2 = s.next_after(before, berlin()).expect("next");
        assert_eq!(n2.to_rfc3339(), "2026-01-15T09:00:00+01:00");
    }

    #[test]
    fn utc_zone_works() {
        let s = CronSchedule::parse("0 0 * * *").expect("cron");
        let tz = parse_zone("UTC").expect("utc");
        let n = s.next_after(utc(2026, 1, 15, 10, 0, 0), tz).expect("next");
        assert_eq!(n.to_rfc3339(), "2026-01-16T00:00:00+00:00");
    }
}
