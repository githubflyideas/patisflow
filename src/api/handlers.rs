//! The data calls: overview, rankings, series, records, sources, status.

use super::{api_error, fail, write_json, Ctx, Server};
use crate::collector::{IfaceCheck, SourceInfo};
use crate::goquote::atoi;
use crate::http::{Query as UrlQuery, Request, Response};
use crate::jsonx::num;
use crate::store::query::{Filter, Query};
use crate::tm;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::time::{Instant, SystemTime};

fn range(key: &str) -> Option<i64> {
    let m = tm::MIN;
    Some(match key {
        "5m" => 5 * m,
        "15m" => 15 * m,
        "30m" => 30 * m,
        "1h" => 60 * m,
        "2h" => 2 * tm::HOUR,
        "4h" => 4 * tm::HOUR,
        "6h" => 6 * tm::HOUR,
        "8h" => 8 * tm::HOUR,
        "12h" => 12 * tm::HOUR,
        "18h" => 18 * tm::HOUR,
        "1d" | "24h" => tm::DAY,
        "2d" | "48h" => 2 * tm::DAY,
        "3d" => 3 * tm::DAY,
        "4d" => 4 * tm::DAY,
        "5d" => 5 * tm::DAY,
        _ => return None,
    })
}

/// historyWindow: the period a request asks for, within the last 8 days.
pub fn history_window(v: &UrlQuery, now: i64) -> Result<(i64, i64), String> {
    let now = tm::trunc(now, 1000);
    let max = crate::store::retention::DETAIL_DAYS * tm::DAY;
    let mut to = now;
    let from;
    if v.has("range") && range(&v.get("range")).is_none() {
        return Err("unsupported range; maximum is 5d".into());
    }
    if v.has("from") || v.has("to") {
        let (f, t) = (atoi(&v.get("from")), atoi(&v.get("to")));
        match (f, t) {
            (Some(fm), Some(tmv)) if tmv > fm => {
                from = fm.saturating_mul(1000);
                to = tmv.saturating_mul(1000);
            }
            _ => return Err("bad from/to".into()),
        }
    } else {
        let mut key = v.get("range");
        if key.is_empty() {
            key = "1h".into();
        }
        let d = range(&key).ok_or("unsupported range; maximum is 5d")?;
        from = now - d;
    }
    if from < now - max || to > now || to.saturating_sub(from) > max {
        return Err("history must be within the last 8 days".into());
    }
    Ok((from, to))
}

fn zone_offset(s: &str) -> i64 {
    match atoi(s) {
        Some(m) if (-14 * 60..=14 * 60).contains(&m) => m * tm::MIN,
        _ => 0,
    }
}

fn go_json_err(e: &serde_json::Error) -> String {
    use serde_json::error::Category;
    match e.classify() {
        Category::Eof => "unexpected end of JSON input".into(),
        Category::Data => "json: cannot unmarshal into Go value of type []store.Filter".into(),
        _ => {
            let s = e.to_string();
            match s.find(" at line ") {
                Some(i) => format!("invalid character: {}", &s[..i]),
                None => s,
            }
        }
    }
}

/// json.Unmarshal of the f parameter into []store.Filter.
fn parse_filters(f: &str) -> Result<Vec<Filter>, String> {
    let v: Value = serde_json::from_str(f).map_err(|e| go_json_err(&e))?;
    let arr = match v {
        Value::Null => return Ok(Vec::new()),
        Value::Array(a) => a,
        _ => return Err("json: cannot unmarshal into Go value of type []store.Filter".into()),
    };
    let mut out = Vec::new();
    for el in arr {
        let mut flt = Filter::default();
        match &el {
            Value::Null => {}
            Value::Object(_) => {
                let ty = |n: &str, t: &str| format!("json: cannot unmarshal into Go struct field Filter.{} of type {}", n, t);
                flt.field = crate::jsonx::str_field(&el, "f").map_err(|_| ty("f", "string"))?;
                flt.neg = crate::jsonx::bool_field(&el, "neg").map_err(|_| ty("neg", "bool"))?;
                flt.value = crate::jsonx::str_field(&el, "v").map_err(|_| ty("v", "string"))?;
            }
            _ => return Err("json: cannot unmarshal into Go value of type store.Filter".into()),
        }
        out.push(flt);
    }
    Ok(out)
}

