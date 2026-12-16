//! Deleting one device's data, and the devices with stored traffic.

use super::db::{self, ts, Q, R};
use super::purge::PurgeSize;
use super::{sql_path, tx, Segment, Store};
use crate::tm;
use duckdb::types::Value;
use duckdb::Connection;
use std::path::Path;

const UNSUMMARISED_KEY: &str = "unsummarised";
const DUP_KEY: &str = "ts, src, dst, sport, dport, proto";

fn promote_dup() -> String {
    format!("CASE WHEN dup AND NOT bool_or(NOT dup) OVER k AND row_number() OVER (PARTITION BY {DUP_KEY} ORDER BY exporter) = 1 THEN false ELSE dup END")
}

fn clamp_col(col: &str) -> String {
    format!("CAST(CASE WHEN sum({col}) > 18446744073709551615::HUGEINT THEN 18446744073709551615::HUGEINT ELSE sum({col}) END AS UBIGINT)")
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TimeWindow {
    pub from: i64,
    pub to: i64,
}

/// One device with stored traffic.
#[derive(Clone, Debug)]
pub struct StoredExporter {
    pub exporter: String,
    pub exporter_address: String,
    pub rows: i64,
    pub wire: u64,
    pub last: i64,
}

impl StoredExporter {
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "exporter": self.exporter,
            "exporter_address": self.exporter_address,
            "rows": self.rows,
            "wire": self.wire,
            "last": crate::timefmt::json_utc(tm::to_sys(self.last)), // the driver gives UTC times
        })
    }
}

fn merge_windows(mut w: Vec<TimeWindow>) -> Vec<TimeWindow> {
    if w.is_empty() {
        return w;
    }
    w.sort_by_key(|x| x.from);
    let mut out = vec![w[0]];
    for x in &w[1..] {
        let last = out.last_mut().unwrap();
        if x.from <= last.to {
            if x.to > last.to {
                last.to = x.to;
            }
            continue;
        }
        out.push(*x);
    }
    out
}

pub(crate) fn in_unsummarised(t: i64, windows: &[TimeWindow]) -> bool {
    windows.iter().any(|w| t >= w.from && t < w.to)
}

const EXISTS4: &str = "SELECT EXISTS(
		SELECT 1 FROM r_ts WHERE ts >= ? AND ts < ?
		UNION ALL SELECT 1 FROM r_host WHERE ts >= ? AND ts < ?
		UNION ALL SELECT 1 FROM r_dim WHERE ts >= ? AND ts < ?
		UNION ALL SELECT 1 FROM r_hour WHERE ts >= ? AND ts < ?)";

impl Store {
    pub fn purge_exporter(&self, exporter: &str) -> R<PurgeSize> {
        let w = self.w.lock().unwrap();
        let conn = &w.conn;
        let mut done = PurgeSize::default();
        let res = self.purge_exporter_locked(conn, exporter, &mut done);
        if res.is_err() || done.rows > 0 {
            let _ = self.load_segments();
        }
        res?;
        Ok(done)
    }

