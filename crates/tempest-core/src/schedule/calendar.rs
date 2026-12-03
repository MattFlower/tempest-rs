//! Schedule cadences, `StartCalendarInterval` mapping, local-time next/previous
//! fire calculation, and sleep/wake catch-up decisions.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::launchd::CalendarDict;

/// Maximum custom calendar intervals allowed in a single schedule.
pub const MAX_CALENDAR_INTERVALS: usize = 100;

/// How late a scheduled launchd fire can arrive before it counts as a wake
/// catch-up run rather than normal launchd jitter (2 minutes).
pub const CATCH_UP_THRESHOLD_MS: u64 = 120_000;

/// One calendar rule corresponding to a launchd `StartCalendarInterval` dict.
/// Omitted fields act as wildcards, matching launchd semantics:
/// - `month`: `1..=12`
/// - `day`: `1..=31`
/// - `weekday`: `0..=6` (`0` = Sunday, `1` = Monday, ..., `6` = Saturday; `7` normalizes to `0`)
/// - `hour`: `0..=23`
/// - `minute`: `0..=59`
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarInterval {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub month: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub day: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekday: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hour: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minute: Option<u8>,
}

impl CalendarInterval {
    pub fn normalized(&self) -> Self {
        Self {
            month: self.month,
            day: self.day,
            weekday: self.weekday.map(|w| if w == 7 { 0 } else { w }),
            hour: self.hour,
            minute: self.minute,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        let norm = self.normalized();
        if norm.month.is_none()
            && norm.day.is_none()
            && norm.weekday.is_none()
            && norm.hour.is_none()
            && norm.minute.is_none()
        {
            return Err(
                "A calendar interval must specify at least one field (month, day, weekday, hour, or minute).".into(),
            );
        }
        if let Some(m) = norm.month
            && !(1..=12).contains(&m)
        {
            return Err(format!("Calendar month must be 1..=12, got {m}"));
        }
        if let Some(d) = norm.day
            && !(1..=31).contains(&d)
        {
            return Err(format!("Calendar day must be 1..=31, got {d}"));
        }
        if let Some(w) = norm.weekday
            && w > 6
        {
            return Err(format!("Calendar weekday must be 0..=7 (0 or 7 = Sunday), got {w}"));
        }
        if let Some(h) = norm.hour
            && h > 23
        {
            return Err(format!("Calendar hour must be 0..=23, got {h}"));
        }
        if let Some(min) = norm.minute
            && min > 59
        {
            return Err(format!("Calendar minute must be 0..=59, got {min}"));
        }
        // Reject impossible fixed month/day dates like Feb 30 or Apr 31.
        if let (Some(m), Some(d)) = (norm.month, norm.day) {
            let max_day = max_days_in_month_any_year(m);
            if d > max_day {
                return Err(format!("Month {m} never has day {d}"));
            }
        }
        Ok(())
    }

    pub fn to_launchd_dict(&self) -> CalendarDict {
        let norm = self.normalized();
        CalendarDict {
            month: norm.month,
            day: norm.day,
            weekday: norm.weekday,
            hour: norm.hour,
            minute: norm.minute,
        }
    }

    /// True if `dt` matches this interval under launchd's `StartCalendarInterval`
    /// semantics. Note: unlike cron, launchd ANDs `Day` and `Weekday` when both
    /// are specified (the job fires only when all specified keys match).
    pub fn matches(&self, dt: LocalDateTime) -> bool {
        let norm = self.normalized();
        norm.month.is_none_or(|m| m == dt.month)
            && norm.day.is_none_or(|d| d == dt.day)
            && norm.weekday.is_none_or(|w| w == dt.weekday())
            && norm.hour.is_none_or(|h| h == dt.hour)
            && norm.minute.is_none_or(|min| min == dt.minute)
    }

    /// Format as key=value pairs (reversible with `parse_calendar_interval`).
    pub fn format_spec(&self) -> String {
        let norm = self.normalized();
        let mut parts = Vec::new();
        if let Some(m) = norm.month {
            parts.push(format!("month={m}"));
        }
        if let Some(d) = norm.day {
            parts.push(format!("day={d}"));
        }
        if let Some(w) = norm.weekday {
            parts.push(format!("weekday={}", weekday_short(w)));
        }
        if let Some(h) = norm.hour {
            parts.push(format!("hour={h:02}"));
        }
        if let Some(min) = norm.minute {
            parts.push(format!("minute={min:02}"));
        }
        parts.join(",")
    }
}

/// When a schedule fires. Every variant maps directly onto launchd's
/// `StartCalendarInterval`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ScheduleCadence {
    /// Every hour at `minute` (`0..=59`).
    Hourly { minute: u8 },
    /// Every day at `hour:minute` local time.
    Daily { hour: u8, minute: u8 },
    /// Monday through Friday at `hour:minute` local time.
    Weekdays { hour: u8, minute: u8 },
    /// Once a week on `weekday` (`0` = Sunday .. `6` = Saturday) at `hour:minute`.
    Weekly { weekday: u8, hour: u8, minute: u8 },
    /// One or more custom launchd `StartCalendarInterval` entries.
    Custom { intervals: Vec<CalendarInterval> },
}

