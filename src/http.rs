//! A small HTTP/1.1 server with the behaviour of Go's net/http that the
//! API and its clients rely on: request parsing and its error answers,
//! canonical header names, keep-alive, timeouts, HEAD, and URL query and
//! cookie parsing.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const MAX_HEADER_BYTES: usize = (1 << 20) + 4096;
const MAX_BODY: usize = 4 << 20;
const MAX_CONNS: usize = 1024;

#[derive(Clone, Debug, Default)]
pub struct Request {
    pub method: String,
    pub target: String,
    pub path: String,
    pub raw_query: String,
    pub proto_minor: u8,
    pub headers: Vec<(String, String)>,
    pub host: String,
    pub body: Vec<u8>,
    pub body_too_big: bool,
    pub remote: String,
    pub tls: bool,
}

/// textproto.CanonicalMIMEHeaderKey.
pub fn canonical(k: &str) -> String {
    let valid = k.bytes().all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c));
    if !valid {
        return k.to_string();
    }
    let mut out = String::with_capacity(k.len());
    let mut upper = true;
    for c in k.chars() {
        if upper {
            out.push(c.to_ascii_uppercase());
        } else {
            out.push(c.to_ascii_lowercase());
        }
        upper = c == '-';
    }
    out
}

impl Request {
    pub fn header(&self, name: &str) -> String {
        let c = canonical(name);
        self.headers.iter().find(|(k, _)| *k == c).map(|(_, v)| v.clone()).unwrap_or_default()
    }

    pub fn query(&self) -> Query {
        Query::parse(&self.raw_query)
    }

    /// r.Cookie(name).
    pub fn cookie(&self, name: &str) -> Option<String> {
        let c = canonical("Cookie");
        for (k, line) in &self.headers {
            if *k != c {
                continue;
            }
            for part in line.trim().split(';') {
                let part = part.trim_matches(|ch| ch == ' ' || ch == '\t');
                if part.is_empty() {
                    continue;
                }
                let (n, v) = part.split_once('=').unwrap_or((part, ""));
                if n != name {
                    continue;
                }
                let v = if v.len() > 1 && v.starts_with('"') && v.ends_with('"') { &v[1..v.len() - 1] } else { v };
                if v.bytes().all(|b| (0x20..0x7f).contains(&b) && b != b'"' && b != b';' && b != b'\\' && b != b',' && b != b' ') {
                    return Some(v.to_string());
                }
            }
        }
        None
    }
}

/// url.Values: the order of keys kept for nothing but Get and Has.
#[derive(Default, Debug, Clone)]
pub struct Query {
    pub m: BTreeMap<String, Vec<String>>,
}

fn unhex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// url.QueryUnescape (plus_space) or url.PathUnescape.
pub fn unescape(s: &str, plus_space: bool) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let h = unhex(*b.get(i + 1)?)?;
                let l = unhex(*b.get(i + 2)?)?;
                out.push(h << 4 | l);
                i += 3;
            }
            b'+' if plus_space => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

impl Query {
    pub fn parse(raw: &str) -> Query {
        let mut q = Query::default();
        for part in raw.split('&') {
            if part.is_empty() || part.contains(';') {
                continue;
            }
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            let (Some(k), Some(v)) = (unescape(k, true), unescape(v, true)) else { continue };
            q.m.entry(k).or_default().push(v);
        }
        q
    }
    pub fn get(&self, k: &str) -> String {
        self.m.get(k).and_then(|v| v.first().cloned()).unwrap_or_default()
    }
    pub fn has(&self, k: &str) -> bool {
        self.m.contains_key(k)
    }
}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub headers: BTreeMap<String, Vec<String>>,
    pub body: Vec<u8>,
}

impl Default for Response {
    fn default() -> Self {
        Response { status: 200, headers: BTreeMap::new(), body: Vec::new() }
    }
}

