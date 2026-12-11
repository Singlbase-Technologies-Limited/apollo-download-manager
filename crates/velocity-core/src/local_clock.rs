//! The computer's local time now, and its offset from UTC (#606). A chosen start time is a
//! wall-clock time, so the queue compares it with the local time.
//!
//! jiff 0.2.38 keeps the system's time zone for 5 minutes (`TTL` in its `tz::system`), and has no
//! public way to read it again sooner. After the user moved the computer to another time zone, a
//! start time could then run up to 5 minutes late. So the offset is read from the system itself:
//! on Windows from `GetTimeZoneInformation`, which reports the zone in force now; elsewhere from
//! `/etc/localtime`, unless `TZ` is set (a process's own `TZ` doesn't change while it runs).
//! jiff's own system zone is only the fallback.

use jiff::civil::DateTime;
use jiff::tz::{Offset, TimeZone};
use jiff::Timestamp;

/// The local time at one moment, and the UTC offset it was read with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalClock {
    pub at: DateTime,
    /// Seconds east of UTC, such as 3600 for UTC+01:00.
    pub utc_offset_secs: i32,
}

/// The local time now, by the time zone in force now.
pub fn local_now() -> LocalClock {
    let now = Timestamp::now();
    let offset = system_offset(now).unwrap_or_else(|| TimeZone::system().to_offset(now));
    LocalClock {
        at: offset.to_datetime(now),
        utc_offset_secs: offset.seconds(),
    }
}

/// `UTC+01:00`, `UTC-05:30` or `UTC+00:00`: how the app names an offset.
pub fn utc_offset_text(secs: i32) -> String {
    let sign = if secs < 0 { '-' } else { '+' };
    let minutes = secs.unsigned_abs() / 60;
    format!("UTC{sign}{:02}:{:02}", minutes / 60, minutes % 60)
}

/// Seconds east of UTC from Windows' biases, in minutes west of UTC: the zone's own, plus its
/// standard or daylight one as `zone_id` says which is in force (`TIME_ZONE_ID_STANDARD`, `…_DAYLIGHT`;
/// any other id has neither).
#[cfg_attr(not(windows), allow(dead_code))]
fn offset_from_bias(zone_id: u32, bias: i32, standard_bias: i32, daylight_bias: i32) -> i32 {
    const STANDARD: u32 = 1;
    const DAYLIGHT: u32 = 2;
    let extra = match zone_id {
        STANDARD => standard_bias,
        DAYLIGHT => daylight_bias,
        _ => 0,
    };
    -(bias.saturating_add(extra)).saturating_mul(60)
}

#[cfg(windows)]
fn system_offset(_now: Timestamp) -> Option<Offset> {
    use windows_sys::Win32::System::Time::{
        GetTimeZoneInformation, TIME_ZONE_ID_INVALID, TIME_ZONE_INFORMATION,
    };

    let mut info = TIME_ZONE_INFORMATION::default();
    // SAFETY: `info` is a valid, writable TIME_ZONE_INFORMATION that outlives the call, which
    // only fills it in.
    let id = unsafe { GetTimeZoneInformation(&mut info) };
    if id == TIME_ZONE_ID_INVALID {
        return None;
    }
    let secs = offset_from_bias(id, info.Bias, info.StandardBias, info.DaylightBias);
    Offset::from_seconds(secs).ok()
}

#[cfg(not(windows))]
fn system_offset(now: Timestamp) -> Option<Offset> {
    if std::env::var_os("TZ").is_some() {
        return None;
    }
    let data = std::fs::read("/etc/localtime").ok()?;
    let zone = TimeZone::tzif("localtime", &data).ok()?;
    Some(zone.to_offset(now))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_offset_is_named_with_its_sign_hours_and_minutes() {
        assert_eq!(utc_offset_text(3600), "UTC+01:00");
        assert_eq!(utc_offset_text(9 * 3600), "UTC+09:00");
        assert_eq!(utc_offset_text(-(5 * 3600 + 1800)), "UTC-05:30");
        assert_eq!(utc_offset_text(5 * 3600 + 45 * 60), "UTC+05:45");
        assert_eq!(utc_offset_text(0), "UTC+00:00");
    }

    #[test]
    fn windows_biases_give_the_offset_in_force() {
        // Central Europe: bias -60, daylight -60 more in summer.
        assert_eq!(offset_from_bias(1, -60, 0, -60), 3600);
        assert_eq!(offset_from_bias(2, -60, 0, -60), 7200);
        // Eastern US in winter, and India, which has no daylight time.
        assert_eq!(offset_from_bias(1, 300, 0, -60), -18_000);
        assert_eq!(offset_from_bias(0, -330, 0, 0), 19_800);
    }

    /// Read now, the clock agrees with the time zone jiff reads from the system (the test doesn't
    /// change the zone while it runs).
    #[test]
    fn the_local_time_now_is_the_systems() {
        let clock = local_now();
        let zoned = jiff::Zoned::now();
        assert_eq!(clock.utc_offset_secs, zoned.offset().seconds());
        let apart = zoned.datetime().duration_since(clock.at).as_secs().abs();
        assert!(apart <= 2, "{clock:?} and {zoned}");
    }
}