impl ScheduleCadence {
    pub fn normalized(&self) -> Self {
        match self {
            ScheduleCadence::Hourly { minute } => ScheduleCadence::Hourly { minute: *minute },
            ScheduleCadence::Daily { hour, minute } => {
                ScheduleCadence::Daily { hour: *hour, minute: *minute }
            }
            ScheduleCadence::Weekdays { hour, minute } => {
                ScheduleCadence::Weekdays { hour: *hour, minute: *minute }
            }
            ScheduleCadence::Weekly { weekday, hour, minute } => ScheduleCadence::Weekly {
                weekday: if *weekday == 7 { 0 } else { *weekday },
                hour: *hour,
                minute: *minute,
            },
            ScheduleCadence::Custom { intervals } => ScheduleCadence::Custom {
                intervals: intervals.iter().map(CalendarInterval::normalized).collect(),
            },
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        match self {
            ScheduleCadence::Hourly { minute } => {
                if *minute > 59 {
                    return Err(format!("Minute must be 0..=59, got {minute}"));
                }
                Ok(())
            }
            ScheduleCadence::Daily { hour, minute }
            | ScheduleCadence::Weekdays { hour, minute } => validate_hhmm(*hour, *minute),
            ScheduleCadence::Weekly { weekday, hour, minute } => {
                if *weekday > 7 {
                    return Err(format!("Weekday must be 0..=7 (0 or 7 = Sunday), got {weekday}"));
                }
                validate_hhmm(*hour, *minute)
            }
            ScheduleCadence::Custom { intervals } => {
                if intervals.is_empty() {
                    return Err("Custom cadence requires at least one calendar interval.".into());
                }
                if intervals.len() > MAX_CALENDAR_INTERVALS {
                    return Err(format!(
                        "Custom cadence has {} intervals (maximum is {MAX_CALENDAR_INTERVALS}).",
                        intervals.len()
                    ));
                }
                for interval in intervals {
                    interval.validate()?;
                }
                Ok(())
            }
        }
    }

    /// Expand this cadence into launchd `StartCalendarInterval` entries.
    pub fn calendar_intervals(&self) -> Vec<CalendarInterval> {
        match self.normalized() {
            ScheduleCadence::Hourly { minute } => {
                vec![CalendarInterval { minute: Some(minute), ..Default::default() }]
            }
            ScheduleCadence::Daily { hour, minute } => {
                vec![CalendarInterval {
                    hour: Some(hour),
                    minute: Some(minute),
                    ..Default::default()
                }]
            }
            ScheduleCadence::Weekdays { hour, minute } => (1..=5)
                .map(|weekday| CalendarInterval {
                    weekday: Some(weekday),
                    hour: Some(hour),
                    minute: Some(minute),
                    ..Default::default()
                })
                .collect(),
            ScheduleCadence::Weekly { weekday, hour, minute } => {
                vec![CalendarInterval {
                    weekday: Some(weekday),
                    hour: Some(hour),
                    minute: Some(minute),
                    ..Default::default()
                }]
            }
            ScheduleCadence::Custom { intervals } => intervals,
        }
    }

    pub fn to_launchd_intervals(&self) -> Vec<CalendarDict> {
        self.calendar_intervals().iter().map(CalendarInterval::to_launchd_dict).collect()
    }

    /// Short human-readable summary for the CLI table and UI.
    pub fn describe(&self) -> String {
        match self.normalized() {
            ScheduleCadence::Hourly { minute } => format!("Hourly at :{minute:02}"),
            ScheduleCadence::Daily { hour, minute } => format!("Daily at {hour:02}:{minute:02}"),
            ScheduleCadence::Weekdays { hour, minute } => {
                format!("Weekdays at {hour:02}:{minute:02}")
            }
            ScheduleCadence::Weekly { weekday, hour, minute } => {
                format!("{}s at {hour:02}:{minute:02}", weekday_name(weekday))
            }
            ScheduleCadence::Custom { intervals } => {
                if intervals.len() == 1 {
                    format!("Custom ({})", intervals[0].format_spec())
                } else {
                    format!("Custom ({} rules)", intervals.len())
                }
            }
        }
    }

    pub fn matches(&self, dt: LocalDateTime) -> bool {
        self.calendar_intervals().iter().any(|interval| interval.matches(dt))
    }

    /// Next matching local calendar minute strictly after `after`.
    /// Searches up to 5 years ahead (handles leap-year dates like Feb 29).
    pub fn next_run_after(&self, after: LocalDateTime) -> Option<LocalDateTime> {
        let intervals = self.calendar_intervals();
        if intervals.is_empty() {
            return None;
        }
        let mut cursor = after.add_minutes(1);
        let max_year = after.year + 5;
        while cursor.year <= max_year {
            if intervals.iter().any(|interval| interval.matches(cursor)) {
                return Some(cursor);
            }
            cursor = advance_towards_match(cursor, &intervals);
        }
        None
    }

    /// Most recent matching local calendar minute at or before `at`.
    /// Searches up to 5 years back.
    pub fn prev_run_at_or_before(&self, at: LocalDateTime) -> Option<LocalDateTime> {
        let intervals = self.calendar_intervals();
        if intervals.is_empty() {
            return None;
        }
        let mut cursor = at;
        let min_year = at.year - 5;
        while cursor.year >= min_year {
            if intervals.iter().any(|interval| interval.matches(cursor)) {
                return Some(cursor);
            }
            cursor = retreat_towards_match(cursor, &intervals);
        }
        None
    }

    /// Next matching fire time in UTC epoch milliseconds, evaluated in the
    /// machine's local timezone.
    pub fn next_run_ms(&self, after_ms: u64) -> Option<u64> {
        let local = LocalDateTime::from_epoch_ms(after_ms)?;
        let next = self.next_run_after(local)?;
        next.to_epoch_ms()
    }

    /// Most recent matching fire time at or before `now_ms`, in UTC epoch
    /// milliseconds, evaluated in the machine's local timezone.
    pub fn prev_run_ms(&self, now_ms: u64) -> Option<u64> {
        let local = LocalDateTime::from_epoch_ms(now_ms)?;
        let prev = self.prev_run_at_or_before(local)?;
        prev.to_epoch_ms()
    }
}

/// Fast-forward `cursor` safely without skipping any possible match in `intervals`.
fn advance_towards_match(cursor: LocalDateTime, intervals: &[CalendarInterval]) -> LocalDateTime {
    // If no interval matches the current month, skip to the start of next month.
    if !intervals.iter().any(|i| i.month.is_none_or(|m| m == cursor.month)) {
        return cursor.start_of_next_month();
    }
    // If no interval matches the current date (month + day + weekday), skip to next day 00:00.
    let wd = cursor.weekday();
    if !intervals.iter().any(|i| {
        i.month.is_none_or(|m| m == cursor.month)
            && i.day.is_none_or(|d| d == cursor.day)
            && i.weekday.is_none_or(|w| w == wd)
    }) {
        return cursor.start_of_next_day();
    }
    // If no interval matches the current hour on this date, skip to next hour :00.
    if !intervals.iter().any(|i| {
        i.month.is_none_or(|m| m == cursor.month)
            && i.day.is_none_or(|d| d == cursor.day)
            && i.weekday.is_none_or(|w| w == wd)
            && i.hour.is_none_or(|h| h == cursor.hour)
    }) {
        return cursor.start_of_next_hour();
    }
    cursor.add_minutes(1)
}

/// Step `cursor` backward safely without skipping any possible match in `intervals`.
fn retreat_towards_match(cursor: LocalDateTime, intervals: &[CalendarInterval]) -> LocalDateTime {
    if !intervals.iter().any(|i| i.month.is_none_or(|m| m == cursor.month)) {
        return cursor.end_of_prev_month();
    }
    let wd = cursor.weekday();
    if !intervals.iter().any(|i| {
        i.month.is_none_or(|m| m == cursor.month)
            && i.day.is_none_or(|d| d == cursor.day)
            && i.weekday.is_none_or(|w| w == wd)
    }) {
        return cursor.end_of_prev_day();
    }
    if !intervals.iter().any(|i| {
        i.month.is_none_or(|m| m == cursor.month)
            && i.day.is_none_or(|d| d == cursor.day)
            && i.weekday.is_none_or(|w| w == wd)
            && i.hour.is_none_or(|h| h == cursor.hour)
    }) {
        return cursor.end_of_prev_hour();
    }
    cursor.sub_minutes(1)
}

/// A local wall-clock calendar timestamp with minute resolution.
/// Pure civil-date arithmetic keeps calendar logic completely testable without
/// depending on the host timezone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LocalDateTime {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
}

