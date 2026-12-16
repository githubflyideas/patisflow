//! The long history: wire bytes per UTC hour and application.

use super::db::{self, ts, Q, R};
use super::exporter::in_unsummarised;
use super::{tx, Store};
use crate::logf;
use crate::tm;
use duckdb::Connection;
use std::collections::HashMap;

pub(crate) const HISTORY_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS r_hour (ts TIMESTAMP, app VARCHAR, wire UBIGINT, exporter VARCHAR DEFAULT '')";
const HISTORY_KEEP: i64 = 125 * tm::DAY;
const HISTORY_REWRITE: i64 = tm::DAY;
pub const HISTORY_HOURS: usize = 120 * 24;

pub struct History {
    pub step: i64,
    pub times: Vec<i64>,
    pub names: Vec<String>,
    pub values: Vec<Vec<Option<f64>>>,
}

impl History {
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "step": self.step,
            "times": self.times,
            "names": self.names,
            "values": self.values.iter().map(|s| s.iter().map(|v| v.map(crate::jsonx::num).unwrap_or(serde_json::Value::Null)).collect::<Vec<_>>()).collect::<Vec<_>>(),
        })
    }
}

impl Store {
    fn rollup_history(&self, conn: &Connection, now: i64, roll_cut: i64) -> R<()> {
        let mut safe = tm::trunc(roll_cut, tm::HOUR);
        if safe < roll_cut {
            safe += tm::HOUR;
        }
        let mut from = tm::trunc(now - HISTORY_REWRITE, tm::HOUR);
        let newest = db::tsv(&conn.one("SELECT max(ts) FROM r_hour", &[])?[0]);
        match newest {
            None => from = safe,
            Some(n) if n < from => from = n,
            _ => {}
        }
        if from < safe {
            from = safe;
        }
        let cut = self.summary_guard_cut();
        if from < cut {
            from = cut;
        }
        tx(conn, |c| {
            c.exec("DELETE FROM r_hour WHERE ts >= ?", &[ts(from)])?;
            c.exec(
                "INSERT INTO r_hour
		SELECT date_trunc('hour', ts), app,
		       CAST(CASE WHEN sum(wire) > 18446744073709551615::HUGEINT THEN 18446744073709551615::HUGEINT ELSE sum(wire) END AS UBIGINT),
		       coalesce(exporter, '')
		FROM r_ts WHERE ts >= ? AND ts < ? GROUP BY 1, 2, 4",
                &[ts(from), ts(now)],
            )?;
            c.exec("DELETE FROM r_hour WHERE ts < ?", &[ts(now - HISTORY_KEEP)])?;
            Ok(())
        })
    }

    pub(crate) fn log_history(&self, conn: &Connection, now: i64, roll_cut: i64) {
        if let Err(e) = self.rollup_history(conn, now, roll_cut) {
            logf!("store: history: {}", e);
        }
    }

    pub fn history(&self, now: i64, k: usize) -> R<History> {
        if k == 0 || k > 20 {
            return Err(format!("bad top {k}"));
        }
        let to = tm::trunc(now, tm::HOUR);
        let mut from = to - HISTORY_HOURS as i64 * tm::HOUR;
        let mut h = History { step: 3600, times: (0..HISTORY_HOURS).map(|i| tm::milli(from + i as i64 * tm::HOUR)).collect(), names: vec![], values: vec![] };
        let first = db::tsv(&self.db.one("SELECT min(ts) FROM r_hour", &[])?[0]);
        let first = match first {
            None => return Ok(h),
            Some(f) => f,
        };
        if first + tm::HOUR > from {
            from = first + tm::HOUR;
        }
        let windows = self.unsummarised_windows();
        let rows = self.db.rows("SELECT ts, app, wire FROM r_hour WHERE ts >= ? AND ts < ?", &[ts(from), ts(to)])?;
        let start = h.times[0];
        let mut pts: Vec<(usize, String, f64)> = Vec::new();
        let mut tot: HashMap<String, f64> = HashMap::new();
        for r in rows {
            let t = db::tsv(&r[0]).unwrap_or(0);
            let i = (tm::milli(t) - start) / 3_600_000;
            if i < 0 || i as usize >= HISTORY_HOURS {
                continue;
            }
            if in_unsummarised(t, &windows) {
                continue;
            }
            let app = db::strv(&r[1]);
            let w = db::u64v(&r[2]) as f64;
            *tot.entry(app.clone()).or_insert(0.0) += w;
            pts.push((i as usize, app, w));
        }
        if pts.is_empty() {
            return Ok(h);
        }
        let mut apps: Vec<&String> = tot.keys().collect();
        apps.sort_by(|a, b| tot[*b].partial_cmp(&tot[*a]).unwrap().then_with(|| a.cmp(b)));
        let mut idx: HashMap<String, usize> = HashMap::new();
        for (i, a) in apps.iter().enumerate() {
            if i < k {
                idx.insert((*a).clone(), i);
                h.names.push((*a).clone());
            } else {
                idx.insert((*a).clone(), k);
            }
        }
        if apps.len() > k {
            h.names.push("__other__".into());
        }
        h.values = vec![vec![None; HISTORY_HOURS]; h.names.len()];
        for (i, app, w) in pts {
            if h.values[0][i].is_none() {
                for s in h.values.iter_mut() {
                    s[i] = Some(0.0);
                }
            }
            let si = idx[&app];
            *h.values[si][i].as_mut().unwrap() += w;
        }
        Ok(h)
    }
}
