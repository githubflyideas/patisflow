//! The store keeps flows in DuckDB: the current hour in a table, older
//! hours as Parquet files, plus small rollup tables for long time ranges.
//! The schema and file layout are the Go version's exactly, so a data
//! directory moves between the two.

pub mod db;
mod coverage;
mod exporter;
mod guard;
mod history;
pub mod purge;
pub mod query;
mod repair;
pub mod retention;
mod series;
mod summaries;

pub use exporter::StoredExporter;
pub use history::{History, HISTORY_HOURS};
pub use purge::PurgeSize;
pub use query::{settle, set_settle, step_for, Filter, Query, Record, Series, TopRow, Totals, LOCAL_IF};
pub use retention::{DETAIL_DAYS, RECORD_DAYS};
pub use summaries::SUMMARY_BUCKET;

use crate::logf;
use crate::tm;
use db::{err, ts, Pool, Q, R};
use duckdb::types::Value;
use duckdb::{appender_params_from_iter, Config, Connection};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};

/// One stored flow slice (one flow, one minute).
#[derive(Clone, Debug, Default)]
pub struct Row {
    pub ts: i64,
    pub src: String,
    pub dst: String,
    pub sport: u16,
    pub dport: u16,
    pub proto: u8,
    pub client: String,
    pub server: String,
    pub cli4: u32,
    pub srv4: u32,
    pub svc_port: u16,
    pub app: String,
    pub bytes: u64,
    pub wire: u64,
    pub pkts: u64,
    pub flows: u32,
    pub exporter: String,
    pub src_type: u8,
    pub in_if: u32,
    pub out_if: u32,
    pub vlan: u16,
    pub encap: u8,
    pub dir: u8,
    pub peer_cc: String,
    pub peer_org: String,
    pub segment: String,
    pub threat: String,
    pub tcp_flags: u8,
    pub mult: f32,
    pub samp_known: bool,
    pub dup: bool,
    pub cli_int: bool,
    pub srv_int: bool,
}

pub const DIR_OUTBOUND: u8 = 1;
pub const DIR_INBOUND: u8 = 2;
pub const DIR_INTERNAL: u8 = 3;
pub const DIR_TRANSIT: u8 = 4;

const FLOW_COLS: &str = "ts TIMESTAMP, src VARCHAR, dst VARCHAR, sport USMALLINT, dport USMALLINT, proto UTINYINT,
	client VARCHAR, server VARCHAR, cli4 UINTEGER, srv4 UINTEGER, svc_port USMALLINT, app VARCHAR,
	bytes UBIGINT, wire UBIGINT, pkts UBIGINT, flows UINTEGER, exporter VARCHAR, src_type UTINYINT,
	in_if UINTEGER, out_if UINTEGER, vlan USMALLINT, encap UTINYINT, dir UTINYINT,
	peer_cc VARCHAR, peer_asn UINTEGER, peer_org VARCHAR, segment VARCHAR, threat VARCHAR,
	tcp_flags UTINYINT, mult FLOAT, samp_known BOOLEAN, dup BOOLEAN, cli_int BOOLEAN, srv_int BOOLEAN";

fn schema() -> Vec<String> {
    vec![
        format!("CREATE TABLE IF NOT EXISTS hot ({FLOW_COLS})"),
        "CREATE TABLE IF NOT EXISTS segments (path VARCHAR PRIMARY KEY, min_ts TIMESTAMP, max_ts TIMESTAMP, rows UBIGINT)".into(),
        "CREATE TABLE IF NOT EXISTS r_ts (ts TIMESTAMP, app VARCHAR, bytes UBIGINT, wire UBIGINT, pkts UBIGINT, flows UBIGINT, exporter VARCHAR DEFAULT '', PRIMARY KEY (ts, app, exporter))".into(),
        "CREATE TABLE IF NOT EXISTS r_host (ts TIMESTAMP, ip VARCHAR, role UTINYINT, internal BOOLEAN, bytes UBIGINT, wire UBIGINT, pkts UBIGINT, flows UBIGINT, exporter VARCHAR DEFAULT '', PRIMARY KEY (ts, ip, role, internal, exporter))".into(),
        "CREATE TABLE IF NOT EXISTS r_dim (ts TIMESTAMP, dim VARCHAR, val VARCHAR, bytes UBIGINT, wire UBIGINT, pkts UBIGINT, flows UBIGINT, exporter VARCHAR DEFAULT '', PRIMARY KEY (ts, dim, val, exporter))".into(),
        "CREATE TABLE IF NOT EXISTS meta (k VARCHAR PRIMARY KEY, v VARCHAR)".into(),
        history::HISTORY_SCHEMA.into(),
    ]
}

