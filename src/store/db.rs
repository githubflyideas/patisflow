//! A small layer over duckdb-rs: a bounded connection pool like Go's
//! database/sql pool of four, and rows read as plain values.

use duckdb::types::{TimeUnit, Value};
use duckdb::{params_from_iter, Connection};
use std::ops::Deref;
use std::sync::{Condvar, Mutex};

pub type R<T> = Result<T, String>;

pub fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// A timestamp parameter, microseconds since the Unix epoch (UTC).
pub fn ts(us: i64) -> Value {
    Value::Timestamp(TimeUnit::Microsecond, us)
}

pub struct Pool {
    conns: Mutex<Vec<Connection>>,
    cv: Condvar,
}

pub struct Pooled<'a> {
    pool: &'a Pool,
    conn: Option<Connection>,
}

impl Deref for Pooled<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.conn.as_ref().unwrap()
    }
}

impl Drop for Pooled<'_> {
    fn drop(&mut self) {
        if let Some(c) = self.conn.take() {
            self.pool.conns.lock().unwrap().push(c);
            self.pool.cv.notify_one();
        }
    }
}

impl Pool {
    pub fn new(conns: Vec<Connection>) -> Pool {
        Pool { conns: Mutex::new(conns), cv: Condvar::new() }
    }
    pub fn get(&self) -> Pooled<'_> {
        let mut g = self.conns.lock().unwrap();
        loop {
            if let Some(c) = g.pop() {
                return Pooled { pool: self, conn: Some(c) };
            }
            g = self.cv.wait(g).unwrap();
        }
    }
}

pub trait Q {
    fn rows(&self, sql: &str, args: &[Value]) -> R<Vec<Vec<Value>>>;
    fn row(&self, sql: &str, args: &[Value]) -> R<Option<Vec<Value>>> {
        Ok(self.rows(sql, args)?.into_iter().next())
    }
    /// One row that must exist (an aggregate).
    fn one(&self, sql: &str, args: &[Value]) -> R<Vec<Value>> {
        self.row(sql, args)?.ok_or_else(|| "sql: no rows in result set".to_string())
    }
    fn exec(&self, sql: &str, args: &[Value]) -> R<usize>;
}

impl Q for Connection {
    fn rows(&self, sql: &str, args: &[Value]) -> R<Vec<Vec<Value>>> {
        let mut st = self.prepare(sql).map_err(err)?;
        let mut rows = st.query(params_from_iter(args.iter())).map_err(err)?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().map_err(err)? {
            let n = r.as_ref().column_count();
            let mut v = Vec::with_capacity(n);
            for i in 0..n {
                v.push(r.get::<_, Value>(i).map_err(err)?);
            }
            out.push(v);
        }
        Ok(out)
    }
    fn exec(&self, sql: &str, args: &[Value]) -> R<usize> {
        if args.is_empty() {
            // statements without parameters (several may be allowed)
            let mut st = self.prepare(sql).map_err(err)?;
            return st.execute([]).map_err(err);
        }
        let mut st = self.prepare(sql).map_err(err)?;
        st.execute(params_from_iter(args.iter())).map_err(err)
    }
}

impl Q for Pool {
    fn rows(&self, sql: &str, args: &[Value]) -> R<Vec<Vec<Value>>> {
        self.get().rows(sql, args)
    }
    fn exec(&self, sql: &str, args: &[Value]) -> R<usize> {
        self.get().exec(sql, args)
    }
}

pub fn u64v(v: &Value) -> u64 {
    match *v {
        Value::UBigInt(x) => x,
        Value::BigInt(x) => x.max(0) as u64,
        Value::Int(x) => x.max(0) as u64,
        Value::UInt(x) => x as u64,
        Value::USmallInt(x) => x as u64,
        Value::UTinyInt(x) => x as u64,
        Value::SmallInt(x) => x.max(0) as u64,
        Value::TinyInt(x) => x.max(0) as u64,
        Value::HugeInt(x) => x.clamp(0, u64::MAX as i128) as u64,
        Value::UHugeInt(x) => x.min(u64::MAX as u128) as u64,
        Value::Double(x) => x as u64,
        Value::Float(x) => x as u64,
        Value::Boolean(b) => b as u64,
        _ => 0,
    }
}

pub fn i64v(v: &Value) -> i64 {
    match *v {
        Value::BigInt(x) => x,
        Value::UBigInt(x) => x as i64,
        Value::HugeInt(x) => x as i64,
        Value::Double(x) => x as i64,
        _ => u64v(v) as i64,
    }
}

pub fn f64v(v: &Value) -> f64 {
    match *v {
        Value::Double(x) => x,
        Value::Float(x) => x as f64,
        Value::BigInt(x) => x as f64,
        Value::HugeInt(x) => x as f64,
        _ => u64v(v) as f64,
    }
}

pub fn f32v(v: &Value) -> f32 {
    match *v {
        Value::Float(x) => x,
        _ => f64v(v) as f32,
    }
}

pub fn boolv(v: &Value) -> bool {
    matches!(*v, Value::Boolean(true))
}

pub fn strv(v: &Value) -> String {
    match v {
        Value::Text(s) => s.clone(),
        Value::Null => String::new(),
        other => format!("{other:?}"),
    }
}

/// A timestamp as microseconds since the Unix epoch, None for NULL.
pub fn tsv(v: &Value) -> Option<i64> {
    match *v {
        Value::Timestamp(u, x) => Some(match u {
            TimeUnit::Second => x * 1_000_000,
            TimeUnit::Millisecond => x * 1000,
            TimeUnit::Microsecond => x,
            TimeUnit::Nanosecond => x.div_euclid(1000),
        }),
        Value::Null => None,
        _ => None,
    }
}