impl Response {
    pub fn new(status: u16) -> Response {
        Response { status, ..Default::default() }
    }
    pub fn set(&mut self, k: &str, v: &str) {
        self.headers.insert(canonical(k), vec![v.to_string()]);
    }
    pub fn add(&mut self, k: &str, v: &str) {
        self.headers.entry(canonical(k)).or_default().push(v.to_string());
    }
    pub fn get(&self, k: &str) -> Option<&str> {
        self.headers.get(&canonical(k)).and_then(|v| v.first()).map(|s| s.as_str())
    }
    pub fn del(&mut self, k: &str) {
        self.headers.remove(&canonical(k));
    }
    /// http.Error: plain text and a newline.
    pub fn error(status: u16, msg: &str) -> Response {
        let mut r = Response::new(status);
        r.set("Content-Type", "text/plain; charset=utf-8");
        r.set("X-Content-Type-Options", "nosniff");
        r.body = format!("{}\n", msg).into_bytes();
        r
    }
}

pub fn status_text(code: u16) -> &'static str {
    match code {
        100 => "Continue",
        200 => "OK",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Request Entity Too Large",
        416 => "Requested Range Not Satisfiable",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "",
    }
}

/// http.DetectContentType, for the few kinds of body this server writes.
pub fn sniff(b: &[u8]) -> &'static str {
    let t: &[u8] = {
        let mut i = 0;
        while i < b.len() && matches!(b[i], b'\t' | b'\n' | 0x0c | b'\r' | b' ') {
            i += 1;
        }
        &b[i..]
    };
    let lower: Vec<u8> = t.iter().take(16).map(|c| c.to_ascii_lowercase()).collect();
    for tag in [&b"<!doctype html"[..], b"<html", b"<head", b"<script", b"<iframe", b"<h1", b"<div", b"<font", b"<table", b"<a", b"<style", b"<title", b"<b", b"<body", b"<br", b"<p", b"<!--"] {
        if lower.starts_with(tag) && (lower.len() == tag.len() || matches!(lower[tag.len()], b' ' | b'>')) {
            return "text/html; charset=utf-8";
        }
    }
    if t.starts_with(b"<?xml") {
        return "text/xml; charset=utf-8";
    }
    if t.starts_with(b"%PDF-") {
        return "application/pdf";
    }
    if b.starts_with(b"\x89PNG\x0d\x0a\x1a\x0a") {
        return "image/png";
    }
    if b.iter().take(512).any(|&c| c <= 0x08 || c == 0x0b || (0x0e..=0x1a).contains(&c) || (0x1c..=0x1f).contains(&c)) {
        return "application/octet-stream";
    }
    "text/plain; charset=utf-8"
}

pub type Handler = Arc<dyn Fn(&Request) -> Response + Send + Sync>;

pub trait Conn: Read + Write + Send {
    fn tcp(&self) -> &TcpStream;
}

impl Conn for TcpStream {
    fn tcp(&self) -> &TcpStream {
        self
    }
}

pub struct TlsConn(pub rustls::StreamOwned<rustls::ServerConnection, TcpStream>);

impl Read for TlsConn {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(b)
    }
}
impl Write for TlsConn {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}
impl Conn for TlsConn {
    fn tcp(&self) -> &TcpStream {
        &self.0.sock
    }
}

enum ReadErr {
    Closed,
    Bad(u16, &'static str),
    Timeout,
}

fn read_line(r: &mut BufReader<Box<dyn Conn>>, budget: &mut usize) -> Result<String, ReadErr> {
    let mut line = Vec::new();
    loop {
        let buf = match r.fill_buf() {
            Ok(b) => b,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => return Err(ReadErr::Timeout),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(ReadErr::Closed),
        };
        if buf.is_empty() {
            return Err(ReadErr::Closed);
        }
        let (n, done) = match buf.iter().position(|&c| c == b'\n') {
            Some(i) => (i + 1, true),
            None => (buf.len(), false),
        };
        if n > *budget {
            return Err(ReadErr::Bad(431, "Request Header Fields Too Large"));
        }
        *budget -= n;
        line.extend_from_slice(&buf[..n]);
        r.consume(n);
        if done {
            break;
        }
    }
    while line.last() == Some(&b'\n') || line.last() == Some(&b'\r') {
        line.pop();
    }
    String::from_utf8(line).map_err(|_| ReadErr::Bad(400, "Bad Request"))
}

fn valid_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c))
}