impl LocalDateTime {
    pub const fn new(year: i32, month: u8, day: u8, hour: u8, minute: u8) -> Self {
        Self { year, month, day, hour, minute }
    }

    /// Day of week: `0` = Sunday, `1` = Monday, ..., `6` = Saturday (matching launchd).
    pub fn weekday(self) -> u8 {
        let days = civil_to_days(self.year as i64, self.month as i64, self.day as i64);
        // 1970-01-01 was Thursday (4).
        (days + 4).rem_euclid(7) as u8
    }

    pub fn add_minutes(self, delta: u32) -> Self {
        let total_min = self.hour as u32 * 60 + self.minute as u32 + delta;
        let extra_days = (total_min / 1440) as i64;
        let rem = total_min % 1440;
        let (year, month, day) = if extra_days == 0 {
            (self.year, self.month, self.day)
        } else {
            let days = civil_to_days(self.year as i64, self.month as i64, self.day as i64);
            let (y, m, d) = days_to_civil(days + extra_days);
            (y as i32, m as u8, d as u8)
        };
        Self { year, month, day, hour: (rem / 60) as u8, minute: (rem % 60) as u8 }
    }

    pub fn sub_minutes(self, delta: u32) -> Self {
        let cur = self.hour as i64 * 60 + self.minute as i64;
        let diff = cur - delta as i64;
        let day_shift = diff.div_euclid(1440);
        let rem = diff.rem_euclid(1440) as u32;
        let (year, month, day) = if day_shift == 0 {
            (self.year, self.month, self.day)
        } else {
            let days = civil_to_days(self.year as i64, self.month as i64, self.day as i64);
            let (y, m, d) = days_to_civil(days + day_shift);
            (y as i32, m as u8, d as u8)
        };
        Self { year, month, day, hour: (rem / 60) as u8, minute: (rem % 60) as u8 }
    }

