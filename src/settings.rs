//! Service settings from flags and VYOS_SFLOW_* variables, with the Go
//! version's names, defaults, checks and messages.

use crate::goflag::{FlagSet, Val};
use crate::goquote::q;
use std::io::{BufRead, Read, Write};
use std::net::IpAddr;

pub const DEFAULT_DATA: &str = "./vyso_sflow_data";
pub const DEFAULT_ADDR: &str = "127.0.0.1:8066";
pub const DEFAULT_LISTEN: &str = "0.0.0.0:6343";

#[derive(Clone, Debug, Default)]
pub struct Config {
    addr_explicit: bool,
    pub accept_48h_retention: bool,
    pub addr: String,
    pub listen: String,
    pub data: String,
    pub user: String,
    pub tls_cert: String,
    pub tls_key: String,
    pub retention_days: i64,
    pub db_threads: i64,
    pub memory_fraction: f64,
    pub allow_remote_http: bool,
}

/// net.SplitHostPort.
pub fn split_host_port(hostport: &str) -> Result<(String, String), String> {
    let err = |why: &str| format!("address {}: {}", hostport, why);
    let i = hostport.rfind(':').ok_or_else(|| err("missing port in address"))?;
    let (host, j, k);
    if hostport.starts_with('[') {
        let end = hostport.find(']').ok_or_else(|| err("missing ']' in address"))?;
        if end + 1 == hostport.len() {
            return Err(err("missing port in address"));
        } else if end + 1 != i {
            if hostport.as_bytes()[end + 1] == b':' {
                return Err(err("too many colons in address"));
            }
            return Err(err("missing port in address"));
        }
        host = hostport[1..end].to_string();
        j = 1;
        k = end + 1;
    } else {
        host = hostport[..i].to_string();
        if host.contains(':') {
            return Err(err("too many colons in address"));
        }
        j = 0;
        k = 0;
    }
    if hostport[j..].contains('[') {
        return Err(err("unexpected '[' in address"));
    }
    if hostport[k..].contains(']') {
        return Err(err("unexpected ']' in address"));
    }
    Ok((host, hostport[i + 1..].to_string()))
}

/// net.JoinHostPort.
pub fn join_host_port(host: &str, port: &str) -> String {
    if host.contains(':') {
        format!("[{}]:{}", host, port)
    } else {
        format!("{}:{}", host, port)
    }
}

/// netip.ParseAddr, including a zone.
pub fn parse_addr_zone(s: &str) -> Option<(IpAddr, String)> {
    if let Some((a, z)) = s.split_once('%') {
        if z.is_empty() {
            return None;
        }
        let ip: std::net::Ipv6Addr = a.parse().ok()?;
        return Some((IpAddr::V6(ip), z.into()));
    }
    crate::netaddr::parse_addr(s).map(|a| (a, String::new()))
}

pub fn flagset(c: &Config) -> FlagSet {
    let mut fs = FlagSet::new("vyos-sflow serve");
    fs.add("accept-48h-retention", Val::Bool(false), "explicitly accept migration of existing history to rolling 48-hour retention");
    fs.add("addr", Val::Str(c.addr.clone()), "web/API address (loopback 127.0.0.1 by default; use a private interface IP or 0.0.0.0 for remote access)");
    fs.add("listen", Val::Str(c.listen.clone()), "one sFlow-only UDP address (all interfaces by default; private interface recommended)");
    fs.add("data", Val::Str(c.data.clone()), "persistent data directory");
    fs.add("user", Val::Str(c.user.clone()), "initial administrator");
    fs.add("tls-cert", Val::Str(String::new()), "TLS certificate PEM");
    fs.add("tls-key", Val::Str(String::new()), "TLS private key PEM");
    fs.add("retention-days", Val::Int(c.retention_days), "history retention days (must be 2; rolling 48 hours)");
    fs.add("db-threads", Val::Int(c.db_threads), "DuckDB query threads");
    fs.add("memory", Val::Float(c.memory_fraction), "database memory fraction; Go uses a separate soft budget");
    fs.add("allow-remote-http", Val::Bool(false), "deprecated no-op; HTTP is allowed on any configured interface");
    fs
}

const ENV: [(&str, &str); 11] = [
    ("ACCEPT_48H_RETENTION", "accept-48h-retention"),
    ("ADDR", "addr"),
    ("LISTEN", "listen"),
    ("DATA", "data"),
    ("USER", "user"),
    ("TLS_CERT", "tls-cert"),
    ("TLS_KEY", "tls-key"),
    ("RETENTION_DAYS", "retention-days"),
    ("DB_THREADS", "db-threads"),
    ("MEMORY_FRACTION", "memory"),
    ("ALLOW_REMOTE_HTTP", "allow-remote-http"),
];