    fn purge_exporter_locked(&self, conn: &Connection, exporter: &str, done: &mut PurgeSize) -> R<()> {
        let ex = || Value::Text(exporter.to_string());
        let src = self.source_all();
        let r = conn.one(
            &format!("SELECT count(*), coalesce(min(ts), TIMESTAMP '1970-01-01'), coalesce(max(ts), TIMESTAMP '1970-01-01') FROM {src} WHERE exporter = ?"),
            &[ex()],
        )?;
        let detail_rows = db::i64v(&r[0]);
        let first = db::tsv(&r[1]).unwrap_or(0);
        let last = db::tsv(&r[2]).unwrap_or(0);
        let (summary_first, summary_last, has_summaries) = self.exporter_summary_range(conn, exporter)?;
        if detail_rows == 0 && !has_summaries {
            return Ok(());
        }
        if detail_rows > 0 {
            let hot = conn.exec("DELETE FROM hot WHERE exporter = ?", &[ex()])? as i64;
            conn.exec(
                &format!(
                    "UPDATE hot SET dup = false WHERE rowid IN (SELECT rowid FROM (SELECT rowid, {} AS keep FROM hot WINDOW k AS (PARTITION BY {DUP_KEY})) WHERE keep = false)",
                    promote_dup()
                ),
                &[],
            )?;
            done.rows += hot;
            for g in self.segments() {
                let (dropped, _) = self.drop_from_segment(conn, &g, exporter).map_err(|e| format!("purge {}: {}", g.path, e))?;
                done.rows += dropped;
                if dropped > 0 {
                    done.files += 1;
                }
            }
            self.load_segments()?;
        }
        for table in ["r_ts", "r_host", "r_dim", "r_hour"] {
            conn.exec(&format!("DELETE FROM {table} WHERE exporter = ?"), &[ex()])?;
        }
        if detail_rows > 0 {
            let affected_from = tm::trunc(first, tm::HOUR);
            let affected_to = tm::trunc(last, tm::HOUR) + tm::HOUR;
            let now = (self.opt.now)();
            let mut complete_from = now - self.opt.raw_days * tm::DAY;
            let (gcut, _) = self.guard_cut_state();
            if gcut > complete_from {
                complete_from = gcut;
            }
            let roll_cut = now - self.opt.rollup_days * tm::DAY;
            if roll_cut > complete_from {
                complete_from = roll_cut;
            }
            let mut rebuilt_from = affected_from;
            if complete_from > rebuilt_from {
                rebuilt_from = tm::trunc(complete_from, tm::HOUR);
                if rebuilt_from < complete_from {
                    rebuilt_from += tm::HOUR;
                }
            }
            let rebuilt_to = affected_to;
            if rebuilt_from < rebuilt_to {
                self.rebuild_summaries(conn, rebuilt_from, rebuilt_to)?;
                self.subtract_unsummarised(conn, rebuilt_from, rebuilt_to)?;
            }
            if affected_from < rebuilt_from {
                let overlap_to = rebuilt_from.min(affected_to);
                if self.has_unattributed_aggregates(conn, affected_from, overlap_to)? {
                    self.add_unsummarised(conn, affected_from, overlap_to)?;
                }
            }
        } else if has_summaries && self.has_unattributed_aggregates(conn, summary_first, summary_last)? {
            self.add_unsummarised(conn, summary_first, summary_last)?;
        }
        self.reset_data_start();
        Ok(())
    }

