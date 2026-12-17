//! Receives only sFlow v5 over UDP and hands records to the pipeline.
//! Includes the one-device rule (sflow-device.txt), the blocklist hook, the
//! effective sampling rate and the interface check against counters.

use crate::blocklist::{unmap, Blocklist};
use crate::decode::{self, FlowSample};
use crate::flow::{IfCounters, Record, Source};
use crate::logf;
use crate::timefmt;
use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

pub trait Sink: Send + Sync {
    fn submit(&self, recs: Vec<Record>);
    fn submit_counters(&self, cs: Vec<IfCounters>);
}


const MAX_AGENTS: usize = 10000;
const MAX_SOURCES: usize = 65536;
const MAX_SUB_AGENTS: usize = 64;
const AGENT_IDLE: Duration = Duration::from_secs(24 * 3600);

const LOCAL_IF: u32 = 0x3FFFFFFF;
const IF_WINDOW: f64 = 600.0;
const IF_SNAP_EVERY: f64 = 30.0;
const IF_MAX: usize = 4096;

pub struct Listener {
    pub addr: String,
    pub proto: String,
    sock: UdpSocket,
    pub rcv_buf: usize,
    pub packets: AtomicU64,
    pub bytes: AtomicU64,
    pub undecoded: AtomicU64,
    pub dropped: AtomicU64,
    pub panics: AtomicU64,
    pub last_err: Mutex<Option<String>>,
}

