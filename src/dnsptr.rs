//! Reverse lookups the way Go's pure resolver does them (the Go release is
//! built with -tags netgo): /etc/hosts first, then a PTR query to the
//! servers in /etc/resolv.conf over UDP, TCP when the answer is truncated.
//! No libc resolver, so the binary can be linked statically.

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

struct Conf {
    servers: Vec<SocketAddr>,
    timeout: Duration,
    attempts: u32,
    rotate: bool,
    tcp: bool,
}

fn read_conf(path: &str) -> Conf {
    let mut c = Conf { servers: Vec::new(), timeout: Duration::from_secs(5), attempts: 2, rotate: false, tcp: false };
    let text = std::fs::read_to_string(path).unwrap_or_default();
    for line in text.lines() {
        let line = line.split(['#', ';']).next().unwrap_or("");
        let mut f = line.split_whitespace();
        match f.next() {
            Some("nameserver") => {
                if c.servers.len() < 3 {
                    if let Some(a) = f.next().and_then(|s| s.parse::<IpAddr>().ok()) {
                        c.servers.push(SocketAddr::new(a, 53));
                    }
                }
            }
            Some("options") => {
                for o in f {
                    if let Some(v) = o.strip_prefix("timeout:") {
                        let n: u64 = v.parse().unwrap_or(5).max(1);
                        c.timeout = Duration::from_secs(n);
                    } else if let Some(v) = o.strip_prefix("attempts:") {
                        c.attempts = v.parse::<u32>().unwrap_or(2).max(1);
                    } else if o == "rotate" {
                        c.rotate = true;
                    } else if o == "use-vc" || o == "usevc" || o == "tcp" {
                        c.tcp = true;
                    }
                }
            }
            _ => {}
        }
    }
    if c.servers.is_empty() {
        c.servers = vec!["127.0.0.1:53".parse().unwrap(), "[::1]:53".parse().unwrap()];
    }
    c
}

/// The first name /etc/hosts gives the address, if any.
fn hosts_name(ip: IpAddr, path: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("");
        let mut f = line.split_whitespace();
        let Some(addr) = f.next() else { continue };
        let addr = addr.split('%').next().unwrap_or(addr);
        let Ok(a) = addr.parse::<IpAddr>() else { continue };
        if crate::netaddr::unmap(a) != ip {
            continue;
        }
        if let Some(n) = f.next() {
            return Some(n.trim_end_matches('.').to_string());
        }
    }
    None
}

fn arpa(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            format!("{}.{}.{}.{}.in-addr.arpa.", o[3], o[2], o[1], o[0])
        }
        IpAddr::V6(v) => {
            let mut s = String::with_capacity(73);
            for b in v.octets().iter().rev() {
                s.push_str(&format!("{:x}.{:x}.", b & 0xf, b >> 4));
            }
            s.push_str("ip6.arpa.");
            s
        }
    }
}

fn random_id() -> u16 {
    let mut b = [0u8; 2];
    unsafe { libc::getrandom(b.as_mut_ptr() as *mut libc::c_void, 2, 0) };
    u16::from_be_bytes(b)
}

fn query(id: u16, name: &str) -> Vec<u8> {
    let mut m = Vec::with_capacity(64);
    m.extend_from_slice(&id.to_be_bytes());
    m.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 1]); // RD; 1 question, 1 additional (EDNS)
    for label in name.trim_end_matches('.').split('.') {
        m.push(label.len() as u8);
        m.extend_from_slice(label.as_bytes());
    }
    m.push(0);
    m.extend_from_slice(&[0, 12, 0, 1]); // PTR, IN
    // EDNS0 OPT, 1232-byte UDP payload, as Go sends
    m.extend_from_slice(&[0, 0, 41, 0x04, 0xd0, 0, 0, 0, 0, 0, 0]);
    m
}

