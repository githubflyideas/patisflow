//! Which minutes of a period have any data recorded at all.

use super::db::{self, ts, Q, R};
use super::query::{bucket_index, data_from_mark, settled_to, Query, Series};
use super::Store;
use crate::tm;
use std::collections::HashSet;

impl Store {
    fn covered_minutes(&self, q: &Query, rollup: bool) -> R<HashSet<i64>> {
        let sql = if rollup {
            "SELECT DISTINCT ts FROM r_ts WHERE ts >= ? AND ts < ?".to_string()
        } else {
            format!("SELECT DISTINCT time_bucket(INTERVAL '60 seconds', ts) FROM {} WHERE ts >= ? AND ts < ?", self.source(q.from, q.to))
        };
        let rows = self.db.rows(&sql, &[ts(q.from), ts(q.to)])?;
        Ok(rows.iter().filter_map(|r| db::tsv(&r[0])).map(|t| tm::trunc(t, tm::MIN) / tm::SEC).collect())
    }

    pub fn partial(&self, q: &Query) -> R<bool> {
        let rollup = self.rollup_ok(q, false);
        let covered = self.covered_minutes(q, rollup)?;
        Ok(partial_data(q, &covered, self.data_start(), settled_to(q.to, rollup)))
    }

    pub(crate) fn finish_values(&self, se: &mut Series, q: &Query, start: i64, step: i64, rollup: bool, vals: Vec<Vec<f64>>, present: Vec<bool>) -> R<()> {
        let covered = self.covered_minutes(q, rollup)?;
        let n = se.times.len();
        let mut bc = vec![false; n];
        for m in &covered {
            let ti = bucket_index(m * tm::SEC, start, step);
            if ti >= 0 && (ti as usize) < n {
                bc[ti as usize] = true;
            }
        }
        for (i, p) in present.iter().enumerate() {
            if *p {
                bc[i] = true;
            }
        }
        se.values = vals.iter().map(|v| (0..n).map(|ti| if bc[ti] { Some(v[ti]) } else { None }).collect()).collect();
        let data_from = self.data_start();
        se.data_from = data_from_mark(start, data_from);
        se.partial = partial_data(q, &covered, data_from, settled_to(q.to, rollup));
        Ok(())
    }
}

pub(crate) fn partial_data(q: &Query, covered: &HashSet<i64>, data_from: i64, settled: i64) -> bool {
    if data_from != 0 && data_from > q.from {
        return true;
    }
    let mut end = q.to;
    if settled < end {
        end = settled;
    }
    if tm::now() - q.to < 2 * tm::MIN {
        let c = tm::trunc(tm::now(), tm::MIN);
        if c < end {
            end = c;
        }
    }
    let mut m = tm::trunc(q.from, tm::MIN);
    loop {
        if m < q.from {
            m += tm::MIN;
            continue;
        }
        if m + tm::MIN <= end {
            if !covered.contains(&(m / tm::SEC)) {
                return true;
            }
            m += tm::MIN;
            continue;
        }
        return false;
    }
}
