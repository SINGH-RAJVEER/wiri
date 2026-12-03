//! The bar clock's text and wake-up schedule, without any OS call: the bar
//! reads the local time (`GetLocalTime`) into a [`LocalTime`] and asks this
//! module what to show and how long to sleep.
//!
//! The format is the strftime subset documented on
//! [`ClockConfig::format`](crate::config::ClockConfig):
//!
//! | Directive | Meaning | Example |
//! | --- | --- | --- |
//! | `%H` | hour, 24-hour, zero-padded | `09` |
//! | `%M` | minute, zero-padded | `05` |
//! | `%S` | second, zero-padded | `07` |
//! | `%I` | hour, 12-hour, zero-padded | `09` |
//! | `%p` | `AM` / `PM` | `PM` |
//! | `%a` / `%A` | weekday, short / full (English) | `Fri` / `Friday` |
//! | `%d` | day of the month, zero-padded | `04` |
//! | `%e` | day of the month, space-padded | ` 4` |
//! | `%b` / `%B` | month, short / full (English) | `Dec` / `December` |
//! | `%m` | month number, zero-padded | `12` |
//! | `%Y` / `%y` | year, four / two digits | `2026` / `26` |
//! | `%%` | a literal `%` | `%` |
//!
//! Any other `%x` is printed as is, and so is a `%` at the very end.

use std::fmt::Write as _;
use std::time::Duration;

/// A local wall-clock time, as `SYSTEMTIME` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LocalTime {
    pub year: u16,
    /// 1..=12.
    pub month: u16,
    /// 1..=31.
    pub day: u16,
    /// 0 = Sunday .. 6 = Saturday (`SYSTEMTIME::wDayOfWeek`).
    pub weekday: u16,
    pub hour: u16,
    pub minute: u16,
    /// 0..=59; 60 during a leap second.
    pub second: u16,
    pub millis: u16,
}

const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// `name[..3]`, or `?` for an out-of-range index.
fn name(names: &[&'static str], index: usize, short: bool) -> &'static str {
    match names.get(index) {
        Some(n) if short => &n[..3],
        Some(n) => n,
        None => "?",
    }
}

/// The clock text for `format` at `t`.
pub fn format(format: &str, t: &LocalTime) -> String {
    let mut out = String::with_capacity(format.len() + 16);
    let mut chars = format.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let Some(d) = chars.next() else {
            out.push('%');
            break;
        };
        let hour12 = match t.hour % 12 {
            0 => 12,
            h => h,
        };
        // Writing to a String cannot fail.
        let _ = match d {
            'H' => write!(out, "{:02}", t.hour),
            'M' => write!(out, "{:02}", t.minute),
            'S' => write!(out, "{:02}", t.second),
            'I' => write!(out, "{hour12:02}"),
            'p' => write!(out, "{}", if t.hour < 12 { "AM" } else { "PM" }),
            'a' => write!(out, "{}", name(&WEEKDAYS, t.weekday as usize, true)),
            'A' => write!(out, "{}", name(&WEEKDAYS, t.weekday as usize, false)),
            'd' => write!(out, "{:02}", t.day),
            'e' => write!(out, "{:>2}", t.day),
            'b' => write!(
                out,
                "{}",
                name(&MONTHS, (t.month as usize).wrapping_sub(1), true)
            ),
            'B' => write!(
                out,
                "{}",
                name(&MONTHS, (t.month as usize).wrapping_sub(1), false)
            ),
            'm' => write!(out, "{:02}", t.month),
            'Y' => write!(out, "{}", t.year),
            'y' => write!(out, "{:02}", t.year % 100),
            '%' => write!(out, "%"),
            other => write!(out, "%{other}"),
        };
    }
    out
}

/// How often a clock with this format must change: every second when it
/// shows seconds (`%S`), else every minute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tick {
    Second,
    Minute,
}

impl Tick {
    pub fn of(format: &str) -> Self {
        let mut chars = format.chars();
        while let Some(c) = chars.next() {
            if c == '%' {
                match chars.next() {
                    Some('S') => return Tick::Second,
                    Some(_) => {}
                    None => break,
                }
            }
        }
        Tick::Minute
    }