pub fn parse_query(r: &Request) -> Result<Query, String> {
    let v = r.query();
    let (from, to) = history_window(&v, tm::now())?;
    let mut q = Query { from, to, ..Default::default() };
    let f = v.get("f");
    if !f.is_empty() {
        q.filters = parse_filters(&f).map_err(|e| format!("bad filters: {}", e))?;
        if q.filters.len() > 20 {
            return Err("too many filters".into());
        }
    }
    crate::store::query::validate_filters_public(&q.filters)?;
    q.include_dup = v.get("dup") == "1";
    q.zone_offset = zone_offset(&v.get("tz"));
    Ok(q)
}

fn limit_param(r: &Request, def: i64) -> i64 {
    match atoi(&r.query().get("limit")) {
        Some(n) if n > 0 => n.min(1000),
        _ => def,
    }
}

fn series_json_nil(se: &crate::store::query::Series) -> Value {
    let mut v = se.json();
    if let Value::Object(m) = &mut v {
        if se.names.is_empty() && se.names.capacity() == 0 {
            m.insert("names".into(), Value::Null);
        }
        if se.values.is_empty() && se.values.capacity() == 0 {
            m.insert("values".into(), Value::Null);
        }
    }
    v
}

fn source_json(si: &SourceInfo) -> Map<String, Value> {
    let t = |x: Option<SystemTime>| Value::String(crate::timefmt::json(x.unwrap_or_else(crate::timefmt::zero)));
    let mut m = Map::new();
    m.insert("exporter".into(), si.exporter.clone().into());
    m.insert("agent_address".into(), si.agent_address.clone().into());
    m.insert("proto".into(), si.proto.clone().into());
    m.insert("domain".into(), si.domain.into());
    m.insert("packets".into(), si.packets.into());
    m.insert("records".into(), si.records.into());
    m.insert("lost_pct".into(), num(si.lost_pct));
    m.insert("lost_records".into(), si.lost_records.into());
    m.insert("transit_pct".into(), num(si.transit_pct));
    m.insert("drop_pct".into(), num(si.drop_pct));
    m.insert("sampling".into(), si.sampling.clone().into());
    m.insert("sampling_state".into(), si.sampling_state.clone().into());
    if si.effective != 0.0 {
        m.insert("effective".into(), num(si.effective));
    }
    m.insert("pending".into(), 0.into());
    m.insert("no_template".into(), 0.into());
    m.insert("templates".into(), 0.into());
    m.insert("counters".into(), si.counters.into());
    m.insert("decode_errors".into(), si.decode_errors.into());
    m.insert("last_seen".into(), t(si.last_seen));
    m.insert("first_seen".into(), t(si.first_seen));
    m.insert("clock_skew_ns".into(), 0.into());
    m
}

fn src_key(si: &SourceInfo) -> String {
    format!("{}|{}|{}", si.exporter, si.proto, si.domain)
}

fn since(t: Option<SystemTime>) -> f64 {
    match t {
        Some(t) => crate::timefmt::sub(SystemTime::now(), t),
        None => crate::timefmt::sub(SystemTime::now(), crate::timefmt::zero()),
    }
}

fn counters_agree(ifs: &[IfaceCheck]) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut bad = HashSet::new();
    for ic in ifs {
        for d in [(ic.est_in_bps, ic.dev_in_bps), (ic.est_out_bps, ic.dev_out_bps)] {
            if d.1 < 1e6 {
                continue;
            }
            let r = d.0 / d.1;
            if !(0.85..=1.15).contains(&r) {
                bad.insert(ic.exporter.clone());
            } else {
                out.insert(ic.exporter.clone());
            }
        }
    }
    for e in bad {
        out.remove(&e);
    }
    out
}

fn statfs_free(dir: &str) -> u64 {
    let Ok(c) = std::ffi::CString::new(dir) else { return 0 };
    unsafe {
        let mut st: libc::statfs = std::mem::zeroed();
        if libc::statfs(c.as_ptr(), &mut st) != 0 {
            return 0;
        }
        st.f_bavail as u64 * st.f_bsize as u64
    }
}

fn zero_ms(us: i64) -> i64 {
    if us == tm::ZERO || us == 0 {
        0
    } else {
        tm::milli(us)
    }
}