impl Listener {
    pub fn local_addr(&self) -> String {
        self.sock.local_addr().map(|a| a.to_string()).unwrap_or_default()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct SfKey {
    agent: IpAddr,
    sub_agent: u32,
    source: u64,
}

#[derive(Default)]
struct SfState {
    last_pool: u32,
    last_seq: u32,
    last_drops: u32,
    init: bool,
    win_drops: f64,
    win_recv: f64,
    eval_at: Option<SystemTime>,
    eff: f64,
    rate: u32,
    drops: u64,
}

struct SfAgent {
    addr: IpAddr,
    datagrams: u64,
    samples: u64,
    counters: u64,
    lost_dgram: u64,
    last_seq: HashMap<u32, u32>,
    last_seen: SystemTime,
    first_seen: Option<SystemTime>,
    decode_err: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct IfKey {
    agent: IpAddr,
    idx: u32,
}

#[derive(Clone, Copy)]
struct IfSnap {
    t: SystemTime,
    est_in: f64,
    est_out: f64,
    dev_in: f64,
    dev_out: f64,
    est_in_pkt: f64,
    est_out_pkt: f64,
    dev_in_pkt: f64,
    dev_out_pkt: f64,
}

impl Default for IfSnap {
    fn default() -> Self {
        IfSnap { t: timefmt::zero(), est_in: 0.0, est_out: 0.0, dev_in: 0.0, dev_out: 0.0, est_in_pkt: 0.0, est_out_pkt: 0.0, dev_in_pkt: 0.0, dev_out_pkt: 0.0 }
    }
}

#[derive(Default)]
struct IfState {
    cur: IfSnap,
    at_cnt: IfSnap,
    last_in: u64,
    last_out: u64,
    last_in_p: u64,
    last_out_p: u64,
    have_cnt: bool,
    speed: u64,
    snaps: Vec<IfSnap>,
}

struct Inner {
    ifc: HashMap<IfKey, IfState>,
    stream_enforced: bool,
    allowed_agent: Option<IpAddr>,
    allowed_sub_agent: u32,
    sf: HashMap<SfKey, SfState>,
    sf_agents: HashMap<IpAddr, SfAgent>,
}

pub struct Collector {
    sink: Arc<dyn Sink>,
    mu: Mutex<Inner>,
    pub listeners: Mutex<Vec<Arc<Listener>>>,
    pub rejected_streams: AtomicU64,
    pub skewed: AtomicU64,
    pub state_limited: AtomicU64,
    pub block: Mutex<Option<Arc<Blocklist>>>,
    pub live: AtomicBool,
}

#[derive(Clone, Debug, Default)]
pub struct SourceInfo {
    pub exporter: String,
    pub proto: String,
    pub domain: u32,
    pub packets: u64,
    pub records: u64,
    pub lost_pct: f64,
    pub lost_records: u64,
    pub transit_pct: f64,
    pub drop_pct: f64,
    pub sampling: String,
    pub sampling_state: String,
    pub effective: f64,
    pub counters: u64,
    pub decode_errors: u64,
    pub last_seen: Option<SystemTime>,
    pub first_seen: Option<SystemTime>,
}

#[derive(Clone, Debug, Default)]
pub struct StreamStatus {
    pub enforced: bool,
    pub configured: bool,
    pub agent: String,
    pub sub_agent: u32,
    pub rejected: u64,
    pub message: String,
}

impl StreamStatus {
    pub fn json(&self) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        m.insert("enforced".into(), self.enforced.into());
        m.insert("configured".into(), self.configured.into());
        m.insert("agent".into(), self.agent.clone().into());
        m.insert("sub_agent".into(), self.sub_agent.into());
        m.insert("rejected_streams".into(), self.rejected.into());
        if !self.message.is_empty() {
            m.insert("message".into(), self.message.clone().into());
        }
        serde_json::Value::Object(m)
    }
}

#[derive(Clone, Debug, Default)]
pub struct IfaceCheck {
    pub exporter: String,
    pub if_index: u32,
    pub speed: u64,
    pub seconds: f64,
    pub dev_in_bps: f64,
    pub est_in_bps: f64,
    pub dev_out_bps: f64,
    pub est_out_bps: f64,
    pub dev_in_pps: f64,
    pub est_in_pps: f64,
    pub dev_out_pps: f64,
    pub est_out_pps: f64,
}

impl IfaceCheck {
    pub fn json(&self) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        m.insert("exporter".into(), self.exporter.clone().into());
        m.insert("ifindex".into(), self.if_index.into());
        if self.speed != 0 {
            m.insert("speed".into(), self.speed.into());
        }
        for (k, v) in [
            ("seconds", self.seconds),
            ("dev_in_bps", self.dev_in_bps),
            ("est_in_bps", self.est_in_bps),
            ("dev_out_bps", self.dev_out_bps),
            ("est_out_bps", self.est_out_bps),
            ("dev_in_pps", self.dev_in_pps),
            ("est_in_pps", self.est_in_pps),
            ("dev_out_pps", self.dev_out_pps),
            ("est_out_pps", self.est_out_pps),
        ] {
            m.insert(k.into(), crate::jsonx::num(v));
        }
        serde_json::Value::Object(m)
    }
}

fn dsub(a: SystemTime, b: SystemTime) -> f64 {
    timefmt::sub(a, b)
}

impl Collector {
    pub fn new(sink: Arc<dyn Sink>) -> Arc<Collector> {
        Arc::new(Collector {
            sink,
            mu: Mutex::new(Inner {
                ifc: HashMap::new(),
                stream_enforced: false,
                allowed_agent: None,
                allowed_sub_agent: 0,
                sf: HashMap::new(),
                sf_agents: HashMap::new(),
            }),
            listeners: Mutex::new(Vec::new()),
            rejected_streams: AtomicU64::new(0),
            skewed: AtomicU64::new(0),
            state_limited: AtomicU64::new(0),
            block: Mutex::new(None),
            live: AtomicBool::new(true),
        })
    }

    pub fn set_block(&self, b: Option<Arc<Blocklist>>) {
        *self.block.lock().unwrap() = b;
    }

    fn blocklist(&self) -> Option<Arc<Blocklist>> {
        self.block.lock().unwrap().clone()
    }

