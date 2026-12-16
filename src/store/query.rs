//! Queries over the flow records and the summaries.

use super::db::{self, ts, Q, R};
use super::Store;
use crate::jsonx::num;
use crate::tm;
use duckdb::types::Value;
use serde_json::json;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicI64, Ordering};

/// One condition: field equals (or, with neg, does not equal) value.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Filter {
    pub field: String,
    pub neg: bool,
    pub value: String,
}

/// Selects flow slices in [from, to).
#[derive(Clone, Debug, Default)]
pub struct Query {
    pub from: i64,
    pub to: i64,
    pub filters: Vec<Filter>,
    pub include_dup: bool,
    /// How far the viewer's clock is ahead of UTC, in microseconds.
    pub zone_offset: i64,
}

pub const LOCAL_IF: u32 = 0x3FFFFFFF;
const MAXU: &str = "18446744073709551615::HUGEINT";

pub(crate) fn clamp_sum(col: &str) -> String {
    format!("CAST(CASE WHEN sum({col}) > {MAXU} THEN {MAXU} ELSE sum({col}) END AS UBIGINT)")
}

fn proto_by_name(s: &str) -> Option<i64> {
    Some(match s {
        "icmp" => 1,
        "igmp" => 2,
        "ipip" => 4,
        "tcp" => 6,
        "udp" => 17,
        "ipv6" => 41,
        "gre" => 47,
        "esp" => 50,
        "ah" => 51,
        "icmpv6" => 58,
        "ospf" => 89,
        "sctp" => 132,
        _ => return None,
    })
}

/// strconv.Atoi: optional sign, decimal digits, fits in int64.
pub fn atoi(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.is_empty() {
        return None;
    }
    let digits = if b[0] == b'+' || b[0] == b'-' { &s[1..] } else { s };
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok()
}

/// netip.ParsePrefix.
pub fn parse_prefix(s: &str) -> Option<(IpAddr, u8)> {
    let (a, b) = s.rsplit_once('/')?;
    let addr: IpAddr = a.parse().ok()?;
    if b.is_empty() || !b.bytes().all(|c| c.is_ascii_digit()) || (b.len() > 1 && b.starts_with('0')) {
        return None;
    }
    let bits: u32 = b.parse().ok()?;
    let max = if addr.is_ipv4() { 32 } else { 128 };
    if bits > max {
        return None;
    }
    Some((addr, bits as u8))
}

fn v4range(addr: IpAddr, bits: u8) -> Option<(u32, u32)> {
    let a = match addr {
        IpAddr::V4(a) => u32::from(a),
        _ => return None,
    };
    if bits == 0 {
        return Some((0, 0xFFFF_FFFF));
    }
    let mask = if bits == 32 { u32::MAX } else { !(u32::MAX >> bits) };
    let lo = a & mask;
    Some((lo, lo | !mask))
}

fn unmap_str(a: IpAddr) -> String {
    crate::netaddr::unmap(a).to_string()
}

impl Query {
    fn span(&self) -> i64 {
        self.to - self.from
    }

    pub(crate) fn local_trunc(&self, t: i64, step: i64) -> i64 {
        tm::trunc(t + self.zone_offset, step) - self.zone_offset
    }

    pub(crate) fn bucket_sql(&self, step: i64) -> String {
        let secs = step / tm::SEC;
        let off = self.zone_offset / tm::SEC;
        if off == 0 {
            return format!("time_bucket(INTERVAL '{secs} seconds', ts)");
        }
        format!("time_bucket(INTERVAL '{secs} seconds', ts + INTERVAL '{off} seconds') - INTERVAL '{off} seconds'")
    }

    fn one_device(&self) -> bool {
        self.filters.iter().any(|f| !f.neg && (f.field == "exporter" || f.field.starts_with("iface")))
    }

