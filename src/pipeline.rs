//! The pipeline turns flow records into stored rows: it enriches them,
//! normalises byte counts to the link layer, spreads long flows over the
//! minutes they covered, marks duplicate reports and maintains rollups.

use crate::collector::Sink;
use crate::enrich;
use crate::flow::{IfCounters, Record};
use crate::logf;
use crate::store::{self, Counters, DimKey, DimMap, HostKey, HostMap, PurgeSize, Row, Store, TSKey, TSMap};
use crate::tm;
use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash, Hasher};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

const DEDUP_WINDOW: i64 = 8 * tm::MIN;
const DEDUP_MAX_PER_MINUTE: usize = 1_000_000;
const MAX_EXPORTER_STRINGS: usize = 4096;
const MAX_MULT: f64 = (1u64 << 24) as f64;
const MAX_RECORD_BYTES: f64 = (1u64 << 46) as f64;
const DELAY_EDGES: [i64; 9] = [2 * tm::SEC, 5 * tm::SEC, 10 * tm::SEC, 20 * tm::SEC, 30 * tm::SEC, 45 * tm::SEC, tm::MIN, 90 * tm::SEC, 2 * tm::MIN];
const MAX_SETTLE: i64 = 2 * tm::MIN;

struct Queued {
    records: Vec<Record>,
    epoch: u64,
    seq: u64,
}

#[derive(Clone, Copy)]
struct DedupOrigin {
    hash: u32,
    exporter: Option<IpAddr>,
}

#[derive(Hash)]
struct DKey {
    src: IpAddr,
    dst: IpAddr,
    sport: u16,
    dport: u16,
    proto: u8,
}

#[derive(Hash)]
struct Origin {
    exporter: Option<IpAddr>,
    domain: u32,
    obs: u64,
    in_if: u32,
    out_if: u32,
    dir: u8,
}

#[derive(Default)]
struct Inner {
    batch: Vec<Row>,
    r_ts: TSMap,
    r_host: HostMap,
    r_dim: DimMap,
    dedup: HashMap<i64, HashMap<u64, DedupOrigin>>,
    newest: i64,
    exp_str: HashMap<IpAddr, String>,
}

#[derive(Default)]
struct Gate {
    purging: HashMap<String, i64>,
    cutoffs: HashMap<String, u64>,
}

#[derive(Default)]
struct DelayHist {
    cur: [f64; 10],
    prev: [f64; 10],
}

pub struct Pipeline {
    l2_overhead: i64,
    st: Arc<Store>,
    tx: SyncSender<Queued>,
    rx: Mutex<Option<Receiver<Queued>>>,
    epoch: AtomicU64,
    io: Mutex<()>,
    queue: Mutex<bool>, // stopping
    gate: Mutex<Gate>,
    gate_rw: RwLock<()>,
    admit_seq: AtomicU64,
    inner: Mutex<Inner>,
    delays: Mutex<DelayHist>,
    seed: RandomState,
    last_err: Mutex<String>,
    last_err_at: AtomicI64,
    done: Mutex<bool>,

    pub records: AtomicU64,
    pub implausible: AtomicU64,
    pub rows: AtomicU64,
    pub dup_rows: AtomicU64,
    pub dedup_full: AtomicU64,
    pub dropped: AtomicU64,
    pub counter_samples: AtomicU64,
    pub dropped_counters: AtomicU64,
    pub write_errs: AtomicU64,
}

fn unmap(a: IpAddr) -> IpAddr {
    crate::netaddr::unmap(a)
}

fn exporter_key(a: Option<IpAddr>) -> String {
    crate::netaddr::fmt_opt(a.map(unmap))
}

fn ipv4num(a: IpAddr) -> u32 {
    match a {
        IpAddr::V4(v) => u32::from(v),
        _ => 0,
    }
}

/// How much of total belongs to this minute: the rounded running total up
/// to it, less what the minutes before it already got.
fn share(total: f64, cum: f64, done: u64) -> u64 {
    let up_to = (total * cum.min(1.0)).round();
    if up_to <= done as f64 {
        return 0;
    }
    up_to as u64 - done
}

fn is_zero_time(us: i64) -> bool {
    us == tm::ZERO
}