fn read_request(r: &mut BufReader<Box<dyn Conn>>, first_timeout: Duration) -> Result<Request, ReadErr> {
    let tcp = r.get_ref().tcp().try_clone().map_err(|_| ReadErr::Closed)?;
    let _ = tcp.set_read_timeout(Some(first_timeout));
    let mut budget = MAX_HEADER_BYTES;
    // Go skips empty lines before a request line? It does not; but a
    // client's stray CRLF after a body is tolerated by most servers.
    let mut line = read_line(r, &mut budget)?;
    let started = Instant::now();
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
    if line.is_empty() {
        line = read_line(r, &mut budget)?;
    }
    let mut parts = line.splitn(3, ' ');
    let (method, target, proto) = match (parts.next(), parts.next(), parts.next()) {
        (Some(m), Some(t), Some(p)) => (m.to_string(), t.to_string(), p.to_string()),
        _ => return Err(ReadErr::Bad(400, "Bad Request")),
    };
    let minor = match proto.as_str() {
        "HTTP/1.1" => 1,
        "HTTP/1.0" => 0,
        p if p.starts_with("HTTP/") => return Err(ReadErr::Bad(505, "HTTP Version Not Supported")),
        _ => return Err(ReadErr::Bad(400, "Bad Request")),
    };
    if !valid_token(&method) {
        return Err(ReadErr::Bad(400, "Bad Request"));
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    loop {
        if started.elapsed() > Duration::from_secs(10) {
            return Err(ReadErr::Timeout);
        }
        let l = read_line(r, &mut budget)?;
        if l.is_empty() {
            break;
        }
        if l.starts_with(' ') || l.starts_with('\t') {
            return Err(ReadErr::Bad(400, "Bad Request"));
        }
        let (k, v) = l.split_once(':').ok_or(ReadErr::Bad(400, "Bad Request"))?;
        if !valid_token(k) {
            return Err(ReadErr::Bad(400, "Bad Request"));
        }
        let v = v.trim_matches(|c| c == ' ' || c == '\t');
        if v.bytes().any(|c| (c < 0x20 && c != b'\t') || c == 0x7f) {
            return Err(ReadErr::Bad(400, "Bad Request"));
        }
        headers.push((canonical(k), v.to_string()));
    }
    let mut req = Request { method, target: target.clone(), proto_minor: minor, headers, ..Default::default() };
    // the target: origin form, or an absolute URL whose host replaces Host
    let mut path_part = target.clone();
    if !target.starts_with('/') {
        if target == "*" && req.method == "OPTIONS" {
            path_part = "*".into();
        } else if let Some(rest) = target.strip_prefix("http://").or_else(|| target.strip_prefix("https://")) {
            let (h, p) = match rest.find('/') {
                Some(i) => (&rest[..i], &rest[i..]),
                None => (rest, "/"),
            };
            req.host = h.to_string();
            path_part = p.to_string();
        } else {
            return Err(ReadErr::Bad(400, "Bad Request"));
        }
    }
    let (p, q) = match path_part.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (path_part.clone(), String::new()),
    };
    req.path = unescape(&p, false).ok_or(ReadErr::Bad(400, "Bad Request"))?;
    req.raw_query = q;
    let hosts: Vec<&(String, String)> = req.headers.iter().filter(|(k, _)| k == "Host").collect();
    if hosts.len() > 1 {
        return Err(ReadErr::Bad(400, "Bad Request"));
    }
    if req.host.is_empty() {
        match hosts.first() {
            Some((_, h)) => req.host = h.clone(),
            None if minor == 1 => return Err(ReadErr::Bad(400, "missing required Host header")),
            None => {}
        }
    }
    if req.host.bytes().any(|c| c <= b' ' || c == 0x7f || c == b'/' || c == b'\\') {
        return Err(ReadErr::Bad(400, "Bad Request"));
    }
    // the body
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(30).saturating_sub(started.elapsed()).max(Duration::from_millis(1))));
    let te = req.header("Transfer-Encoding");
    let cl: Vec<String> = req.headers.iter().filter(|(k, _)| k == "Content-Length").map(|(_, v)| v.clone()).collect();
    if !te.is_empty() {
        if !te.eq_ignore_ascii_case("chunked") {
            return Err(ReadErr::Bad(501, "Not Implemented"));
        }
        if req.header("Expect").eq_ignore_ascii_case("100-continue") {
            let _ = r.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        }
        loop {
            let mut b2 = MAX_HEADER_BYTES;
            let sz = read_line(r, &mut b2)?;
            let sz = sz.split(';').next().unwrap_or("").trim();
            let n = usize::from_str_radix(sz, 16).map_err(|_| ReadErr::Bad(400, "Bad Request"))?;
            if n == 0 {
                loop {
                    let mut b3 = MAX_HEADER_BYTES;
                    if read_line(r, &mut b3)?.is_empty() {
                        break;
                    }
                }
                break;
            }
            let mut chunk = vec![0u8; n.min(MAX_BODY + 1)];
            r.read_exact(&mut chunk).map_err(|_| ReadErr::Closed)?;
            if n > chunk.len() {
                req.body_too_big = true;
                return Ok(req);
            }
            if req.body.len() + n > MAX_BODY {
                req.body_too_big = true;
            } else {
                req.body.extend_from_slice(&chunk);
            }
            let mut b4 = 4;
            read_line(r, &mut b4)?;
        }
    } else if let Some(first) = cl.first() {
        if cl.iter().any(|v| v != first) {
            return Err(ReadErr::Bad(400, "Bad Request"));
        }
        let n: usize = first.trim().parse().map_err(|_| ReadErr::Bad(400, "Bad Request"))?;
        if n > 0 && req.header("Expect").eq_ignore_ascii_case("100-continue") {
            let _ = r.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        }
        if n > MAX_BODY {
            req.body_too_big = true;
            let mut lim = r.take(MAX_BODY as u64);
            let _ = lim.read_to_end(&mut req.body);
        } else {
            req.body = vec![0u8; n];
            r.read_exact(&mut req.body).map_err(|_| ReadErr::Closed)?;
        }
    }
    Ok(req)
}