    fn start_of_next_hour(self) -> Self {
        self.add_minutes(60 - self.minute as u32)
    }

    fn start_of_next_day(self) -> Self {
        let days = civil_to_days(self.year as i64, self.month as i64, self.day as i64) + 1;
        let (y, m, d) = days_to_civil(days);
        Self::new(y as i32, m as u8, d as u8, 0, 0)
    }

    fn start_of_next_month(self) -> Self {
        if self.month == 12 {
            Self::new(self.year + 1, 1, 1, 0, 0)
        } else {
            Self::new(self.year, self.month + 1, 1, 0, 0)
        }
    }

    fn end_of_prev_hour(self) -> Self {
        self.sub_minutes(self.minute as u32 + 1)
    }

    fn end_of_prev_day(self) -> Self {
        let days = civil_to_days(self.year as i64, self.month as i64, self.day as i64) - 1;
        let (y, m, d) = days_to_civil(days);
        Self::new(y as i32, m as u8, d as u8, 23, 59)
    }

    fn end_of_prev_month(self) -> Self {
        let (year, month) =
            if self.month == 1 { (self.year - 1, 12) } else { (self.year, self.month - 1) };
        let day = days_in_month(year, month);
        Self::new(year, month, day, 23, 59)
    }

    /// Convert UTC epoch milliseconds to local wall-clock time via `localtime_r`.
    pub fn from_epoch_ms(ms: u64) -> Option<Self> {
        let secs: libc::time_t = (ms / 1000) as libc::time_t;
        // SAFETY: `localtime_r` writes only into `parts`.
        let mut parts: libc::tm = unsafe { std::mem::zeroed() };
        if unsafe { libc::localtime_r(&secs, &mut parts) }.is_null() {
            return None;
        }
        Some(Self {
            year: parts.tm_year + 1900,
            month: (parts.tm_mon + 1) as u8,
            day: parts.tm_mday as u8,
            hour: parts.tm_hour as u8,
            minute: parts.tm_min as u8,
        })
    }

