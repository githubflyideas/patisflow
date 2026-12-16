//! Exporter addresses whose datagrams are dropped on arrival (blocked.txt).

use crate::logf;
use crate::timefmt;
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::RwLock;
use std::time::SystemTime;

pub const BLOCK_FILE: &str = "blocked.txt";

#[derive(Clone, Debug)]
pub struct Block {
    pub addr: IpAddr,
    pub address: String,
    pub note: String,
    pub since: SystemTime,
    pub dropped: u64,
}

impl Block {
    pub fn json(&self) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        m.insert("address".into(), self.address.clone().into());
        if !self.note.is_empty() {
            m.insert("note".into(), self.note.clone().into());
        }
        m.insert("since".into(), timefmt::json(self.since).into());
        m.insert("dropped".into(), self.dropped.into());
        serde_json::Value::Object(m)
    }
}

pub struct Blocklist {
    m: RwLock<HashMap<IpAddr, Block>>,
    path: Option<PathBuf>,
    dirty: AtomicBool,
}

pub fn unmap(a: IpAddr) -> IpAddr {
    match a {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => a,
        },
        _ => a,
    }
}

/// Whether a can be the source address of a datagram at all.
pub fn blockable(a: IpAddr) -> Result<(), String> {
    if a.is_unspecified() {
        return Err("the unspecified address is never a sender".into());
    }
    if a.is_multicast() {
        return Err("a multicast address is never a sender".into());
    }
    Ok(())
}

impl Blocklist {
    /// Reads the list from dir. A missing file is what a fresh install has;
    /// an unusable line is logged and skipped.
    pub fn new(dir: &str) -> std::io::Result<Blocklist> {
        let path = if dir.is_empty() { None } else { Some(Path::new(dir).join(BLOCK_FILE)) };
        let b = Blocklist { m: RwLock::new(HashMap::new()), path, dirty: AtomicBool::new(false) };
        let Some(p) = &b.path else { return Ok(b) };
        let text = match std::fs::read(p) {
            Ok(t) => String::from_utf8_lossy(&t).into_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(b),
            Err(e) => return Err(e),
        };
        {
            let mut m = b.m.write().unwrap();
            for raw in text.split('\n') {
                let line = raw.trim_end_matches('\r').trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let f: Vec<&str> = line.split_whitespace().collect();
                let a = match crate::netaddr::parse_addr(f[0]) {
                    Some(a) if blockable(unmap(a)).is_ok() => unmap(a),
                    _ => {
                        logf!("collector: blocklist: ignoring unusable line {} in {}", crate::goquote::quote(line), p.display());
                        continue;
                    }
                };
                let mut e = Block { addr: a, address: crate::netaddr::fmt(a), note: String::new(), since: timefmt::zero(), dropped: 0 };
                let mut rest = &f[1..];
                if let Some(first) = rest.first() {
                    if let Some(t) = timefmt::parse_rfc3339(first) {
                        e.since = t;
                        rest = &rest[1..];
                    }
                }
                if let Some(first) = rest.first() {
                    if let Some(n) = first.strip_prefix("dropped=") {
                        if let Ok(n) = n.parse::<u64>() {
                            e.dropped = n;
                            rest = &rest[1..];
                        }
                    }
                }
                e.note = rest.join(" ");
                m.insert(a, e);
            }
        }
        Ok(b)
    }

    /// Whether datagrams from a are dropped; counts the drop.
    pub fn has(&self, a: IpAddr) -> bool {
        {
            let m = self.m.read().unwrap();
            if !m.contains_key(&a) {
                return false;
            }
        }
        if let Some(e) = self.m.write().unwrap().get_mut(&a) {
            e.dropped += 1;
        }
        self.dirty.store(true, Ordering::SeqCst);
        true
    }

    pub fn blocked(&self, a: IpAddr) -> bool {
        self.m.read().unwrap().contains_key(&a)
    }

    /// Oldest block first.
    pub fn list(&self) -> Vec<Block> {
        let mut out: Vec<Block> = self.m.read().unwrap().values().cloned().collect();
        out.sort_by(|a, b| {
            if a.since == b.since {
                a.address.cmp(&b.address)
            } else {
                a.since.cmp(&b.since)
            }
        });
        out
    }

    pub fn add(&self, a: IpAddr, note: &str, now: SystemTime) -> Result<(), String> {
        let a = unmap(a);
        blockable(a)?;
        {
            let mut m = self.m.write().unwrap();
            match m.get_mut(&a) {
                None => {
                    m.insert(a, Block { addr: a, address: crate::netaddr::fmt(a), note: note.to_string(), since: trunc_utc(now), dropped: 0 });
                }
                Some(e) => {
                    if !note.is_empty() {
                        e.note = note.to_string();
                    }
                }
            }
        }
        self.save()
    }

    pub fn remove(&self, a: IpAddr) -> Result<bool, String> {
        let a = unmap(a);
        let had = self.m.write().unwrap().remove(&a).is_some();
        if !had {
            return Ok(false);
        }
        self.save().map(|_| true)
    }

    pub fn flush(&self) -> Result<(), String> {
        if !self.dirty.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        self.save()
    }

    fn save(&self) -> Result<(), String> {
        let Some(p) = &self.path else { return Ok(()) };
        let mut sb = String::new();
        sb.push_str("# Sources whose datagrams vyos-sflow drops on arrival.\n");
        sb.push_str("# One address per line, then the time it was blocked, the datagrams\n");
        sb.push_str("# dropped from it so far, and an optional note.\n");
        sb.push_str("# A blocked sender can change address, and a UDP source address can be\n");
        sb.push_str("# forged, so this stops a known nuisance rather than an attacker: allow\n");
        sb.push_str("# only your own devices to the collector ports in your firewall.\n");
        for e in self.list() {
            let since = if timefmt::is_zero(e.since) { SystemTime::now() } else { e.since };
            let mut line = format!("{} {}", e.address, timefmt::rfc3339_utc(since));
            if e.dropped > 0 {
                line += &format!(" dropped={}", e.dropped);
            }
            let n = e.note.replace('\n', " ");
            let n = n.trim();
            if !n.is_empty() {
                line.push(' ');
                line.push_str(n);
            }
            sb.push_str(&line);
            sb.push('\n');
        }
        crate::fsutil::write_atomic(p, sb.as_bytes(), 0o644).map_err(|e| format!("blocklist: {e}"))
    }
}

/// Go keeps the monotonic-free UTC time; the file writes whole seconds.
fn trunc_utc(t: SystemTime) -> SystemTime {
    t
}
