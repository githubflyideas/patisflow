//! Deleting flow history, one device's data, and releasing the device.

use super::{api_error, audit, fail, parse_url, write_json, Ctx, Server};
use crate::http::{Request, Response};
use crate::jsonx;
use crate::tm;
use serde_json::{json, Value};

/// mime.ParseMediaType's media type, lower-cased, and whether its
/// parameters parsed.
pub fn media_type(v: &str) -> (String, bool) {
    let mut parts = v.split(';');
    let t = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    let tok = |s: &str| !s.is_empty() && s.bytes().all(|c| c > 0x20 && c < 0x7f && !b"()<>@,;:\\\"/[]?=".contains(&c));
    let valid_type = match t.split_once('/') {
        Some((a, b)) => tok(a) && tok(b),
        None => false,
    };
    if !valid_type {
        return (String::new(), false);
    }
    let mut ok = true;
    for p in parts {
        let p = p.trim();
        if p.is_empty() {
            continue;
        }
        match p.split_once('=') {
            Some((k, val)) => {
                let val = val.trim();
                let quoted = val.len() >= 2 && val.starts_with('"') && val.ends_with('"');
                if !tok(k.trim()) || !(quoted || tok(val)) {
                    ok = false;
                }
            }
            None => ok = false,
        }
    }
    (t, ok)
}

struct Lex<'a> {
    b: &'a [u8],
    i: usize,
}

impl Lex<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\r' | b'\n') {
            self.i += 1;
        }
    }
    fn peek(&mut self) -> Option<u8> {
        self.ws();
        self.b.get(self.i).copied()
    }
    /// One JSON value, as serde reads it; its end.
    fn value(&mut self) -> Result<Value, ()> {
        self.ws();
        let rest = &self.b[self.i..];
        let mut it = serde_json::Deserializer::from_slice(rest).into_iter::<Value>();
        match it.next() {
            Some(Ok(v)) => {
                self.i += it.byte_offset();
                Ok(v)
            }
            _ => Err(()),
        }
    }
}

const REQ: &str = "cleanup requires all=true and confirm=true";
const INVALID: &str = "invalid cleanup request";

fn strict_body(b: &[u8]) -> Result<(), String> {
    let mut l = Lex { b, i: 0 };
    if l.peek() != Some(b'{') {
        return Err(REQ.into());
    }
    l.i += 1;
    let mut seen: Vec<String> = Vec::new();
    let mut first = true;
    loop {
        match l.peek() {
            None | Some(b'}') | Some(b']') => break,
            _ => {}
        }
        if !first {
            if l.peek() != Some(b',') {
                return Err(INVALID.into());
            }
            l.i += 1;
        }
        if l.peek() != Some(b'"') {
            return Err(INVALID.into());
        }
        let key = match l.value() {
            Ok(Value::String(s)) => s,
            _ => return Err(INVALID.into()),
        };
        if (key != "all" && key != "confirm") || seen.contains(&key) {
            return Err("unknown or duplicate cleanup field".into());
        }
        if l.peek() != Some(b':') {
            return Err(REQ.into());
        }
        l.i += 1;
        match l.value() {
            Ok(Value::Bool(true)) => {}
            _ => return Err(REQ.into()),
        }
        seen.push(key);
        first = false;
    }
    if l.peek() != Some(b'}') {
        return Err(INVALID.into());
    }
    l.i += 1;
    if !(seen.iter().any(|k| k == "all") && seen.iter().any(|k| k == "confirm")) {
        return Err(REQ.into());
    }
    if l.peek().is_some() {
        return Err("trailing cleanup request data".into());
    }
    Ok(())
}

fn validate_cleanup_request(r: &Request) -> Result<(), String> {
    if !r.raw_query.is_empty() {
        return Err("cleanup does not accept query parameters".into());
    }
    let (t, ok) = media_type(&r.header("Content-Type"));
    if !ok || t != "application/json" {
        return Err("cleanup requires application/json".into());
    }
    if r.header("Sec-Fetch-Site") == "cross-site" {
        return Err("cross-site cleanup is forbidden".into());
    }
    let origin = r.header("Origin");
    if !origin.is_empty() {
        let bad = match parse_url(&origin) {
            None => true,
            Some(u) => (u.scheme != "http" && u.scheme != "https") || u.host != r.host || u.user || !u.query.is_empty() || !u.fragment.is_empty() || !u.path.is_empty(),
        };
        if bad {
            return Err("cross-origin cleanup is forbidden".into());
        }
    }
    if r.body.len() > 1024 {
        return Err("invalid cleanup request body".into());
    }
    strict_body(&r.body)
}

