//! host:port parsing for listeners, the way Go's net package accepts it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};

/// Split "host:port" like net.SplitHostPort ("[::1]:80", ":6343").
pub fn split_host_port(s: &str) -> Result<(String, String), String> {
    if let Some(rest) = s.strip_prefix('[') {
        let Some(end) = rest.find(']') else { return Err(format!("address {s}: missing ']' in address")) };
        let host = &rest[..end];
        let after = &rest[end + 1..];
        let Some(port) = after.strip_prefix(':') else { return Err(format!("address {s}: missing port in address")) };
        return Ok((host.to_string(), port.to_string()));
    }
    let Some(i) = s.rfind(':') else { return Err(format!("address {s}: missing port in address")) };
    let host = &s[..i];
    if host.contains(':') {
        return Err(format!("address {s}: too many colons in address"));
    }
    Ok((host.to_string(), s[i + 1..].to_string()))
}

pub fn parse_port(p: &str) -> Option<u16> {
    if p.is_empty() {
        return Some(0);
    }
    p.parse::<u32>().ok().filter(|&n| n <= 65535).map(|n| n as u16)
}

fn resolve(addr: &str, net: &str) -> Result<SocketAddr, String> {
    let (host, port) = split_host_port(addr)?;
    let Some(port) = parse_port(&port) else { return Err(format!("address {addr}: invalid port")) };
    if host.is_empty() {
        return Ok(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port));
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, port));
    }
    let res: Vec<SocketAddr> = (host.as_str(), port).to_socket_addrs().map_err(|_| format!("lookup {host}: no such host"))?.collect();
    let _ = net;
    res.iter().find(|a| a.is_ipv4()).or(res.first()).copied().ok_or_else(|| format!("lookup {host}: no such host"))
}

pub fn resolve_udp(addr: &str) -> Result<SocketAddr, String> {
    resolve(addr, "udp")
}

pub fn resolve_tcp(addr: &str) -> Result<SocketAddr, String> {
    resolve(addr, "tcp")
}

/// How Go prints the address in "listen udp 127.0.0.1:6343: bind: ...".
pub fn go_addr(sa: &SocketAddr) -> String {
    if sa.ip() == IpAddr::V6(Ipv6Addr::UNSPECIFIED) {
        return format!(":{}", sa.port());
    }
    if sa.ip() == IpAddr::V4(Ipv4Addr::UNSPECIFIED) {
        return format!("0.0.0.0:{}", sa.port());
    }
    sa.to_string()
}

pub fn errno_text(e: &std::io::Error) -> String {
    crate::goerr::io_text(e)
}