    /// Convert local wall-clock time back to UTC epoch milliseconds via `mktime`.
    pub fn to_epoch_ms(self) -> Option<u64> {
        // SAFETY: `tm` is a POD struct; `tm_isdst = -1` asks mktime to determine DST.
        let mut parts: libc::tm = unsafe { std::mem::zeroed() };
        parts.tm_year = self.year - 1900;
        parts.tm_mon = self.month as libc::c_int - 1;
        parts.tm_mday = self.day as libc::c_int;
        parts.tm_hour = self.hour as libc::c_int;
        parts.tm_min = self.minute as libc::c_int;
        parts.tm_sec = 0;
        parts.tm_isdst = -1;
        // SAFETY: `mktime` reads and normalizes `parts`.
        let secs = unsafe { libc::mktime(&mut parts) };
        if secs < 0 {
            return None;
        }
        Some((secs as u64) * 1000)
    }
}

impl fmt::Display for LocalDateTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02} {:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute
        )
    }
}

/// Decision made when launchd fires `tempest schedule run <id> --scheduled`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CatchUpDecision {
    /// Normal on-time scheduled firing for `scheduled_for_ms`.
    OnTime { scheduled_for_ms: u64 },
    /// The Mac woke past one or more scheduled slots; make one catch-up run
    /// representing `scheduled_for_ms`.
    CatchUp { scheduled_for_ms: u64 },
    /// This slot was already run (or happened before the schedule was enabled);
    /// skip so at most one catch-up run ever executes.
    Skip { reason: String },
}