/// Reads a possibly compressed name at off; returns the name and the
/// offset just past it in the original position.
fn read_name(m: &[u8], mut off: usize) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut end = None;
    let mut hops = 0;
    loop {
        let len = *m.get(off)? as usize;
        if len & 0xc0 == 0xc0 {
            let p = ((len & 0x3f) << 8) | *m.get(off + 1)? as usize;
            if end.is_none() {
                end = Some(off + 2);
            }
            hops += 1;
            if hops > 32 {
                return None;
            }
            off = p;
            continue;
        }
        if len & 0xc0 != 0 {
            return None;
        }
        if len == 0 {
            off += 1;
            break;
        }
        let label = m.get(off + 1..off + 1 + len)?;
        if !out.is_empty() {
            out.push('.');
        }
        out.push_str(&String::from_utf8_lossy(label));
        off += 1 + len;
    }
    Some((out, end.unwrap_or(off)))
}

/// Go's isDomainName: letters, digits, '-', '_', dots; labels 1..63; total ≤ 254.
fn is_domain_name(s: &str) -> bool {
    if s.is_empty() || s.len() > 254 {
        return false;
    }
    let mut non_numeric = false;
    for label in s.split('.') {
        if label.is_empty() || label.len() > 63 || label.starts_with('-') || label.ends_with('-') {
            return false;
        }
        for c in label.bytes() {
            match c {
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => non_numeric = true,
                b'0'..=b'9' => {}
                b'-' => non_numeric = true,
                _ => return false,
            }
        }
    }
    non_numeric
}

enum Answer {
    Name(String),
    NotFound,
    Truncated,
    Retry,
}

fn parse(m: &[u8], id: u16, qname: &str) -> Answer {
    if m.len() < 12 || u16::from_be_bytes([m[0], m[1]]) != id || m[2] & 0x80 == 0 {
        return Answer::Retry;
    }
    if m[2] & 0x02 != 0 {
        return Answer::Truncated;
    }
    let rcode = m[3] & 0x0f;
    if rcode == 3 {
        return Answer::NotFound;
    }
    if rcode != 0 {
        return Answer::Retry;
    }
    let qd = u16::from_be_bytes([m[4], m[5]]);
    let an = u16::from_be_bytes([m[6], m[7]]);
    let mut off = 12;
    for _ in 0..qd {
        let Some((n, o)) = read_name(m, off) else { return Answer::Retry };
        if !n.eq_ignore_ascii_case(qname.trim_end_matches('.')) {
            return Answer::Retry;
        }
        off = o + 4;
    }
    for _ in 0..an {
        let Some((_, o)) = read_name(m, off) else { return Answer::Retry };
        if m.len() < o + 10 {
            return Answer::Retry;
        }
        let ty = u16::from_be_bytes([m[o], m[o + 1]]);
        let class = u16::from_be_bytes([m[o + 2], m[o + 3]]);
        let rdlen = u16::from_be_bytes([m[o + 8], m[o + 9]]) as usize;
        let rd = o + 10;
        if m.len() < rd + rdlen {
            return Answer::Retry;
        }
        if ty == 12 && class == 1 {
            if let Some((n, _)) = read_name(m, rd) {
                if is_domain_name(&n) {
                    return Answer::Name(n);
                }
            }
        }
        off = rd + rdlen;
    }
    Answer::NotFound
}

fn ask_udp(server: SocketAddr, msg: &[u8], timeout: Duration) -> Option<Vec<u8>> {
    let bind: SocketAddr = if server.is_ipv4() { "0.0.0.0:0".parse().unwrap() } else { "[::]:0".parse().unwrap() };
    let s = UdpSocket::bind(bind).ok()?;
    s.connect(server).ok()?;
    s.set_read_timeout(Some(timeout)).ok()?;
    s.send(msg).ok()?;
    let mut buf = vec![0u8; 1232];
    let n = s.recv(&mut buf).ok()?;
    buf.truncate(n);
    Some(buf)
}

