//! Daily schedule: switch the connection off at one time of day and on at another
//! ("off at midnight, on again at 7").
//!
//! The schedule acts at its two times only. What the user does with the Connect switch
//! in between stays until the next scheduled time. A time that passed unnoticed (the PC
//! slept, or the clock was set forward) acts as soon as it is noticed; when both passed,
//! the later one counts. Changing the schedule starts it from now, so a time that has
//! just passed does not act.
//!
//! Times are local wall-clock times, counted in minutes since 1601-01-01 00:00 local
//! ([`local_minutes_now`]), so the minute of the day is that count modulo 1440.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::Config;

const MINUTES_PER_DAY: i64 = 24 * 60;

/// Off time used when the configured one is not a time of day.
pub const DEFAULT_OFF_TIME: &str = "00:00";
/// On time used when the configured one is not a time of day.
pub const DEFAULT_ON_TIME: &str = "07:00";

/// What the schedule does to the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    Off,
    On,
}

/// `"HH:MM"` (24-hour) for a minute of the day.
pub fn format_time(minute: u16) -> String {
    let minute = minute % MINUTES_PER_DAY as u16;
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

/// The minute of the day for a time as people type it: `7`, `7:30`, `07:30`, `0730`,
/// `7.30`, `7am`, `7:30 pm`, `12am`. `None` when it is not a time of day.
pub fn parse_time(text: &str) -> Option<u16> {
    let text = text.trim().to_ascii_lowercase();
    let (clock, half) = if let Some(rest) = text.strip_suffix("am") {
        (rest, Some(false))
    } else if let Some(rest) = text.strip_suffix("pm") {
        (rest, Some(true))
    } else {
        (text.as_str(), None)
    };
    let clock = clock.trim();
    let number = |digits: &str| -> Option<u16> {
        let fits = !digits.is_empty() && digits.len() <= 2;
        (fits && digits.bytes().all(|b| b.is_ascii_digit()))
            .then(|| digits.parse().ok())
            .flatten()
    };
    let (hour, minute) = match clock.split_once([':', '.']) {
        Some((hour, minute)) if minute.len() == 2 => (number(hour)?, number(minute)?),
        Some(_) => return None,
        // "0730" and "730"; one or two digits are an hour.
        None if clock.len() >= 3 => {
            let (hour, minute) = clock.split_at_checked(clock.len() - 2)?;
            (number(hour)?, number(minute)?)
        }
        None => (number(clock)?, 0),
    };
    if minute > 59 {
        return None;
    }
    let hour = match half {
        None if hour <= 23 => hour,
        // 12-hour clock: 12am is midnight, 12pm is noon.
        Some(pm) if (1..=12).contains(&hour) => hour % 12 + if pm { 12 } else { 0 },
        _ => return None,
    };
    Some(hour * 60 + minute)
}

/// The configured times; `None` for a time that is switched off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Schedule {
    /// Minute of the day at which the connection is switched off.
    pub off: Option<u16>,
    /// Minute of the day at which the connection is switched on.
    pub on: Option<u16>,
}

impl Schedule {
    /// The schedule in `config`. A time that does not parse counts as its default.
    pub fn from_config(config: &Config) -> Schedule {
        Schedule {
            off: config
                .schedule_off_enabled
                .then(|| config.schedule_off_minute()),
            on: config
                .schedule_on_enabled
                .then(|| config.schedule_on_minute()),
        }
    }

    /// The switch whose time came last in `(after, now]` (local minutes), if any. With
    /// both at the same minute the connection is switched on.
    pub fn due(&self, after: i64, now: i64) -> Option<Switch> {
        if now <= after {
            return None;
        }
        // The last time the clock showed `time` at or before `now`.
        let last = |time: Option<u16>| {
            let at = now - (now - i64::from(time?)).rem_euclid(MINUTES_PER_DAY);
            (at > after).then_some(at)
        };
        match (last(self.off), last(self.on)) {
            (Some(off), Some(on)) if off > on => Some(Switch::Off),
            (_, Some(_)) => Some(Switch::On),
            (Some(_), None) => Some(Switch::Off),
            (None, None) => None,
        }
    }

