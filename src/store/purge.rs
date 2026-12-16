//! Deleting the data before a time.

use super::db::{self, ts, Q, R};
use super::{sql_path, Segment, Store};
use crate::logf;
use crate::tm;
use duckdb::types::Value;
use duckdb::Connection;
use std::path::{Component, Path, PathBuf};

pub(crate) const OUTSIDE_DATA_DIR: &str = "segment path outside the data directory";

/// What deleting the data before a time would remove.
#[derive(Clone, Copy, Debug, Default)]
pub struct PurgeSize {
    pub files: i64,
    pub bytes: i64,
    pub rows: i64,
}

impl PurgeSize {
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({"files": self.files, "bytes": self.bytes, "rows": self.rows})
    }
}

fn file_size(p: &str) -> Option<i64> {
    std::fs::metadata(p).ok().map(|m| m.len() as i64)
}

/// filepath.Abs: join with the working directory and clean.
fn abs(p: &str) -> Option<PathBuf> {
    let pb = Path::new(p);
    let joined = if pb.is_absolute() { pb.to_path_buf() } else { std::env::current_dir().ok()?.join(pb) };
    let mut out = PathBuf::from("/");
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(x) => out.push(x),
            _ => {}
        }
    }
    Some(out)
}

impl Store {
    /// PurgeSizeBefore estimates purge_before(before); ZERO means all data.
    pub fn purge_size_before(&self, before: i64) -> PurgeSize {
        let mut p = PurgeSize::default();
        let all = before == tm::ZERO;
        let segs = self.segments();
        for g in &segs {
            if all || g.max < before {
                p.files += 1;
                if let Some(n) = file_size(&g.path) {
                    p.bytes += n;
                }
            }
        }
        let mut n = 0i64;
        if all {
            if let Ok(Some(r)) = self.db.row("SELECT coalesce(sum(rows),0) FROM segments", &[]) {
                n = db::i64v(&r[0]);
            }
        } else {
            if let Ok(Some(r)) = self.db.row("SELECT coalesce(sum(rows),0) FROM segments WHERE max_ts < ?", &[ts(before)]) {
                n = db::i64v(&r[0]);
            }
            for g in segs.iter().filter(|g| g.min < before && g.max >= before) {
                if let Ok(Some(r)) = self.db.row(
                    &format!("SELECT count(*) FILTER (WHERE ts < ?), count(*) FROM read_parquet('{}')", sql_path(&g.path)),
                    &[ts(before)],
                ) {
                    let m = db::i64v(&r[0]);
                    let all = db::i64v(&r[1]);
                    n += m;
                    if let Some(sz) = file_size(&g.path) {
                        if all > 0 {
                            p.bytes += sz * m / all;
                        }
                    }
                }
            }
        }
        p.rows = n;
        let h = if all {
            self.db.row("SELECT count(*) FROM hot", &[])
        } else {
            self.db.row("SELECT count(*) FROM hot WHERE ts < ?", &[ts(before)])
        };
        if let Ok(Some(r)) = h {
            p.rows += db::i64v(&r[0]);
        }
        p
    }

    /// PurgeBefore deletes everything recorded before a time; ZERO deletes
    /// all retained flow data.
    pub fn purge_before(&self, before: i64) -> R<PurgeSize> {
        let w = self.w.lock().unwrap();
        let conn = &w.conn;
        let all = before == tm::ZERO;
        let mut done = PurgeSize::default();
        let res = self.purge_locked(conn, before, all, &mut done);
        let _ = self.load_segments();
        res?;
        logf!("store: purged {} files, {} flow records (before {})", done.files, done.rows, tm::go_v(before));
        self.reset_data_start();
        Ok(done)
    }