impl Server {
    pub(super) fn get_cleanup(&self, r: &Request, _c: &Ctx) -> Response {
        if !r.raw_query.is_empty() {
            return fail("cleanup does not accept query parameters");
        }
        let all = self.store.purge_size_before(tm::ZERO);
        let u = self.store.usage();
        let exps = self.store.stored_exporters().unwrap_or_default();
        write_json(
            200,
            &json!({"all": true, "estimate": all.json(), "disk_bytes": u.disk_bytes, "oldest": crate::timefmt::json_utc(tm::to_sys(u.oldest)),
                "exporters": exps.iter().map(|e| e.json()).collect::<Vec<_>>(), "stream": self.col.stream_status().json()}),
        )
    }

    pub(super) fn post_release_device(&self, r: &Request, c: &Ctx) -> Response {
        let _g = self.cleanup_mu.lock().unwrap();
        if media_type(&r.header("Content-Type")).0 != "application/json" {
            return api_error(400, "json_required");
        }
        let b = if r.body.len() > 1024 { &r.body[..1024] } else { &r.body[..] };
        let confirm = jsonx::decode_first(b).and_then(|v| {
            jsonx::want_object(&v)?;
            jsonx::bool_field(&v, "confirm")
        });
        if !matches!(confirm, Ok(true)) {
            return api_error(400, "confirm_required");
        }
        let was = match self.col.release() {
            Ok(w) => w,
            Err(e) => return fail(&e),
        };
        let mut out = serde_json::Map::new();
        if let Some(a) = was {
            let s = crate::netaddr::fmt(a);
            out.insert("released".into(), s.clone().into());
            audit(r, c, "accepted UDP source released", &[("source_address", s)]);
        }
        write_json(200, &Value::Object(out))
    }

    pub(super) fn post_cleanup(&self, r: &Request, c: &Ctx) -> Response {
        let _g = self.cleanup_mu.lock().unwrap();
        if let Err(e) = validate_cleanup_request(r) {
            return fail(&e);
        }
        let disk = self.store.usage().disk_bytes;
        let mut done = crate::store::purge::PurgeSize::default();
        let res = self.col.clear_history(|| {
            done = self.pipe.purge(tm::ZERO)?;
            Ok(())
        });
        if let Err(e) = res {
            return fail(&e);
        }
        done.bytes = (disk - self.store.usage().disk_bytes).max(0);
        audit(r, c, "all flow history deleted", &[("records", done.rows.to_string())]);
        write_json(200, &done.json())
    }

    pub(super) fn post_purge_exporter(&self, r: &Request, c: &Ctx) -> Response {
        let _g = self.cleanup_mu.lock().unwrap();
        if media_type(&r.header("Content-Type")).0 != "application/json" {
            return api_error(400, "json_required");
        }
        let b = if r.body.len() > 1024 { &r.body[..1024] } else { &r.body[..] };
        let parsed = jsonx::decode_first(b).and_then(|v| {
            jsonx::want_object(&v)?;
            Ok((jsonx::str_field(&v, "exporter")?, jsonx::bool_field(&v, "confirm")?))
        });
        let exporter = match parsed {
            Ok((e, true)) => e,
            _ => return api_error(400, "confirm_required"),
        };
        let Some(a) = crate::netaddr::parse_addr(exporter.trim()) else { return api_error(400, "bad_exporter") };
        let a = crate::netaddr::unmap(a);
        let s = crate::netaddr::fmt(a);
        let disk = self.store.usage().disk_bytes;
        self.col.begin_exporter_purge(a);
        self.pipe.begin_exporter_purge(&s);
        let res = self.pipe.purge_exporter(&s);
        self.pipe.end_exporter_purge(&s);
        if res.is_ok() {
            self.drop_src_rates(&format!("{}|", s));
        }
        self.col.finish_exporter_purge(a, res.is_ok());
        let mut done = match res {
            Ok(d) => d,
            Err(e) => return fail(&e),
        };
        done.bytes = (disk - self.store.usage().disk_bytes).max(0);
        audit(r, c, "exporter flow records deleted", &[("exporter", s), ("records", done.rows.to_string())]);
        write_json(200, &done.json())
    }
}