fn http_date() -> String {
    crate::tm::fmt(crate::tm::now(), "%a, %d %b %Y %H:%M:%S GMT")
}

fn write_response(w: &mut dyn Write, req: &Request, mut resp: Response, close: bool) -> std::io::Result<()> {
    let head = req.method == "HEAD";
    let no_body = resp.status == 304 || resp.status == 204 || (100..200).contains(&resp.status);
    if !no_body && !resp.body.is_empty() && !resp.headers.contains_key("Content-Type") {
        resp.set("Content-Type", sniff(&resp.body));
    }
    if !resp.headers.contains_key("Date") {
        resp.set("Date", &http_date());
    }
    if !no_body && !resp.headers.contains_key("Content-Length") {
        resp.set("Content-Length", &resp.body.len().to_string());
    }
    if close {
        resp.set("Connection", "close");
    }
    let mut out = format!("HTTP/1.{} {} {}\r\n", if req.proto_minor == 0 { 0 } else { 1 }, resp.status, status_text(resp.status));
    for (k, vs) in &resp.headers {
        for v in vs {
            let v: String = v.chars().map(|c| if c == '\r' || c == '\n' { ' ' } else { c }).collect();
            out.push_str(&format!("{}: {}\r\n", k, v.trim()));
        }
    }
    out.push_str("\r\n");
    let mut buf = out.into_bytes();
    if !head && !no_body {
        buf.extend_from_slice(&resp.body);
    }
    w.write_all(&buf)?;
    w.flush()
}

fn serve_conn(conn: Box<dyn Conn>, remote: SocketAddr, tls: bool, h: Handler, stop: Arc<AtomicBool>) {
    let tcp = match conn.tcp().try_clone() {
        Ok(t) => t,
        Err(_) => return,
    };
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(60)));
    let mut r = BufReader::with_capacity(8192, conn);
    let mut first = true;
    loop {
        let wait = if first { Duration::from_secs(10) } else { Duration::from_secs(60) };
        first = false;
        let req = match read_request(&mut r, wait) {
            Ok(mut q) => {
                q.remote = remote.to_string();
                q.tls = tls;
                q
            }
            Err(ReadErr::Closed) | Err(ReadErr::Timeout) => return,
            Err(ReadErr::Bad(code, text)) => {
                let body = if code == 431 || code == 400 && text == "Bad Request" || code == 505 || code == 501 {
                    format!("{} {}", code, text)
                } else {
                    format!("{} Bad Request: {}", code, text)
                };
                let msg = format!("HTTP/1.1 {} {}\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: close\r\n\r\n{}", code, status_text(code), body);
                let _ = r.get_mut().write_all(msg.as_bytes());
                return;
            }
        };
        let conn_hdr = req.header("Connection").to_ascii_lowercase();
        let mut close = stop.load(Ordering::SeqCst)
            || conn_hdr.split(',').any(|t| t.trim() == "close")
            || (req.proto_minor == 0 && !conn_hdr.split(',').any(|t| t.trim() == "keep-alive"))
            || req.body_too_big;
        let resp = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| h(&req))) {
            Ok(r) => r,
            Err(_) => {
                crate::logf!("http: panic serving {}", remote);
                return;
            }
        };
        if resp.get("Connection").map(|v| v.eq_ignore_ascii_case("close")).unwrap_or(false) {
            close = true;
        }
        if req.proto_minor == 0 && !close {
            // HTTP/1.0 keep-alive is acknowledged
        }
        if write_response(r.get_mut(), &req, resp, close).is_err() || close {
            let _ = tcp.shutdown(std::net::Shutdown::Write);
            return;
        }
    }
}