    fn purge_locked(&self, conn: &Connection, before: i64, all: bool, done: &mut PurgeSize) -> R<()> {
        let catalog = conn.rows("SELECT path,min_ts,max_ts FROM segments", &[])?;
        let old: Vec<Segment> = catalog
            .iter()
            .map(|r| Segment { path: db::strv(&r[0]), min: db::tsv(&r[1]).unwrap_or(0), max: db::tsv(&r[2]).unwrap_or(0) })
            .filter(|g| all || g.max < before)
            .collect();
        for g in &old {
            let size = file_size(&g.path);
            let r = conn.one("SELECT rows FROM segments WHERE path = ?", &[Value::Text(g.path.clone())])?;
            let rows = db::i64v(&r[0]);
            if let Err(e) = self.remove_segment(&g.path) {
                if e == OUTSIDE_DATA_DIR {
                    continue;
                }
                return Err(format!("purge {}: {}", g.path, e));
            }
            conn.exec("DELETE FROM segments WHERE path = ?", &[Value::Text(g.path.clone())])?;
            let dir = Path::new(&g.path).parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
            if self.inside_data_dir(&dir) {
                let _ = std::fs::remove_dir(&dir);
            }
            done.files += 1;
            done.rows += rows;
            if let Some(n) = size {
                done.bytes += n;
            }
        }
        if !all {
            let cut: Vec<Segment> = self.segments().into_iter().filter(|g| g.min < before && g.max >= before).collect();
            for g in &cut {
                let n = self.trim_segment(conn, g, before).map_err(|e| format!("purge {}: {}", g.path, e))?;
                done.rows += n;
            }
        }
        self.load_segments()?;
        let (cond, args) = if all { ("true", vec![]) } else { ("ts < ?", vec![ts(before)]) };
        done.rows += conn.exec(&format!("DELETE FROM hot WHERE {cond}"), &args)? as i64;
        for t in ["r_ts", "r_host", "r_dim", "r_hour"] {
            conn.exec(&format!("DELETE FROM {t} WHERE {cond}"), &args)?;
        }
        if all {
            self.clear_unsummarised(conn)?;
        } else {
            self.prune_unsummarised(conn, before)?;
        }
        conn.exec("CHECKPOINT", &[]).map_err(|e| format!("purge: checkpoint: {e}"))?;
        Ok(())
    }

    /// Rewrites a flow file without its records before a time and returns
    /// how many it dropped.
    pub(crate) fn trim_segment(&self, conn: &Connection, g: &Segment, before: i64) -> R<i64> {
        let src = format!("'{}'", sql_path(&g.path));
        let r = conn.one(
            &format!("SELECT count(*), count(*) FILTER (WHERE ts >= ?), min(ts) FILTER (WHERE ts >= ?) FROM read_parquet({src})"),
            &[ts(before), ts(before)],
        )?;
        let total = db::i64v(&r[0]);
        let keep = db::i64v(&r[1]);
        let mn = db::tsv(&r[2]);
        let tmp = format!("{}.trim", g.path);
        let q = format!(
            "COPY (SELECT * FROM read_parquet({src}) WHERE ts >= ? ORDER BY ts, client) TO '{}' (FORMAT parquet, COMPRESSION zstd, ROW_GROUP_SIZE 122880)",
            sql_path(&tmp)
        );
        if let Err(e) = conn.exec(&q, &[ts(before)]) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&tmp, &g.path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(crate::goerr::link_err("rename", &tmp, &g.path, &e));
        }
        // Go writes the zero time when no row is left (NullTime.Time)
        conn.exec("UPDATE segments SET min_ts = ?, rows = ? WHERE path = ?", &[ts(mn.unwrap_or(tm::ZERO)), Value::BigInt(keep), Value::Text(g.path.clone())])?;
        Ok(total - keep)
    }

    pub(crate) fn inside_data_dir(&self, path: &str) -> bool {
        let dir = match abs(&self.opt.dir) {
            Some(d) => d,
            None => return false,
        };
        let p = match abs(path) {
            Some(p) => p,
            None => return false,
        };
        match p.strip_prefix(&dir) {
            Ok(rel) => {
                let rel = rel.to_string_lossy();
                // Go: rel != ".." && !IsAbs && len(rel) > 3 && rel[:3] != "../"
                rel.len() > 3
            }
            Err(_) => false,
        }
    }

    pub(crate) fn remove_segment(&self, path: &str) -> Result<(), String> {
        if !self.inside_data_dir(path) {
            logf!("store: refusing to delete {}: outside the data directory {}", path, self.opt.dir);
            return Err(OUTSIDE_DATA_DIR.into());
        }
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(crate::goerr::path_err("remove", path, &e)),
        }
    }
}
