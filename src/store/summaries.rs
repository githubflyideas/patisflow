//! Summary rows merge on their key, are capped per hour (keys past the cap
//! fold into "__other__"), and the disk guard may cut the oldest. See the
//! Go version's summaries.go for the reasoning; this follows it exactly.

use super::db::{self, err, ts, Q, R};
use super::{tx, Counters, DimKey, DimMap, HostKey, HostMap, Store, TSKey, TSMap, W};
use crate::logf;
use crate::tm;
use duckdb::types::Value;
use duckdb::{appender_params_from_iter, Connection};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;

pub(crate) const OVERFLOW_KEY: &str = "__other__";
const MAX_HOSTS_PER_HOUR: usize = 8192;
const MAX_APPS_PER_HOUR: usize = 512;
const MAX_DIM_VALS_PER_HOUR: usize = 2048;

/// The bucket the host and dimension summaries are keyed by.
pub const SUMMARY_BUCKET: i64 = 5 * tm::MIN;

fn dim_cap(dim: &str) -> usize {
    if dim == "app" {
        MAX_APPS_PER_HOUR
    } else {
        MAX_DIM_VALS_PER_HOUR
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct HostId {
    ip: String,
    role: u8,
    internal: bool,
}

#[derive(Default)]
pub(crate) struct HourAdmission {
    hosts: HashSet<HostId>,
    hosts_full: bool,
    apps: HashSet<String>,
    apps_full: bool,
    dims: HashMap<String, HashSet<String>>,
    dims_full: HashMap<String, bool>,
}

fn add_to<K: std::hash::Hash + Eq>(m: &mut HashMap<K, Counters>, k: K, c: &Counters) {
    m.entry(k).or_default().add(c);
}

impl Store {
    fn admission<'a>(&self, w: &'a mut W, hour: i64) -> R<&'a mut HourAdmission> {
        if !w.adm.contains_key(&hour) {
            let mut a = HourAdmission::default();
            let to = hour + tm::HOUR;
            let rows = w.conn.rows(
                "SELECT ip, role, internal FROM r_host
		WHERE ts >= ? AND ts < ? AND ip <> ? GROUP BY 1, 2, 3 LIMIT ?",
                &[ts(hour), ts(to), Value::Text(OVERFLOW_KEY.into()), Value::BigInt(MAX_HOSTS_PER_HOUR as i64 + 1)],
            )?;
            for r in rows {
                a.hosts.insert(HostId { ip: db::strv(&r[0]), role: db::u64v(&r[1]) as u8, internal: db::boolv(&r[2]) });
            }
            a.hosts_full = a.hosts.len() > MAX_HOSTS_PER_HOUR;
            let rows = w.conn.rows(
                "SELECT v FROM (
			SELECT app AS v FROM r_ts WHERE ts >= ? AND ts < ?
			UNION SELECT val FROM r_dim WHERE dim = 'app' AND ts >= ? AND ts < ?)
		WHERE v <> ? LIMIT ?",
                &[ts(hour), ts(to), ts(hour), ts(to), Value::Text(OVERFLOW_KEY.into()), Value::BigInt(MAX_APPS_PER_HOUR as i64 + 1)],
            )?;
            for r in rows {
                a.apps.insert(db::strv(&r[0]));
            }
            a.apps_full = a.apps.len() > MAX_APPS_PER_HOUR;
            w.adm.insert(hour, a);
        }
        Ok(w.adm.get_mut(&hour).unwrap())
    }

    fn dim_admission(conn: &Connection, a: &mut HourAdmission, hour: i64, dim: &str) -> R<()> {
        if a.dims.contains_key(dim) {
            return Ok(());
        }
        let mut set = HashSet::new();
        let rows = conn.rows(
            "SELECT val FROM r_dim
		WHERE dim = ? AND ts >= ? AND ts < ? AND val <> ? GROUP BY 1 LIMIT ?",
            &[Value::Text(dim.into()), ts(hour), ts(hour + tm::HOUR), Value::Text(OVERFLOW_KEY.into()), Value::BigInt(dim_cap(dim) as i64 + 1)],
        )?;
        for r in rows {
            set.insert(db::strv(&r[0]));
        }
        a.dims_full.insert(dim.into(), set.len() > dim_cap(dim));
        a.dims.insert(dim.into(), set);
        Ok(())
    }

    pub(crate) fn evict_admission(&self, w: &mut W) {
        let mut keep = tm::trunc((self.opt.now)() - 4 * tm::HOUR, tm::HOUR);
        let cut = self.summary_guard_cut();
        if cut > keep {
            keep = cut;
        }
        w.adm.retain(|h, _| *h >= keep);
    }

    pub(crate) fn fold_rollups(&self, w: &mut W, tsm: &TSMap, host: &HostMap, dim: &DimMap, cut: i64) -> R<(TSMap, HostMap, DimMap)> {
        let mut ots = TSMap::new();
        let mut ohost = HostMap::new();
        let mut odim = DimMap::new();

        // Hosts, grouped by hour, largest first.
        let mut by_hour: HashMap<i64, Vec<&HostKey>> = HashMap::new();
        for k in host.keys() {
            if k.ts < cut {
                continue;
            }
            by_hour.entry(tm::trunc(k.ts, tm::HOUR)).or_default().push(k);
        }
        for (hour, mut keys) in by_hour {
            keys.sort_by(|a, b| host[*b].wire.cmp(&host[*a].wire).then_with(|| a.ip.cmp(&b.ip)));
            let a = self.admission(w, hour)?;
            for k in keys {
                let c = &host[k];
                if k.ip == OVERFLOW_KEY {
                    add_to(&mut ohost, k.clone(), c);
                    continue;
                }
                let id = HostId { ip: k.ip.clone(), role: k.role, internal: k.internal };
                if a.hosts.contains(&id) {
                    add_to(&mut ohost, k.clone(), c);
                    continue;
                }
                if !a.hosts_full && a.hosts.len() < MAX_HOSTS_PER_HOUR {
                    a.hosts.insert(id);
                    add_to(&mut ohost, k.clone(), c);
                    continue;
                }
                self.folded.fetch_add(1, Ordering::Relaxed);
                let mut nk = k.clone();
                nk.ip = OVERFLOW_KEY.into();
                add_to(&mut ohost, nk, c);
            }
        }

        // Applications: r_ts rows and r_dim app rows share one admission.
        let mut app_wire: HashMap<i64, HashMap<String, u64>> = HashMap::new();
        let mut note = |t: i64, app: &str, wire: u64| {
            let m = app_wire.entry(tm::trunc(t, tm::HOUR)).or_default();
            let e = m.entry(app.to_string()).or_insert(0);
            if wire > *e {
                *e = wire;
            }
        };
        for (k, c) in tsm {
            if k.ts >= cut {
                note(k.ts, &k.app, c.wire);
            }
        }
        for (k, c) in dim {
            if k.dim == "app" && k.ts >= cut {
                note(k.ts, &k.val, c.wire);
            }
        }
        let mut fold_app: HashMap<i64, HashSet<String>> = HashMap::new();
        for (hour, m) in app_wire {
            let a = self.admission(w, hour)?;
            let mut apps: Vec<&String> = m.keys().collect();
            apps.sort_by(|x, y| m[*y].cmp(&m[*x]).then_with(|| x.cmp(y)));
            let mut fold = HashSet::new();
            for app in apps {
                if app == OVERFLOW_KEY || a.apps.contains(app) {
                    continue;
                }
                if !a.apps_full && a.apps.len() < MAX_APPS_PER_HOUR {
                    a.apps.insert(app.clone());
                    continue;
                }
                fold.insert(app.clone());
            }
            fold_app.insert(hour, fold);
        }
        let app_folded = |t: i64, app: &str| fold_app.get(&tm::trunc(t, tm::HOUR)).map(|f| f.contains(app)).unwrap_or(false);
        for (k, c) in tsm {
            if k.ts < cut {
                continue;
            }
            let mut k = k.clone();
            if app_folded(k.ts, &k.app) {
                self.folded.fetch_add(1, Ordering::Relaxed);
                k.app = OVERFLOW_KEY.into();
            }
            add_to(&mut ots, k, c);
        }

        // The other dimensions, grouped by hour and dimension.
        let mut by_hd: HashMap<(i64, String), Vec<&DimKey>> = HashMap::new();
        for (k, c) in dim {
            if k.ts < cut {
                continue;
            }
            if k.dim == "app" {
                let mut nk = k.clone();
                if app_folded(k.ts, &k.val) {
                    self.folded.fetch_add(1, Ordering::Relaxed);
                    nk.val = OVERFLOW_KEY.into();
                }
                add_to(&mut odim, nk, c);
                continue;
            }
            by_hd.entry((tm::trunc(k.ts, tm::HOUR), k.dim.clone())).or_default().push(k);
        }
        for ((hour, d), mut keys) in by_hd {
            keys.sort_by(|a, b| dim[*b].wire.cmp(&dim[*a].wire).then_with(|| a.val.cmp(&b.val)));
            self.admission(w, hour)?;
            let conn = &w.conn;
            let a = w.adm.get_mut(&hour).unwrap();
            Self::dim_admission(conn, a, hour, &d)?;
            let full = *a.dims_full.get(&d).unwrap_or(&false);
            let set = a.dims.get_mut(&d).unwrap();
            for k in keys {
                let c = &dim[k];
                if k.val == OVERFLOW_KEY || set.contains(&k.val) {
                    add_to(&mut odim, k.clone(), c);
                    continue;
                }
                if !full && set.len() < dim_cap(&d) {
                    set.insert(k.val.clone());
                    add_to(&mut odim, k.clone(), c);
                    continue;
                }
                self.folded.fetch_add(1, Ordering::Relaxed);
                let mut nk = k.clone();
                nk.val = OVERFLOW_KEY.into();
                add_to(&mut odim, nk, c);
            }
        }
        Ok((ots, ohost, odim))
    }

    pub(crate) fn write_rollups(&self, conn: &Connection, tsm: &TSMap, host: &HostMap, dim: &DimMap) -> R<()> {
        let ts_row = |k: &TSKey, c: &Counters| {
            vec![ts(k.ts), Value::Text(k.app.clone()), Value::UBigInt(c.bytes), Value::UBigInt(c.wire), Value::UBigInt(c.pkts), Value::UBigInt(c.flows), Value::Text(k.exporter.clone())]
        };
        let host_row = |k: &HostKey, c: &Counters| {
            vec![
                ts(k.ts),
                Value::Text(k.ip.clone()),
                Value::UTinyInt(k.role),
                Value::Boolean(k.internal),
                Value::UBigInt(c.bytes),
                Value::UBigInt(c.wire),
                Value::UBigInt(c.pkts),
                Value::UBigInt(c.flows),
                Value::Text(k.exporter.clone()),
            ]
        };
        let dim_row = |k: &DimKey, c: &Counters| {
            vec![
                ts(k.ts),
                Value::Text(k.dim.clone()),
                Value::Text(k.val.clone()),
                Value::UBigInt(c.bytes),
                Value::UBigInt(c.wire),
                Value::UBigInt(c.pkts),
                Value::UBigInt(c.flows),
                Value::Text(k.exporter.clone()),
            ]
        };
        if !self.merged {
            let mut a = conn.appender("r_ts").map_err(err)?;
            for (k, c) in tsm {
                a.append_row(appender_params_from_iter(ts_row(k, c))).map_err(err)?;
            }
            a.flush().map_err(err)?;
            let mut a = conn.appender("r_host").map_err(err)?;
            for (k, c) in host {
                a.append_row(appender_params_from_iter(host_row(k, c))).map_err(err)?;
            }
            a.flush().map_err(err)?;
            let mut a = conn.appender("r_dim").map_err(err)?;
            for (k, c) in dim {
                a.append_row(appender_params_from_iter(dim_row(k, c))).map_err(err)?;
            }
            return a.flush().map_err(err);
        }
        let stage = |table: &str, ddl: &str, conflict: &str, rows: Vec<Vec<Value>>| -> R<()> {
            conn.execute_batch(&format!("CREATE OR REPLACE TEMP TABLE stage_{table} ({ddl})")).map_err(err)?;
            {
                let mut a = conn.appender_to_catalog_and_db(&format!("stage_{table}"), "temp", "main").map_err(err)?;
                for r in rows {
                    a.append_row(appender_params_from_iter(r)).map_err(err)?;
                }
                a.flush().map_err(err)?;
            }
            let q = format!(
                "INSERT INTO {table} SELECT * FROM stage_{table} ON CONFLICT ({conflict}) DO UPDATE SET {}, {}, {}, {}",
                sat_add_sql(table, "bytes"),
                sat_add_sql(table, "wire"),
                sat_add_sql(table, "pkts"),
                sat_add_sql(table, "flows")
            );
            conn.execute_batch(&q).map_err(err)?;
            conn.execute_batch(&format!("DROP TABLE stage_{table}")).map_err(err)
        };
        if !tsm.is_empty() {
            stage(
                "r_ts",
                "ts TIMESTAMP, app VARCHAR, bytes UBIGINT, wire UBIGINT, pkts UBIGINT, flows UBIGINT, exporter VARCHAR",
                "ts, app, exporter",
                tsm.iter().map(|(k, c)| ts_row(k, c)).collect(),
            )?;
        }
        if !host.is_empty() {
            stage(
                "r_host",
                "ts TIMESTAMP, ip VARCHAR, role UTINYINT, internal BOOLEAN, bytes UBIGINT, wire UBIGINT, pkts UBIGINT, flows UBIGINT, exporter VARCHAR",
                "ts, ip, role, internal, exporter",
                host.iter().map(|(k, c)| host_row(k, c)).collect(),
            )?;
        }
        if !dim.is_empty() {
            stage(
                "r_dim",
                "ts TIMESTAMP, dim VARCHAR, val VARCHAR, bytes UBIGINT, wire UBIGINT, pkts UBIGINT, flows UBIGINT, exporter VARCHAR",
                "ts, dim, val, exporter",
                dim.iter().map(|(k, c)| dim_row(k, c)).collect(),
            )?;
        }
        Ok(())
    }

    /// Rebuilds any summary table that has no primary key including the
    /// exporter into a keyed table. Returns whether the tables are keyed.
    pub(crate) fn migrate_summaries(&self) -> bool {
        let rows = match self.db.rows(
            "SELECT table_name FROM information_schema.key_column_usage
		WHERE table_schema = 'main' AND column_name = 'exporter'
		AND table_name IN ('r_ts', 'r_host', 'r_dim')",
            &[],
        ) {
            Ok(r) => r,
            Err(e) => {
                logf!("store: summary tables: {}; keeping append mode", e);
                return false;
            }
        };
        let keyed: HashSet<String> = rows.iter().map(|r| db::strv(&r[0])).collect();
        let conn = self.db.get();
        let mut rebuilt = Vec::new();
        let res = tx(&conn, |c| {
            for (name, ddl, keys) in SUMMARY_TABLES {
                if keyed.contains(*name) {
                    continue;
                }
                if let Err(e) = rebuild_summary(c, name, ddl, keys) {
                    return Err(format!("\u{0}{name}\u{0}{e}"));
                }
                rebuilt.push(name.to_string());
            }
            Ok(())
        });
        if let Err(e) = res {
            if let Some(rest) = e.strip_prefix('\u{0}') {
                let (name, e) = rest.split_once('\u{0}').unwrap_or(("", rest));
                logf!("store: rebuilding {} as a keyed table failed ({}); keeping append mode", name, e);
            } else {
                logf!("store: summary tables: {}; keeping append mode", e);
            }
            return false;
        }
        if !rebuilt.is_empty() {
            logf!("store: summary tables [{}] rebuilt as keyed tables; duplicate rows merged", rebuilt.join(" "));
        }
        true
    }
}

