//! The disk guard: the oldest flow detail goes early when the file system
//! runs short, the oldest summaries only when it is critically low.

use super::db::{self, ts, Q};
use super::Store;
use crate::logf;
use crate::tm;
use duckdb::types::Value;
use duckdb::Connection;

const GUARD_SHARE: u64 = 10;
const GUARD_MIN: u64 = 1 << 30;
const GUARD_MAX: u64 = 5 << 30;
const GUARD_KEEP: i64 = tm::HOUR;
const GUARD_STEP: i64 = 1; // a microsecond
const GUARD_CRITICAL_SHARE: u64 = 16;
const GUARD_CRITICAL_MIN: u64 = 4 << 20;
const GUARD_CRITICAL_MAX: u64 = 64 << 20;
const SUMMARY_ROW_BYTES: u64 = 40;

const SUMMARY_GUARD_CUT_KEY: &str = "summary_guard_cut";
const SUMMARY_GUARD_DEFICIT_KEY: &str = "summary_guard_deficit";

#[derive(Default)]
pub(crate) struct GuardState {
    pub cut: i64, // 0 when not
    pub short: bool,
    pub summary_cut: i64,
    pub summary_deficit: u64,
}

pub fn disk_space(dir: &str) -> Option<(u64, u64)> {
    let c = std::ffi::CString::new(dir).ok()?;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some((st.f_bavail as u64 * st.f_bsize as u64, st.f_blocks as u64 * st.f_bsize as u64))
}

fn guard_critical(total: u64) -> u64 {
    (total / GUARD_CRITICAL_SHARE).max(GUARD_CRITICAL_MIN).min(GUARD_CRITICAL_MAX)
}

impl Store {
    /// The time before which the guard removed flow detail early in its
    /// last pass (0 when it did not), and whether the disk was still short.
    pub fn guard_cut_state(&self) -> (i64, bool) {
        let g = self.guard.lock().unwrap();
        (g.cut, g.short)
    }

    pub fn summary_guard_cut(&self) -> i64 {
        self.guard.lock().unwrap().summary_cut
    }

    pub fn disk_critical(&self) -> bool {
        match (self.opt.disk_space)(&self.opt.dir) {
            Some((free, total)) => total > 0 && free < guard_critical(total),
            None => false,
        }
    }

    pub(crate) fn load_summary_guard(&self) {
        let cut = self.meta(SUMMARY_GUARD_CUT_KEY);
        let def = self.meta(SUMMARY_GUARD_DEFICIT_KEY);
        let mut g = self.guard.lock().unwrap();
        if !cut.is_empty() {
            if let Some(t) = tm::parse_rfc3339(&cut) {
                g.summary_cut = t;
            }
        }
        if let Ok(n) = def.parse::<u64>() {
            g.summary_deficit = n;
        }
    }

    fn save_summary_guard(&self) {
        let (cut, deficit) = {
            let g = self.guard.lock().unwrap();
            (g.summary_cut, g.summary_deficit)
        };
        if cut != 0 {
            if let Err(e) = self.set_meta(SUMMARY_GUARD_CUT_KEY, &tm::rfc3339(cut)) {
                logf!("store: disk guard: {}", e);
            }
        }
        if let Err(e) = self.set_meta(SUMMARY_GUARD_DEFICIT_KEY, &deficit.to_string()) {
            logf!("store: disk guard: {}", e);
        }
    }