    /// How long to sleep from `t` so the wake-up lands just after the next
    /// second or minute boundary.  The small slack absorbs timer jitter, so we
    /// never wake at 12:33:59.998 and render 12:33 again.
    pub fn until_next(self, t: &LocalTime) -> Duration {
        const SLACK_MS: u64 = 25;
        let millis = t.millis.min(999) as u64;
        let into = match self {
            Tick::Second => millis,
            Tick::Minute => t.second.min(59) as u64 * 1000 + millis,
        };
        let period = match self {
            Tick::Second => 1000,
            Tick::Minute => 60_000,
        };
        Duration::from_millis(period - into + SLACK_MS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Friday 4 December 2026, 21:05:07.250.
    fn t() -> LocalTime {
        LocalTime {
            year: 2026,
            month: 12,
            day: 4,
            weekday: 5,
            hour: 21,
            minute: 5,
            second: 7,
            millis: 250,
        }
    }

    fn at(hour: u16, minute: u16, second: u16, millis: u16) -> LocalTime {
        LocalTime {
            hour,
            minute,
            second,
            millis,
            ..t()
        }
    }

    #[test]
    fn every_directive() {
        let t = t();
        for (fmt, want) in [
            ("%H", "21"),
            ("%M", "05"),
            ("%S", "07"),
            ("%I", "09"),
            ("%p", "PM"),
            ("%a", "Fri"),
            ("%A", "Friday"),
            ("%d", "04"),
            ("%e", " 4"),
            ("%b", "Dec"),
            ("%B", "December"),
            ("%m", "12"),
            ("%Y", "2026"),
            ("%y", "26"),
            ("%%", "%"),
        ] {
            assert_eq!(format(fmt, &t), want, "{fmt}");
        }
    }

    #[test]
    fn combined_formats() {
        assert_eq!(format("%H:%M", &t()), "21:05");
        assert_eq!(format("%a %e %b  %I:%M %p", &t()), "Fri  4 Dec  09:05 PM");
        assert_eq!(format("%Y-%m-%d %H:%M:%S", &t()), "2026-12-04 21:05:07");
        assert_eq!(format("100%% at %H", &t()), "100% at 21");
        assert_eq!(format("", &t()), "");
        assert_eq!(
            format("no directives · ünïcode", &t()),
            "no directives · ünïcode"
        );
    }

    #[test]
    fn unknown_directives_and_a_trailing_percent_are_literal() {
        assert_eq!(format("%x %Q %H", &t()), "%x %Q 21");
        assert_eq!(format("%H%", &t()), "21%");
        assert_eq!(format("%", &t()), "%");
        assert_eq!(format("%é", &t()), "%é");
    }

    #[test]
    fn twelve_hour_clock_edges() {
        assert_eq!(format("%I %p", &at(0, 0, 0, 0)), "12 AM");
        assert_eq!(format("%I %p", &at(11, 59, 0, 0)), "11 AM");
        assert_eq!(format("%I %p", &at(12, 0, 0, 0)), "12 PM");
        assert_eq!(format("%I %p", &at(13, 0, 0, 0)), "01 PM");
        assert_eq!(format("%I %p", &at(23, 0, 0, 0)), "11 PM");
    }

    #[test]
    fn names_and_padding() {
        let sunday_jan = LocalTime {
            weekday: 0,
            month: 1,
            day: 31,
            year: 2005,
            ..t()
        };
        assert_eq!(
            format("%a %A %b %B %e %y", &sunday_jan),
            "Sun Sunday Jan January 31 05"
        );
        // Out-of-range values from a bogus SYSTEMTIME never panic.
        let bogus = LocalTime {
            weekday: 9,
            month: 0,
            ..t()
        };
        assert_eq!(format("%a %B", &bogus), "? ?");
    }

    #[test]
    fn tick_follows_seconds_in_the_format() {
        assert_eq!(Tick::of("%H:%M"), Tick::Minute);
        assert_eq!(Tick::of("%H:%M:%S"), Tick::Second);
        assert_eq!(Tick::of("%%S"), Tick::Minute, "an escaped %");
        assert_eq!(Tick::of("%%%S"), Tick::Second);
        assert_eq!(Tick::of("S %s %"), Tick::Minute);
        assert_eq!(Tick::of(""), Tick::Minute);
    }

    #[test]
    fn wakes_just_after_the_minute_boundary() {
        let m = Tick::Minute;
        assert_eq!(
            m.until_next(&at(12, 0, 0, 0)),
            Duration::from_millis(60_025)
        );
        assert_eq!(
            m.until_next(&at(12, 0, 30, 500)),
            Duration::from_millis(29_525)
        );
        assert_eq!(m.until_next(&at(12, 0, 59, 999)), Duration::from_millis(26));
    }

    #[test]
    fn wakes_just_after_the_second_boundary() {
        let s = Tick::Second;
        assert_eq!(s.until_next(&at(12, 0, 0, 0)), Duration::from_millis(1_025));
        assert_eq!(
            s.until_next(&at(12, 0, 30, 500)),
            Duration::from_millis(525)
        );
        assert_eq!(s.until_next(&at(12, 0, 59, 999)), Duration::from_millis(26));
    }

    #[test]
    fn leap_second_is_clamped() {
        // SYSTEMTIME can report second 60 around a leap second; never underflow.
        assert_eq!(
            Tick::Minute.until_next(&at(23, 59, 60, 500)),
            Duration::from_millis(525)
        );
        assert_eq!(
            Tick::Second.until_next(&at(23, 59, 60, 1500)),
            Duration::from_millis(26)
        );
    }
}
