//! The local time for the clock module.  Formatting and the wake-up schedule
//! are pure and live in `wiri_shell_core::clock`.

use windows::Win32::System::SystemInformation::GetLocalTime;
use wiri_shell_core::clock::LocalTime;

pub fn now() -> LocalTime {
    let t = unsafe { GetLocalTime() };
    LocalTime {
        year: t.wYear,
        month: t.wMonth,
        day: t.wDay,
        weekday: t.wDayOfWeek,
        hour: t.wHour,
        minute: t.wMinute,
        second: t.wSecond,
        millis: t.wMilliseconds,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_is_in_range() {
        let t = now();
        assert!(t.year >= 2024);
        assert!((1..=12).contains(&t.month));
        assert!((1..=31).contains(&t.day));
        assert!(t.weekday <= 6);
        assert!(t.hour <= 23 && t.minute <= 59 && t.second <= 60 && t.millis <= 999);
    }
}