/// Splits a record's span into minute buckets; an instant keeps its time.
fn minute_slices(start: i64, mut end: i64) -> Vec<(i64, f64)> {
    let mut out = Vec::new();
    if is_zero_time(end) {
        end = tm::now();
    }
    let mut start = start;
    if is_zero_time(start) || start >= end {
        out.push((end, 1.0));
        return out;
    }
    if end - start > 6 * tm::HOUR {
        start = end - tm::HOUR;
    }
    let total = (end - start) as f64 / tm::SEC as f64;
    let mut b = tm::trunc(start, tm::MIN);
    while b < end {
        let lo = b.max(start);
        let hi = (b + tm::MIN).min(end);
        let ov = (hi - lo) as f64 / tm::SEC as f64;
        if ov > 0.0 {
            out.push((b, ov / total));
        }
        b += tm::MIN;
    }
    if out.is_empty() {
        out.push((end, 1.0));
    }
    out
}

fn sys_us(t: std::time::SystemTime) -> i64 {
    tm::from_sys(t)
}

impl Pipeline {
    pub fn new(l2_overhead: i64, st: Arc<Store>) -> Arc<Pipeline> {
        let (tx, rx) = sync_channel(4096);
        Arc::new(Pipeline {
            l2_overhead: if l2_overhead <= 0 { 18 } else { l2_overhead },
            st,
            tx,
            rx: Mutex::new(Some(rx)),
            epoch: AtomicU64::new(0),
            io: Mutex::new(()),
            queue: Mutex::new(false),
            gate: Mutex::new(Gate::default()),
            gate_rw: RwLock::new(()),
            admit_seq: AtomicU64::new(0),
            inner: Mutex::new(Inner::default()),
            delays: Mutex::new(DelayHist::default()),
            seed: RandomState::new(),
            last_err: Mutex::new(String::new()),
            last_err_at: AtomicI64::new(0),
            done: Mutex::new(false),
            records: AtomicU64::new(0),
            implausible: AtomicU64::new(0),
            rows: AtomicU64::new(0),
            dup_rows: AtomicU64::new(0),
            dedup_full: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            counter_samples: AtomicU64::new(0),
            dropped_counters: AtomicU64::new(0),
            write_errs: AtomicU64::new(0),
        })
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.st
    }

    pub fn begin_exporter_purge(&self, exporter: &str) {
        let _w = self.gate_rw.write().unwrap();
        let mut g = self.gate.lock().unwrap();
        *g.purging.entry(exporter.to_string()).or_insert(0) += 1;
        g.cutoffs.insert(exporter.to_string(), self.admit_seq.load(Ordering::SeqCst));
    }

    pub fn end_exporter_purge(&self, exporter: &str) {
        let mut g = self.gate.lock().unwrap();
        match g.purging.get_mut(exporter) {
            Some(n) if *n > 1 => *n -= 1,
            _ => {
                g.purging.remove(exporter);
            }
        }
    }

    fn admit_records(&self, recs: Vec<Record>) -> Vec<Record> {
        let g = self.gate.lock().unwrap();
        if g.purging.is_empty() {
            return recs;
        }
        recs.into_iter().filter(|r| g.purging.get(&exporter_key(r.exporter)).copied().unwrap_or(0) == 0).collect()
    }

