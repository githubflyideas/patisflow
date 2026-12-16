//! Zeroes counters that wrapped around in versions up to 1.6.0.

use super::db::{self, Q, R};
use super::{sql_path, Store};
use crate::logf;

const WRAP_LIMIT: u64 = 1 << 62;

impl Store {
    pub(crate) fn repair_wrapped(&self) -> R<()> {
        const KEY: &str = "repair_wrapped_v1";
        if !self.meta(KEY).is_empty() {
            return Ok(());
        }
        let l = WRAP_LIMIT;
        let bad = format!("bytes > {l} OR wire > {l} OR pkts > {l}");
        let mut fixed = 0i64;
        for t in ["hot", "r_ts", "r_host", "r_dim"] {
            let q = format!(
                "UPDATE {t} SET bytes = CASE WHEN bytes > {l} THEN 0 ELSE bytes END,
			wire = CASE WHEN wire > {l} THEN 0 ELSE wire END, pkts = CASE WHEN pkts > {l} THEN 0 ELSE pkts END
			WHERE {bad}"
            );
            fixed += self.db.exec(&q, &[]).map_err(|e| format!("repair {t}: {e}"))? as i64;
        }
        for g in self.segments() {
            let src = format!("'{}'", sql_path(&g.path));
            let n = db::i64v(&self.db.one(&format!("SELECT count(*) FROM read_parquet({src}) WHERE {bad}"), &[]).map_err(|e| format!("repair {}: {}", g.path, e))?[0]);
            if n == 0 {
                continue;
            }
            let tmp = format!("{}.repair", g.path);
            let q = format!(
                "COPY (SELECT * REPLACE (
			CASE WHEN bytes > {l} THEN 0::UBIGINT ELSE bytes END AS bytes,
			CASE WHEN wire > {l} THEN 0::UBIGINT ELSE wire END AS wire,
			CASE WHEN pkts > {l} THEN 0::UBIGINT ELSE pkts END AS pkts)
			FROM read_parquet({src}) ORDER BY ts, client) TO '{}' (FORMAT parquet, COMPRESSION zstd, ROW_GROUP_SIZE 122880)",
                sql_path(&tmp)
            );
            if let Err(e) = self.db.exec(&q, &[]) {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("repair {}: {}", g.path, e));
            }
            if let Err(e) = std::fs::rename(&tmp, &g.path) {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("repair {}: {}", g.path, crate::goerr::link_err("rename", &tmp, &g.path, &e)));
            }
            fixed += n;
        }
        if fixed > 0 {
            logf!("store: repaired {} records with impossible counters", fixed);
        }
        self.set_meta(KEY, "1")
    }
}
