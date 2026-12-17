//! Address parsing and printing as Go's net/netip does it.

use std::net::IpAddr;

pub fn parse_addr(s: &str) -> Option<IpAddr> {
    s.parse::<IpAddr>().ok()
}

pub fn fmt(a: IpAddr) -> String {
    a.to_string()
}

pub fn fmt_opt(a: Option<IpAddr>) -> String {
    match a {
        Some(a) => a.to_string(),
        None => "invalid IP".into(),
    }
}

pub use crate::blocklist::unmap;