pub type DiskSpaceFn = fn(&str) -> Option<(u64, u64)>;

/// Options configure a Store.
pub struct Options {
    pub dir: String,
    pub memory_fraction: f64,
    pub threads: i64,
    pub raw_days: i64,
    pub rollup_days: i64,
    pub accept_retention_change: bool,
    pub enforce_single_stream: bool,
    pub stream_agent: String,
    pub stream_sub_agent: u32,
    pub now: fn() -> i64,
    pub disk_space: DiskSpaceFn,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            dir: String::new(),
            memory_fraction: 0.0,
            threads: 0,
            raw_days: 0,
            rollup_days: 0,
            accept_retention_change: false,
            enforce_single_stream: false,
            stream_agent: String::new(),
            stream_sub_agent: 0,
            now: tm::now,
            disk_space: guard::disk_space,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Segment {
    pub path: String,
    pub min: i64,
    pub max: i64,
}

/// What the write lock guards: the writing connection and the per-hour
/// summary admissions.
pub(crate) struct W {
    pub conn: Connection,
    pub adm: HashMap<i64, summaries::HourAdmission>,
}

pub struct Store {
    pub(crate) opt: Options,
    pub(crate) guard: Mutex<guard::GuardState>,
    pub(crate) db: Pool,
    pub(crate) w: Mutex<W>,
    pub(crate) merged: bool,
    pub(crate) folded: AtomicU64,
    pub(crate) seg_cache: RwLock<Vec<Segment>>,
    ds: Mutex<(i64, Option<std::time::Instant>)>, // data start, when read
    retention: RwLock<(String, i64)>,             // last error, last success
}

/// Counters is one rollup accumulator.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Counters {
    pub bytes: u64,
    pub wire: u64,
    pub pkts: u64,
    pub flows: u64,
}

