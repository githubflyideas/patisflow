//! Times as microseconds since the Unix epoch, UTC: what the store keeps
//! and what DuckDB's TIMESTAMP holds.

use chrono::{SecondsFormat, TimeZone, Utc};
use std::time::{SystemTime, UNIX_EPOCH};

pub const SEC: i64 = 1_000_000;
pub const MIN: i64 = 60 * SEC;
pub const HOUR: i64 = 60 * MIN;
pub const DAY: i64 = 24 * HOUR;

/// Go's zero time, used where Go passes time.Time{}.
pub const ZERO: i64 = crate::timefmt::ZERO_UNIX * SEC;

pub fn now() -> i64 {
    from_sys(SystemTime::now())
}

pub fn from_sys(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_micros() as i64,
        Err(e) => -(e.duration().as_micros() as i64),
    }
}

pub fn to_sys(us: i64) -> SystemTime {
    crate::timefmt::from_unix_nano(us as i128 * 1000)
}

/// Truncate down to a multiple of step (Go's Time.Truncate for steps that
/// divide a day).
pub fn trunc(us: i64, step: i64) -> i64 {
    us - us.rem_euclid(step)
}

pub fn fmt(us: i64, pattern: &str) -> String {
    let dt = Utc.timestamp_opt(us.div_euclid(SEC), (us.rem_euclid(SEC) * 1000) as u32).single().unwrap();
    dt.format(pattern).to_string()
}

/// time.RFC3339 of a UTC time: "2006-01-02T15:04:05Z".
pub fn rfc3339(us: i64) -> String {
    let dt = Utc.timestamp_opt(us.div_euclid(SEC), 0).single().unwrap();
    dt.to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn parse_rfc3339(s: &str) -> Option<i64> {
    let dt = chrono::DateTime::parse_from_rfc3339(s).ok()?;
    Some(dt.timestamp() * SEC + dt.timestamp_subsec_micros() as i64)
}

pub fn milli(us: i64) -> i64 {
    us.div_euclid(1000)
}

/// Go's fmt %v of a time.Time in UTC: "2006-01-02 15:04:05.999999999 +0000 UTC".
pub fn go_v(us: i64) -> String {
    if us == ZERO {
        return "0001-01-01 00:00:00 +0000 UTC".into();
    }
    let base = fmt(us, "%Y-%m-%d %H:%M:%S");
    let frac = us.rem_euclid(SEC);
    let mut s = base;
    if frac != 0 {
        let f = format!("{:06}", frac);
        s.push('.');
        s.push_str(f.trim_end_matches('0'));
    }
    s.push_str(" +0000 UTC");
    s
}
