//! Retention: the open gates, the recorded policy and the rolling cleanup.

use super::db::{self, ts, Q, R};
use super::purge::OUTSIDE_DATA_DIR;
use super::{tx, Segment, Store};
use crate::tm;
use duckdb::types::Value;
use std::collections::{HashMap, HashSet};

/// How long the flow records are kept, at most.
pub const RECORD_DAYS: i64 = 2;
/// The longest the summaries can be kept.
pub const DETAIL_DAYS: i64 = 8;

const RETENTION_POLICY_KEY: &str = "flow_retention_policy";
const STREAM_AGENT_KEY: &str = "flow_stream_agent";
const STREAM_SUB_AGENT_KEY: &str = "flow_stream_subagent";

impl Store {
    fn policy(&self) -> String {
        format!("rolling-v1:raw={}:rollup={}", self.opt.raw_days, self.opt.rollup_days)
    }

    fn lengthens(&self, recorded: &str) -> bool {
        let rest = match recorded.strip_prefix("rolling-v1:raw=") {
            Some(r) => r,
            None => return false,
        };
        let (raw, roll) = match rest.split_once(":rollup=") {
            Some(v) => v,
            None => return false,
        };
        let raw: i64 = match go_scan_int(raw) {
            Some(v) => v,
            None => return false,
        };
        let roll: i64 = match go_scan_int(roll) {
            Some(v) => v,
            None => return false,
        };
        raw > 0 && roll > 0 && raw <= self.opt.raw_days && roll <= self.opt.rollup_days
    }

    pub(crate) fn authorize_open(&self, existed: bool) -> R<()> {
        let rows = self.db.rows("SELECT table_name FROM information_schema.tables WHERE table_schema='main'", &[])?;
        let tables: HashSet<String> = rows.iter().map(|r| db::strv(&r[0])).collect();
        let mut meta: HashMap<String, String> = HashMap::new();
        if tables.contains("meta") {
            for r in self.db.rows(
                "SELECT k,v FROM meta WHERE k IN (?,?,?)",
                &[Value::Text(RETENTION_POLICY_KEY.into()), Value::Text(STREAM_AGENT_KEY.into()), Value::Text(STREAM_SUB_AGENT_KEY.into())],
            )? {
                meta.insert(db::strv(&r[0]), db::strv(&r[1]));
            }
        }
        if self.opt.enforce_single_stream {
            if let Some(agent) = meta.get(STREAM_AGENT_KEY) {
                if *agent != self.opt.stream_agent || meta.get(STREAM_SUB_AGENT_KEY).map(|s| s.as_str()).unwrap_or("") != self.opt.stream_sub_agent.to_string() {
                    return Err("single-stream identity does not match this database; use a new data directory for a different agent or subagent (existing history was not changed)".into());
                }
            } else {
                for table in ["hot", "segments", "r_ts", "r_host", "r_dim", "r_hour"] {
                    if !tables.contains(table) {
                        continue;
                    }
                    let r = self.db.one(&format!("SELECT EXISTS(SELECT 1 FROM {table} LIMIT 1)"), &[])?;
                    if db::boolv(&r[0]) {
                        return Err("existing flow/aggregate history has no verified single-stream identity; use a new data directory, or back up and explicitly clear flow history first; -accept-48h-retention cannot claim or erase unidentified stream history".into());
                    }
                }
            }
        }
        let old = meta.get(RETENTION_POLICY_KEY).cloned().unwrap_or_default();
        if existed && old != self.policy() && !self.lengthens(&old) && !self.opt.accept_retention_change {
            return Err(format!(
                "existing database has not accepted the rolling {}-day flow retention policy; restart with -accept-48h-retention (the flag keeps its name) to permanently delete flow records older than {} days and flow aggregates older than {} days (not accounts, configuration, or unrelated legacy business data); back up the data directory first",
                self.opt.raw_days, self.opt.raw_days, self.opt.rollup_days
            ));
        }
        Ok(())
    }