impl Counters {
    pub fn add(&mut self, o: &Counters) {
        self.bytes = self.bytes.saturating_add(o.bytes);
        self.wire = self.wire.saturating_add(o.wire);
        self.pkts = self.pkts.saturating_add(o.pkts);
        self.flows = self.flows.saturating_add(o.flows);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TSKey {
    pub ts: i64,
    pub app: String,
    pub exporter: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HostKey {
    pub ts: i64,
    pub ip: String,
    pub role: u8,
    pub internal: bool,
    pub exporter: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DimKey {
    pub ts: i64,
    pub dim: String,
    pub val: String,
    pub exporter: String,
}

pub type TSMap = HashMap<TSKey, Counters>;
pub type HostMap = HashMap<HostKey, Counters>;
pub type DimMap = HashMap<DimKey, Counters>;

pub(crate) fn sql_path(p: &str) -> String {
    p.replace('\'', "''")
}

pub fn total_memory() -> u64 {
    if let Ok(s) = std::fs::read_to_string("/proc/meminfo") {
        for line in s.lines() {
            let fs: Vec<&str> = line.split_whitespace().collect();
            if fs.len() >= 2 && fs[0] == "MemTotal:" {
                return fs[1].parse::<u64>().unwrap_or(0) * 1024;
            }
        }
    }
    4 << 30
}

fn cpus() -> i64 {
    std::thread::available_parallelism().map(|n| n.get() as i64).unwrap_or(1)
}

/// Run f in a transaction on conn.
pub(crate) fn tx<T>(conn: &Connection, f: impl FnOnce(&Connection) -> R<T>) -> R<T> {
    conn.execute_batch("BEGIN TRANSACTION").map_err(err)?;
    match f(conn) {
        Ok(v) => match conn.execute_batch("COMMIT") {
            Ok(()) => Ok(v),
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(err(e))
            }
        },
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

impl Store {
    /// Open creates or opens the store in opt.dir.
    pub fn open(mut opt: Options) -> R<Store> {
        if opt.memory_fraction <= 0.0 {
            opt.memory_fraction = 0.10;
        }
        if opt.threads <= 0 {
            opt.threads = cpus() - 1;
            if opt.threads < 2 {
                opt.threads = 2.min(cpus());
            }
        }
        if opt.raw_days <= 0 {
            opt.raw_days = 2;
        }
        if opt.rollup_days <= 0 {
            opt.rollup_days = 2;
        }
        let dir = PathBuf::from(&opt.dir);
        let dbfile = dir.join("traffic66.duckdb");
        let existed = match std::fs::metadata(&dbfile) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(crate::goerr::path_err("stat", &dbfile, &e)),
        };
        std::fs::create_dir_all(dir.join("raw")).map_err(|e| crate::goerr::path_err("mkdir", &dir.join("raw"), &e))?;
        let tmp = dir.join("tmp");
        if let Err(e) = std::fs::create_dir_all(&tmp) {
            return Err(format!(
                "cannot create the database's temporary directory {}: {}",
                tmp.display(),
                crate::goerr::path_err("mkdir", &tmp, &e)
            ));
        }
        let mut mem_mb = (total_memory() as f64 * opt.memory_fraction / (1u64 << 20) as f64) as i64;
        if mem_mb < 256 {
            mem_mb = 256;
        }
        let cfg = Config::default()
            .with("autoinstall_known_extensions", "false")
            .and_then(|c| c.with("autoload_known_extensions", "false"))
            .and_then(|c| c.with("home_directory", &opt.dir))
            .and_then(|c| c.with("temp_directory", tmp.to_string_lossy()))
            .map_err(err)?;
        let base = match Connection::open_with_flags(&dbfile, cfg) {
            Ok(c) => c,
            Err(e) => {
                let es = e.to_string();
                if es.contains("lock") {
                    return Err(format!("the data directory {} is in use by another vyos-sflow process ({})", opt.dir, es));
                }
                return Err(format!("cannot open the database in {}: {}", opt.dir, es));
            }
        };
        let init = |c: &Connection| -> R<()> {
            for q in [
                format!("SET memory_limit='{mem_mb}MB'"),
                format!("SET threads={}", opt.threads),
                "SET preserve_insertion_order=false".to_string(),
            ] {
                c.execute_batch(&q).map_err(|e| format!("database setup failed ({q}): {e}"))?;
            }
            Ok(())
        };
        let mut conns = Vec::new();
        for _ in 0..4 {
            let c = base.try_clone().map_err(err)?;
            init(&c)?;
            conns.push(c);
        }
        let wconn = base.try_clone().map_err(err)?;
        init(&wconn)?;
        drop(base);
        let mut s = Store {
            opt,
            guard: Mutex::new(guard::GuardState::default()),
            db: Pool::new(conns),
            w: Mutex::new(W { conn: wconn, adm: HashMap::new() }),
            merged: false,
            folded: AtomicU64::new(0),
            seg_cache: RwLock::new(Vec::new()),
            ds: Mutex::new((0, None)),
            retention: RwLock::new((String::new(), 0)),
        };
        s.authorize_open(existed)?;
        for q in schema() {
            s.db.exec(&q, &[]).map_err(|e| format!("schema: {e}"))?;
        }
        for table in ["r_ts", "r_host", "r_dim", "r_hour"] {
            let r = s
                .db
                .one(
                    "SELECT count(*) FROM information_schema.columns WHERE table_schema = 'main' AND table_name = ? AND column_name = 'exporter'",
                    &[Value::Text(table.into())],
                )
                .map_err(|e| format!("schema: {e}"))?;
            if db::i64v(&r[0]) > 0 {
                continue;
            }
            s.db.exec(&format!("ALTER TABLE {table} ADD COLUMN exporter VARCHAR DEFAULT ''"), &[]).map_err(|e| format!("schema: {e}"))?;
            s.db.exec(&format!("UPDATE {table} SET exporter = '' WHERE exporter IS NULL"), &[]).map_err(|e| format!("schema: {e}"))?;
        }
        s.merged = s.migrate_summaries();
        s.load_summary_guard();
        s.load_segments()?;
        s.retain((s.opt.now)())?;
        s.record_policy()?;
        if let Err(e) = s.repair_wrapped() {
            logf!("store: {}", e);
        }
        logf!("store: {}, DuckDB memory limit {} MB, {} threads", s.opt.dir, mem_mb, s.opt.threads);
        Ok(s)
    }

    /// AppendRows writes flow slices.
    pub fn append_rows(&self, rows: &[Row]) -> R<()> {
        let w = self.w.lock().unwrap();
        let cut = (self.opt.now)() - self.opt.raw_days * tm::DAY;
        let mut app = w.conn.appender("hot").map_err(err)?;
        for r in rows {
            if r.ts < cut {
                continue;
            }
            let vals: Vec<Value> = vec![
                ts(r.ts),
                Value::Text(r.src.clone()),
                Value::Text(r.dst.clone()),
                Value::USmallInt(r.sport),
                Value::USmallInt(r.dport),
                Value::UTinyInt(r.proto),
                Value::Text(r.client.clone()),
                Value::Text(r.server.clone()),
                Value::UInt(r.cli4),
                Value::UInt(r.srv4),
                Value::USmallInt(r.svc_port),
                Value::Text(r.app.clone()),
                Value::UBigInt(r.bytes),
                Value::UBigInt(r.wire),
                Value::UBigInt(r.pkts),
                Value::UInt(r.flows),
                Value::Text(r.exporter.clone()),
                Value::UTinyInt(r.src_type),
                Value::UInt(r.in_if),
                Value::UInt(r.out_if),
                Value::USmallInt(r.vlan),
                Value::UTinyInt(r.encap),
                Value::UTinyInt(r.dir),
                Value::Text(r.peer_cc.clone()),
                Value::UInt(0),
                Value::Text(r.peer_org.clone()),
                Value::Text(r.segment.clone()),
                Value::Text(r.threat.clone()),
                Value::UTinyInt(r.tcp_flags),
                Value::Float(r.mult),
                Value::Boolean(r.samp_known),
                Value::Boolean(r.dup),
                Value::Boolean(r.cli_int),
                Value::Boolean(r.srv_int),
            ];
            app.append_row(appender_params_from_iter(vals)).map_err(err)?;
        }
        app.flush().map_err(err)
    }

    /// AppendRollups writes one flush of rollup rows. Rows older than the
    /// summary retention, or than the disk guard's summary cut, are
    /// dropped; keys past the per-hour caps fold into the overflow bucket.
    pub fn append_rollups(&self, tsm: &TSMap, host: &HostMap, dim: &DimMap) -> R<()> {
        let mut w = self.w.lock().unwrap();
        let mut cut = (self.opt.now)() - self.opt.rollup_days * tm::DAY;
        let g = self.summary_guard_cut();
        if g > cut {
            cut = g;
        }
        let (ots, ohost, odim) = self.fold_rollups(&mut w, tsm, host, dim, cut)?;
        self.evict_admission(&mut w);
        self.write_rollups(&w.conn, &ots, &ohost, &odim)
    }

    /// Seal moves every hot row older than the current hour (with a grace
    /// period for late records) into a Parquet file.
    pub fn seal(&self, now: i64) -> R<()> {
        let boundary = tm::trunc(now - 5 * tm::MIN, tm::HOUR);
        let w = self.w.lock().unwrap();
        let c = &w.conn;
        let r = c.one("SELECT count(*), min(ts), max(ts) FROM hot WHERE ts < ?", &[ts(boundary)])?;
        let n = db::i64v(&r[0]);
        if n == 0 {
            return Ok(());
        }
        let mn = db::tsv(&r[1]).unwrap_or(0);
        let mx = db::tsv(&r[2]).unwrap_or(0);
        let name = format!("{}_{}.parquet", tm::fmt(mx, "%Y-%m-%dT%H"), crate::timefmt::unix_nano(tm::to_sys(now)));
        let day = Path::new(&self.opt.dir).join("raw").join(tm::fmt(mx, "%Y-%m-%d"));
        let path = day.join(&name);
        std::fs::create_dir_all(&day).map_err(|e| crate::goerr::path_err("mkdir", &day, &e))?;
        let pstr = path.to_string_lossy().to_string();
        let q = format!(
            "COPY (SELECT * FROM hot WHERE ts < ? ORDER BY ts, client) TO '{}' (FORMAT parquet, COMPRESSION zstd, ROW_GROUP_SIZE 122880)",
            sql_path(&pstr)
        );
        c.exec(&q, &[ts(boundary)]).map_err(|e| format!("seal: {e}"))?;
        tx(c, |c| {
            c.exec("INSERT INTO segments VALUES (?, ?, ?, ?)", &[Value::Text(pstr.clone()), ts(mn), ts(mx), Value::UBigInt(n as u64)])?;
            c.exec("DELETE FROM hot WHERE ts < ?", &[ts(boundary)])?;
            Ok(())
        })?;
        self.load_segments()?;
        c.exec("CHECKPOINT", &[]).map_err(|e| format!("seal: checkpoint: {e}"))?;
        logf!("store: sealed {} rows into {}", n, name);
        self.load_segments()
    }

    pub(crate) fn load_segments(&self) -> R<()> {
        let rows = self.db.rows("SELECT path, min_ts, max_ts FROM segments ORDER BY min_ts", &[])?;
        let mut segs = Vec::new();
        for r in rows {
            let g = Segment { path: db::strv(&r[0]), min: db::tsv(&r[1]).unwrap_or(0), max: db::tsv(&r[2]).unwrap_or(0) };
            if std::fs::metadata(&g.path).is_ok() {
                segs.push(g);
            }
        }
        *self.seg_cache.write().unwrap() = segs;
        Ok(())
    }

    pub(crate) fn segments(&self) -> Vec<Segment> {
        self.seg_cache.read().unwrap().clone()
    }

    /// Source returns a SQL relation over all flow rows overlapping [from, to).
    pub fn source(&self, from: i64, to: i64) -> String {
        let files: Vec<String> = self
            .seg_cache
            .read()
            .unwrap()
            .iter()
            .filter(|g| !(g.max < from || g.min >= to))
            .map(|g| format!("'{}'", sql_path(&g.path)))
            .collect();
        if files.is_empty() {
            return "hot".into();
        }
        format!("(SELECT * FROM hot UNION ALL BY NAME SELECT * FROM read_parquet([{}]))", files.join(","))
    }

    pub(crate) fn source_all(&self) -> String {
        self.source(tm::ZERO, 253402214400 * tm::SEC) // 9999-12-31
    }

    /// DataStart is the time of the oldest stored row, raw or summarised,
    /// or 0 when nothing is stored. Read again at most once a minute.
    pub fn data_start(&self) -> i64 {
        let mut g = self.ds.lock().unwrap();
        if g.0 != 0 {
            if let Some(at) = g.1 {
                if at.elapsed() < std::time::Duration::from_secs(60) {
                    return g.0;
                }
            }
        }
        let v = self
            .db
            .row("SELECT min(m) FROM (SELECT min(ts) AS m FROM hot UNION ALL SELECT min(min_ts) FROM segments UNION ALL SELECT min(ts) FROM r_ts)", &[])
            .ok()
            .flatten()
            .and_then(|r| db::tsv(&r[0]));
        *g = (v.unwrap_or(0), Some(std::time::Instant::now()));
        g.0
    }

    pub(crate) fn reset_data_start(&self) {
        *self.ds.lock().unwrap() = (0, None);
    }

    pub fn usage(&self) -> Usage {
        let mut u = Usage::default();
        if let Ok(Some(r)) = self.db.row("SELECT count(*) FROM hot", &[]) {
            u.hot_rows = db::i64v(&r[0]);
        }
        let mut oldest = None;
        if let Ok(Some(r)) = self.db.row("SELECT count(*), coalesce(sum(rows),0), min(min_ts) FROM segments", &[]) {
            u.segments = db::i64v(&r[0]);
            u.segment_rows = db::i64v(&r[1]);
            oldest = db::tsv(&r[2]);
        }
        u.oldest = match oldest {
            Some(t) => t,
            None => self.db.row("SELECT min(ts) FROM hot", &[]).ok().flatten().and_then(|r| db::tsv(&r[0])).unwrap_or(tm::ZERO),
        };
        u.disk_bytes = dir_size(Path::new(&self.opt.dir));
        u
    }

    pub fn meta(&self, k: &str) -> String {
        self.db
            .row("SELECT v FROM meta WHERE k = ?", &[Value::Text(k.into())])
            .ok()
            .flatten()
            .map(|r| db::strv(&r[0]))
            .unwrap_or_default()
    }

    pub fn set_meta(&self, k: &str, v: &str) -> R<()> {
        self.db
            .exec("INSERT INTO meta VALUES (?, ?) ON CONFLICT (k) DO UPDATE SET v = excluded.v", &[Value::Text(k.into()), Value::Text(v.into())])
            .map(|_| ())
    }

    pub fn summary_folded(&self) -> u64 {
        self.folded.load(Ordering::Relaxed)
    }

    pub fn retention_days(&self) -> i64 {
        self.opt.raw_days
    }

    pub fn summary_days(&self) -> i64 {
        if self.opt.rollup_days > 2 {
            self.opt.rollup_days - 1
        } else {
            self.opt.rollup_days
        }
    }

    pub fn dir(&self) -> &str {
        &self.opt.dir
    }

    pub fn close(&self) {
        let w = self.w.lock().unwrap();
        let _ = w.conn.execute_batch("CHECKPOINT");
    }
}

#[derive(Default, Debug)]
pub struct Usage {
    pub hot_rows: i64,
    pub segments: i64,
    pub segment_rows: i64,
    pub disk_bytes: i64,
    pub oldest: i64,
}

fn dir_size(p: &Path) -> i64 {
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            if let Ok(ft) = e.file_type() {
                if ft.is_dir() {
                    n += dir_size(&e.path());
                } else if let Ok(m) = e.metadata() {
                    n += m.len() as i64;
                }
            }
        }
    }
    n
}