    /// True when `minute` of the day lies in the off part of the day: from the off time
    /// up to the on time. Needs both times (with one alone there is no such part).
    pub fn off_at(&self, minute: u16) -> bool {
        let (Some(off), Some(on)) = (self.off, self.on) else {
            return false;
        };
        let since_off = (i64::from(minute) - i64::from(off)).rem_euclid(MINUTES_PER_DAY);
        let length = (i64::from(on) - i64::from(off)).rem_euclid(MINUTES_PER_DAY);
        since_off < length
    }
}

/// Follows the clock and reports each switch of a [`Schedule`] once when it comes due.
#[derive(Debug, Clone, Copy, Default)]
pub struct Watch {
    schedule: Schedule,
    /// Local minute of the last [`Watch::poll`].
    checked: Option<i64>,
}

impl Watch {
    /// A watch that starts counting at `now` (local minutes).
    pub fn new(schedule: Schedule, now: i64) -> Watch {
        Watch {
            schedule,
            checked: Some(now),
        }
    }

    pub fn schedule(&self) -> Schedule {
        self.schedule
    }

    /// Replace the schedule; it counts from `now`, so a time that has passed does not act.
    pub fn set(&mut self, schedule: Schedule, now: i64) {
        *self = Watch::new(schedule, now);
    }

    /// The switch that has come due since the last call, if any. A clock that was set
    /// back only moves the starting point: nothing acts twice because of it.
    pub fn poll(&mut self, now: i64) -> Option<Switch> {
        let after = self.checked.replace(now)?;
        self.schedule.due(after, now)
    }
}

/// The minute of the day (0..1440) of a local-minutes count.
pub fn minute_of_day(local_minutes: i64) -> u16 {
    local_minutes.rem_euclid(MINUTES_PER_DAY) as u16
}