    /// Opens a UDP socket; proto is only a label.
    pub fn listen(&self, addr: &str, proto: &str) -> Result<Arc<Listener>, String> {
        let sa: SocketAddr = crate::netaddr_sock::resolve_udp(addr)?;
        let domain = if sa.is_ipv4() { socket2::Domain::IPV4 } else { socket2::Domain::IPV6 };
        let s = socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP)).map_err(|e| format!("listen {addr} ({proto}): {e}"))?;
        if sa.is_ipv6() && sa.ip().is_unspecified() {
            let _ = s.set_only_v6(false);
        }
        s.bind(&sa.into()).map_err(|e| format!("listen {addr} ({proto}): listen udp {}: bind: {}", crate::netaddr_sock::go_addr(&sa), crate::netaddr_sock::errno_text(&e)))?;
        let want = 16usize << 20;
        let _ = s.set_recv_buffer_size(want);
        let size = |s: &socket2::Socket| s.recv_buffer_size().map(|v| v / 2).unwrap_or(0);
        if size(&s) < want {
            unsafe {
                use std::os::fd::AsRawFd;
                let v: libc::c_int = want as libc::c_int;
                libc::setsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUFFORCE, &v as *const _ as *const libc::c_void, std::mem::size_of::<libc::c_int>() as u32);
            }
        }
        let rcv = size(&s);
        if rcv > 0 && rcv < 4 << 20 {
            logf!("collector: {} receive buffer is only {} KB; bursts may be lost (raise net.core.rmem_max on Linux)", addr, rcv / 1024);
        }
        let sock: UdpSocket = s.into();
        let l = Arc::new(Listener {
            addr: addr.to_string(),
            proto: proto.to_string(),
            sock,
            rcv_buf: rcv,
            packets: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            undecoded: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            panics: AtomicU64::new(0),
            last_err: Mutex::new(None),
        });
        self.listeners.lock().unwrap().push(l.clone());
        Ok(l)
    }

    /// Reads from l until stop is set. Runs on its own thread.
    pub fn serve(self: &Arc<Self>, l: Arc<Listener>, stop: Arc<AtomicBool>) {
        let _ = l.sock.set_read_timeout(Some(Duration::from_millis(500)));
        let mut buf = vec![0u8; 65535];
        loop {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            let (n, from) = match l.sock.recv_from(&mut buf) {
                Ok(x) => x,
                Err(e) => {
                    if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted) {
                        continue;
                    }
                    *l.last_err.lock().unwrap() = Some(e.to_string());
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
            };
            l.packets.fetch_add(1, Ordering::Relaxed);
            l.bytes.fetch_add(n as u64, Ordering::Relaxed);
            let from = unmap(from.ip());
            if let Some(b) = self.blocklist() {
                if b.has(from) {
                    l.dropped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            }
            let data = &buf[..n];
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.handle(data, from, SystemTime::now())));
            match res {
                Ok(true) => {}
                Ok(false) => {
                    l.undecoded.fetch_add(1, Ordering::Relaxed);
                }
                Err(p) => {
                    let msg = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_default();
                    l.panics.fetch_add(1, Ordering::Relaxed);
                    l.undecoded.fetch_add(1, Ordering::Relaxed);
                    *l.last_err.lock().unwrap() = Some(format!("panic decoding {} bytes from {}: {}", n, from, msg));
                    logf!("collector: panic decoding {} bytes from {}: {}", n, from, msg);
                }
            }
        }
    }

    /// Decodes one datagram; reports whether it was understood.
    pub fn handle(&self, b: &[u8], from: IpAddr, now: SystemTime) -> bool {
        if b.len() < 4 {
            return false;
        }
        if u32::from_be_bytes([b[0], b[1], b[2], b[3]]) == 5 {
            return self.handle_sflow(b, from, now);
        }
        false
    }

    pub fn tick(&self, now: SystemTime) {
        {
            let mut g = self.mu.lock().unwrap();
            g.ifc.retain(|_, st| dsub(now, st.cur.t) <= 3600.0);
            g.sf_agents.retain(|_, ag| dsub(now, ag.last_seen) <= AGENT_IDLE.as_secs_f64());
            let agents: std::collections::HashSet<IpAddr> = g.sf_agents.keys().copied().collect();
            g.sf.retain(|k, _| agents.contains(&k.agent));
        }
        if let Some(b) = self.blocklist() {
            if let Err(e) = b.flush() {
                logf!("collector: blocklist: {}", e);
            }
        }
    }

    fn handle_sflow(&self, b: &[u8], from: IpAddr, now: SystemTime) -> bool {
        let (d, err) = decode::decode(b, now);
        let mut g = self.mu.lock().unwrap();
        // In production, malformed packets never create source identity/state.
        if g.stream_enforced {
            let agent = match (&d, &err) {
                (Some(d), None) => match d.agent {
                    Some(a) => a,
                    None => return false,
                },
                _ => return false,
            };
            let sub = d.as_ref().unwrap().sub_agent;
            if g.allowed_agent.is_none() || Some(unmap(agent)) != g.allowed_agent || sub != g.allowed_sub_agent {
                self.rejected_streams.fetch_add(1, Ordering::SeqCst);
                return true; // understood, but refused; distinct from decode failure
            }
        }
        let agent_addr = match d.as_ref().and_then(|d| d.agent) {
            Some(a) => unmap(a),
            None => from,
        };
        if !g.sf_agents.contains_key(&agent_addr) {
            if g.sf_agents.len() >= MAX_AGENTS {
                self.state_limited.fetch_add(1, Ordering::SeqCst);
                return false;
            }
            g.sf_agents.insert(
                agent_addr,
                SfAgent { addr: agent_addr, datagrams: 0, samples: 0, counters: 0, lost_dgram: 0, last_seq: HashMap::new(), last_seen: now, first_seen: None, decode_err: 0 },
            );
        }
        let inner = &mut *g;
        let ag = inner.sf_agents.get_mut(&agent_addr).unwrap();
        ag.last_seen = now;
        if ag.first_seen.is_none() {
            ag.first_seen = Some(now);
        }
        let Some(mut d) = d else {
            ag.decode_err += 1;
            return false;
        };
        if err.is_some() {
            ag.decode_err += 1;
            return false;
        }
        if !ag.last_seq.contains_key(&d.sub_agent) && ag.last_seq.len() >= MAX_SUB_AGENTS {
            self.state_limited.fetch_add(1, Ordering::SeqCst);
            return false;
        }
        ag.datagrams += 1;
        if let Some(&last) = ag.last_seq.get(&d.sub_agent) {
            let gap = d.seq.wrapping_sub(last).wrapping_sub(1);
            if gap > 0 && gap < 1 << 20 {
                ag.lost_dgram += gap as u64;
            }
        }
        ag.last_seq.insert(d.sub_agent, d.seq);
        let mut recs = Vec::with_capacity(d.flows.len());
        for s in d.flows.iter() {
            inner.sf_agents.get_mut(&agent_addr).unwrap().samples += 1;
            if s.rate == 0 {
                continue;
            }
            let key = SfKey { agent: agent_addr, sub_agent: d.sub_agent, source: s.source_id };
            if !inner.sf.contains_key(&key) {
                if inner.sf.len() >= MAX_SOURCES {
                    self.state_limited.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
                inner.sf.insert(key, SfState { eval_at: Some(now), ..Default::default() });
            }
            let st = inner.sf.get_mut(&key).unwrap();
            if !st.update(s, now) || !s.decoded {
                continue;
            }
            let mut r = s.record.clone();
            r.exporter = Some(agent_addr);
            if st.eff > 0.0 {
                r.mult = st.eff;
            }
            recs.push(r);
        }
        for c in d.counters.iter_mut() {
            c.exporter = Some(agent_addr);
        }
        inner.sf_agents.get_mut(&agent_addr).unwrap().counters += d.counters.len() as u64;
        note_flows(inner, agent_addr, &recs);
        note_counters(inner, agent_addr, &d.counters, now);
        self.sink.submit(recs);
        self.sink.submit_counters(std::mem::take(&mut d.counters));
        true
    }

    /// Enables explicit header identity admission. An empty agent is
    /// fail-closed, not first-seen binding. Call before listen/serve. The
    /// header is self-reported and this policy is NOT source authentication.
    pub fn set_allowed_stream(&self, agent: &str, sub: u32) -> Result<(), String> {
        let mut a = None;
        if !agent.is_empty() {
            match crate::netaddr::parse_addr(agent) {
                Some(x) if !agent.contains('%') => a = Some(unmap(x)),
                _ => return Err("agent must be a numeric IP without a zone".into()),
            }
        }
        let mut g = self.mu.lock().unwrap();
        if g.stream_enforced {
            if g.allowed_agent == a && g.allowed_sub_agent == sub {
                return Ok(());
            }
            return Err("stream policy is immutable; restart with the new configuration".into());
        }
        if !g.sf_agents.is_empty() || !g.sf.is_empty() {
            return Err("configure stream before receiving datagrams".into());
        }
        g.stream_enforced = true;
        g.allowed_agent = a;
        g.allowed_sub_agent = sub;
        Ok(())
    }

    pub fn stream_status(&self) -> StreamStatus {
        let g = self.mu.lock().unwrap();
        let mut s = StreamStatus {
            enforced: g.stream_enforced,
            configured: g.allowed_agent.is_some(),
            sub_agent: g.allowed_sub_agent,
            rejected: self.rejected_streams.load(Ordering::SeqCst),
            ..Default::default()
        };
        if let Some(a) = g.allowed_agent {
            s.agent = a.to_string();
        }
        if s.enforced && !s.configured {
            s.message = "explicit internal stream policy has no identity; all samples are rejected".into();
        }
        s
    }

    /// Runs the deletion of stored history with ingest held, so no record
    /// is submitted while it runs.
    pub fn clear_history<F: FnOnce() -> Result<(), String>>(&self, f: F) -> Result<(), String> {
        let _g = self.mu.lock().unwrap();
        f()
    }

    // ---- listings ----

    /// Every exporter seen; None when there is none.
    pub fn sources(&self) -> Option<Vec<SourceInfo>> {
        let g = self.mu.lock().unwrap();
        let mut out = Vec::new();
        for ag in g.sf_agents.values() {
            let mut si = SourceInfo {
                exporter: ag.addr.to_string(),
                proto: Source::SFlow.name().into(),
                packets: ag.datagrams,
                records: ag.samples,
                counters: ag.counters,
                decode_errors: ag.decode_err,
                last_seen: Some(ag.last_seen),
                first_seen: ag.first_seen,
                sampling_state: "known".into(),
                ..Default::default()
            };
            if g.stream_enforced {
                si.domain = g.allowed_sub_agent;
            }
            let mut drops = 0u64;
            let mut rates: Vec<u32> = Vec::new();
            let (mut eff_sum, mut eff_n) = (0.0f64, 0.0f64);
            for (k, st) in &g.sf {
                if k.agent != ag.addr {
                    continue;
                }
                drops += st.drops;
                if let Err(pos) = rates.binary_search(&st.rate) {
                    rates.insert(pos, st.rate);
                }
                if st.eff > 0.0 {
                    eff_sum += st.eff;
                    eff_n += 1.0;
                }
            }
            let mut transit = 0.0;
            let t = ag.datagrams + ag.lost_dgram;
            if t > 0 {
                transit = ag.lost_dgram as f64 / t as f64;
            }
            let mut lost = 0u64;
            if transit > 0.0 && transit < 1.0 {
                lost = (ag.samples as f64 * transit / (1.0 - transit)) as u64;
            }
            si.lost_records = lost + drops;
            si.transit_pct = transit * 100.0;
            if ag.samples + drops > 0 {
                si.drop_pct = drops as f64 / (ag.samples + drops) as f64 * 100.0;
            }
            if ag.samples + si.lost_records > 0 {
                si.lost_pct = si.lost_records as f64 / (ag.samples + si.lost_records) as f64 * 100.0;
            }
            for (j, r) in rates.iter().enumerate() {
                if j > 0 {
                    si.sampling += ", ";
                }
                si.sampling += &format!("1:{r}");
                if j == 3 {
                    si.sampling += "…";
                    break;
                }
            }
            if eff_n > 0.0 {
                si.effective = eff_sum / eff_n;
            }
            out.push(si);
        }
        drop(g);
        if out.is_empty() {
            return None;
        }
        out.sort_by(|a, b| a.exporter.cmp(&b.exporter));
        Some(out)
    }

    /// The ports sFlow is enabled on, "exporter/ifindex", sorted.
    pub fn sampled_ifaces(&self) -> Vec<String> {
        let g = self.mu.lock().unwrap();
        let mut seen = BTreeSet::new();
        for k in g.sf.keys() {
            if k.source >> 32 != 0 || k.source as u32 == 0 {
                continue;
            }
            seen.insert(format!("{}/{}", k.agent, k.source as u32));
        }
        seen.into_iter().collect()
    }

    /// Interfaces with counters and traffic in the last minutes, busiest first.
    pub fn iface_checks(&self, now: SystemTime) -> Option<Vec<IfaceCheck>> {
        struct E {
            key: IfKey,
            have_cnt: bool,
            n_snaps: usize,
            cur_t: SystemTime,
            first: IfSnap,
            at_cnt: IfSnap,
            speed: u64,
        }
        let (ports, entries) = {
            let g = self.mu.lock().unwrap();
            let ports: Vec<IfKey> = g.sf.keys().filter(|k| !(k.source >> 32 != 0 || k.source as u32 == 0)).map(|k| IfKey { agent: k.agent, idx: k.source as u32 }).collect();
            let entries: Vec<E> = g
                .ifc
                .iter()
                .map(|(k, s)| E { key: *k, have_cnt: s.have_cnt, n_snaps: s.snaps.len(), cur_t: s.cur.t, first: s.snaps.first().copied().unwrap_or_default(), at_cnt: s.at_cnt, speed: s.speed })
                .collect();
            (ports, entries)
        };
        let mut sampled: HashMap<IpAddr, std::collections::HashSet<u32>> = HashMap::new();
        for p in ports {
            sampled.entry(p.agent).or_default().insert(p.idx);
        }
        let mut out = Vec::new();
        for e in entries {
            if let Some(ps) = sampled.get(&e.key.agent) {
                if !ps.contains(&e.key.idx) {
                    continue;
                }
            }
            if !e.have_cnt || e.n_snaps == 0 || dsub(now, e.cur_t) > 300.0 {
                continue;
            }
            let (a, b) = (e.first, e.at_cnt);
            let sec = dsub(b.t, a.t);
            if sec < 20.0 {
                continue;
            }
            let ic = IfaceCheck {
                exporter: e.key.agent.to_string(),
                if_index: e.key.idx,
                speed: e.speed,
                seconds: sec,
                dev_in_bps: (b.dev_in - a.dev_in) * 8.0 / sec,
                est_in_bps: (b.est_in - a.est_in) * 8.0 / sec,
                dev_out_bps: (b.dev_out - a.dev_out) * 8.0 / sec,
                est_out_bps: (b.est_out - a.est_out) * 8.0 / sec,
                dev_in_pps: (b.dev_in_pkt - a.dev_in_pkt) / sec,
                est_in_pps: (b.est_in_pkt - a.est_in_pkt) / sec,
                dev_out_pps: (b.dev_out_pkt - a.dev_out_pkt) / sec,
                est_out_pps: (b.est_out_pkt - a.est_out_pkt) / sec,
            };
            if ic.dev_in_bps + ic.dev_out_bps + ic.est_in_bps + ic.est_out_bps <= 0.0 {
                continue;
            }
            out.push(ic);
        }
        out.sort_by(|x, y| {
            let (a, b) = (x.dev_in_bps + x.dev_out_bps, y.dev_in_bps + y.dev_out_bps);
            if a != b {
                b.partial_cmp(&a).unwrap_or(std::cmp::Ordering::Equal)
            } else {
                x.if_index.cmp(&y.if_index)
            }
        });
        out.truncate(64);
        if out.is_empty() {
            return None;
        }
        Some(out)
    }
}