impl Server {
    pub(super) fn sample_sources(&self, now: Instant) {
        let srcs = self.col.sources();
        let mut st = self.mu.lock().unwrap();
        let dt = st.src.at.map(|a| now.duration_since(a).as_secs_f64()).unwrap_or(f64::INFINITY);
        for si in &srcs {
            let k = src_key(si);
            if let Some(&last) = st.src.last.get(&k) {
                if dt > 0.5 {
                    let mut r = si.records.wrapping_sub(last) as f64 / dt;
                    if let Some(&old) = st.src.ps.get(&k) {
                        r = old * 0.6 + r * 0.4;
                    }
                    st.src.ps.insert(k.clone(), r);
                }
            }
            st.src.last.insert(k, si.records);
        }
        st.src.at = Some(now);
    }

    pub(super) fn drop_src_rates(&self, prefix: &str) {
        let mut st = self.mu.lock().unwrap();
        st.src.last.retain(|k, _| !k.starts_with(prefix));
        st.src.ps.retain(|k, _| !k.starts_with(prefix));
    }

    pub(super) fn overview(&self, r: &Request, _c: &Ctx) -> Response {
        let q = match parse_query(r) {
            Ok(q) => q,
            Err(e) => return fail(&e),
        };
        let mut out = Map::new();
        out.insert("from".into(), tm::milli(q.from).into());
        out.insert("to".into(), tm::milli(q.to).into());
        let tot = match self.store.sums(&q) {
            Ok(t) => t,
            Err(e) => return fail(&e),
        };
        out.insert("totals".into(), tot.json());
        let mut now_q = q.clone();
        now_q.to = tm::trunc(tm::now(), tm::MIN);
        now_q.from = now_q.to - 5 * tm::MIN;
        if let Ok(nt) = self.store.sums(&now_q) {
            out.insert("now_bps".into(), num(nt.wire as f64 * 8.0 / 300.0));
        }
        let se = match self.store.series_by_app(&q, 8) {
            Ok(s) => s,
            Err(e) => return fail(&e),
        };
        out.insert("series".into(), series_json_nil(&se));
        out.insert("partial".into(), se.partial.into());
        let dir = r.query().get("dir");
        match dir.as_str() {
            "" | "in" | "out" => {}
            _ => return api_error(400, "bad_dir"),
        }
        if dir == "in" || dir == "out" {
            let mut ifk = self.col.sampled_ifaces().join(",");
            if ifk.is_empty() {
                ifk = match self.store.busiest_iface(&q) {
                    Ok(s) => s,
                    Err(e) => return fail(&e),
                };
            }
            out.insert("dir_iface".into(), ifk.clone().into());
            let ds_json = if !ifk.is_empty() {
                let mut qd = q.clone();
                qd.include_dup = true;
                qd.filters.push(Filter { field: if dir == "in" { "iface_in".into() } else { "iface_out".into() }, neg: false, value: ifk.clone() });
                match self.store.series_by_app(&qd, 8) {
                    Ok(s) => series_json_nil(&s),
                    Err(e) => return fail(&e),
                }
            } else {
                let ds = crate::store::query::Series { times: se.times.clone(), step: se.step, settled_to: se.settled_to, data_from: se.data_from, ..Default::default() };
                series_json_nil(&ds)
            };
            out.insert("dir_series".into(), ds_json);
        }
        let (mut peak, mut peak_at) = (0.0f64, 0i64);
        for i in 0..se.times.len() {
            let mut sum = 0.0;
            for v in &se.values {
                if let Some(Some(x)) = v.get(i) {
                    sum += *x;
                }
            }
            if sum > peak {
                peak = sum;
                peak_at = se.times[i];
            }
        }
        out.insert("peak_bps".into(), num(peak));
        out.insert("peak_at".into(), peak_at.into());
        write_json(200, &Value::Object(out))
    }