    pub(crate) fn where_(&self) -> R<(String, Vec<Value>)> {
        validate_filters(&self.filters, true)?;
        let mut conds = vec!["ts >= ?".to_string(), "ts < ?".to_string()];
        let mut args = vec![ts(self.from), ts(self.to)];
        if !self.include_dup && !self.one_device() {
            conds.push("NOT dup".into());
        }
        for f in &self.filters {
            let mut v = f.value.trim().to_string();
            let c: String = match f.field.as_str() {
                "ip" => {
                    let mut parts = Vec::new();
                    match parse_prefix(&v) {
                        Some((a, bits)) if !(bits == if a.is_ipv4() { 32 } else { 128 }) => {
                            let (lo, hi) = v4range(a, bits).ok_or_else(|| format!("IPv6 prefixes are not supported in filters yet: {v}"))?;
                            for col in ["cli4", "srv4"] {
                                parts.push(format!("{col} BETWEEN ? AND ?"));
                                args.push(Value::UInt(lo));
                                args.push(Value::UInt(hi));
                            }
                        }
                        _ => {
                            if let Ok(a) = v.strip_suffix("/32").unwrap_or(&v).parse::<IpAddr>() {
                                v = unmap_str(a);
                            }
                            for col in ["client", "server"] {
                                parts.push(format!("{col} = ?"));
                                args.push(Value::Text(v.clone()));
                            }
                        }
                    }
                    format!("({})", parts.join(" OR "))
                }
                "src" | "dst" => {
                    let a: IpAddr = v.parse().map_err(|_| format!("bad address {}", crate::goquote::q(&v)))?;
                    args.push(Value::Text(unmap_str(a)));
                    format!("{} = ?", f.field)
                }
                "port" => {
                    let mut port = v.as_str();
                    let mut done = None;
                    if let Some(i) = v.find('/') {
                        if i > 0 {
                            port = &v[..i];
                            if let Some(pn) = proto_by_name(&v[i + 1..].to_lowercase()) {
                                args.push(Value::BigInt(atoi(port).unwrap_or(0)));
                                args.push(Value::BigInt(pn));
                                done = Some("(svc_port = ? AND proto = ?)".to_string());
                            }
                        }
                    }
                    match done {
                        Some(c) => c,
                        None => {
                            let pv = atoi(port).ok_or_else(|| format!("bad port {}", crate::goquote::q(&v)))?;
                            args.push(Value::BigInt(pv));
                            "svc_port = ?".into()
                        }
                    }
                }
                "app" => {
                    args.push(Value::Text(v.clone()));
                    "app = ?".into()
                }
                "proto" => {
                    let n = match proto_by_name(&v.to_lowercase()) {
                        Some(n) => n,
                        None => atoi(&v).ok_or_else(|| format!("bad protocol {}", crate::goquote::q(&v)))?,
                    };
                    args.push(Value::BigInt(n));
                    "proto = ?".into()
                }
                "exporter" => {
                    args.push(Value::Text(v.clone()));
                    "exporter = ?".into()
                }
                "iface" | "iface_in" | "iface_out" => {
                    let mut any = Vec::new();
                    for one in v.split(',') {
                        let one = one.trim();
                        let i = match one.rfind('/') {
                            Some(i) if i > 0 => i,
                            _ => return Err(format!("bad interface {}", crate::goquote::q(one))),
                        };
                        let n = atoi(&one[i + 1..]).ok_or_else(|| format!("bad interface {}", crate::goquote::q(one)))?;
                        let ex = Value::Text(one[..i].to_string());
                        match f.field.as_str() {
                            "iface_in" => {
                                any.push("(exporter = ? AND in_if = ?)");
                                args.extend([ex, Value::BigInt(n)]);
                            }
                            "iface_out" => {
                                any.push("(exporter = ? AND out_if = ?)");
                                args.extend([ex, Value::BigInt(n)]);
                            }
                            _ => {
                                any.push("(exporter = ? AND (in_if = ? OR out_if = ?))");
                                args.extend([ex, Value::BigInt(n), Value::BigInt(n)]);
                            }
                        }
                    }
                    format!("({})", any.join(" OR "))
                }
                other => return Err(format!("unknown filter field {}", crate::goquote::q(other))),
            };
            conds.push(if f.neg { format!("NOT {c}") } else { c });
        }
        Ok((conds.join(" AND "), args))
    }
}