impl SfState {
    /// Effective sampling rate: the declared rate raised only by the agent's
    /// own drop counter, after 30 s and 30 samples; above 4x is a reset.
    fn update(&mut self, s: &FlowSample, now: SystemTime) -> bool {
        if self.init && s.seq == self.last_seq && s.pool == self.last_pool {
            return false;
        }
        if !self.init || s.rate != self.rate {
            if self.init {
                self.eff = 0.0;
            }
            self.win_drops = 0.0;
            self.win_recv = 0.0;
            self.eval_at = Some(now);
        }
        self.rate = s.rate;
        if self.init {
            self.win_recv += 1.0;
            let dd = s.drops.wrapping_sub(self.last_drops);
            if dd < 1 << 31 {
                self.drops += dd as u64;
                self.win_drops += dd as f64;
            }
        }
        self.init = true;
        self.last_pool = s.pool;
        self.last_seq = s.seq;
        self.last_drops = s.drops;
        let eval_at = self.eval_at.unwrap_or(now);
        if dsub(now, eval_at) >= 30.0 && self.win_recv >= 30.0 {
            let cfg = s.rate as f64;
            let mut e = cfg * (self.win_recv + self.win_drops) / self.win_recv;
            if e > cfg * 4.0 {
                e = cfg;
            }
            self.eff = e;
            self.win_drops = 0.0;
            self.win_recv = 0.0;
            self.eval_at = Some(now);
        }
        true
    }
}

