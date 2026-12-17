//! Deleting one device's data, and the devices with stored traffic.

use super::db::{self, ts, Q, R};
use super::purge::PurgeSize;
use super::query::Query;
use super::{sql_path, Segment, Store};
use crate::tm;
use duckdb::types::Value;
use duckdb::Connection;
use std::path::Path;

const UNSUMMARISED_KEY: &str = "unsummarised";

// A flow two devices reported is stored twice, the later copy marked as a
// duplicate and left out of the totals. When the device whose copy counted
// is deleted, one remaining copy of each such flow counts instead.
const DUP_KEY: &str = "ts, src, dst, sport, dport, proto";

fn promote_dup() -> String {
    format!("CASE WHEN dup AND NOT bool_or(NOT dup) OVER k AND row_number() OVER (PARTITION BY {DUP_KEY} ORDER BY exporter) = 1 THEN false ELSE dup END")
}

/// One device with flow records kept.
#[derive(Clone, Debug)]
pub struct StoredExporter {
    pub exporter: String,
    pub rows: i64,
    pub wire: u64,
    pub last: i64,
}

impl StoredExporter {
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "exporter": self.exporter,
            "rows": self.rows,
            "wire": self.wire,
            "last": crate::timefmt::json_utc(tm::to_sys(self.last)), // the driver gives UTC times
        })
    }
}

impl Store {
    /// PurgeExporter deletes every flow record one device exported: from
    /// the table of recent rows and from the hourly files, which are
    /// rewritten without them. The summaries have no device column; the
    /// hours the device had data in are noted, and queries over them read
    /// the flow records instead (see summaries_ok).
    pub fn purge_exporter(&self, exporter: &str) -> R<PurgeSize> {
        let w = self.w.lock().unwrap();
        let conn = &w.conn;
        let mut done = PurgeSize::default();
        let ex = || Value::Text(exporter.to_string());
        let src = self.source(tm::ZERO, tm::now() + tm::DAY);
        let r = conn.one(
            &format!("SELECT count(*), coalesce(min(ts), TIMESTAMP '1970-01-01'), coalesce(max(ts), TIMESTAMP '1970-01-01') FROM {src} WHERE exporter = ?"),
            &[ex()],
        )?;
        if db::i64v(&r[0]) == 0 {
            return Ok(done);
        }
        let first = db::tsv(&r[1]).unwrap_or(0);
        let last = db::tsv(&r[2]).unwrap_or(0);
        self.note_unsummarised(conn, first, last)?;
        let res = (|| -> R<()> {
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
                let dropped = self.drop_from_segment(conn, &g, exporter).map_err(|e| format!("purge {}: {}", g.path, e))?;
                done.rows += dropped;
                if dropped > 0 {
                    done.files += 1;
                }
            }
            Ok(())
        })();
        let _ = self.load_segments();
        res?;
        self.reset_data_start();
        Ok(done)
    }

    /// Rewrites one hourly file without a device's records, or removes it
    /// when nothing else is left.
    fn drop_from_segment(&self, conn: &Connection, g: &Segment, exporter: &str) -> R<i64> {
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
            return Ok(0);
        }
        if keep == 0 {
            if let Err(er) = self.remove_segment(&g.path) {
                return Err(er);
            }
            conn.exec("DELETE FROM segments WHERE path = ?", &[Value::Text(g.path.clone())])?;
            if let Some(d) = Path::new(&g.path).parent() {
                if self.inside_data_dir(&d.to_string_lossy()) {
                    let _ = std::fs::remove_dir(d);
                }
            }
            return Ok(total);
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
        Ok(total - keep)
    }

    /// Widens the window whose summaries still hold a deleted device's
    /// traffic, by whole hours.
    fn note_unsummarised(&self, conn: &Connection, first: i64, last: i64) -> R<()> {
        let mut from = tm::trunc(first, tm::HOUR);
        let mut to = tm::trunc(last, tm::HOUR) + tm::HOUR;
        if let Some((f, t)) = self.unsummarised() {
            if f < from {
                from = f;
            }
            if t > to {
                to = t;
            }
        }
        conn.exec(
            "INSERT INTO meta VALUES (?, ?) ON CONFLICT (k) DO UPDATE SET v = excluded.v",
            &[Value::Text(UNSUMMARISED_KEY.into()), Value::Text(format!("{} {}", tm::rfc3339(from), tm::rfc3339(to)))],
        )
        .map(|_| ())
    }

    fn unsummarised(&self) -> Option<(i64, i64)> {
        let v = self.meta(UNSUMMARISED_KEY);
        let mut it = v.split_whitespace();
        let a = it.next()?;
        let b = it.next()?;
        Some((tm::parse_rfc3339(a)?, tm::parse_rfc3339(b)?))
    }

    /// Whether the summaries can answer for q: not when it overlaps hours a
    /// deleted device still counts in.
    pub(crate) fn summaries_ok(&self, q: &Query) -> bool {
        match self.unsummarised() {
            None => true,
            Some((f, t)) => q.from >= t || q.to <= f,
        }
    }

    /// The devices that have flow records kept, most traffic first.
    pub fn stored_exporters(&self) -> R<Option<Vec<StoredExporter>>> {
        let src = self.source(tm::ZERO, tm::now() + tm::DAY);
        let rows = self.db.rows(
            &format!("SELECT exporter, count(*), CAST(CASE WHEN sum(wire) > 18446744073709551615::HUGEINT THEN 18446744073709551615::HUGEINT ELSE sum(wire) END AS UBIGINT), max(ts) FROM {src} GROUP BY exporter ORDER BY 3 DESC LIMIT 200"),
            &[],
        )?;
        if rows.is_empty() {
            return Ok(None);
        }
        Ok(Some(
            rows.iter()
                .map(|r| StoredExporter { exporter: db::strv(&r[0]), rows: db::i64v(&r[1]), wire: db::u64v(&r[2]), last: db::tsv(&r[3]).unwrap_or(0) })
                .collect(),
        ))
    }
}