pub fn parse(args: &[String], getenv: &dyn Fn(&str) -> String) -> Result<Config, String> {
    let mut c = Config {
        addr: DEFAULT_ADDR.into(),
        listen: DEFAULT_LISTEN.into(),
        data: DEFAULT_DATA.into(),
        user: "admin".into(),
        retention_days: 2,
        db_threads: 1,
        memory_fraction: 0.05,
        ..Default::default()
    };
    let mut fs = flagset(&c);
    // Go ranges over a map here, so which bad variable is reported first
    // is not fixed there; this takes them in a fixed order.
    for (env, name) in ENV {
        let v = getenv(&format!("VYOS_SFLOW_{}", env));
        if !v.is_empty() {
            if let Err(e) = fs.set(name, &v) {
                return Err(format!("invalid VYOS_SFLOW_{}: {}", env, e));
            }
        }
    }
    let env_visited = fs.visited("addr");
    fs.parse(args)?;
    let get = |fs: &FlagSet, c: &mut Config| {
        c.accept_48h_retention = fs.bool("accept-48h-retention");
        c.addr = fs.str("addr");
        c.listen = fs.str("listen");
        c.data = fs.str("data");
        c.user = fs.str("user");
        c.tls_cert = fs.str("tls-cert");
        c.tls_key = fs.str("tls-key");
        c.retention_days = fs.int("retention-days");
        c.db_threads = fs.int("db-threads");
        c.memory_fraction = fs.float("memory");
        c.allow_remote_http = fs.bool("allow-remote-http");
    };
    get(&fs, &mut c);
    if let Some(a) = fs.args.first() {
        return Err(format!("unexpected argument {}", q(a)));
    }
    // fs.Visit sees flags set from the environment too (fs.Set marks them)
    c.addr_explicit = fs.visited("addr") || env_visited;

    if c.retention_days != 2 {
        return Err("retention-days must be 2 (rolling 48 hours)".into());
    }
    if c.db_threads < 1 || c.db_threads > 256 {
        return Err("db-threads must be between 1 and 256".into());
    }
    let m = c.memory_fraction;
    if !m.is_finite() || m <= 0.0 || m > 0.5 {
        return Err("memory must be finite and in (0,0.5]".into());
    }
    if c.data.is_empty() {
        return Err("data directory must not be empty".into());
    }
    if !c.data.starts_with('/') {
        let cwd = std::env::current_dir().map_err(|e| format!("resolve data directory: {}", crate::goerr::errno_text(e.raw_os_error().unwrap_or(0))))?;
        c.data = clean(&format!("{}/{}", cwd.display(), c.data));
    }
    if c.user.is_empty() || c.user.len() > 64 || c.user.contains([':', ' ', '\t', '\r', '\n']) {
        return Err("invalid initial user".into());
    }
    if c.tls_cert.is_empty() != c.tls_key.is_empty() {
        return Err("tls-cert and tls-key must be configured together".into());
    }
    if !c.tls_cert.is_empty() {
        if let Err(e) = crate::tlscert::load_pair(&c.tls_cert, &c.tls_key) {
            return Err(format!("invalid TLS certificate/key pair: {}", e));
        }
    }
    for addr in [&c.listen, &c.addr] {
        let (host, port) = split_host_port(addr).map_err(|e| format!("invalid listen address {}: {}", q(addr), e))?;
        match crate::goquote::atoi(&port) {
            Some(n) if (0..=65535).contains(&n) => {}
            _ => return Err(format!("invalid port in {}", q(addr))),
        }
        if !host.is_empty() && host != "localhost" && parse_addr_zone(&host).is_none() {
            return Err(format!("address must use a numeric IP or localhost: {}", q(addr)));
        }
    }
    Ok(c)
}

/// filepath.Clean for an absolute path.
pub fn clean(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            x => out.push(x),
        }
    }
    format!("/{}", out.join("/"))
}

#[derive(Clone, Debug)]
pub struct LocalAddr {
    pub ip: IpAddr,
    pub iface: String,
}

fn is_private(a: IpAddr) -> bool {
    match a {
        IpAddr::V4(v) => v.is_private(),
        IpAddr::V6(v) => (v.segments()[0] & 0xfe00) == 0xfc00,
    }
}

impl Config {
    /// PromptWebAddress changes only the Web listener.
    pub fn prompt_web_address(&mut self, interactive: bool, input: &mut dyn Read, out: &mut dyn Write, local: &[LocalAddr]) -> Result<(), String> {
        if !interactive || self.addr_explicit {
            return Ok(());
        }
        out.write_all(b"Web address: Enter for this machine only (127.0.0.1), a private local IP for LAN access, or 0.0.0.0 for all interfaces: ").map_err(|e| e.to_string())?;
        let _ = out.flush();
        let mut line = Vec::new();
        let mut lim = input.take(1024);
        let mut rd = std::io::BufReader::new(&mut lim);
        rd.read_until(b'\n', &mut line).map_err(|e| format!("read Web address: {}", e))?;
        if !line.ends_with(b"\n") {
            return Err("read Web address: EOF".into());
        }
        let line = String::from_utf8_lossy(&line).trim().to_string();
        let host = match line.as_str() {
            "" => "127.0.0.1".to_string(),
            "0.0.0.0" | "::" => line.clone(),
            _ => {
                let bad = || "web address must be a private local IP, 0.0.0.0 for all interfaces, or Enter for loopback only".to_string();
                let (addr, zone) = parse_addr_zone(&line).ok_or_else(bad)?;
                let u = crate::netaddr::unmap(addr);
                if !zone.is_empty() || !(is_private(addr) || u.is_loopback()) {
                    return Err(bad());
                }
                if !u.is_loopback() && !local.iter().any(|a| crate::netaddr::unmap(a.ip) == u) {
                    return Err(format!("web address {} is not assigned to a local interface", line));
                }
                u.to_string()
            }
        };
        let (_, port) = split_host_port(&self.addr)?;
        self.addr = join_host_port(&host, &port);
        Ok(())
    }
}