/// Decide whether a scheduled invocation should run normally, run once as a
/// catch-up run, or be skipped as a duplicate / pre-enable firing.
pub fn decide_catch_up(
    prev_slot_ms: Option<u64>,
    now_ms: u64,
    enabled_at_ms: Option<u64>,
    last_scheduled_slot_ms: Option<u64>,
) -> CatchUpDecision {
    let Some(slot_ms) = prev_slot_ms else {
        return CatchUpDecision::OnTime { scheduled_for_ms: now_ms };
    };
    if let Some(enabled_at) = enabled_at_ms {
        // Ignore a scheduled slot that predates enabling by more than a minute
        // (minute-granularity tolerance so enabling at 09:00:05 still allows a
        // 09:00 slot if launchd triggers right away).
        if slot_ms + 60_000 < enabled_at {
            return CatchUpDecision::Skip {
                reason: "Most recent calendar slot predates when this schedule was enabled.".into(),
            };
        }
    }
    if let Some(last_slot) = last_scheduled_slot_ms
        && last_slot >= slot_ms
    {
        return CatchUpDecision::Skip { reason: "This scheduled slot has already run.".into() };
    }
    let delay = now_ms.saturating_sub(slot_ms);
    if delay > CATCH_UP_THRESHOLD_MS {
        CatchUpDecision::CatchUp { scheduled_for_ms: slot_ms }
    } else {
        CatchUpDecision::OnTime { scheduled_for_ms: slot_ms }
    }
}

fn validate_hhmm(hour: u8, minute: u8) -> Result<(), String> {
    if hour > 23 {
        return Err(format!("Hour must be 0..=23, got {hour}"));
    }
    if minute > 59 {
        return Err(format!("Minute must be 0..=59, got {minute}"));
    }
    Ok(())
}

/// Parse `HH:MM` (24-hour clock).
pub fn parse_hhmm(text: &str) -> Result<(u8, u8), String> {
    let Some((h, m)) = text.trim().split_once(':') else {
        return Err(format!("Expected time as HH:MM (24-hour), got '{text}'"));
    };
    let hour: u8 = h.parse().map_err(|_| format!("Invalid hour in '{text}' (expected 00..=23)"))?;
    let minute: u8 =
        m.parse().map_err(|_| format!("Invalid minute in '{text}' (expected 00..=59)"))?;
    validate_hhmm(hour, minute)?;
    Ok((hour, minute))
}

/// Parse a weekday name or number (`0`/`7`/`sun`/`sunday` .. `6`/`sat`/`saturday`).
pub fn parse_weekday(text: &str) -> Result<u8, String> {
    match text.trim().to_ascii_lowercase().as_str() {
        "0" | "7" | "sun" | "sunday" => Ok(0),
        "1" | "mon" | "monday" => Ok(1),
        "2" | "tue" | "tues" | "tuesday" => Ok(2),
        "3" | "wed" | "wednesday" => Ok(3),
        "4" | "thu" | "thur" | "thurs" | "thursday" => Ok(4),
        "5" | "fri" | "friday" => Ok(5),
        "6" | "sat" | "saturday" => Ok(6),
        other => {
            Err(format!("Invalid weekday '{other}'. Expected sun..sat or 0..7 (0/7 = Sunday)."))
        }
    }
}

/// Parse `<weekday>@<HH:MM>` (e.g. `mon@09:00` or `fri@17:30`).
pub fn parse_weekly_spec(text: &str) -> Result<(u8, u8, u8), String> {
    let Some((day, time)) = text.trim().split_once('@') else {
        return Err(format!(
            "Expected weekly schedule as <day>@<HH:MM> (e.g. mon@09:00), got '{text}'"
        ));
    };
    let weekday = parse_weekday(day)?;
    let (hour, minute) = parse_hhmm(time)?;
    Ok((weekday, hour, minute))
}