/// Rejects removed dimensions before any storage operation.
pub fn validate_filters_public(filters: &[Filter]) -> R<()> {
    validate_filters(filters, false)
}

fn validate_filters(filters: &[Filter], internal: bool) -> R<()> {
    for f in filters {
        match f.field.as_str() {
            "ip" | "src" | "dst" | "port" | "proto" | "app" | "exporter" => {}
            "iface" | "iface_in" | "iface_out" if internal => {}
            other => return Err(format!("unknown filter field {}", crate::goquote::q(other))),
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct TopRow {
    pub key: String,
    pub bytes: u64,
    pub wire: u64,
    pub pkts: u64,
    pub flows: u64,
}

impl TopRow {
    pub fn json(&self) -> serde_json::Value {
        json!({"key": self.key, "bytes": self.bytes, "wire": self.wire, "pkts": self.pkts, "flows": self.flows})
    }
}

#[derive(Clone, Debug, Default)]
pub struct Series {
    pub step: i64,
    pub times: Vec<i64>,
    pub names: Vec<String>,
    pub values: Vec<Vec<Option<f64>>>,
    pub partial: bool,
    pub totals: Vec<f64>,
    pub distinct: i64,
    pub settled_to: i64,
    pub data_from: i64,
}

impl Series {
    pub fn json(&self) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        m.insert("step".into(), json!(self.step));
        m.insert("times".into(), if self.times.is_empty() && self.times.capacity() == 0 { serde_json::Value::Null } else { json!(self.times) });
        m.insert("names".into(), json!(self.names));
        m.insert(
            "values".into(),
            serde_json::Value::Array(self.values.iter().map(|s| serde_json::Value::Array(s.iter().map(|v| v.map(num).unwrap_or(serde_json::Value::Null)).collect())).collect()),
        );
        m.insert("partial".into(), json!(self.partial));
        if !self.totals.is_empty() {
            m.insert("totals".into(), serde_json::Value::Array(self.totals.iter().map(|v| num(*v)).collect()));
        }
        if self.distinct != 0 {
            m.insert("distinct".into(), json!(self.distinct));
        }
        if self.settled_to != 0 {
            m.insert("settled_to".into(), json!(self.settled_to));
        }
        if self.data_from != 0 {
            m.insert("data_from".into(), json!(self.data_from));
        }
        serde_json::Value::Object(m)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Totals {
    pub bytes: u64,
    pub wire: u64,
    pub pkts: u64,
    pub flows: u64,
    pub hosts: u64,
    pub peers: u64,
}

impl Totals {
    pub fn json(&self) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        m.insert("bytes".into(), json!(self.bytes));
        m.insert("wire".into(), json!(self.wire));
        m.insert("pkts".into(), json!(self.pkts));
        m.insert("flows".into(), json!(self.flows));
        if self.hosts != 0 {
            m.insert("hosts".into(), json!(self.hosts));
        }
        if self.peers != 0 {
            m.insert("peers".into(), json!(self.peers));
        }
        serde_json::Value::Object(m)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Record {
    pub ts: i64,
    pub client: String,
    pub server: String,
    pub cport: u16,
    pub svc_port: u16,
    pub proto: u8,
    pub app: String,
    pub wire: u64,
    pub pkts: u64,
    pub in_if: u32,
    pub out_if: u32,
    pub flags: u8,
    pub mult: f32,
}

/// Go's encoding of a float32: the shortest form that reads back as the
/// same float32.
pub fn f32_json(v: f32) -> serde_json::Value {
    if v == v.trunc() && v.abs() < 1e15 {
        return json!(v as i64);
    }
    let s = format!("{v}");
    serde_json::from_str::<serde_json::Value>(&s).unwrap_or(json!(0))
}

impl Record {
    pub fn json(&self) -> serde_json::Value {
        json!({
            "ts": self.ts, "client": self.client, "server": self.server, "cport": self.cport,
            "port": self.svc_port, "proto": self.proto, "app": self.app, "wire": self.wire,
            "pkts": self.pkts, "in_if": self.in_if, "out_if": self.out_if, "tcp_flags": self.flags,
            "mult": f32_json(self.mult),
        })
    }
}

static SETTLE_US: AtomicI64 = AtomicI64::new(tm::MIN);

/// Records the current delay of incoming data.
pub fn set_settle(d: i64) {
    SETTLE_US.store(d, Ordering::Relaxed);
}

pub fn settle() -> i64 {
    SETTLE_US.load(Ordering::Relaxed)
}

pub(crate) fn bucket_secs(start: i64, i: i64, step: i64, to: i64, data_from: i64) -> f64 {
    let mut b = start + i * step;
    let mut e = b + step;
    let mut end = to;
    if tm::now() - to > 2 * tm::MIN {
        let c = tm::trunc(to, tm::MIN);
        if c < to {
            end = c + tm::MIN;
        }
    }
    if e > end {
        e = end;
    }
    if data_from > b {
        b = data_from;
    }
    (((e - b) as f64) / tm::SEC as f64).max(1.0)
}

pub(crate) fn data_from_mark(start: i64, data_from: i64) -> i64 {
    if data_from == 0 || data_from <= start {
        return 0;
    }
    tm::milli(data_from)
}

pub(crate) fn settled_to(to: i64, rollup: bool) -> i64 {
    let now = tm::now();
    let mut s = settle();
    if rollup {
        s += tm::MIN;
    }
    if now - to > s + 2 * tm::MIN {
        return to;
    }
    let mut e = now;
    if s > 5 * tm::SEC {
        e = tm::trunc(now - s, tm::MIN);
    }
    if e < to {
        e
    } else {
        to
    }
}

pub(crate) fn unsettled_mark(settled: i64, to: i64) -> i64 {
    if settled >= to {
        0
    } else {
        tm::milli(settled)
    }
}

pub(crate) fn bucket_count(start: i64, to: i64, step: i64) -> i64 {
    let mut n = (to - start) / step + 1;
    if n > 1 && to - (start + (n - 1) * step) < 15 * tm::SEC {
        n -= 1;
    }
    n
}

/// A bucket size giving at most 360 points.
pub fn step_for(span: i64) -> i64 {
    for s in [tm::MIN, 5 * tm::MIN, 15 * tm::MIN, 30 * tm::MIN, tm::HOUR, 3 * tm::HOUR, 6 * tm::HOUR, 24 * tm::HOUR] {
        if span / s <= 360 {
            return s;
        }
    }
    24 * tm::HOUR
}

/// Go's integer division of durations truncates toward zero.
pub(crate) fn bucket_index(t: i64, start: i64, step: i64) -> i64 {
    (t - start) / step
}

impl Store {
    /// Summaries answer only unfiltered, complete hourly windows: over six
    /// hours long, or older than the flow records.
    pub(crate) fn rollup_ok(&self, q: &Query, _hosts: bool) -> bool {
        !q.include_dup
            && q.filters.is_empty()
            && (q.span() > 6 * tm::HOUR || q.to < (self.opt.now)() - super::RECORD_DAYS * tm::DAY)
            && !self.unsummarised_overlap(q.from, q.to)
            && q.from == tm::trunc(q.from, tm::HOUR)
            && q.to == tm::trunc(q.to, tm::HOUR)
    }

    pub fn top_n(&self, q: &Query, dim: &str, limit: i64) -> R<Vec<TopRow>> {
        self.top_n_by(q, dim, limit, "wire", false)
    }

    pub fn top_n_by(&self, q: &Query, dim: &str, mut limit: i64, by: &str, asc: bool) -> R<Vec<TopRow>> {
        let (expr, rollup) = match dim {
            "host" => ("unnest(list_distinct([client, server]))", "host"),
            "client" => ("client", "client"),
            "server" => ("server", "server"),
            "app" => ("app", "app"),
            "proto" => ("CAST(proto AS VARCHAR)", "proto"),
            _ => return Err(format!("unknown dimension {}", crate::goquote::q(dim))),
        };
        let order = match by {
            "wire" | "bytes" | "pkts" | "flows" => by,
            _ => return Err(format!("unknown ranking {}", crate::goquote::q(by))),
        };
        if limit <= 0 || limit > 1000 {
            limit = 66;
        }
        let direction = if asc { "ASC" } else { "DESC" };
        let rok = self.rollup_ok(q, false);
        if q.span() > super::RECORD_DAYS * 24 * tm::HOUR && !rok {
            if q.filters.is_empty() && !q.include_dup && q.from == tm::trunc(q.from, tm::HOUR) && q.to == tm::trunc(q.to, tm::HOUR) && self.unsummarised_overlap(q.from, q.to) {
                return Err(format!("the hourly summaries for part of this range may still hold a deleted device's traffic from before summaries were kept per device; choose a range within {} hours, or one outside that device's hours", super::RECORD_DAYS * 24));
            }
            return Err(format!("ranges over {} hours are answered from the hourly summaries: whole hours, no filters", super::RECORD_DAYS * 24));
        }
        let (whr, mut args) = q.where_()?;
        let src = self.source(q.from, q.to);
        let mut inner = format!("SELECT {expr} AS k, bytes, wire, pkts, flows FROM {src} WHERE {whr}");
        if dim == "host" {
            inner = format!("SELECT client AS k, bytes, wire, pkts, flows FROM {src} WHERE {whr} UNION ALL SELECT server, bytes, wire, pkts, flows FROM {src} WHERE {whr} AND server <> client");
            let a = args.clone();
            args.extend(a);
        }
        if rok {
            if dim == "host" {
                inner = "SELECT ip AS k, bytes, wire, pkts, flows FROM r_host WHERE ts>=? AND ts<?".into();
                args = vec![ts(q.from), ts(q.to)];
            } else if dim == "client" || dim == "server" {
                inner = "SELECT ip AS k, bytes, wire, pkts, flows FROM r_host WHERE ts>=? AND ts<? AND role=?".into();
                args = vec![ts(q.from), ts(q.to), Value::BigInt(if dim == "client" { 1 } else { 2 })];
            } else {
                inner = "SELECT val AS k, bytes, wire, pkts, flows FROM r_dim WHERE ts>=? AND ts<? AND dim=?".into();
                args = vec![ts(q.from), ts(q.to), Value::Text(rollup.into())];
            }
        }
        let clamp = |c: &str| format!("coalesce(CAST(CASE WHEN {c} > {MAXU} THEN {MAXU} ELSE {c} END AS UBIGINT),0)");
        let short = match order {
            "wire" => "w",
            "bytes" => "b",
            "pkts" => "p",
            _ => "f",
        };
        let sql = format!(
            "SELECT k, {}, {}, {}, {} FROM (SELECT k, sum(bytes) AS b, sum(wire) AS w, sum(pkts) AS p, sum(flows) AS f FROM ({inner}) GROUP BY k ORDER BY sum({order}) {direction}, k LIMIT {limit}) ORDER BY {short} {direction}, k",
            clamp("b"),
            clamp("w"),
            clamp("p"),
            clamp("f")
        );
        let rows = self.db.rows(&sql, &args)?;
        Ok(rows
            .iter()
            .map(|r| TopRow { key: db::strv(&r[0]), bytes: db::u64v(&r[1]), wire: db::u64v(&r[2]), pkts: db::u64v(&r[3]), flows: db::u64v(&r[4]) })
            .collect())
    }

    pub fn series_by_app(&self, q: &Query, k: usize) -> R<Series> {
        let step = step_for(q.span());
        let rollup = self.rollup_ok(q, false);
        let settled = settled_to(q.to, rollup);
        let bucket = q.bucket_sql(step);
        let rows = if rollup {
            self.db.rows(
                &format!("SELECT {bucket} AS b, app, {} FROM r_ts WHERE ts >= ? AND ts < ? GROUP BY 1,2", clamp_sum("wire")),
                &[ts(q.from), ts(q.to)],
            )?
        } else {
            let (whr, args) = q.where_()?;
            self.db.rows(&format!("SELECT {bucket} AS b, app, {} FROM {} WHERE {whr} GROUP BY 1,2", clamp_sum("wire"), self.source(q.from, q.to)), &args)?
        };
        let mut pts: Vec<(i64, String, f64)> = Vec::new();
        let mut tot: HashMap<String, f64> = HashMap::new();
        for r in rows {
            let t = db::tsv(&r[0]).unwrap_or(0);
            let app = db::strv(&r[1]);
            let v = db::u64v(&r[2]) as f64;
            *tot.entry(app.clone()).or_insert(0.0) += v;
            pts.push((t, app, v));
        }
        let mut names: Vec<String> = tot.keys().cloned().collect();
        names.sort_by(|a, b| tot[b].partial_cmp(&tot[a]).unwrap().then_with(|| a.cmp(b)));
        if names.len() > k {
            names.truncate(k);
            names.push("__other__".into());
        }
        let idx: HashMap<&str, usize> = names.iter().enumerate().map(|(i, n)| (n.as_str(), i)).collect();
        let start = q.local_trunc(q.from, step);
        let n = bucket_count(start, q.to, step);
        let mut se = Series { step: step / tm::SEC, names: names.clone(), ..Default::default() };
        se.settled_to = unsettled_mark(settled, q.to);
        let data_from = self.data_start();
        se.times = Vec::with_capacity(n.max(0) as usize);
        for i in 0..n {
            se.times.push(tm::milli(start + i * step));
        }
        let mut vals = vec![vec![0.0f64; n.max(0) as usize]; names.len()];
        let mut present = vec![false; n.max(0) as usize];
        for (t, app, v) in pts {
            let ti = bucket_index(t, start, step);
            if ti < 0 || ti >= n {
                continue;
            }
            let si = match idx.get(app.as_str()) {
                Some(i) => *i,
                None => idx["__other__"],
            };
            vals[si][ti as usize] += v * 8.0 / bucket_secs(start, ti, step, q.to, data_from);
            present[ti as usize] = true;
        }
        self.finish_values(&mut se, q, start, step, rollup, vals, present)?;
        Ok(se)
    }

    pub fn total_series(&self, q: &Query) -> R<Series> {
        let se = self.series_by_app(q, 1 << 30)?;
        let mut tot: Vec<Option<f64>> = vec![None; se.times.len()];
        for v in &se.values {
            for (i, x) in v.iter().enumerate() {
                if let Some(x) = x {
                    *tot[i].get_or_insert(0.0) += *x;
                }
            }
        }
        Ok(Series {
            step: se.step,
            times: se.times,
            names: vec!["total".into()],
            values: vec![tot],
            settled_to: se.settled_to,
            data_from: se.data_from,
            partial: se.partial,
            ..Default::default()
        })
    }

    pub fn totals(&self, q: &Query) -> R<Totals> {
        self.totals_inner(q, true)
    }

    pub fn sums(&self, q: &Query) -> R<Totals> {
        self.totals_inner(q, false)
    }

    fn totals_inner(&self, q: &Query, hosts: bool) -> R<Totals> {
        let mut t = Totals::default();
        let sums = format!(
            "coalesce({},0), coalesce({},0), coalesce({},0), coalesce({},0)",
            clamp_sum("bytes"),
            clamp_sum("wire"),
            clamp_sum("pkts"),
            clamp_sum("flows")
        );
        if self.rollup_ok(q, false) {
            let r = self.db.one(&format!("SELECT {sums} FROM r_ts WHERE ts >= ? AND ts < ?"), &[ts(q.from), ts(q.to)])?;
            t.bytes = db::u64v(&r[0]);
            t.wire = db::u64v(&r[1]);
            t.pkts = db::u64v(&r[2]);
            t.flows = db::u64v(&r[3]);
            if !hosts {
                return Ok(t);
            }
            let r = self.db.one(
                "SELECT count(DISTINCT ip) FILTER (WHERE internal), count(DISTINCT ip) FILTER (WHERE NOT internal) FROM r_host WHERE ts >= ? AND ts < ?",
                &[ts(q.from), ts(q.to)],
            )?;
            t.hosts = db::u64v(&r[0]);
            t.peers = db::u64v(&r[1]);
            return Ok(t);
        }
        let (whr, args) = q.where_()?;
        let src = self.source(q.from, q.to);
        let r = self.db.one(&format!("SELECT {sums}\n\t\tFROM {src} WHERE {whr}"), &args)?;
        t.bytes = db::u64v(&r[0]);
        t.wire = db::u64v(&r[1]);
        t.pkts = db::u64v(&r[2]);
        t.flows = db::u64v(&r[3]);
        if !hosts {
            return Ok(t);
        }
        let r = self.db.one(&self.host_counts(q, &whr), &args)?;
        t.hosts = db::u64v(&r[0]);
        t.peers = db::u64v(&r[1]);
        Ok(t)
    }

    fn host_counts(&self, q: &Query, whr: &str) -> String {
        format!(
            "WITH x AS NOT MATERIALIZED (SELECT client, server, cli_int, srv_int FROM {} WHERE {whr})
		SELECT (SELECT count(*) FROM (SELECT client FROM x WHERE cli_int UNION SELECT server FROM x WHERE srv_int)),
			(SELECT count(*) FROM (SELECT CASE WHEN NOT srv_int THEN server ELSE client END FROM x WHERE NOT srv_int OR NOT cli_int GROUP BY 1))",
            self.source(q.from, q.to)
        )
    }

    pub fn records(&self, q: &Query, limit: i64, offset: i64) -> R<Vec<Record>> {
        let (whr, args) = q.where_()?;
        let rows = self.db.rows(
            &format!(
                "SELECT ts, client, server, CASE WHEN client = src THEN sport ELSE dport END, svc_port, proto, app,
		wire, pkts, in_if, out_if, tcp_flags, mult FROM {} WHERE {whr} ORDER BY ts DESC, wire DESC LIMIT {limit} OFFSET {}",
                self.source(q.from, q.to),
                offset.max(0)
            ),
            &args,
        )?;
        Ok(rows
            .iter()
            .map(|r| Record {
                ts: tm::milli(db::tsv(&r[0]).unwrap_or(0)),
                client: db::strv(&r[1]),
                server: db::strv(&r[2]),
                cport: db::u64v(&r[3]) as u16,
                svc_port: db::u64v(&r[4]) as u16,
                proto: db::u64v(&r[5]) as u8,
                app: db::strv(&r[6]),
                wire: db::u64v(&r[7]),
                pkts: db::u64v(&r[8]),
                in_if: db::u64v(&r[9]) as u32,
                out_if: db::u64v(&r[10]) as u32,
                flags: db::u64v(&r[11]) as u8,
                mult: db::f32v(&r[12]),
            })
            .collect())
    }

    /// The interface most of the traffic in q went in or out through, as
    /// "exporter/ifindex".
    pub fn busiest_iface(&self, q: &Query) -> R<String> {
        let (whr, args) = q.where_()?;
        let src = self.source(q.from, q.to);
        let mut a = args.clone();
        a.extend(args);
        let r = self.db.row(
            &format!(
                "SELECT exporter, i FROM (
			SELECT exporter, in_if AS i, wire FROM {src} WHERE {whr} AND in_if NOT IN (0, {l})
			UNION ALL SELECT exporter, out_if, wire FROM {src} WHERE {whr} AND out_if NOT IN (0, {l}))
		GROUP BY 1, 2 ORDER BY {} DESC LIMIT 1",
                clamp_sum("wire"),
                l = LOCAL_IF
            ),
            &a,
        )?;
        Ok(match r {
            None => String::new(),
            Some(r) => format!("{}/{}", db::strv(&r[0]), db::u64v(&r[1])),
        })
    }
}
