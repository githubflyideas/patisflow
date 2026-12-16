//! Time formatting the way Go's encoding/json and time package write it.

use chrono::{DateTime, Local, SecondsFormat, TimeZone, Utc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Seconds since the epoch, negative before it.
pub fn unix(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs_f64().ceil() as i64),
    }
}

pub fn unix_milli(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    }
}

pub fn unix_nano(t: SystemTime) -> i128 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

pub fn from_unix(secs: i64) -> SystemTime {
    if secs >= 0 {
        UNIX_EPOCH + Duration::from_secs(secs as u64)
    } else {
        UNIX_EPOCH - Duration::from_secs((-secs) as u64)
    }
}

pub fn from_unix_nano(n: i128) -> SystemTime {
    if n >= 0 {
        UNIX_EPOCH + Duration::from_nanos(n as u64)
    } else {
        UNIX_EPOCH - Duration::from_nanos((-n) as u64)
    }
}

/// Go's zero time.Time, which JSON writes as 0001-01-01T00:00:00Z.
pub const ZERO_UNIX: i64 = -62135596800;

pub fn zero() -> SystemTime {
    from_unix(ZERO_UNIX)
}

pub fn is_zero(t: SystemTime) -> bool {
    unix_nano(t) == ZERO_UNIX as i128 * 1_000_000_000
}

/// A time as Go's JSON writes it: RFC 3339 with nanoseconds trimmed, in the
/// local zone ("Z" when local is UTC). The zero time is written in UTC.
pub fn json(t: SystemTime) -> String {
    if is_zero(t) {
        return "0001-01-01T00:00:00Z".into();
    }
    let n = unix_nano(t);
    let secs = n.div_euclid(1_000_000_000) as i64;
    let nanos = n.rem_euclid(1_000_000_000) as u32;
    let dt: DateTime<Local> = Local.timestamp_opt(secs, nanos).single().unwrap_or_else(|| Utc.timestamp_opt(0, 0).unwrap().with_timezone(&Local));
    let s = dt.to_rfc3339_opts(SecondsFormat::Nanos, true);
    trim_nanos(&s)
}

/// RFC 3339 in UTC with trimmed nanoseconds.
pub fn json_utc(t: SystemTime) -> String {
    let n = unix_nano(t);
    let secs = n.div_euclid(1_000_000_000) as i64;
    let nanos = n.rem_euclid(1_000_000_000) as u32;
    let dt = Utc.timestamp_opt(secs, nanos).single().unwrap();
    trim_nanos(&dt.to_rfc3339_opts(SecondsFormat::Nanos, true))
}

/// RFC 3339 to the second, UTC ("2006-01-02T15:04:05Z").
pub fn rfc3339_utc(t: SystemTime) -> String {
    let dt = Utc.timestamp_opt(unix(t), 0).single().unwrap();
    dt.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn trim_nanos(s: &str) -> String {
    // "2026-12-16T01:02:03.120000000+09:00" -> "...03.12+09:00"
    if let Some(dot) = s.find('.') {
        let end = s[dot..].find(|c: char| c == 'Z' || c == '+' || c == '-').map(|i| dot + i).unwrap_or(s.len());
        let frac = s[dot + 1..end].trim_end_matches('0');
        let mut out = String::with_capacity(s.len());
        out.push_str(&s[..dot]);
        if !frac.is_empty() {
            out.push('.');
            out.push_str(frac);
        }
        out.push_str(&s[end..]);
        return out;
    }
    s.to_string()
}

pub fn parse_rfc3339(s: &str) -> Option<SystemTime> {
    let dt = DateTime::parse_from_rfc3339(s).ok()?;
    Some(from_unix_nano(dt.timestamp_nanos_opt()? as i128))
}

pub fn since(t: SystemTime) -> Duration {
    SystemTime::now().duration_since(t).unwrap_or_default()
}

pub fn sub(a: SystemTime, b: SystemTime) -> f64 {
    match a.duration_since(b) {
        Ok(d) => d.as_secs_f64(),
        Err(e) => -e.duration().as_secs_f64(),
    }
}