    pub(crate) fn record_policy(&self) -> R<()> {
        let conn = self.db.get();
        tx(&conn, |c| {
            let put = |k: &str, v: &str| {
                c.exec("INSERT INTO meta VALUES (?,?) ON CONFLICT(k) DO UPDATE SET v=excluded.v", &[Value::Text(k.into()), Value::Text(v.into())]).map(|_| ())
            };
            put(RETENTION_POLICY_KEY, &self.policy())?;
            if self.opt.enforce_single_stream && !self.opt.stream_agent.is_empty() {
                put(STREAM_AGENT_KEY, &self.opt.stream_agent)?;
                put(STREAM_SUB_AGENT_KEY, &self.opt.stream_sub_agent.to_string())?;
            }
            Ok(())
        })
    }

    pub fn last_retention_error(&self) -> String {
        self.retention.read().unwrap().0.clone()
    }

    pub fn last_retention_success(&self) -> i64 {
        self.retention.read().unwrap().1
    }

    /// Retain deletes what is past its time, rewriting mixed Parquet files.
    pub fn retain(&self, now: i64) -> R<()> {
        let mut w = self.w.lock().unwrap();
        let res = self.retain_locked(&mut w, now);
        let mut r = self.retention.write().unwrap();
        match &res {
            Err(e) => r.0 = e.clone(),
            Ok(()) => {
                r.0.clear();
                r.1 = now;
            }
        }
        res
    }

    fn retain_locked(&self, w: &mut super::W, now: i64) -> R<()> {
        let mut raw_cut = now - self.opt.raw_days * tm::DAY;
        let roll_cut = now - self.opt.rollup_days * tm::DAY;
        self.log_history(&w.conn, now, roll_cut);
        raw_cut = self.guard_cut(&w.conn, now, raw_cut);
        let conn = &w.conn;
        let rows = conn.rows("SELECT path,min_ts,max_ts FROM segments WHERE min_ts < ?", &[ts(raw_cut)])?;
        let segs: Vec<Segment> = rows
            .iter()
            .map(|r| Segment { path: db::strv(&r[0]), min: db::tsv(&r[1]).unwrap_or(0), max: db::tsv(&r[2]).unwrap_or(0) })
            .collect();
        let pass = (|| -> R<()> {
            for g in &segs {
                if g.max < raw_cut {
                    if let Err(e) = self.remove_segment(&g.path) {
                        if e == OUTSIDE_DATA_DIR {
                            continue;
                        }
                        return Err(format!("retain: remove {}: {}", g.path, e));
                    }
                    conn.exec("DELETE FROM segments WHERE path=?", &[Value::Text(g.path.clone())]).map_err(|e| format!("retain: segment catalog: {e}"))?;
                } else {
                    self.trim_segment(conn, g, raw_cut).map_err(|e| format!("retain: trim {}: {}", g.path, e))?;
                }
            }
            Ok(())
        })();
        if let Err(e) = pass {
            let _ = self.load_segments();
            return Err(e);
        }
        self.load_segments()?;
        let r = tx(conn, |c| {
            for table in ["hot", "r_ts", "r_host", "r_dim"] {
                let cut = if table == "hot" { raw_cut } else { roll_cut };
                c.exec(&format!("DELETE FROM {table} WHERE ts < ?"), &[ts(cut)]).map_err(|e| format!("retain {table}: {e}"))?;
            }
            Ok(())
        });
        let _ = self.load_segments();
        r?;
        self.prune_unsummarised(conn, tm::ZERO).map_err(|e| format!("retain: {e}"))?;
        conn.exec("CHECKPOINT", &[]).map_err(|e| format!("retain: checkpoint: {e}"))?;
        let cut = self.cut_summaries(conn, now).map_err(|e| format!("retain: summaries: {e}"))?;
        self.evict_admission(w);
        if cut {
            w.conn.exec("CHECKPOINT", &[]).map_err(|e| format!("retain: checkpoint: {e}"))?;
        }
        self.reset_data_start();
        Ok(())
    }
}

/// fmt.Sscanf's %d on the start of s, as far as the digits go.
fn go_scan_int(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let st = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i == st {
        return None;
    }
    s[..i].parse().ok()
}
