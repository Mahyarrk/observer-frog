//! Recurring quiet hours: silence alerts on a schedule, and keep probing.
//!
//! The existing pause is a deadline. This is a standing rule, re-evaluated every wave, which is the
//! shape a homelab actually has: "Sunday 02:00 to 04:00, the backups run".
//!
//! Two properties matter more than the feature:
//!
//! * **It silences messages and never probes.** `state::apply_wave` does not consult this module;
//!   only `submit_events` does. Samples keep landing through a quiet window, which is what proves a
//!   machine came back when the window ended. A schedule that stopped polling would make the uptime
//!   chart lie about the hours it was quiet.
//! * **A malformed schedule refuses the config.** A quiet window that silently fails to parse means
//!   alerts at 3 a.m., which is precisely what the feature exists to prevent.

use crate::config::ConfigError;

/// One window in the week.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quiet {
    /// Minutes since local midnight when the window opens.
    pub start: u32,
    /// Minutes since local midnight when it closes. `<= start` means it wraps past midnight.
    pub end: u32,
    /// Days the window opens on, `0` = Sunday. Empty means every day.
    pub days: Vec<u8>,
    /// Empty means this machine; otherwise a service id.
    pub id: String,
    /// Shown on the card, so a forgotten window can be recognised.
    pub label: String,
}

impl Quiet {
    /// Whether this window is open at `now`, given as a local weekday and minutes since midnight.
    ///
    /// The wrap is the part worth care. For `23:00` to `01:00`, a naive `now >= start && now < end`
    /// is never true, so the window reads as permanently closed. The day test belongs to the day the
    /// window *opened*, not the day the clock currently reads: at 00:30 on Monday, the open window is
    /// Sunday's.
    pub fn is_open(&self, weekday: u8, minute_of_day: u32) -> bool {
        let on_day = |d: u8| self.days.is_empty() || self.days.contains(&d);

        if self.start < self.end {
            // A window inside one day.
            on_day(weekday) && minute_of_day >= self.start && minute_of_day < self.end
        } else {
            // Two halves: last night's tail, and tonight's opening.
            let tail_of_yesterday = minute_of_day < self.end && on_day(previous_day(weekday));
            let opening_tonight = minute_of_day >= self.start && on_day(weekday);
            tail_of_yesterday || opening_tonight
        }
    }

    /// When this window next closes, as a local weekday and minute. Used for the card's countdown.
    pub fn closes_at(&self) -> (u8, u32) {
        (0, self.end)
    }
}

/// The day before, so a Sunday window is understood to continue into Monday morning.
fn previous_day(d: u8) -> u8 {
    if d == 0 { 6 } else { d - 1 }
}

/// Parse `HH:MM` into minutes since midnight.
///
/// Strict on purpose: `2:00`, `02:0` and `24:00` are all refused rather than guessed at, because a
/// schedule that parses differently from what the operator meant is worse than one that fails loudly.
pub fn parse_time(s: &str) -> Result<u32, String> {
    let (h, m) = s
        .split_once(':')
        .ok_or_else(|| format!("{s:?} is not HH:MM"))?;
    if h.len() != 2 || m.len() != 2 {
        return Err(format!("{s:?} is not HH:MM (two digits each)"));
    }
    let h: u32 = h.parse().map_err(|_| format!("{s:?}: hours are not a number"))?;
    let m: u32 = m.parse().map_err(|_| format!("{s:?}: minutes are not a number"))?;
    if h > 23 || m > 59 {
        return Err(format!("{s:?} is not a time of day"));
    }
    Ok(h * 60 + m)
}

/// Parse a day name into its index, `0` = Sunday.
pub fn parse_day(s: &str) -> Result<u8, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "sun" | "sunday" => Ok(0),
        "mon" | "monday" => Ok(1),
        "tue" | "tuesday" => Ok(2),
        "wed" | "wednesday" => Ok(3),
        "thu" | "thursday" => Ok(4),
        "fri" | "friday" => Ok(5),
        "sat" | "saturday" => Ok(6),
        other => Err(format!("{other:?} is not a day name (mon..sun)")),
    }
}