    pub(super) fn topn(&self, r: &Request, _c: &Ctx) -> Response {
        let mut q = match parse_query(r) {
            Ok(q) => q,
            Err(e) => return fail(&e),
        };
        let v = r.query();
        let dim = v.get("dim");
        let mut by = v.get("by");
        if by.is_empty() {
            by = "wire".into();
        }
        let d = q.to - q.from;
        if d > crate::store::retention::RECORD_DAYS * tm::DAY {
            q.to = tm::trunc(q.to, tm::HOUR) + tm::HOUR;
            let h = tm::HOUR;
            let rounded = (d + h / 2) / h * h;
            q.from = q.to - rounded;
        }
        let rows = match self.store.top_n_by(&q, &dim, limit_param(r, 66), &by, v.get("asc") == "1") {
            Ok(r) => r,
            Err(e) => return fail(&e),
        };
        let partial = match self.store.partial(&q) {
            Ok(p) => p,
            Err(e) => return fail(&e),
        };
        write_json(200, &json!({"dim": dim, "rows": rows.iter().map(|r| r.json()).collect::<Vec<_>>(), "partial": partial}))
    }

    pub(super) fn sources(&self, _r: &Request, _c: &Ctx) -> Response {
        let now = SystemTime::now();
        let srcs = self.col.sources();
        let ifaces = self.col.iface_checks(now);
        let agrees = counters_agree(&ifaces);
        let rec_ps: HashMap<String, f64> = {
            let st = self.mu.lock().unwrap();
            srcs.iter().map(|si| (src_key(si), st.src.ps.get(&src_key(si)).copied().unwrap_or(0.0))).collect()
        };
        let mut active = HashSet::new();
        for si in &srcs {
            if since(si.last_seen) < 120.0 {
                active.insert(si.exporter.clone());
            }
        }
        let bl = self.col.block.lock().unwrap().clone().map(|b| b.list()).unwrap_or_default();
        let on: HashSet<String> = bl.iter().map(|b| b.address.clone()).collect();
        let mut out = Vec::new();
        let mut stale = Vec::new();
        for si in &srcs {
            let mut status = "ok";
            let mut issues: Vec<&str> = Vec::new();
            let mut issue = |level: &'static str, code: &'static str| {
                issues.push(code);
                if level == "bad" || status == "ok" {
                    status = level;
                }
            };
            let age = since(si.last_seen);
            if age > 120.0 {
                issue("bad", "silent");
            }
            match si.sampling_state.as_str() {
                "waiting" => issue("warn", "waiting_sampling"),
                "assumed1" => issue("warn", "assumed_unsampled"),
                _ => {}
            }
            if si.transit_pct >= 1.0 && !agrees.contains(&si.exporter) {
                issue("warn", "loss");
            }
            if si.drop_pct >= 1.0 {
                issue("warn", "agent_drops");
            }
            if si.decode_errors > 0 && si.decode_errors.saturating_mul(100) > si.packets {
                issue("warn", "decode_errors");
            }
            if age > 3600.0 && active.contains(&si.exporter) {
                let mut m = Map::new();
                m.insert("exporter".into(), si.exporter.clone().into());
                m.insert("proto".into(), si.proto.clone().into());
                m.insert("domain".into(), si.domain.into());
                m.insert("last_seen".into(), crate::timefmt::json(si.last_seen.unwrap_or_else(crate::timefmt::zero)).into());
                if on.contains(&si.exporter) {
                    m.insert("blocked".into(), true.into());
                }
                stale.push(Value::Object(m));
                continue;
            }
            let mut m = source_json(si);
            m.insert("status".into(), status.into());
            m.insert("issues".into(), json!(issues));
            m.insert("rec_per_sec".into(), num(rec_ps.get(&src_key(si)).copied().unwrap_or(0.0)));
            if on.contains(&si.exporter) {
                m.insert("blocked".into(), true.into());
            }
            out.push(Value::Object(m));
        }
        let ls: Vec<Value> = self
            .col
            .listeners
            .lock()
            .unwrap()
            .iter()
            .map(|l| {
                json!({"addr": l.local_addr(), "proto": l.proto, "packets": l.packets.load(Ordering::Relaxed), "undecoded": l.undecoded.load(Ordering::Relaxed),
                "dropped": l.dropped.load(Ordering::Relaxed), "panics": l.panics.load(Ordering::Relaxed), "rcvbuf": l.rcv_buf})
            })
            .collect();
        write_json(
            200,
            &json!({"sources": out, "listeners": ls, "stale": stale, "stream": self.col.stream_status().json(),
                "ifaces": ifaces.iter().map(|i| i.json()).collect::<Vec<_>>(),
                "state_limited": self.col.state_limited.load(Ordering::Relaxed), "blocked": bl.iter().map(|b| b.json()).collect::<Vec<_>>()}),
        )
    }