/// Parse a comma-separated `StartCalendarInterval` spec, e.g.
/// `weekday=mon,hour=9,minute=30` or `day=1,hour=8,minute=0`.
pub fn parse_calendar_interval(text: &str) -> Result<CalendarInterval, String> {
    let mut interval = CalendarInterval::default();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("Calendar interval cannot be empty.".into());
    }
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((key, raw_val)) = part.split_once('=') else {
            return Err(format!(
                "Invalid calendar field '{part}'. Expected key=value (month, day, weekday, hour, minute)."
            ));
        };
        let val = raw_val.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "month" | "mon" => {
                interval.month = Some(
                    val.parse::<u8>()
                        .map_err(|_| format!("Invalid month '{val}' (expected 1..=12)"))?,
                );
            }
            "day" | "dom" => {
                interval.day = Some(
                    val.parse::<u8>()
                        .map_err(|_| format!("Invalid day '{val}' (expected 1..=31)"))?,
                );
            }
            "weekday" | "dow" => {
                interval.weekday = Some(parse_weekday(val)?);
            }
            "hour" | "hr" => {
                interval.hour = Some(
                    val.parse::<u8>()
                        .map_err(|_| format!("Invalid hour '{val}' (expected 0..=23)"))?,
                );
            }
            "minute" | "min" => {
                interval.minute = Some(
                    val.parse::<u8>()
                        .map_err(|_| format!("Invalid minute '{val}' (expected 0..=59)"))?,
                );
            }
            other => {
                return Err(format!(
                    "Unknown calendar key '{other}'. Expected month, day, weekday, hour, or minute."
                ));
            }
        }
    }
    interval.validate()?;
    Ok(interval.normalized())
}

pub fn weekday_name(weekday: u8) -> &'static str {
    match weekday % 7 {
        0 => "Sunday",
        1 => "Monday",
        2 => "Tuesday",
        3 => "Wednesday",
        4 => "Thursday",
        5 => "Friday",
        _ => "Saturday",
    }
}

pub fn weekday_short(weekday: u8) -> &'static str {
    match weekday % 7 {
        0 => "sun",
        1 => "mon",
        2 => "tue",
        3 => "wed",
        4 => "thu",
        5 => "fri",
        _ => "sat",
    }
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn max_days_in_month_any_year(month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 29,
        _ => 0,
    }
}

fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant's civil-from-days / days-from-civil algorithms (1970-01-01 = 0).
fn civil_to_days(year: i64, month: i64, day: i64) -> i64 {
    let shifted_year = if month <= 2 { year - 1 } else { year };
    let era = shifted_year.div_euclid(400);
    let yoe = shifted_year.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn days_to_civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2), m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_map_to_launchd_calendar_intervals() {
        assert_eq!(
            ScheduleCadence::Hourly { minute: 15 }.to_launchd_intervals(),
            vec![CalendarDict { minute: Some(15), ..Default::default() }]
        );
        assert_eq!(
            ScheduleCadence::Daily { hour: 9, minute: 0 }.to_launchd_intervals(),
            vec![CalendarDict { hour: Some(9), minute: Some(0), ..Default::default() }]
        );
        let weekdays = ScheduleCadence::Weekdays { hour: 8, minute: 30 }.to_launchd_intervals();
        assert_eq!(weekdays.len(), 5);
        assert_eq!(
            weekdays.iter().map(|d| d.weekday).collect::<Vec<_>>(),
            vec![Some(1), Some(2), Some(3), Some(4), Some(5)]
        );
        assert_eq!(
            ScheduleCadence::Weekly { weekday: 7, hour: 18, minute: 45 }.to_launchd_intervals(),
            vec![CalendarDict {
                weekday: Some(0),
                hour: Some(18),
                minute: Some(45),
                ..Default::default()
            }]
        );
    }

    #[test]
    fn next_and_prev_run_handle_presets_weekends_and_leap_years() {
        // 2026-12-04 is Friday (weekday 5).
        let fri_morning = LocalDateTime::new(2026, 12, 4, 8, 59);
        assert_eq!(fri_morning.weekday(), 5);

        let weekdays = ScheduleCadence::Weekdays { hour: 9, minute: 0 };
        assert_eq!(
            weekdays.next_run_after(fri_morning),
            Some(LocalDateTime::new(2026, 12, 4, 9, 0))
        );
        // After Friday 09:00, skips Sat/Sun to Monday Dec 7 09:00.
        assert_eq!(
            weekdays.next_run_after(LocalDateTime::new(2026, 12, 4, 9, 0)),
            Some(LocalDateTime::new(2026, 12, 7, 9, 0))
        );
        // Prev run on Sunday Dec 6 is Friday Dec 4 09:00.
        assert_eq!(
            weekdays.prev_run_at_or_before(LocalDateTime::new(2026, 12, 6, 14, 0)),
            Some(LocalDateTime::new(2026, 12, 4, 9, 0))
        );

        // Leap day: Feb 29 at 12:00 finds 2028-02-29 from 2026.
        let leap = ScheduleCadence::Custom {
            intervals: vec![CalendarInterval {
                month: Some(2),
                day: Some(29),
                hour: Some(12),
                minute: Some(0),
                ..Default::default()
            }],
        };
        assert_eq!(
            leap.next_run_after(LocalDateTime::new(2026, 12, 4, 0, 0)),
            Some(LocalDateTime::new(2028, 2, 29, 12, 0))
        );

        // Hourly at :45 wraps across midnight and year boundary.
        let hourly = ScheduleCadence::Hourly { minute: 45 };
        assert_eq!(
            hourly.next_run_after(LocalDateTime::new(2026, 12, 31, 23, 50)),
            Some(LocalDateTime::new(2027, 1, 1, 0, 45))
        );
        assert_eq!(
            hourly.prev_run_at_or_before(LocalDateTime::new(2027, 1, 1, 0, 10)),
            Some(LocalDateTime::new(2026, 12, 31, 23, 45))
        );
    }

    #[test]
    fn catch_up_runs_at_most_once_and_skips_pre_enable_or_duplicate_slots() {
        let slot = 1_700_000_000_000_u64;
        // Normal jitter (15 s after scheduled minute).
        assert_eq!(
            decide_catch_up(Some(slot), slot + 15_000, Some(slot - 3_600_000), None),
            CatchUpDecision::OnTime { scheduled_for_ms: slot }
        );
        // Woke up 2 hours later -> one catch-up run.
        assert_eq!(
            decide_catch_up(Some(slot), slot + 7_200_000, Some(slot - 3_600_000), None),
            CatchUpDecision::CatchUp { scheduled_for_ms: slot }
        );
        // Second firing for the same missed slot -> skipped.
        assert!(matches!(
            decide_catch_up(Some(slot), slot + 7_260_000, Some(slot - 3_600_000), Some(slot)),
            CatchUpDecision::Skip { .. }
        ));
        // Slot happened before the schedule was enabled -> skipped.
        assert!(matches!(
            decide_catch_up(Some(slot), slot + 7_200_000, Some(slot + 3_600_000), None),
            CatchUpDecision::Skip { .. }
        ));
    }

    #[test]
    fn parsing_and_validation_reject_bad_inputs() {
        assert_eq!(parse_hhmm("09:30").unwrap(), (9, 30));
        assert!(parse_hhmm("24:00").is_err());
        assert!(parse_hhmm("12:60").is_err());
        assert_eq!(parse_weekly_spec("mon@08:15").unwrap(), (1, 8, 15));
        assert_eq!(parse_weekly_spec("sun@00:00").unwrap(), (0, 0, 0));
        assert!(parse_weekly_spec("monday").is_err());

        let parsed = parse_calendar_interval("weekday=fri,hour=17,minute=0").unwrap();
        assert_eq!(
            parsed,
            CalendarInterval {
                weekday: Some(5),
                hour: Some(17),
                minute: Some(0),
                ..Default::default()
            }
        );
        assert_eq!(parsed.format_spec(), "weekday=fri,hour=17,minute=00");

        // Feb 30 is impossible.
        assert!(parse_calendar_interval("month=2,day=30,hour=9,minute=0").is_err());
        // Empty interval is rejected.
        assert!(CalendarInterval::default().validate().is_err());
    }
}