    /// Moves the flow detail's cut point later when the disk is short.
    pub(crate) fn guard_cut(&self, conn: &Connection, now: i64, raw_cut: i64) -> i64 {
        let mut cut = 0i64;
        let mut short = false;
        let res = (|| {
            let (free, total) = match (self.opt.disk_space)(&self.opt.dir) {
                Some(v) if v.1 > 0 => v,
                _ => return raw_cut,
            };
            let need = (total / 100 * GUARD_SHARE).max(GUARD_MIN).min(GUARD_MAX);
            if free >= need {
                return raw_cut;
            }
            let want = need - free;
            let rows = match conn.rows("SELECT path, max_ts FROM segments WHERE max_ts >= ? ORDER BY max_ts", &[ts(raw_cut)]) {
                Ok(r) => r,
                Err(e) => {
                    logf!("store: disk guard: {}", e);
                    return raw_cut;
                }
            };
            let limit = now - GUARD_KEEP;
            let mut freed = 0u64;
            for r in rows {
                if freed >= want {
                    break;
                }
                let path = db::strv(&r[0]);
                let mx = db::tsv(&r[1]).unwrap_or(0);
                if mx >= limit {
                    break;
                }
                if let Ok(m) = std::fs::metadata(&path) {
                    freed += m.len();
                }
                cut = mx + GUARD_STEP;
            }
            short = freed < want;
            if cut == 0 {
                logf!("store: disk guard: {} MB free of {} MB and no flow detail older than an hour to remove", free >> 20, total >> 20);
                return raw_cut;
            }
            logf!("store: disk guard: {} MB free of {} MB: removing flow detail before {} early", free >> 20, total >> 20, tm::rfc3339(cut));
            raw_cut.max(cut)
        })();
        let mut g = self.guard.lock().unwrap();
        g.cut = cut;
        g.short = short;
        res
    }

    /// Removes the oldest summaries when free space is critically low.
    pub(crate) fn cut_summaries(&self, conn: &Connection, now: i64) -> Result<bool, String> {
        let (free, total) = match (self.opt.disk_space)(&self.opt.dir) {
            Some(v) if v.1 > 0 => v,
            _ => return Ok(false),
        };
        let critical = guard_critical(total);
        let covered = self.guard.lock().unwrap().summary_deficit;
        if free >= critical {
            if covered != 0 {
                self.guard.lock().unwrap().summary_deficit = 0;
                self.save_summary_guard();
            }
            return Ok(false);
        }
        let deficit = critical - free;
        if deficit <= covered {
            return Ok(false);
        }
        let rows_wanted = ((deficit - covered) / SUMMARY_ROW_BYTES + 1) as i64;
        let mut rows_cut = 0i64;
        let mut cut_to = 0i64;
        let floor = tm::trunc(now, tm::HOUR);
        while rows_cut < rows_wanted {
            let r = conn
                .one(
                    "SELECT min(ts) FROM (
			SELECT min(ts) AS ts FROM r_ts
			UNION ALL SELECT min(ts) FROM r_host
			UNION ALL SELECT min(ts) FROM r_dim)",
                    &[],
                )
                .map_err(|e| e)?;
            let oldest = match db::tsv(&r[0]) {
                Some(t) if t < floor => t,
                _ => break,
            };
            let hour_end = (tm::trunc(oldest, tm::HOUR) + tm::HOUR).min(floor);
            for table in ["r_ts", "r_host", "r_dim"] {
                rows_cut += conn.exec(&format!("DELETE FROM {table} WHERE ts < ?"), &[ts(hour_end)])? as i64;
            }
            cut_to = hour_end;
        }
        let hour_floor = tm::trunc(now - 24 * tm::HOUR, tm::HOUR);
        let mut hour_cut = false;
        while rows_cut < rows_wanted {
            let r = conn.one("SELECT min(ts) FROM r_hour", &[])?;
            let oldest = match db::tsv(&r[0]) {
                Some(t) if t < hour_floor => t,
                _ => break,
            };
            let hour_end = (tm::trunc(oldest, tm::HOUR) + tm::HOUR).min(hour_floor);
            rows_cut += conn.exec("DELETE FROM r_hour WHERE ts < ?", &[ts(hour_end)])? as i64;
            hour_cut = true;
        }
        {
            let mut g = self.guard.lock().unwrap();
            if cut_to > g.summary_cut {
                g.summary_cut = cut_to;
            }
            g.summary_deficit = deficit;
            g.short = true;
        }
        self.save_summary_guard();
        {
            // the caller holds the write lock; admissions are evicted on the
            // next flush through evict_admission
        }
        let _ = Value::Null;
        logf!(
            "store: disk guard: {} MB free of {} MB: removed {} summary rows before {} (hourly totals cut: {})",
            free >> 20,
            total >> 20,
            rows_cut,
            if cut_to == 0 { "0001-01-01T00:00:00Z".to_string() } else { tm::rfc3339(cut_to) },
            hour_cut
        );
        Ok(rows_cut > 0)
    }
}