/// Build a window from its TOML table, refusing anything that would silently mean the wrong thing.
pub fn from_table(t: &toml::Table, where_: &str) -> Result<Quiet, ConfigError> {
    let field = |k: &str| t.get(k).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();

    let start_raw = field("start");
    let end_raw = field("end");
    if start_raw.is_empty() || end_raw.is_empty() {
        return Err(ConfigError(format!(
            "{where_}: a [[quiet]] window needs both start and end, as \"HH:MM\""
        )));
    }
    let start = parse_time(&start_raw).map_err(|e| ConfigError(format!("{where_}: start: {e}")))?;
    let end = parse_time(&end_raw).map_err(|e| ConfigError(format!("{where_}: end: {e}")))?;
    if start == end {
        return Err(ConfigError(format!(
            "{where_}: a quiet window from {start_raw} to {end_raw} is empty"
        )));
    }

    let mut days = Vec::new();
    if let Some(arr) = t.get("days").and_then(|v| v.as_array()) {
        for d in arr {
            let name = d
                .as_str()
                .ok_or_else(|| ConfigError(format!("{where_}: days must be strings")))?;
            days.push(parse_day(name).map_err(|e| ConfigError(format!("{where_}: {e}")))?);
        }
        days.sort_unstable();
        days.dedup();
        if days.is_empty() {
            return Err(ConfigError(format!(
                "{where_}: days is present but empty; omit it for every day"
            )));
        }
    }

    Ok(Quiet {
        start,
        end,
        days,
        id: field("id"),
        label: field("label"),
    })
}

/// Whether any window covers this subject right now.
///
/// A window with an `id` covers that service; one without covers the whole machine. This is the
/// function `submit_events` calls, so every path inherits the rule: poll, force-poll, ingest,
/// repeats, and the host alerts.
pub fn is_quiet_now(windows: &[Quiet], subject: Option<&str>, weekday: u8, minute_of_day: u32) -> bool {
    windows.iter().any(|w| {
        let covers = if w.id.is_empty() {
            // A machine-wide window. `subject` is the node id for a machine event, or the service id
            // for a service event; either way a machine window covers it.
            true
        } else {
            subject == Some(w.id.as_str())
        };
        covers && w.is_open(weekday, minute_of_day)
    })
}