    fn exporter_summary_range(&self, conn: &Connection, exporter: &str) -> R<(i64, i64, bool)> {
        let e = Value::Text(exporter.into());
        let r = conn.one(
            "SELECT count(*), coalesce(min(ts), TIMESTAMP '1970-01-01'), coalesce(max(ts), TIMESTAMP '1970-01-01') FROM (
		SELECT ts FROM r_ts WHERE exporter = ?
		UNION ALL SELECT ts FROM r_host WHERE exporter = ?
		UNION ALL SELECT ts FROM r_dim WHERE exporter = ?
		UNION ALL SELECT ts FROM r_hour WHERE exporter = ?)",
            &[e.clone(), e.clone(), e.clone(), e],
        )?;
        if db::i64v(&r[0]) == 0 {
            return Ok((0, 0, false));
        }
        let mn = db::tsv(&r[1]).unwrap_or(0);
        let mx = db::tsv(&r[2]).unwrap_or(0);
        Ok((tm::trunc(mn, tm::HOUR), tm::trunc(mx, tm::HOUR) + tm::HOUR, true))
    }

    fn rebuild_summaries(&self, conn: &Connection, from: i64, to: i64) -> R<()> {
        let src = self.source(from, to);
        let counters = format!("{}, {}, {}, {}", clamp_col("bytes"), clamp_col("wire"), clamp_col("pkts"), clamp_col("flows"));
        let ft = || vec![ts(from), ts(to)];
        let ft2 = || vec![ts(from), ts(to), ts(from), ts(to)];
        let stmts: Vec<(String, Vec<Value>)> = vec![
            ("DELETE FROM r_ts WHERE ts >= ? AND ts < ?".into(), ft()),
            (format!("INSERT INTO r_ts SELECT date_trunc('minute', ts), app, {counters}, exporter FROM {src} WHERE ts >= ? AND ts < ? AND NOT dup GROUP BY 1, 2, exporter"), ft()),
            ("DELETE FROM r_host WHERE ts >= ? AND ts < ?".into(), ft()),
            (
                format!(
                    "INSERT INTO r_host
			SELECT time_bucket(INTERVAL '5' MINUTE, ts), client, 1, cli_int, {counters}, exporter FROM {src} WHERE ts >= ? AND ts < ? AND NOT dup GROUP BY 1, 2, 3, 4, exporter
			UNION ALL
			SELECT time_bucket(INTERVAL '5' MINUTE, ts), server, 2, srv_int, {counters}, exporter FROM {src} WHERE ts >= ? AND ts < ? AND NOT dup GROUP BY 1, 2, 3, 4, exporter"
                ),
                ft2(),
            ),
            ("DELETE FROM r_dim WHERE ts >= ? AND ts < ?".into(), ft()),
            (
                format!(
                    "INSERT INTO r_dim
			SELECT time_bucket(INTERVAL '5' MINUTE, ts), 'app', app, {counters}, exporter FROM {src} WHERE ts >= ? AND ts < ? AND NOT dup GROUP BY 1, 2, 3, exporter
			UNION ALL
			SELECT time_bucket(INTERVAL '5' MINUTE, ts), 'proto', CAST(proto AS VARCHAR), {counters}, exporter FROM {src} WHERE ts >= ? AND ts < ? AND NOT dup GROUP BY 1, 2, 3, exporter
"
                ),
                ft2(),
            ),
            ("DELETE FROM r_hour WHERE ts >= ? AND ts < ?".into(), ft()),
            (format!("INSERT INTO r_hour SELECT date_trunc('hour', ts), app, {}, coalesce(exporter, '') FROM r_ts WHERE ts >= ? AND ts < ? GROUP BY 1, 2, exporter", clamp_col("wire")), ft()),
        ];
        tx(conn, |c| {
            for (q, a) in &stmts {
                c.exec(q, a)?;
            }
            Ok(())
        })
    }

    fn has_unattributed_aggregates(&self, conn: &Connection, from: i64, to: i64) -> R<bool> {
        let a: Vec<Value> = (0..4).flat_map(|_| [ts(from), ts(to)]).collect();
        let r = conn.one(
            "SELECT EXISTS(
		SELECT 1 FROM r_ts WHERE coalesce(exporter, '') = '' AND ts >= ? AND ts < ?
		UNION ALL SELECT 1 FROM r_host WHERE coalesce(exporter, '') = '' AND ts >= ? AND ts < ?
		UNION ALL SELECT 1 FROM r_dim WHERE coalesce(exporter, '') = '' AND ts >= ? AND ts < ?
		UNION ALL SELECT 1 FROM r_hour WHERE coalesce(exporter, '') = '' AND ts >= ? AND ts < ?)",
            &a,
        )?;
        Ok(db::boolv(&r[0]))
    }

    fn has_aggregates<C: Q + ?Sized>(&self, conn: &C, from: i64, to: i64) -> R<bool> {
        let a: Vec<Value> = (0..4).flat_map(|_| [ts(from), ts(to)]).collect();
        Ok(db::boolv(&conn.one(EXISTS4, &a)?[0]))
    }

    fn has_summaries(&self, from: i64, to: i64) -> R<bool> {
        let a: Vec<Value> = (0..3).flat_map(|_| [ts(from), ts(to)]).collect();
        let r = self.db.one(
            "SELECT EXISTS(
		SELECT 1 FROM r_ts WHERE ts >= ? AND ts < ?
		UNION ALL SELECT 1 FROM r_host WHERE ts >= ? AND ts < ?
		UNION ALL SELECT 1 FROM r_dim WHERE ts >= ? AND ts < ?)",
            &a,
        )?;
        Ok(db::boolv(&r[0]))
    }

    fn drop_from_segment(&self, conn: &Connection, g: &Segment, exporter: &str) -> R<(i64, bool)> {
        let src = format!("'{}'", sql_path(&g.path));
        let e = || Value::Text(exporter.to_string());
        let r = conn.one(
            &format!("SELECT count(*), count(*) FILTER (WHERE exporter <> ?), coalesce(min(ts) FILTER (WHERE exporter <> ?), TIMESTAMP '1970-01-01'), coalesce(max(ts) FILTER (WHERE exporter <> ?), TIMESTAMP '1970-01-01') FROM read_parquet({src})"),
            &[e(), e(), e()],
        )?;
        let total = db::i64v(&r[0]);
        let keep = db::i64v(&r[1]);
        let mn = db::tsv(&r[2]).unwrap_or(0);
        let mx = db::tsv(&r[3]).unwrap_or(0);
        if keep == total {
            return Ok((0, false));
        }
        if keep == 0 {
            if let Err(er) = std::fs::remove_file(&g.path) {
                if er.kind() != std::io::ErrorKind::NotFound {
                    return Err(crate::goerr::path_err("remove", &g.path, &er));
                }
            }
            conn.exec("DELETE FROM segments WHERE path = ?", &[Value::Text(g.path.clone())])?;
            if let Some(d) = Path::new(&g.path).parent() {
                let _ = std::fs::remove_dir(d);
            }
            return Ok((total, true));
        }
        let tmp = format!("{}.purge", g.path);
        let q = format!(
            "COPY (SELECT * REPLACE ({} AS dup) FROM read_parquet({src}) WHERE exporter <> ? WINDOW k AS (PARTITION BY {DUP_KEY}) ORDER BY ts, client) TO '{}' (FORMAT parquet, COMPRESSION zstd, ROW_GROUP_SIZE 122880)",
            promote_dup(),
            sql_path(&tmp)
        );
        if let Err(er) = conn.exec(&q, &[e()]) {
            let _ = std::fs::remove_file(&tmp);
            return Err(er);
        }
        if let Err(er) = std::fs::rename(&tmp, &g.path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(crate::goerr::link_err("rename", &tmp, &g.path, &er));
        }
        conn.exec("UPDATE segments SET min_ts = ?, max_ts = ?, rows = ? WHERE path = ?", &[ts(mn), ts(mx), Value::BigInt(keep), Value::Text(g.path.clone())])?;
        Ok((total - keep, false))
    }

    pub(crate) fn unsummarised_windows(&self) -> Vec<TimeWindow> {
        let v = self.meta(UNSUMMARISED_KEY);
        let fields: Vec<&str> = v.split_whitespace().collect();
        let mut out = Vec::new();
        let mut i = 0;
        while i + 1 < fields.len() {
            if let (Some(f), Some(t)) = (tm::parse_rfc3339(fields[i]), tm::parse_rfc3339(fields[i + 1])) {
                if f < t {
                    out.push(TimeWindow { from: f, to: t });
                }
            }
            i += 2;
        }
        merge_windows(out)
    }

    fn set_unsummarised_windows<C: Q + ?Sized>(&self, conn: &C, w: Vec<TimeWindow>) -> R<()> {
        let w = merge_windows(w);
        if w.is_empty() {
            return conn.exec("DELETE FROM meta WHERE k = ?", &[Value::Text(UNSUMMARISED_KEY.into())]).map(|_| ());
        }
        let parts: Vec<String> = w.iter().flat_map(|x| [tm::rfc3339(x.from), tm::rfc3339(x.to)]).collect();
        conn.exec(
            "INSERT INTO meta VALUES (?, ?) ON CONFLICT (k) DO UPDATE SET v = excluded.v",
            &[Value::Text(UNSUMMARISED_KEY.into()), Value::Text(parts.join(" "))],
        )
        .map(|_| ())
    }

    fn add_unsummarised(&self, conn: &Connection, from: i64, to: i64) -> R<()> {
        if from >= to {
            return Ok(());
        }
        let mut w = self.unsummarised_windows_on(conn);
        w.push(TimeWindow { from, to });
        self.set_unsummarised_windows(conn, w)
    }

    fn subtract_unsummarised(&self, conn: &Connection, from: i64, to: i64) -> R<()> {
        let mut out = Vec::new();
        for w in self.unsummarised_windows_on(conn) {
            if from >= w.to || to <= w.from {
                out.push(w);
                continue;
            }
            if w.from < from {
                out.push(TimeWindow { from: w.from, to: from });
            }
            if to < w.to {
                out.push(TimeWindow { from: to, to: w.to });
            }
        }
        self.set_unsummarised_windows(conn, out)
    }

    /// Windows read on the writing connection (which may hold uncommitted
    /// changes of its own).
    fn unsummarised_windows_on(&self, conn: &Connection) -> Vec<TimeWindow> {
        let v = conn
            .row("SELECT v FROM meta WHERE k = ?", &[Value::Text(UNSUMMARISED_KEY.into())])
            .ok()
            .flatten()
            .map(|r| db::strv(&r[0]))
            .unwrap_or_default();
        let fields: Vec<&str> = v.split_whitespace().collect();
        let mut out = Vec::new();
        let mut i = 0;
        while i + 1 < fields.len() {
            if let (Some(f), Some(t)) = (tm::parse_rfc3339(fields[i]), tm::parse_rfc3339(fields[i + 1])) {
                if f < t {
                    out.push(TimeWindow { from: f, to: t });
                }
            }
            i += 2;
        }
        merge_windows(out)
    }

    pub(crate) fn prune_unsummarised(&self, conn: &Connection, cutoff: i64) -> R<()> {
        let mut out = Vec::new();
        for mut w in self.unsummarised_windows_on(conn) {
            if w.from < cutoff {
                w.from = cutoff;
            }
            if w.from >= w.to {
                continue;
            }
            if self.has_aggregates(conn, w.from, w.to)? {
                out.push(w);
            }
        }
        self.set_unsummarised_windows(conn, out)
    }

    pub(crate) fn clear_unsummarised(&self, conn: &Connection) -> R<()> {
        self.set_unsummarised_windows(conn, Vec::new())
    }

    pub(crate) fn unsummarised_overlap(&self, from: i64, to: i64) -> bool {
        for w in self.unsummarised_windows() {
            if from < w.to && to > w.from {
                let f = from.max(w.from);
                let t = to.min(w.to);
                if let Ok(true) = self.has_summaries(f, t) {
                    return true;
                }
            }
        }
        false
    }

    pub fn stored_exporters(&self) -> R<Vec<StoredExporter>> {
        let src = self.source_all();
        let rows = self.db.rows(
            &format!(
                "WITH detail AS (
			SELECT exporter, count(*) AS rows,
			       {w} AS wire,
			       max(ts) AS last
			FROM {src} GROUP BY exporter),
		summary AS (
			SELECT exporter,
			       {w} AS wire,
			       max(ts) AS last
			FROM r_ts WHERE coalesce(exporter, '') <> '' GROUP BY exporter),
		hourly AS (
			SELECT exporter,
			       {w} AS wire,
			       max(ts) AS last
			FROM r_hour WHERE coalesce(exporter, '') <> '' GROUP BY exporter)
		SELECT coalesce(d.exporter, sm.exporter, h.exporter),
		       coalesce(d.rows, 0),
		       coalesce(d.wire, h.wire, sm.wire, 0),
		       greatest(coalesce(d.last, TIMESTAMP '1970-01-01'), coalesce(sm.last, TIMESTAMP '1970-01-01'), coalesce(h.last, TIMESTAMP '1970-01-01'))
		FROM detail d
		FULL OUTER JOIN summary sm ON sm.exporter = d.exporter
		FULL OUTER JOIN hourly h ON h.exporter = coalesce(d.exporter, sm.exporter)
		ORDER BY 3 DESC LIMIT 200",
                w = clamp_col("wire")
            ),
            &[],
        )?;
        Ok(rows
            .iter()
            .map(|r| {
                let e = db::strv(&r[0]);
                StoredExporter { exporter: e.clone(), exporter_address: e, rows: db::i64v(&r[1]), wire: db::u64v(&r[2]), last: db::tsv(&r[3]).unwrap_or(0) }
            })
            .collect())
    }
}