    fn waiting(&self, srcs: &[SourceInfo]) -> Value {
        if srcs.is_empty() {
            return json!({"reason": "nothing"});
        }
        let settle = crate::store::query::settle();
        if settle > 0 {
            return json!({"reason": "settling", "seconds": settle / tm::SEC});
        }
        json!({})
    }

    pub(super) fn status(&self, _r: &Request, _c: &Ctx) -> Response {
        let u = self.store.usage();
        let (rec, rows) = {
            let r = self.rates.lock().unwrap();
            (r.rec_per_sec, r.row_rate)
        };
        let free = statfs_free(&self.data_dir);
        let mut need: i64 = -1;
        if u.oldest != tm::ZERO && u.oldest != 0 {
            let age = (tm::now() - u.oldest) as f64 / tm::HOUR as f64 / 24.0;
            if age >= 1.0 && u.disk_bytes > 0 {
                need = (u.disk_bytes as f64 / age * self.store.retention_days() as f64) as i64;
            }
        }
        let (guard_cut, disk_short) = self.store.guard_cut_state();
        let srcs = self.col.sources();
        let mut warn = 0;
        for si in &srcs {
            if si.sampling_state == "waiting" || si.lost_pct >= 1.0 || since(si.last_seen) > 120.0 {
                warn += 1;
            }
        }
        let stream = self.col.stream_status();
        if stream.silent {
            warn += 1;
        }
        let p = &self.pipe;
        let listen: Vec<Value> = self.listen.iter().map(|l| json!({"name": l.name, "port": l.port})).collect();
        let tls = match &self.cert {
            None => Value::Null,
            Some(c) => json!({"self_signed": c.self_signed, "names": c.names, "fingerprint": c.fingerprint, "expires": tm::fmt(c.not_after_unix * tm::SEC, "%Y-%m-%d")}),
        };
        let v = json!({
            "version": self.version, "build": self.build_kind, "tls": tls, "now": crate::timefmt::unix_milli(SystemTime::now()),
            "settle_s": num(crate::store::query::settle() as f64 / tm::SEC as f64), "demo": self.demo, "uptime": self.started.elapsed().as_secs() as i64,
            "records_per_sec": num(rec), "rows_per_sec": num(rows), "dropped": p.dropped.load(Ordering::Relaxed), "dup_rows": p.dup_rows.load(Ordering::Relaxed),
            "dedup_full": p.dedup_full.load(Ordering::Relaxed), "counter_samples": p.counter_samples.load(Ordering::Relaxed),
            "dropped_counters": p.dropped_counters.load(Ordering::Relaxed), "history_days": self.store.summary_days(),
            "write_errors": p.write_errs.load(Ordering::Relaxed), "implausible": p.implausible.load(Ordering::Relaxed), "last_error": p.last_error(),
            "disk_bytes": u.disk_bytes, "disk_free": free, "disk_need": need, "retention_days": self.store.retention_days(), "oldest": tm::milli(u.oldest),
            "guard_cut": zero_ms(guard_cut), "disk_short": disk_short, "summary_guard_cut": zero_ms(self.store.summary_guard_cut()),
            "summary_folded": self.store.summary_folded(), "hot_rows": u.hot_rows, "segments": u.segments, "segment_rows": u.segment_rows,
            "dns_upstream": self.dns.upstream(), "dns_queries": self.dns.queries.load(Ordering::Relaxed),
            "waiting": self.waiting(&srcs), "source_warnings": warn, "skewed": self.col.skewed.load(Ordering::Relaxed),
            "state_limited": self.col.state_limited.load(Ordering::Relaxed), "go": env!("RUSTC_VERSION"),
            "sources": srcs.len(), "listen": listen, "addrs": crate::netif::local_ips(), "stream": stream.json(),
        });
        write_json(200, &v)
    }