pub struct Server {
    pub handler: Handler,
    pub tls: Option<Arc<rustls::ServerConfig>>,
    pub stop: Arc<AtomicBool>,
    conns: Arc<AtomicUsize>,
}

impl Server {
    pub fn new(handler: Handler, tls: Option<Arc<rustls::ServerConfig>>) -> Arc<Server> {
        Arc::new(Server { handler, tls, stop: Arc::new(AtomicBool::new(false)), conns: Arc::new(AtomicUsize::new(0)) })
    }

    /// Accepts on ln until stop is set.
    pub fn serve(self: &Arc<Self>, ln: TcpListener) -> std::io::Result<()> {
        ln.set_nonblocking(true)?;
        while !self.stop.load(Ordering::SeqCst) {
            match ln.accept() {
                Ok((s, remote)) => {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_nodelay(true);
                    if self.conns.load(Ordering::SeqCst) >= MAX_CONNS {
                        continue;
                    }
                    let me = self.clone();
                    self.conns.fetch_add(1, Ordering::SeqCst);
                    std::thread::spawn(move || {
                        me.handle_stream(s, remote);
                        me.conns.fetch_sub(1, Ordering::SeqCst);
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(20)),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
        Ok(())
    }

    fn handle_stream(&self, s: TcpStream, remote: SocketAddr) {
        match &self.tls {
            None => serve_conn(Box::new(s), remote, false, self.handler.clone(), self.stop.clone()),
            Some(cfg) => {
                let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
                let mut peek = [0u8; 5];
                if let Ok(n) = s.peek(&mut peek) {
                    // a plain HTTP request on the TLS port
                    if n >= 4 && peek[0] != 0x16 && peek[..n].iter().all(|c| c.is_ascii_uppercase() || *c == b' ') {
                        let mut s2 = s;
                        let _ = s2.write_all(b"HTTP/1.0 400 Bad Request\r\n\r\nClient sent an HTTP request to an HTTPS server.\n");
                        return;
                    }
                }
                let conn = match rustls::ServerConnection::new(cfg.clone()) {
                    Ok(c) => c,
                    Err(_) => return,
                };
                let mut stream = rustls::StreamOwned::new(conn, s);
                let deadline = Instant::now() + Duration::from_secs(10);
                while stream.conn.is_handshaking() {
                    if Instant::now() > deadline {
                        return;
                    }
                    match stream.conn.complete_io(&mut stream.sock) {
                        Ok(_) => {}
                        Err(e) => {
                            crate::logf!("http: TLS handshake error from {}: {}", remote, e);
                            return;
                        }
                    }
                }
                serve_conn(Box::new(TlsConn(stream)), remote, true, self.handler.clone(), self.stop.clone());
            }
        }
    }

    /// Stops accepting and waits up to timeout for open requests.
    pub fn shutdown(&self, timeout: Duration) {
        self.stop.store(true, Ordering::SeqCst);
        let end = Instant::now() + timeout;
        while self.conns.load(Ordering::SeqCst) > 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// path.Clean, as the mux applies it to request paths.
pub fn clean_path(p: &str) -> String {
    if p.is_empty() {
        return "/".into();
    }
    let rooted = p.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if !out.is_empty() && *out.last().unwrap() != ".." {
                    out.pop();
                } else if !rooted {
                    out.push("..");
                }
            }
            x => out.push(x),
        }
    }
    let mut s = out.join("/");
    if rooted {
        s = format!("/{}", s);
    }
    if s.is_empty() {
        s = ".".into();
    }
    if p.ends_with('/') && s != "/" {
        s.push('/');
    }
    s
}