    pub fn submit_records(&self, recs: Vec<Record>) {
        if recs.is_empty() {
            return;
        }
        let stopping = self.queue.lock().unwrap();
        if *stopping {
            self.dropped.fetch_add(recs.len() as u64, Ordering::Relaxed);
            return;
        }
        let seq = self.admit_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let recs = self.admit_records(recs);
        if recs.is_empty() {
            return;
        }
        let n = recs.len() as u64;
        match self.tx.try_send(Queued { records: recs, epoch: self.epoch.load(Ordering::SeqCst), seq }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(n, Ordering::Relaxed);
            }
        }
    }

    pub fn submit_if_counters(&self, c: Vec<IfCounters>) {
        if c.is_empty() {
            return;
        }
        let stopping = self.queue.lock().unwrap();
        if *stopping {
            self.dropped_counters.fetch_add(c.len() as u64, Ordering::Relaxed);
            return;
        }
        let g = self.gate.lock().unwrap();
        let kept = c.iter().filter(|x| g.purging.get(&exporter_key(x.exporter)).copied().unwrap_or(0) == 0).count();
        drop(g);
        self.counter_samples.fetch_add(kept as u64, Ordering::Relaxed);
    }

    /// Processes records synchronously.
    pub fn ingest(&self, recs: Vec<Record>) {
        let _r = self.gate_rw.read().unwrap();
        let recs = self.admit_records(recs);
        let mut inner = self.inner.lock().unwrap();
        for r in &recs {
            self.process(&mut inner, r);
        }
    }

    fn ingest_queued(&self, q: Queued) {
        let _r = self.gate_rw.read().unwrap();
        if q.epoch != self.epoch.load(Ordering::SeqCst) {
            return;
        }
        let kept: Vec<Record> = {
            let g = self.gate.lock().unwrap();
            if g.cutoffs.is_empty() && g.purging.is_empty() {
                q.records
            } else {
                q.records
                    .into_iter()
                    .filter(|r| {
                        let key = exporter_key(r.exporter);
                        if g.purging.get(&key).copied().unwrap_or(0) > 0 {
                            return false;
                        }
                        if let Some(c) = g.cutoffs.get(&key) {
                            if q.seq <= *c {
                                return false;
                            }
                        }
                        true
                    })
                    .collect()
            }
        };
        let mut inner = self.inner.lock().unwrap();
        self.note_delay(&kept, tm::now());
        for r in &kept {
            self.process(&mut inner, r);
        }
    }

    /// Runs until stop is set, then drains accepted records and writes.
    pub fn run(self: &Arc<Self>, stop: Arc<AtomicBool>) {
        let rx = self.rx.lock().unwrap().take().expect("pipeline run twice");
        let start = Instant::now();
        let mut next_row = start + Duration::from_secs(1);
        let mut next_roll = start + Duration::from_secs(60);
        let mut next_seal = start + Duration::from_secs(300);
        let mut next_retain = start + Duration::from_secs(3600);
        let mut last_retain: i64 = 0;
        loop {
            if stop.load(Ordering::SeqCst) {
                *self.queue.lock().unwrap() = true;
                while let Ok(q) = rx.try_recv() {
                    self.ingest_queued(q);
                    if self.inner.lock().unwrap().batch.len() > 50000 {
                        self.flush_rows();
                    }
                }
                self.flush_rows();
                self.flush_rollups();
                *self.done.lock().unwrap() = true;
                return;
            }
            let now = Instant::now();
            let next = next_row.min(next_roll).min(next_seal).min(next_retain);
            let wait = next.saturating_duration_since(now).min(Duration::from_millis(200));
            match rx.recv_timeout(wait) {
                Ok(q) => {
                    self.ingest_queued(q);
                    if self.inner.lock().unwrap().batch.len() > 50000 {
                        self.flush_rows();
                    }
                    // Go's select takes a due ticker even while records keep
                    // arriving; fall through to the timers rather than letting
                    // the batch grow to 50,000 rows under steady load.
                    if Instant::now() < next {
                        continue;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {}
            }
            let now = Instant::now();
            if now >= next_row {
                while next_row <= now {
                    next_row += Duration::from_secs(1);
                }
                self.flush_rows();
            }
            if now >= next_roll {
                while next_roll <= now {
                    next_roll += Duration::from_secs(60);
                }
                let wall = tm::now();
                self.flush_rollups();
                self.update_settle();
                if wall - last_retain >= 10 * tm::MIN && self.st.disk_critical() {
                    last_retain = wall;
                    if let Err(e) = self.st.retain(wall) {
                        self.fail(&e);
                    }
                }
            }
            if now >= next_seal {
                while next_seal <= now {
                    next_seal += Duration::from_secs(300);
                }
                self.flush_rows();
                if let Err(e) = self.st.seal(tm::now()) {
                    self.fail(&e);
                }
            }
            if now >= next_retain {
                while next_retain <= now {
                    next_retain += Duration::from_secs(3600);
                }
                let wall = tm::now();
                last_retain = wall;
                if let Err(e) = self.st.retain(wall) {
                    self.fail(&e);
                }
            }
        }
    }

    pub fn is_done(&self) -> bool {
        *self.done.lock().unwrap()
    }

    fn fail(&self, e: &str) {
        self.write_errs.fetch_add(1, Ordering::Relaxed);
        *self.last_err.lock().unwrap() = e.to_string();
        self.last_err_at.store(crate::timefmt::unix_nano(std::time::SystemTime::now()) as i64, Ordering::Relaxed);
        logf!("pipeline: {}", e);
    }

    /// Whether a write failed at or after t (unix nanoseconds).
    pub fn failed_since_nanos(&self, t: i64) -> bool {
        let at = self.last_err_at.load(Ordering::Relaxed);
        at != 0 && at >= t
    }

    pub fn last_error(&self) -> String {
        self.last_err.lock().unwrap().clone()
    }

    pub fn flush_rows(&self) {
        let _io = self.io.lock().unwrap();
        let b = std::mem::take(&mut self.inner.lock().unwrap().batch);
        if b.is_empty() {
            return;
        }
        if let Err(e) = self.st.append_rows(&b) {
            self.fail(&e);
            return;
        }
        self.rows.fetch_add(b.len() as u64, Ordering::Relaxed);
    }

    pub fn forget(&self, t: i64) {
        let mut inner = self.inner.lock().unwrap();
        Self::forget_locked(&mut inner, t);
    }

    fn forget_locked(inner: &mut Inner, t: i64) {
        let old = |ts: i64| t == tm::ZERO || ts < t;
        inner.batch.retain(|r| !old(r.ts));
        inner.r_ts.retain(|k, _| !old(k.ts));
        inner.r_host.retain(|k, _| !old(k.ts));
        inner.r_dim.retain(|k, _| !old(k.ts));
    }

    pub fn flush_rollups(&self) {
        let _io = self.io.lock().unwrap();
        let (ts, host, dim) = {
            let mut i = self.inner.lock().unwrap();
            (std::mem::take(&mut i.r_ts), std::mem::take(&mut i.r_host), std::mem::take(&mut i.r_dim))
        };
        if ts.len() + host.len() + dim.len() == 0 {
            return;
        }
        if let Err(e) = self.st.append_rollups(&ts, &host, &dim) {
            self.fail(&e);
        }
    }

    fn exporter_str(inner: &mut Inner, a: Option<IpAddr>) -> String {
        let a = match a {
            Some(a) => unmap(a),
            None => return "invalid IP".into(),
        };
        if let Some(s) = inner.exp_str.get(&a) {
            return s.clone();
        }
        let s = a.to_string();
        if inner.exp_str.len() < MAX_EXPORTER_STRINGS {
            inner.exp_str.insert(a, s.clone());
        }
        s
    }

    fn process(&self, inner: &mut Inner, r: &Record) {
        self.records.fetch_add(1, Ordering::Relaxed);
        let (src, dst) = match (r.src, r.dst) {
            (Some(s), Some(d)) => (unmap(s), unmap(d)),
            _ => return,
        };
        let mut mult = r.mult;
        if mult <= 0.0 {
            mult = 1.0;
        }
        if mult > MAX_MULT || r.bytes as f64 * mult > MAX_RECORD_BYTES || r.packets as f64 * mult > MAX_RECORD_BYTES {
            self.note_implausible(r);
            return;
        }
        let src_is_client = enrich::role(r);
        let (client, server) = if src_is_client { (src, dst) } else { (dst, src) };
        let sport = if src_is_client { r.dst_port } else { r.src_port };
        let cli_int = enrich::internal(client);
        let srv_int = enrich::internal(server);
        let dir = match (cli_int, srv_int) {
            (true, false) => store::DIR_OUTBOUND,
            (false, true) => store::DIR_INBOUND,
            (true, true) => store::DIR_INTERNAL,
            _ => store::DIR_TRANSIT,
        };
        let svc_port = if r.proto != 6 && r.proto != 17 && r.proto != 132 { 0 } else { sport };
        let app = enrich::app(r.proto, svc_port);
        let pkts = r.packets as f64 * mult;
        let (wire, l3) = if r.l2 {
            let wire = r.bytes as f64 * mult;
            (wire, (wire - pkts * 18.0).max(0.0))
        } else {
            let l3 = r.bytes as f64 * mult;
            let mut oh = self.l2_overhead as f64;
            if r.vlan != 0 {
                oh += 4.0;
            }
            (l3 + pkts * oh, l3)
        };
        let src_str = src.to_string();
        let dst_str = dst.to_string();
        let (cli_str, srv_str) = if src_is_client { (src_str.clone(), dst_str.clone()) } else { (dst_str.clone(), src_str.clone()) };
        let base = Row {
            src: src_str,
            dst: dst_str,
            sport: r.src_port,
            dport: r.dst_port,
            proto: r.proto,
            client: cli_str,
            server: srv_str,
            cli4: ipv4num(client),
            srv4: ipv4num(server),
            svc_port,
            app,
            exporter: Self::exporter_str(inner, r.exporter),
            src_type: r.source as u8,
            in_if: r.in_if,
            out_if: r.out_if,
            vlan: r.vlan,
            encap: r.encap as u8,
            dir,
            tcp_flags: r.tcp_flags,
            mult: mult as f32,
            samp_known: r.sampling_known,
            cli_int,
            srv_int,
            ..Default::default()
        };
        let key = DKey { src, dst, sport: r.src_port, dport: r.dst_port, proto: r.proto };
        let org = Origin { exporter: r.exporter, domain: r.domain, obs: r.observation, in_if: r.in_if, out_if: r.out_if, dir: r.direction };
        let start = if r.start == std::time::SystemTime::UNIX_EPOCH { tm::ZERO } else { sys_us(r.start) };
        let end = if r.end == std::time::SystemTime::UNIX_EPOCH { tm::ZERO } else { sys_us(r.end) };
        let slices = minute_slices(start, end);
        let mut cum = 0.0;
        let (mut b_done, mut w_done, mut p_done) = (0u64, 0u64, 0u64);
        let last = slices.len() - 1;
        for (i, (t, frac)) in slices.into_iter().enumerate() {
            let mut row = base.clone();
            row.ts = t;
            cum += frac;
            if i == last {
                cum = 1.0;
                row.flows = 1;
            }
            let b = share(l3, cum, b_done);
            let w = share(wire, cum, w_done);
            let pk = share(pkts, cum, p_done);
            b_done += b;
            w_done += w;
            p_done += pk;
            row.bytes = b;
            row.wire = w;
            row.pkts = pk;
            row.dup = self.is_dup(inner, tm::trunc(t, tm::MIN), &key, &org);
            let dup = row.dup;
            if !dup {
                Self::rollup(inner, &row);
            } else {
                self.dup_rows.fetch_add(1, Ordering::Relaxed);
            }
            inner.batch.push(row);
        }
    }

    fn hash<T: Hash>(&self, v: &T) -> u64 {
        let mut h = self.seed.build_hasher();
        v.hash(&mut h);
        h.finish()
    }

    fn is_dup(&self, inner: &mut Inner, t: i64, k: &DKey, o: &Origin) -> bool {
        if t > inner.newest {
            inner.newest = t;
            inner.dedup.retain(|m, _| *m >= t - DEDUP_WINDOW);
        }
        if t < inner.newest - DEDUP_WINDOW {
            return false;
        }
        let kh = self.hash(k);
        let oh = self.hash(o) as u32;
        let m = inner.dedup.entry(t).or_default();
        match m.get(&kh) {
            None => {
                if m.len() >= DEDUP_MAX_PER_MINUTE {
                    if self.dedup_full.fetch_add(1, Ordering::Relaxed) + 1 == 1 {
                        logf!("pipeline: more than {} distinct flows in a minute; flows beyond that are not checked for duplicates", DEDUP_MAX_PER_MINUTE);
                    }
                    return false;
                }
                m.insert(kh, DedupOrigin { hash: oh, exporter: o.exporter.map(unmap) });
                false
            }
            Some(prev) => prev.hash != oh,
        }
    }

    fn rollup(inner: &mut Inner, r: &Row) {
        let c = Counters { bytes: r.bytes, wire: r.wire, pkts: r.pkts, flows: r.flows as u64 };
        inner.r_ts.entry(TSKey { ts: tm::trunc(r.ts, tm::MIN), app: r.app.clone(), exporter: r.exporter.clone() }).or_default().add(&c);
        let bucket = tm::trunc(r.ts, store::SUMMARY_BUCKET);
        for hk in [
            HostKey { ts: bucket, ip: r.client.clone(), role: 1, internal: r.cli_int, exporter: r.exporter.clone() },
            HostKey { ts: bucket, ip: r.server.clone(), role: 2, internal: r.srv_int, exporter: r.exporter.clone() },
        ] {
            inner.r_host.entry(hk).or_default().add(&c);
        }
        for dk in [
            DimKey { ts: bucket, dim: "app".into(), val: r.app.clone(), exporter: r.exporter.clone() },
            DimKey { ts: bucket, dim: "proto".into(), val: r.proto.to_string(), exporter: r.exporter.clone() },
        ] {
            inner.r_dim.entry(dk).or_default().add(&c);
        }
    }

    fn note_delay(&self, recs: &[Record], now: i64) {
        let mut d = self.delays.lock().unwrap();
        for r in recs {
            let start = if r.start == std::time::SystemTime::UNIX_EPOCH { tm::ZERO } else { sys_us(r.start) };
            let delay = now.saturating_sub(start);
            let b = r.bytes as f64 * r.mult.max(1.0);
            let mut k = DELAY_EDGES.len();
            for (j, e) in DELAY_EDGES.iter().enumerate() {
                if delay <= *e {
                    k = j;
                    break;
                }
            }
            d.cur[k] += b.max(1.0);
        }
    }

    fn update_settle(&self) {
        let h = {
            let mut d = self.delays.lock().unwrap();
            let h = DelayHist { cur: d.cur, prev: d.prev };
            d.prev = d.cur;
            d.cur = [0.0; 10];
            h
        };
        let mut sum = [0.0; 10];
        let mut tot = 0.0;
        for k in 0..10 {
            sum[k] = h.cur[k] + h.prev[k];
            tot += sum[k];
        }
        if tot == 0.0 {
            return;
        }
        let mut s = MAX_SETTLE;
        let mut acc = 0.0;
        for (k, e) in DELAY_EDGES.iter().enumerate() {
            acc += sum[k];
            if acc >= 0.97 * tot {
                s = *e;
                break;
            }
        }
        store::set_settle(s + tm::SEC);
    }

    fn note_implausible(&self, r: &Record) {
        let n = self.implausible.fetch_add(1, Ordering::Relaxed) + 1;
        if n == 1 || n % 1000 == 0 {
            logf!("pipeline: refused {} record(s) with an impossible sampling rate, size or time; latest from {}", n, crate::netaddr::fmt_opt(r.exporter));
        }
    }

    /// Clears all flow history. Only ZERO is accepted.
    pub fn purge(&self, before: i64) -> Result<PurgeSize, String> {
        if before != tm::ZERO {
            return Err("manual cleanup only supports clearing all flow history".into());
        }
        let _q = self.queue.lock().unwrap();
        let _io = self.io.lock().unwrap();
        let mut inner = self.inner.lock().unwrap();
        let result = match self.st.purge_before(tm::ZERO) {
            Ok(r) => r,
            Err(e) => {
                self.fail(&e);
                return Err(e);
            }
        };
        // queued records carry the old epoch and are dropped on arrival
        self.epoch.fetch_add(1, Ordering::SeqCst);
        Self::forget_locked(&mut inner, tm::ZERO);
        inner.dedup.clear();
        inner.newest = 0;
        Ok(result)
    }

    pub fn purge_exporter(&self, exporter: &str) -> Result<PurgeSize, String> {
        self.begin_exporter_purge(exporter);
        let res = (|| {
            let _io = self.io.lock().unwrap();
            let (batch, rts, rhost, rdim) = {
                let mut i = self.inner.lock().unwrap();
                let b = std::mem::take(&mut i.batch);
                let t = std::mem::take(&mut i.r_ts);
                let h = std::mem::take(&mut i.r_host);
                let d = std::mem::take(&mut i.r_dim);
                if let Ok(addr) = exporter.parse::<IpAddr>() {
                    let addr = unmap(addr);
                    for minute in i.dedup.values_mut() {
                        minute.retain(|_, o| o.exporter != Some(addr));
                    }
                    i.exp_str.remove(&addr);
                }
                (b, t, h, d)
            };
            if !batch.is_empty() {
                match self.st.append_rows(&batch) {
                    Err(e) => self.fail(&e),
                    Ok(()) => {
                        self.rows.fetch_add(batch.len() as u64, Ordering::Relaxed);
                    }
                }
            }
            if rts.len() + rhost.len() + rdim.len() > 0 {
                if let Err(e) = self.st.append_rollups(&rts, &rhost, &rdim) {
                    self.fail(&e);
                }
            }
            self.st.purge_exporter(exporter)
        })();
        self.end_exporter_purge(exporter);
        res
    }
}

impl Sink for Pipeline {
    fn submit(&self, recs: Vec<Record>) {
        self.submit_records(recs);
    }
    fn submit_counters(&self, cs: Vec<IfCounters>) {
        self.submit_if_counters(cs);
    }
}