/// The local wall-clock time in minutes since 1601-01-01 00:00 local time (UTC when
/// Windows cannot convert it).
pub fn local_minutes_now() -> i64 {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::Storage::FileSystem::FileTimeToLocalFileTime;

    /// 100 ns ticks from 1601-01-01 to 1970-01-01.
    const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
    const TICKS_PER_MINUTE: u64 = 600_000_000;

    let since_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let utc_ticks = UNIX_EPOCH_TICKS + (since_unix.as_nanos() / 100) as u64;
    let utc = FILETIME {
        dwLowDateTime: utc_ticks as u32,
        dwHighDateTime: (utc_ticks >> 32) as u32,
    };
    let mut local = FILETIME::default();
    // SAFETY: both pointers are valid FILETIMEs for the duration of the call.
    let ticks = match unsafe { FileTimeToLocalFileTime(&utc, &mut local) } {
        Ok(()) => (u64::from(local.dwHighDateTime) << 32) | u64::from(local.dwLowDateTime),
        Err(_) => utc_ticks,
    };
    (ticks / TICKS_PER_MINUTE) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Local minutes of `day` at `hh:mm`.
    fn at(day: i64, hh: i64, mm: i64) -> i64 {
        day * MINUTES_PER_DAY + hh * 60 + mm
    }

    fn schedule(off: Option<&str>, on: Option<&str>) -> Schedule {
        Schedule {
            off: off.map(|t| parse_time(t).unwrap()),
            on: on.map(|t| parse_time(t).unwrap()),
        }
    }

    #[test]
    fn times_parse_the_way_people_type_them() {
        for (text, expected) in [
            ("00:00", 0),
            ("07:00", 7 * 60),
            ("7:05", 7 * 60 + 5),
            ("7", 7 * 60),
            ("23", 23 * 60),
            ("0730", 7 * 60 + 30),
            ("730", 7 * 60 + 30),
            ("2359", 23 * 60 + 59),
            ("7.30", 7 * 60 + 30),
            (" 7:30 ", 7 * 60 + 30),
            ("7am", 7 * 60),
            ("7 AM", 7 * 60),
            ("7:30 pm", 19 * 60 + 30),
            ("12am", 0),
            ("12:15 am", 15),
            ("12pm", 12 * 60),
            ("11:59pm", 23 * 60 + 59),
        ] {
            assert_eq!(parse_time(text), Some(expected), "{text:?}");
        }
        for text in [
            "", "24:00", "7:60", "7:5", "7:005", "-1", "abc", "7:xx", "13pm", "0am", "12345",
            "7::30", "am", "+7", "7:30:00", "٧",
        ] {
            assert_eq!(parse_time(text), None, "{text:?}");
        }
    }

    #[test]
    fn times_are_shown_as_24_hour_clock() {
        assert_eq!(format_time(0), "00:00");
        assert_eq!(format_time(7 * 60 + 5), "07:05");
        assert_eq!(format_time(23 * 60 + 59), "23:59");
        for minute in 0..1440 {
            assert_eq!(parse_time(&format_time(minute)), Some(minute));
        }
    }

    #[test]
    fn config_switches_and_times_make_the_schedule() {
        let mut config = Config::default();
        assert_eq!(Schedule::from_config(&config), Schedule::default());
        config.schedule_off_enabled = true;
        assert_eq!(
            Schedule::from_config(&config),
            schedule(Some("00:00"), None)
        );
        config.schedule_on_enabled = true;
        config.schedule_on_time = "6:45".into();
        assert_eq!(
            Schedule::from_config(&config),
            schedule(Some("00:00"), Some("06:45"))
        );
        // A time that is not one falls back to the default instead of switching at random.
        config.schedule_off_time = "soon".into();
        config.schedule_on_time = String::new();
        assert_eq!(
            Schedule::from_config(&config),
            schedule(Some(DEFAULT_OFF_TIME), Some(DEFAULT_ON_TIME))
        );
    }

    #[test]
    fn a_switch_is_due_when_its_time_passes() {
        let s = schedule(Some("00:00"), Some("07:00"));
        // Midnight belongs to the new day.
        assert_eq!(s.due(at(1, 23, 59), at(2, 0, 0)), Some(Switch::Off));
        assert_eq!(s.due(at(2, 0, 0), at(2, 0, 1)), None);
        assert_eq!(s.due(at(2, 6, 59), at(2, 7, 0)), Some(Switch::On));
        assert_eq!(s.due(at(2, 7, 0), at(2, 23, 59)), None);
        // Nothing is due within the same minute, or when the clock went back.
        assert_eq!(s.due(at(2, 7, 0), at(2, 7, 0)), None);
        assert_eq!(s.due(at(2, 7, 30), at(2, 6, 30)), None);
    }

    #[test]
    fn the_later_of_two_missed_times_counts() {
        let s = schedule(Some("00:00"), Some("07:00"));
        // Asleep from 23:00 to 08:00: off and on both passed, on came last.
        assert_eq!(s.due(at(1, 23, 0), at(2, 8, 0)), Some(Switch::On));
        // Asleep from 23:00 to 03:00: only off passed.
        assert_eq!(s.due(at(1, 23, 0), at(2, 3, 0)), Some(Switch::Off));
        // Asleep from 06:00 until after the next midnight: off came last.
        assert_eq!(s.due(at(2, 6, 0), at(3, 0, 30)), Some(Switch::Off));
        // Away for days: still the last one before now.
        assert_eq!(s.due(at(2, 12, 0), at(9, 12, 0)), Some(Switch::On));
        assert_eq!(s.due(at(2, 12, 0), at(9, 3, 0)), Some(Switch::Off));
    }

    #[test]
    fn one_time_alone_and_equal_times() {
        let off_only = schedule(Some("23:30"), None);
        assert_eq!(
            off_only.due(at(1, 23, 29), at(1, 23, 30)),
            Some(Switch::Off)
        );
        assert_eq!(off_only.due(at(1, 23, 30), at(2, 23, 29)), None);
        let on_only = schedule(None, Some("07:00"));
        assert_eq!(on_only.due(at(1, 6, 0), at(1, 9, 0)), Some(Switch::On));
        assert_eq!(Schedule::default().due(at(1, 0, 0), at(5, 0, 0)), None);
        // The same minute for both: the connection stays on.
        let same = schedule(Some("07:00"), Some("07:00"));
        assert_eq!(same.due(at(1, 6, 59), at(1, 7, 0)), Some(Switch::On));
        assert!(!same.off_at(7 * 60));
    }

    #[test]
    fn the_off_part_of_the_day_runs_from_off_to_on() {
        let night = schedule(Some("00:00"), Some("07:00"));
        assert!(night.off_at(0));
        assert!(night.off_at(3 * 60));
        assert!(night.off_at(6 * 60 + 59));
        assert!(!night.off_at(7 * 60));
        assert!(!night.off_at(12 * 60));
        assert!(!night.off_at(23 * 60 + 59));

        // Across midnight.
        let late = schedule(Some("23:00"), Some("06:30"));
        assert!(late.off_at(23 * 60));
        assert!(late.off_at(0));
        assert!(late.off_at(6 * 60 + 29));
        assert!(!late.off_at(6 * 60 + 30));
        assert!(!late.off_at(22 * 60 + 59));

        // During the day.
        let work = schedule(Some("09:00"), Some("17:00"));
        assert!(work.off_at(12 * 60));
        assert!(!work.off_at(8 * 60));
        assert!(!work.off_at(17 * 60));

        // One time alone has no off part.
        assert!(!schedule(Some("00:00"), None).off_at(3 * 60));
        assert!(!schedule(None, Some("07:00")).off_at(3 * 60));
    }

    #[test]
    fn the_watch_reports_each_switch_once() {
        let mut watch = Watch::new(schedule(Some("00:00"), Some("07:00")), at(1, 23, 58));
        assert_eq!(watch.poll(at(1, 23, 58)), None);
        assert_eq!(watch.poll(at(1, 23, 59)), None);
        assert_eq!(watch.poll(at(2, 0, 0)), Some(Switch::Off));
        assert_eq!(watch.poll(at(2, 0, 0)), None);
        assert_eq!(watch.poll(at(2, 0, 1)), None);
        // The PC sleeps until 07:10.
        assert_eq!(watch.poll(at(2, 7, 10)), Some(Switch::On));
        assert_eq!(watch.poll(at(2, 7, 11)), None);
    }

    #[test]
    fn a_changed_schedule_counts_from_now() {
        let mut watch = Watch::new(Schedule::default(), at(1, 0, 20));
        assert_eq!(watch.poll(at(1, 0, 30)), None);
        // Set at 00:30 to "off at 00:00": midnight has passed and does not act today.
        watch.set(schedule(Some("00:00"), Some("07:00")), at(1, 0, 30));
        assert_eq!(watch.schedule(), schedule(Some("00:00"), Some("07:00")));
        assert_eq!(watch.poll(at(1, 0, 31)), None);
        assert_eq!(watch.poll(at(1, 7, 0)), Some(Switch::On));
        assert_eq!(watch.poll(at(2, 0, 0)), Some(Switch::Off));
    }

    #[test]
    fn a_clock_set_back_does_not_act_until_a_time_passes_again() {
        let mut watch = Watch::new(schedule(Some("02:30"), None), at(1, 2, 0));
        assert_eq!(watch.poll(at(1, 2, 30)), Some(Switch::Off));
        // The clock goes back an hour (end of daylight saving time).
        assert_eq!(watch.poll(at(1, 1, 45)), None);
        assert_eq!(watch.poll(at(1, 2, 29)), None);
        assert_eq!(watch.poll(at(1, 2, 30)), Some(Switch::Off));
        // The clock jumps over the time (start of daylight saving time).
        let mut watch = Watch::new(schedule(Some("02:30"), None), at(1, 1, 59));
        assert_eq!(watch.poll(at(1, 3, 0)), Some(Switch::Off));
    }

    #[test]
    fn local_minutes_follow_the_system_clock() {
        let now = local_minutes_now();
        // Between 2024 and 2200, and within a day of UTC.
        let utc = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            / 60
            + 194_074_560; // minutes from 1601 to 1970
        assert!((now - utc).abs() <= 15 * 60, "local {now}, utc {utc}");
        assert!(minute_of_day(now) < 1440);
        assert_eq!(minute_of_day(at(3, 7, 5)), 7 * 60 + 5);
    }
}