    pub(super) fn resolve(&self, r: &Request, _c: &Ctx) -> Response {
        let limit = 64 << 10;
        if r.body.len() > limit {
            // a value cut off by the limit fails as the MaxBytesReader does
            if crate::jsonx::decode_first(&r.body[..limit]).is_err() {
                return api_error(400, "bad_json");
            }
        }
        let v = match super::decode_body(r, limit) {
            Ok(v) => v,
            Err(_) => return api_error(400, "bad_json"),
        };
        if crate::jsonx::want_object(&v).is_err() {
            return api_error(400, "bad_json");
        }
        let mut ips: Vec<String> = Vec::new();
        match crate::jsonx::field(&v, "ips") {
            None | Some(Value::Null) => {}
            Some(Value::Array(a)) => {
                for x in a {
                    match x {
                        Value::String(s) => ips.push(s.clone()),
                        Value::Null => ips.push(String::new()),
                        _ => return api_error(400, "bad_json"),
                    }
                }
            }
            Some(_) => return api_error(400, "bad_json"),
        }
        ips.truncate(500);
        let ask: Vec<String> = ips.into_iter().filter(|ip| crate::netaddr::parse_addr(ip).is_some()).collect();
        let found = self.dns.lookup(&ask, std::time::Duration::from_millis(800));
        let m: Map<String, Value> = found.into_iter().map(|(k, v)| (k, Value::String(v))).collect();
        write_json(200, &Value::Object(m))
    }

    pub(super) fn series(&self, r: &Request, _c: &Ctx) -> Response {
        let q = match parse_query(r) {
            Ok(q) => q,
            Err(e) => return fail(&e),
        };
        let v = r.query();
        let mut measure = v.get("measure");
        if measure.is_empty() {
            measure = "wire".into();
        }
        let top = atoi(&v.get("top")).unwrap_or(0);
        match self.store.series_by(&q, &v.get("by"), &measure, top) {
            Ok(se) => write_json(200, &series_json_nil(&se)),
            Err(e) => fail(&e),
        }
    }

    pub(super) fn history(&self, _r: &Request, _c: &Ctx) -> Response {
        match self.store.history(tm::now(), 8) {
            Ok(h) => write_json(200, &h.json()),
            Err(e) => fail(&e),
        }
    }

    pub(super) fn records(&self, r: &Request, _c: &Ctx) -> Response {
        let mut q = match parse_query(r) {
            Ok(q) => q,
            Err(e) => return fail(&e),
        };
        if q.to - q.from > tm::DAY {
            q.from = q.to - tm::DAY;
        }
        let limit = limit_param(r, 100).min(500);
        let offset = atoi(&r.query().get("offset")).unwrap_or(0).clamp(0, 100000);
        let mut rows = match self.store.records(&q, limit + 1, offset) {
            Ok(r) => r,
            Err(e) => return fail(&e),
        };
        let more = rows.len() as i64 > limit;
        if more {
            rows.truncate(limit as usize);
        }
        let t = |us: i64| crate::timefmt::json_utc(tm::to_sys(us));
        write_json(200, &json!({"rows": rows.iter().map(|r| r.json()).collect::<Vec<_>>(), "from": t(q.from), "to": t(q.to), "limit": limit, "offset": offset, "more": more}))
    }

    pub(super) fn cert_download(&self, _r: &Request) -> Response {
        let Some(c) = &self.cert else { return api_error(404, "not_found") };
        if c.cert_path.is_empty() {
            return api_error(404, "not_found");
        }
        let Ok(b) = std::fs::read(&c.cert_path) else { return api_error(404, "not_found") };
        let mut out = Vec::new();
        for item in rustls_pemfile::read_all(&mut &b[..]) {
            match item {
                Ok(rustls_pemfile::Item::X509Certificate(der)) => out.extend_from_slice(&pem_encode("CERTIFICATE", der.as_ref())),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        if out.is_empty() {
            return api_error(404, "not_found");
        }
        let mut resp = Response::new(200);
        resp.set("Content-Type", "application/x-pem-file");
        resp.set("Content-Disposition", "attachment; filename=\"vyos-sflow.crt\"");
        resp.body = out;
        resp
    }
}

pub fn pem_encode(kind: &str, der: &[u8]) -> Vec<u8> {
    use base64::Engine;
    let b = base64::engine::general_purpose::STANDARD.encode(der);
    let mut s = format!("-----BEGIN {}-----\n", kind);
    for chunk in b.as_bytes().chunks(64) {
        s.push_str(std::str::from_utf8(chunk).unwrap());
        s.push('\n');
    }
    s.push_str(&format!("-----END {}-----\n", kind));
    s.into_bytes()
}
