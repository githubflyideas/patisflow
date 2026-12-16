//! A measure over time split by a dimension.

use super::db::{self, ts, Q, R};
use super::query::{bucket_count, bucket_index, bucket_secs, settled_to, step_for, unsettled_mark, Query, Series};
use super::Store;
use crate::tm;
use std::collections::HashMap;

const MAXU: &str = "18446744073709551615::HUGEINT";

fn rollup_sql(by: &str, b: &str) -> Option<String> {
    let w = format!("CAST(CASE WHEN sum(wire) > {MAXU} THEN {MAXU} ELSE sum(wire) END AS UBIGINT)");
    let p = format!("CAST(CASE WHEN sum(pkts) > {MAXU} THEN {MAXU} ELSE sum(pkts) END AS UBIGINT)");
    match by {
        "app" => Some(format!("SELECT {b},app,{w},{p} FROM r_ts WHERE ts>=? AND ts<? GROUP BY 1,2")),
        "proto" => Some(format!("SELECT {b},val,{w},{p} FROM r_dim WHERE ts>=? AND ts<? AND dim='proto' GROUP BY 1,2")),
        _ => None,
    }
}

impl Store {
    pub fn series_by(&self, q: &Query, by: &str, measure: &str, mut k: i64) -> R<Series> {
        let (key, hourly) = match by {
            "host" => ("unnest(list_distinct([client, server]))", false),
            "app" => ("app", false),
            "proto" => ("CAST(proto AS VARCHAR)", true),
            _ => return Err(format!("unknown series {}", crate::goquote::q(by))),
        };
        if measure != "wire" && measure != "pkts" {
            return Err(format!("unknown measure {}", crate::goquote::q(measure)));
        }
        if k <= 0 || k > 20 {
            k = 8;
        }
        let has_rollup = by != "host";
        let rollup = has_rollup && self.rollup_ok(q, by == "host");
        let mut step = step_for(q.to - q.from);
        if rollup && hourly && step < tm::HOUR {
            step = tm::HOUR;
        }
        let settled = settled_to(q.to, rollup);
        let bucket = q.bucket_sql(step);
        let (inner, args) = if rollup {
            (rollup_sql(by, &bucket).unwrap(), vec![ts(q.from), ts(q.to)])
        } else {
            let (whr, wargs) = q.where_()?;
            let src = self.source(q.from, q.to);
            if by == "host" {
                let mut a = wargs.clone();
                a.extend(wargs);
                (
                    format!("SELECT {bucket}, client, wire, pkts FROM {src} WHERE {whr} UNION ALL SELECT {bucket}, server, wire, pkts FROM {src} WHERE {whr} AND server <> client"),
                    a,
                )
            } else {
                (format!("SELECT {bucket}, {key}, wire, pkts FROM {src} WHERE {whr} AND true"), wargs)
            }
        };
        let m = if measure == "pkts" { "p" } else { "w" };
        let sql = format!(
            "WITH b AS NOT MATERIALIZED (SELECT * FROM ({inner}) AS x(t, k, w, p)),
			top AS (SELECT k FROM b GROUP BY k ORDER BY sum({m}) DESC LIMIT {k})
		SELECT t, CASE WHEN k IN (SELECT k FROM top) THEN k ELSE '__other__' END AS kk, CAST(sum({m}) AS DOUBLE), (SELECT approx_count_distinct(k) FROM b)
		FROM b GROUP BY 1,2"
        );
        let rows = self.db.rows(&sql, &args)?;
        let mut pts: Vec<(i64, String, f64)> = Vec::new();
        let mut tot: HashMap<String, f64> = HashMap::new();
        let mut distinct = 0i64;
        for r in rows {
            let t = db::tsv(&r[0]).unwrap_or(0);
            let kk = db::strv(&r[1]);
            let v = db::f64v(&r[2]);
            distinct = db::i64v(&r[3]);
            *tot.entry(kk.clone()).or_insert(0.0) += v;
            pts.push((t, kk, v));
        }
        let mut names: Vec<String> = tot.keys().filter(|n| *n != "__other__").cloned().collect();
        names.sort_by(|a, b| tot[b].partial_cmp(&tot[a]).unwrap().then_with(|| a.cmp(b)));
        if tot.contains_key("__other__") {
            names.push("__other__".into());
        }
        let idx: HashMap<String, usize> = names.iter().enumerate().map(|(i, n)| (n.clone(), i)).collect();
        let start = q.local_trunc(q.from, step);
        let n = bucket_count(start, q.to, step);
        let mut se = Series { step: step / tm::SEC, names: names.clone(), distinct, ..Default::default() };
        se.settled_to = unsettled_mark(settled, q.to);
        let data_from = self.data_start();
        se.totals = names.iter().map(|nm| tot[nm]).collect();
        se.times = Vec::with_capacity(n.max(0) as usize);
        for i in 0..n {
            se.times.push(tm::milli(start + i * step));
        }
        let nn = n.max(0) as usize;
        let mut vals = vec![vec![0.0f64; nn]; names.len()];
        let mut present = vec![false; nn];
        let f = if measure == "pkts" { 1.0 } else { 8.0 };
        for (t, kk, v) in pts {
            let ti = bucket_index(t, start, step);
            if ti < 0 || ti >= n {
                continue;
            }
            vals[idx[&kk]][ti as usize] += v * f / bucket_secs(start, ti, step, q.to, data_from);
            present[ti as usize] = true;
        }
        self.finish_values(&mut se, q, start, step, rollup, vals, present)?;
        Ok(se)
    }
}
