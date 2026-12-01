//! Wall-clock time for the bar: `HH:MM`, waking once per minute on the minute.

use std::time::Duration;

use windows::Win32::System::SystemInformation::GetLocalTime;

/// Local time, to the minute, plus where we are inside the current minute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Now {
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
    pub millis: u16,
}

impl Now {
    pub fn local() -> Self {
        let t = unsafe { GetLocalTime() };
        Self {
            hour: t.wHour,
            minute: t.wMinute,
            second: t.wSecond,
            millis: t.wMilliseconds,
        }
    }

    /// `HH:MM`, 24-hour.
    pub fn hhmm(&self) -> String {
        format!("{:02}:{:02}", self.hour, self.minute)
    }

    /// How long to sleep so the next wake-up lands just after the next minute
    /// boundary.  The small slack absorbs timer jitter, so we never wake at
    /// 12:33:59.998 and render 12:33 again.
    pub fn until_next_minute(&self) -> Duration {
        const SLACK_MS: u64 = 25;
        let into_minute = self.second.min(59) as u64 * 1000 + self.millis.min(999) as u64;
        Duration::from_millis(60_000 - into_minute + SLACK_MS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(hour: u16, minute: u16, second: u16, millis: u16) -> Now {
        Now {
            hour,
            minute,
            second,
            millis,
        }
    }

    #[test]
    fn formats_zero_padded_24h() {
        assert_eq!(at(0, 0, 0, 0).hhmm(), "00:00");
        assert_eq!(at(9, 5, 30, 0).hhmm(), "09:05");
        assert_eq!(at(23, 59, 59, 999).hhmm(), "23:59");
    }

    #[test]
    fn wakes_just_after_the_minute_boundary() {
        assert_eq!(
            at(12, 0, 0, 0).until_next_minute(),
            Duration::from_millis(60_025)
        );
        assert_eq!(
            at(12, 0, 30, 500).until_next_minute(),
            Duration::from_millis(29_525)
        );
        assert_eq!(
            at(12, 0, 59, 999).until_next_minute(),
            Duration::from_millis(26)
        );
    }

    #[test]
    fn leap_second_is_clamped() {
        // SYSTEMTIME can report second 60 around a leap second; never underflow.
        assert_eq!(
            at(23, 59, 60, 500).until_next_minute(),
            Duration::from_millis(525)
        );
    }
}