const SUMMARY_TABLES: &[(&str, &str, &str)] = &[
    ("r_ts", "ts TIMESTAMP, app VARCHAR, bytes UBIGINT, wire UBIGINT, pkts UBIGINT, flows UBIGINT, exporter VARCHAR DEFAULT ''", "ts, app, exporter"),
    (
        "r_host",
        "ts TIMESTAMP, ip VARCHAR, role UTINYINT, internal BOOLEAN, bytes UBIGINT, wire UBIGINT, pkts UBIGINT, flows UBIGINT, exporter VARCHAR DEFAULT ''",
        "ts, ip, role, internal, exporter",
    ),
    ("r_dim", "ts TIMESTAMP, dim VARCHAR, val VARCHAR, bytes UBIGINT, wire UBIGINT, pkts UBIGINT, flows UBIGINT, exporter VARCHAR DEFAULT ''", "ts, dim, val, exporter"),
];

pub(crate) fn sat_sum(col: &str) -> String {
    format!("CAST(CASE WHEN sum({col}) > 18446744073709551615::HUGEINT THEN 18446744073709551615::HUGEINT ELSE sum({col}) END AS UBIGINT)")
}

fn sat_add_sql(table: &str, col: &str) -> String {
    format!("{col} = CAST(least({table}.{col}::HUGEINT + excluded.{col}::HUGEINT, 18446744073709551615::HUGEINT) AS UBIGINT)")
}

fn rebuild_summary(c: &Connection, name: &str, ddl: &str, keys: &str) -> R<()> {
    c.execute_batch(&format!("CREATE TABLE {name}_new ({ddl}, PRIMARY KEY ({keys}))")).map_err(err)?;
    c.execute_batch(&format!(
        "INSERT INTO {name}_new ({keys}, bytes, wire, pkts, flows) SELECT {keys}, {}, {}, {}, {} FROM {name} GROUP BY {keys}",
        sat_sum("bytes"),
        sat_sum("wire"),
        sat_sum("pkts"),
        sat_sum("flows")
    ))
    .map_err(err)?;
    c.execute_batch(&format!("DROP TABLE {name}")).map_err(err)?;
    c.execute_batch(&format!("ALTER TABLE {name}_new RENAME TO {name}")).map_err(err)
}