fn ifs(g: &mut Inner, k: IfKey) -> Option<&mut IfState> {
    if !g.ifc.contains_key(&k) {
        if g.ifc.len() >= IF_MAX {
            return None;
        }
        g.ifc.insert(k, IfState::default());
    }
    g.ifc.get_mut(&k)
}

fn note_flows(g: &mut Inner, agent: IpAddr, recs: &[Record]) {
    for r in recs {
        let m = if r.mult <= 0.0 { 1.0 } else { r.mult };
        let mut b = r.bytes as f64;
        if !r.l2 {
            b += r.packets as f64 * 18.0;
        }
        b *= m;
        let p = r.packets as f64 * m;
        if r.in_if != 0 && r.in_if != LOCAL_IF {
            if let Some(s) = ifs(g, IfKey { agent, idx: r.in_if }) {
                s.cur.est_in += b;
                s.cur.est_in_pkt += p;
            }
        }
        if r.out_if != 0 && r.out_if != LOCAL_IF {
            if let Some(s) = ifs(g, IfKey { agent, idx: r.out_if }) {
                s.cur.est_out += b;
                s.cur.est_out_pkt += p;
            }
        }
    }
}

fn note_counters(g: &mut Inner, agent: IpAddr, cs: &[IfCounters], now: SystemTime) {
    for x in cs {
        if x.if_index == 0 {
            continue;
        }
        let Some(s) = ifs(g, IfKey { agent, idx: x.if_index }) else { continue };
        if x.speed > 0 {
            s.speed = x.speed;
        }
        if s.have_cnt {
            if x.in_octets >= s.last_in && x.out_octets >= s.last_out {
                s.cur.dev_in += (x.in_octets - s.last_in) as f64;
                s.cur.dev_out += (x.out_octets - s.last_out) as f64;
            }
            if x.in_pkts >= s.last_in_p && x.out_pkts >= s.last_out_p {
                s.cur.dev_in_pkt += (x.in_pkts - s.last_in_p) as f64;
                s.cur.dev_out_pkt += (x.out_pkts - s.last_out_p) as f64;
            }
        } else {
            s.cur.est_in = 0.0;
            s.cur.est_out = 0.0;
            s.cur.est_in_pkt = 0.0;
            s.cur.est_out_pkt = 0.0;
        }
        s.last_in = x.in_octets;
        s.last_out = x.out_octets;
        s.last_in_p = x.in_pkts;
        s.last_out_p = x.out_pkts;
        s.have_cnt = true;
        s.cur.t = now;
        s.at_cnt = s.cur;
        let n = s.snaps.len();
        if n == 0 || dsub(now, s.snaps[n - 1].t) >= IF_SNAP_EVERY {
            s.snaps.push(s.cur);
            while s.snaps.len() > 1 && dsub(now, s.snaps[1].t) >= IF_WINDOW {
                s.snaps.remove(0);
            }
        }
    }
}