fn ask_tcp(server: SocketAddr, msg: &[u8], timeout: Duration) -> Option<Vec<u8>> {
    let mut s = TcpStream::connect_timeout(&server, timeout).ok()?;
    s.set_read_timeout(Some(timeout)).ok()?;
    s.set_write_timeout(Some(timeout)).ok()?;
    let mut out = (msg.len() as u16).to_be_bytes().to_vec();
    out.extend_from_slice(msg);
    s.write_all(&out).ok()?;
    let mut l = [0u8; 2];
    s.read_exact(&mut l).ok()?;
    let mut buf = vec![0u8; u16::from_be_bytes(l) as usize];
    s.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// The name for ip, or None, within the deadline.
pub fn reverse(ip: IpAddr, within: Duration) -> Option<String> {
    reverse_with(ip, within, "/etc/hosts", "/etc/resolv.conf")
}

pub fn reverse_with(ip: IpAddr, within: Duration, hosts: &str, resolv: &str) -> Option<String> {
    let ip = crate::netaddr::unmap(ip);
    if let Some(n) = hosts_name(ip, hosts) {
        return Some(n);
    }
    let deadline = Instant::now() + within;
    let conf = read_conf(resolv);
    let qname = arpa(ip);
    let mut servers = conf.servers.clone();
    if conf.rotate && servers.len() > 1 {
        let k = random_id() as usize % servers.len();
        servers.rotate_left(k);
    }
    for _ in 0..conf.attempts {
        for &srv in &servers {
            let left = deadline.checked_duration_since(Instant::now())?;
            let timeout = conf.timeout.min(left);
            if timeout.is_zero() {
                return None;
            }
            let id = random_id();
            let msg = query(id, &qname);
            let mut resp = if conf.tcp { ask_tcp(srv, &msg, timeout) } else { ask_udp(srv, &msg, timeout) };
            if let Some(r) = &resp {
                if matches!(parse(r, id, &qname), Answer::Truncated) && !conf.tcp {
                    resp = ask_tcp(srv, &msg, timeout);
                }
            }
            let Some(r) = resp else { continue };
            match parse(&r, id, &qname) {
                Answer::Name(n) => return Some(n),
                Answer::NotFound => return None,
                Answer::Truncated | Answer::Retry => continue,
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arpa_names() {
        assert_eq!(arpa("192.0.2.5".parse().unwrap()), "5.2.0.192.in-addr.arpa.");
        assert!(arpa("2001:db8::1".parse().unwrap()).starts_with("1.0.0.0."));
        assert!(arpa("2001:db8::1".parse().unwrap()).ends_with(".8.b.d.0.1.0.0.2.ip6.arpa."));
    }

    #[test]
    fn answers_from_a_fake_server() {
        let srv = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = srv.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            let (n, from) = srv.recv_from(&mut buf).unwrap();
            let q = &buf[..n];
            // question ends 4 bytes after the name's terminating zero
            let qend = 12 + q[12..].iter().position(|&b| b == 0).unwrap() + 1 + 4;
            let mut r = q[..2].to_vec();
            r.extend_from_slice(&[0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0]);
            r.extend_from_slice(&q[12..qend]);
            r.extend_from_slice(&[0xc0, 12, 0, 12, 0, 1, 0, 0, 0, 60]);
            let name = b"\x04host\x07example\x00";
            r.extend_from_slice(&(name.len() as u16).to_be_bytes());
            r.extend_from_slice(name);
            srv.send_to(&r, from).unwrap();
        });
        let dir = std::env::temp_dir().join(format!("dnsptr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let conf = dir.join("resolv.conf");
        std::fs::write(&conf, format!("nameserver {}\noptions timeout:1 attempts:1\n", addr.ip())).unwrap();
        // the port is not 53, so ask directly
        let id = 7;
        let q = query(id, "5.2.0.192.in-addr.arpa.");
        let r = ask_udp(addr, &q, Duration::from_secs(1)).unwrap();
        match parse(&r, id, "5.2.0.192.in-addr.arpa.") {
            Answer::Name(n) => assert_eq!(n, "host.example"),
            _ => panic!("no name"),
        }
        let hosts = dir.join("hosts");
        std::fs::write(&hosts, "192.0.2.9 nine.lan nine\n").unwrap();
        assert_eq!(reverse_with("192.0.2.9".parse().unwrap(), Duration::from_secs(1), hosts.to_str().unwrap(), conf.to_str().unwrap()).as_deref(), Some("nine.lan"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