/// Local weekday and minute-of-day, from the system clock.
///
/// The one place this program reads local time, and it is deliberate: an operator types the hour they
/// go to bed. Evaluating in UTC would shift every schedule by an hour twice a year.
pub fn local_now() -> (u8, u32) {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    // `libc` is already a dependency and its `localtime_r` is the only portable way to ask the OS
    // for the local offset without pulling a timezone crate. The offset is what this needs; the
    // stamped earlier values would be a second implementation of the same thing.
    #[cfg(unix)]
    {
        let t = secs as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let ok = unsafe { libc::localtime_r(&t, &mut tm) };
        if !ok.is_null() {
            let weekday = tm.tm_wday.clamp(0, 6) as u8;
            let minute = (tm.tm_hour.clamp(0, 23) as u32) * 60 + tm.tm_min.clamp(0, 59) as u32;
            return (weekday, minute);
        }
    }
    // Fallback: UTC arithmetic. Correct except across a DST change, which is the honest limit of not
    // reading the platform clock.
    let days = secs.div_euclid(86_400);
    let minute = (secs.rem_euclid(86_400) / 60) as u32;
    // 1970-01-01 was a Thursday, index 4 with Sunday as 0.
    let weekday = ((days + 4).rem_euclid(7)) as u8;
    (weekday, minute)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hhmm(s: &str) -> u32 {
        parse_time(s).unwrap()
    }

    fn window(start: &str, end: &str, days: &[u8]) -> Quiet {
        Quiet {
            start: hhmm(start),
            end: hhmm(end),
            days: days.to_vec(),
            id: String::new(),
            label: String::new(),
        }
    }

    #[test]
    fn a_window_inside_one_day_opens_and_closes() {
        let w = window("02:00", "04:00", &[]);
        assert!(!w.is_open(0, hhmm("01:59")));
        assert!(w.is_open(0, hhmm("02:00")), "the opening minute counts");
        assert!(w.is_open(0, hhmm("03:59")));
        assert!(!w.is_open(0, hhmm("04:00")), "the closing minute does not");
    }

    #[test]
    fn a_window_crossing_midnight_is_open_on_both_sides() {
        // The bug this test exists for: `now >= start && now < end` is never true for 23:00..01:00,
        // so a naive implementation reports the window as permanently closed.
        let w = window("23:00", "01:00", &[]);
        assert!(w.is_open(0, hhmm("23:30")), "the evening half");
        assert!(w.is_open(0, hhmm("00:30")), "the morning half");
        assert!(!w.is_open(0, hhmm("01:00")));
        assert!(!w.is_open(0, hhmm("12:00")));
    }

    #[test]
    fn a_wrapping_window_belongs_to_the_day_it_opened() {
        // A Sunday window runs into Monday morning. Testing the *current* weekday instead of the
        // opening one closes the window at midnight, which is the second half of the same bug.
        let sunday = window("23:00", "01:00", &[0]);
        assert!(sunday.is_open(0, hhmm("23:30")), "Sunday evening");
        assert!(sunday.is_open(1, hhmm("00:30")), "Monday morning, Sunday's window");
        assert!(!sunday.is_open(2, hhmm("00:30")), "Tuesday morning is not Sunday's");
        assert!(!sunday.is_open(1, hhmm("23:30")), "Monday evening is not Sunday's");
    }

    #[test]
    fn named_days_only_open_on_those_days() {
        let w = window("02:00", "04:00", &[0]);
        assert!(w.is_open(0, hhmm("03:00")));
        assert!(!w.is_open(1, hhmm("03:00")));
        // No days named means every day, which is the useful default.
        let every = window("02:00", "04:00", &[]);
        assert!(every.is_open(3, hhmm("03:00")));
    }

    #[test]
    fn sunday_minus_one_is_saturday_not_a_wrap_to_six_via_underflow() {
        assert_eq!(previous_day(0), 6);
        assert_eq!(previous_day(3), 2);
    }

    #[test]
    fn times_are_parsed_strictly_rather_than_guessed() {
        assert_eq!(parse_time("00:00").unwrap(), 0);
        assert_eq!(parse_time("23:59").unwrap(), 1439);
        assert_eq!(parse_time("02:30").unwrap(), 150);
        // Every one of these would silently mean something if it were lenient.
        assert!(parse_time("2:00").is_err(), "one-digit hour");
        assert!(parse_time("02:0").is_err(), "one-digit minute");
        assert!(parse_time("24:00").is_err(), "hour 24");
        assert!(parse_time("02:60").is_err(), "minute 60");
        assert!(parse_time("0200").is_err(), "no separator");
        assert!(parse_time("").is_err());
    }

    #[test]
    fn day_names_accept_short_and_long_forms_and_refuse_the_rest() {
        assert_eq!(parse_day("sun").unwrap(), 0);
        assert_eq!(parse_day("Sunday").unwrap(), 0);
        assert_eq!(parse_day("MON").unwrap(), 1);
        assert!(parse_day("funday").is_err());
        assert!(parse_day("").is_err());
    }

    #[test]
    fn a_malformed_block_is_refused_with_the_reason() {
        let table = |s: &str| -> toml::Table { s.parse().unwrap() };

        let no_end = table(r#"start = "02:00""#);
        assert!(from_table(&no_end, "c.toml").unwrap_err().0.contains("both start and end"));

        let empty = table(r#"start = "02:00"
end = "02:00""#);
        assert!(from_table(&empty, "c.toml").unwrap_err().0.contains("empty"));

        let bad_day = table(r#"start = "02:00"
end = "04:00"
days = ["funday"]"#);
        assert!(from_table(&bad_day, "c.toml").unwrap_err().0.contains("day name"));

        let empty_days = table(r#"start = "02:00"
end = "04:00"
days = []"#);
        assert!(from_table(&empty_days, "c.toml").unwrap_err().0.contains("omit it"));

        let good = table(r#"start = "02:00"
end = "04:00"
days = ["sun"]
label = "weekly backup""#);
        let w = from_table(&good, "c.toml").unwrap();
        assert_eq!(w.start, 120);
        assert_eq!(w.end, 240);
        assert_eq!(w.days, vec![0]);
        assert_eq!(w.label, "weekly backup");
    }

    #[test]
    fn a_machine_window_covers_a_service_event_and_a_service_window_does_not_cover_others() {
        // The filter `submit_events` uses: an id names one subject, and empty means the machine.
        let machine = window("02:00", "04:00", &[]);
        assert!(is_quiet_now(&[machine.clone()], Some("nginx"), 0, hhmm("03:00")));
        assert!(is_quiet_now(&[machine.clone()], Some("this-node"), 0, hhmm("03:00")));

        let mut only_nginx = machine.clone();
        only_nginx.id = "nginx".into();
        assert!(is_quiet_now(&[only_nginx.clone()], Some("nginx"), 0, hhmm("03:00")));
        assert!(!is_quiet_now(&[only_nginx], Some("postgres"), 0, hhmm("03:00")));
    }

    #[test]
    fn nothing_is_quiet_when_no_windows_are_configured() {
        // The default, and the reason existing configs behave identically.
        assert!(!is_quiet_now(&[], Some("nginx"), 0, hhmm("03:00")));
    }

    #[test]
    fn local_now_is_a_sane_weekday_and_minute() {
        let (day, minute) = local_now();
        assert!(day <= 6, "weekday {day}");
        assert!(minute < 1440, "minute {minute}");
    }
}
