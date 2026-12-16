//! The JSON API and the embedded web UI, answering as the Go version does.

mod accounts;
mod cleanup;
mod handlers;
mod files;

use crate::auth::FileChecker;
use crate::collector::Collector;
use crate::dnsres::Resolver;
use crate::http::{Request, Response};
use crate::jsonx;
use crate::pipeline::Pipeline;
use crate::store::Store;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

pub const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; font-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

const SESSION_IDLE: Duration = Duration::from_secs(12 * 3600);
const SESSION_MAX: Duration = Duration::from_secs(7 * 24 * 3600);
const SESSIONS_PER_USER: usize = 32;
const COOKIE: &str = "t66s";
const MAX_FAILS: u32 = 5;
const FAIL_WINDOW: Duration = Duration::from_secs(60);
const LOCK_FOR: Duration = Duration::from_secs(60);

#[derive(Clone)]
struct Session {
    user: String,
    exp: Instant,
    created: Instant,
    must_change: bool,
}

struct FailState {
    n: u32,
    first: Instant,
    lock: Option<Instant>,
}

#[derive(Default)]
struct Rates {
    rec_per_sec: f64,
    row_rate: f64,
    last_rec: u64,
    last_row: u64,
}

#[derive(Default)]
struct SrcRate {
    last: HashMap<String, u64>,
    at: Option<Instant>,
    ps: HashMap<String, f64>,
}

struct State {
    sessions: HashMap<String, Session>,
    src: SrcRate,
}

pub struct ListenInfo {
    pub name: String,
    pub port: String,
}

pub struct Server {
    pub store: Arc<Store>,
    pub pipe: Arc<Pipeline>,
    pub col: Arc<Collector>,
    pub dns: Arc<Resolver>,
    pub version: String,
    pub build_kind: String,
    pub cert: Option<crate::tlscert::Info>,
    pub demo: bool,
    pub accounts: Arc<FileChecker>,
    pub local_tok: String,
    pub api_tok: String,
    pub api_tok_ro: String,
    pub started: Instant,
    pub data_dir: String,
    pub listen: Vec<ListenInfo>,
    mu: Mutex<State>,
    cleanup_mu: Mutex<()>,
    fails: Mutex<HashMap<String, FailState>>,
    rates: Mutex<Rates>,
}

/// Who a request came from, as the auth wrapper found it.
#[derive(Clone, Default)]
pub struct Ctx {
    pub user: String,
    pub local: bool,
    pub tier: &'static str,
}

type H = fn(&Server, &Request, &Ctx) -> Response;

#[derive(Clone, Copy, PartialEq)]
enum Gate {
    /// No session: sign-in and sign-out, refused from another origin.
    SameOrigin,
    /// Nothing at all.
    Open,
    Auth,
    Admin,
    /// Auth, and the ds selector refused.
    Data,
}

struct Route {
    method: &'static str,
    path: &'static str, // under /api, without the version
    gate: Gate,
    h: H,
}

fn routes() -> &'static [Route] {
    use Gate::*;
    static R: std::sync::OnceLock<Vec<Route>> = std::sync::OnceLock::new();
    R.get_or_init(|| {
        vec![
            Route { method: "POST", path: "/api/login", gate: SameOrigin, h: Server::login },
            Route { method: "POST", path: "/api/logout", gate: SameOrigin, h: Server::logout },
            Route { method: "GET", path: "/api/loginhint", gate: Open, h: Server::login_hint },
            Route { method: "GET", path: "/api/status", gate: Auth, h: Server::status },
            Route { method: "GET", path: "/api/openapi.json", gate: Auth, h: Server::openapi },
            Route { method: "GET", path: "/api/manual", gate: Auth, h: Server::manual },
            Route { method: "GET", path: "/api/manual/images/{name}", gate: Auth, h: Server::manual_image },
            Route { method: "GET", path: "/api/me", gate: Auth, h: Server::me },
            Route { method: "POST", path: "/api/password", gate: Auth, h: Server::change_password },
            Route { method: "GET", path: "/api/users", gate: Auth, h: Server::list_users },
            Route { method: "POST", path: "/api/users", gate: Auth, h: Server::put_user },
            Route { method: "DELETE", path: "/api/users", gate: Auth, h: Server::delete_user },
            Route { method: "GET", path: "/api/overview", gate: Data, h: Server::overview },
            Route { method: "GET", path: "/api/topn", gate: Data, h: Server::topn },
            Route { method: "GET", path: "/api/series", gate: Data, h: Server::series },
            Route { method: "GET", path: "/api/history", gate: Data, h: Server::history },
            Route { method: "GET", path: "/api/records", gate: Data, h: Server::records },
            Route { method: "GET", path: "/api/sources", gate: Auth, h: Server::sources },
            Route { method: "POST", path: "/api/resolve", gate: Auth, h: Server::resolve },
            Route { method: "GET", path: "/api/cleanup", gate: Admin, h: Server::get_cleanup },
            Route { method: "POST", path: "/api/cleanup", gate: Admin, h: Server::post_cleanup },
            Route { method: "POST", path: "/api/cleanup/exporter", gate: Admin, h: Server::post_purge_exporter },
            Route { method: "POST", path: "/api/cleanup/device", gate: Admin, h: Server::post_release_device },
        ]
    })
}

/// The request path with /api/v1/ spelled /api/.
fn api_path(p: &str) -> String {
    match p.strip_prefix("/api/v1/") {
        Some(rest) => format!("/api/{}", rest),
        None => p.to_string(),
    }
}

/// Whether a route's path matches: exact, or the one wildcard segment.
fn path_matches(route: &str, p: &str) -> bool {
    match route.strip_suffix("{name}") {
        Some(prefix) => match p.strip_prefix(prefix) {
            Some(rest) => !rest.is_empty() && !rest.contains('/'),
            None => false,
        },
        None => route == p,
    }
}

fn method_matches(route: &str, m: &str) -> bool {
    route == m || (route == "GET" && m == "HEAD")
}

const ALLOWED_BEFORE_CHANGE: [&str; 3] = ["/api/me", "/api/password", "/api/status"];

pub fn write_json(status: u16, v: &Value) -> Response {
    let mut r = Response::new(status);
    r.set("Content-Type", "application/json; charset=utf-8");
    r.set("Cache-Control", "no-store");
    r.body = jsonx::encode(v);
    r
}

pub fn error_text(code: &str) -> Option<&'static str> {
    Some(match code {
        "bad_request" => "The request is not valid.",
        "bad_json" => "The request body is not valid JSON or has fields of the wrong type.",
        "json_required" => "The request body must be JSON (Content-Type: application/json).",
        "confirm_required" => "The request must say what to delete and carry confirm: true.",
        "bad_dir" => "dir is in or out.",
        "bad_exporter" => "The exporter address is not an IP address.",
        "bad_user" => "A user name cannot be empty, longer than 64 characters, or contain spaces, colons or a leading #.",
        "too_short" => "The new password needs at least 12 characters.",
        "default" => "The new password cannot be the default password.",
        "wrong_old" => "The current password is wrong.",
        "wrong_login" => "Wrong user name or password.",
        "too_many_attempts" => "Too many failed sign-ins from this address; try again in a minute.",
        "login" => "Sign in first.",
        "change_password" => "The default password must be changed first.",
        "cross_origin" => "The request came from another site.",
        "not_admin" => "Only the administrator may do this.",
        "read_only" => "This API token is read-only; it cannot change anything.",
        "fixed" => "The passwords were given at start and cannot be changed here.",
        "exists" => "A user with this name already exists.",
        "no_user" => "There is no such user.",
        "self" => "You cannot delete yourself.",
        "last_user" => "The last user cannot be deleted.",
        "not_available" => "This is not available in this edition.",
        "not_found" => "There is no such API route.",
        "method_not_allowed" => "The route does not take this method; Allow lists the ones it takes.",
        "file" => "A file could not be read or written; the reason is in the service log.",
        "database_memory" => "The database ran out of memory; try a shorter range.",
        "database_storage" => "The database is busy or failing; try again shortly.",
        _ => return None,
    })
}

pub fn api_error(status: u16, code: &str) -> Response {
    let (code, msg) = match error_text(code) {
        Some(m) => (code, m),
        None => ("bad_request", error_text("bad_request").unwrap()),
    };
    write_json(status, &json!({"error": code, "message": msg}))
}

/// DuckDB's error format: `\b[A-Z][A-Za-z]* Error: `.
fn duck_err(msg: &str) -> bool {
    let b = msg.as_bytes();
    let mut from = 0;
    while let Some(i) = msg[from..].find(" Error: ") {
        let end = from + i;
        let mut s = end;
        while s > 0 && b[s - 1].is_ascii_alphabetic() {
            s -= 1;
        }
        // the word must start with a capital at a word boundary
        let boundary = s == 0 || !(b[s - 1].is_ascii_alphanumeric() || b[s - 1] == b'_');
        if s < end && boundary && b[s].is_ascii_uppercase() {
            return true;
        }
        // a lowercase run may still hold a capitalised suffix after a boundary
        from = end + 1;
    }
    false
}

/// Whether an error came from a file operation (fs.PathError or
/// os.LinkError): an operation and an absolute path.
fn path_error(msg: &str) -> bool {
    const OPS: [&str; 18] = ["open", "read", "write", "stat", "lstat", "mkdir", "remove", "rename", "chmod", "close", "sync", "fsync", "readdirent", "unlinkat", "link", "symlink", "truncate", "seek"];
    for op in OPS {
        let pat = format!("{} /", op);
        let mut from = 0;
        while let Some(i) = msg[from..].find(&pat) {
            let at = from + i;
            if at == 0 || msg.as_bytes()[at - 1] == b' ' {
                return true;
            }
            from = at + 1;
        }
    }
    false
}

/// fail answers a failed request the way the Go version's fail does.
pub fn fail(err: &str) -> Response {
    let kind = if err.contains("Out of Memory") || err.contains("memory_limit") || err.contains("failed to allocate") {
        "memory"
    } else if duck_err(err) || err.contains("database") || err.contains("driver:") {
        "storage"
    } else {
        ""
    };
    if !kind.is_empty() {
        crate::logf!("api: database ({}): {}", kind, err);
        let code = format!("database_{}", kind);
        let mut r = write_json(503, &json!({"error": code, "message": error_text(&code).unwrap(), "kind": kind}));
        r.set("Retry-After", "30");
        return r;
    }
    if path_error(err) {
        crate::logf!("api: {}", err);
        return api_error(500, "file");
    }
    // the filter parameter's decoding errors are json errors in Go
    // (isJSONError), every one of them: syntax and type alike
    if err.starts_with("bad filters: ") {
        return api_error(400, "bad_json");
    }
    crate::logf!("api: refused: {}", err);
    write_json(400, &json!({"error": "bad_request", "message": err}))
}

pub fn client_ip(r: &Request) -> String {
    match crate::netaddr_sock::split_host_port(&r.remote) {
        Ok((h, _)) => h,
        Err(_) => r.remote.clone(),
    }
}

fn actor_of(c: &Ctx) -> &str {
    if !c.user.is_empty() {
        return &c.user;
    }
    if c.tier == "read_only" {
        return "api-read-only";
    }
    if c.local {
        return "local";
    }
    ""
}

pub fn audit(r: &Request, c: &Ctx, event: &str, fields: &[(&str, String)]) {
    let mut s = format!("audit: {}", event);
    for (k, v) in fields {
        s.push_str(&format!(" {}={}", k, crate::goquote::q(v)));
    }
    s.push_str(&format!(" by={} ip={}", crate::goquote::q(actor_of(c)), client_ip(r)));
    crate::logx::line(&s);
}

/// A URL as net/url parses the parts the origin checks look at.
pub struct Url {
    pub scheme: String,
    pub user: bool,
    pub host: String,
    pub path: String,
    pub query: String,
    pub fragment: String,
}

pub fn parse_url(s: &str) -> Option<Url> {
    if s.bytes().any(|c| c < 0x20 || c == 0x7f) {
        return None;
    }
    let (rest, fragment) = match s.split_once('#') {
        Some((a, b)) => (a, b.to_string()),
        None => (s, String::new()),
    };
    let mut u = Url { scheme: String::new(), user: false, host: String::new(), path: String::new(), query: String::new(), fragment };
    let mut rest = rest;
    // scheme
    if let Some(i) = rest.find(':') {
        let sch = &rest[..i];
        let valid = !sch.is_empty() && sch.as_bytes()[0].is_ascii_alphabetic() && sch.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'+' || c == b'-' || c == b'.');
        if valid {
            u.scheme = sch.to_ascii_lowercase();
            rest = &rest[i + 1..];
        } else if i == 0 {
            return None; // "missing protocol scheme"
        }
    }
    let (rest2, q) = match rest.split_once('?') {
        Some((a, b)) => (a, b.to_string()),
        None => (rest, String::new()),
    };
    u.query = q;
    let mut rest = rest2;
    if (!u.scheme.is_empty() || rest.starts_with("///") || true) && rest.starts_with("//") {
        let auth_end = rest[2..].find('/').map(|i| i + 2).unwrap_or(rest.len());
        let mut auth = &rest[2..auth_end];
        rest = &rest[auth_end..];
        if let Some(at) = auth.rfind('@') {
            u.user = true;
            auth = &auth[at + 1..];
        }
        u.host = crate::http::unescape(auth, false)?;
    } else if !u.scheme.is_empty() && !rest.starts_with('/') {
        // opaque
        u.path = String::new();
        return Some(u);
    }
    u.path = crate::http::unescape(rest, false)?;
    Some(u)
}

/// sameOrigin: changes asked by another site's page are refused.
fn same_origin(r: &Request) -> bool {
    if r.method == "GET" || r.method == "HEAD" || r.method == "OPTIONS" {
        return true;
    }
    let site = r.header("Sec-Fetch-Site");
    if site == "cross-site" || site == "same-site" {
        return false;
    }
    let origin = r.header("Origin");
    if !origin.is_empty() {
        let fwd_h = r.header("X-Forwarded-Host");
        let fwd = fwd_h.split(',').next().unwrap_or("").trim().to_string();
        match parse_url(&origin) {
            None => return false,
            Some(u) => {
                if (u.host != r.host && (fwd.is_empty() || u.host != fwd)) || (u.scheme != "http" && u.scheme != "https") {
                    return false;
                }
            }
        }
    }
    true
}

fn secure_cookie(r: &Request) -> bool {
    if r.tls {
        return true;
    }
    let p = r.header("X-Forwarded-Proto");
    let first = p.split(',').next().unwrap_or("").trim().to_string();
    first.eq_ignore_ascii_case("https")
}

fn set_cookie(resp: &mut Response, value: &str, max_age_neg: bool, secure: bool) {
    let mut c = format!("{}={}; Path=/", COOKIE, value);
    if max_age_neg {
        c.push_str("; Max-Age=0");
    }
    c.push_str("; HttpOnly");
    if secure {
        c.push_str("; Secure");
    }
    c.push_str("; SameSite=Strict");
    resp.add("Set-Cookie", &c);
}

/// The JSON a request body decodes to, read as json.NewDecoder over a
/// MaxBytesReader of limit bytes would.
pub fn decode_body(r: &Request, limit: usize) -> Result<Value, String> {
    let b = if r.body.len() > limit { &r.body[..limit] } else { &r.body[..] };
    let v = jsonx::decode_first(b);
    match v {
        Ok(v) => Ok(v),
        Err(e) => Err(e),
    }
}

impl Server {
    #[allow(clippy::too_many_arguments)]
    pub fn new(store: Arc<Store>, pipe: Arc<Pipeline>, col: Arc<Collector>, dns: Arc<Resolver>, accounts: Arc<FileChecker>) -> Server {
        Server {
            store,
            pipe,
            col,
            dns,
            version: String::new(),
            build_kind: "community".into(),
            cert: None,
            demo: false,
            accounts,
            local_tok: String::new(),
            api_tok: String::new(),
            api_tok_ro: String::new(),
            started: Instant::now(),
            data_dir: String::new(),
            listen: Vec::new(),
            mu: Mutex::new(State { sessions: HashMap::new(), src: SrcRate::default() }),
            cleanup_mu: Mutex::new(()),
            fails: Mutex::new(HashMap::new()),
            rates: Mutex::new(Rates::default()),
        }
    }

    /// The per-second samplers behind records_per_sec and rec_per_sec.
    pub fn start_sampling(self: &Arc<Self>, stop: Arc<std::sync::atomic::AtomicBool>) {
        let s = self.clone();
        std::thread::spawn(move || {
            let mut n = 0u64;
            let start = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                n += 1;
                let next = start + Duration::from_secs(n);
                let now = Instant::now();
                if next > now {
                    std::thread::sleep(next - now);
                }
                if n % 5 == 0 {
                    s.sample_sources(Instant::now());
                }
                let rec = s.pipe.records.load(Ordering::Relaxed);
                let row = s.pipe.rows.load(Ordering::Relaxed);
                let mut r = s.rates.lock().unwrap();
                r.rec_per_sec = r.rec_per_sec * 0.8 + (rec.wrapping_sub(r.last_rec)) as f64 * 0.2;
                r.row_rate = r.row_rate * 0.8 + (row.wrapping_sub(r.last_row)) as f64 * 0.2;
                r.last_rec = rec;
                r.last_row = row;
            }
        });
    }

    fn blocked(&self, ip: &str) -> bool {
        let f = self.fails.lock().unwrap();
        matches!(f.get(ip), Some(st) if st.lock.is_some_and(|l| Instant::now() < l))
    }

    fn fail_login(&self, ip: &str) -> bool {
        let mut f = self.fails.lock().unwrap();
        let now = Instant::now();
        if f.len() > 10000 {
            f.retain(|_, v| !(now.duration_since(v.first) > FAIL_WINDOW && v.lock.is_none_or(|l| now > l)));
        }
        let fresh = match f.get(ip) {
            None => true,
            Some(st) => now.duration_since(st.first) > FAIL_WINDOW,
        };
        if fresh {
            let lock = f.get(ip).and_then(|s| s.lock);
            f.insert(ip.to_string(), FailState { n: 0, first: now, lock });
            // a fresh window keeps no lock in Go either: the state is new
            f.get_mut(ip).unwrap().lock = None;
        }
        let st = f.get_mut(ip).unwrap();
        st.n += 1;
        if st.n >= MAX_FAILS {
            st.lock = Some(now + LOCK_FOR);
            st.n = 0;
            st.first = now;
            return true;
        }
        false
    }

    fn ok_login(&self, ip: &str) {
        self.fails.lock().unwrap().remove(ip);
    }

    fn must_change_now(&self, pw: &str) -> bool {
        !self.demo && !self.accounts.fixed() && pw == crate::auth::DEFAULT_PASSWORD
    }

    fn check_password(&self, u: &str, p: &str) -> bool {
        self.accounts.check(u, p)
    }

    pub fn is_admin(&self, c: &Ctx) -> bool {
        if c.local {
            return c.tier != "read_only";
        }
        !c.user.is_empty() && c.user == self.accounts.admin()
    }

    /// auth: a token or a session, else 401.
    fn authenticate(&self, r: &Request) -> Result<Ctx, Response> {
        if !same_origin(r) {
            return Err(api_error(403, "cross_origin"));
        }
        let ah = r.header("Authorization");
        let tok = ah.strip_prefix("Bearer ").unwrap_or(&ah);
        if !tok.is_empty() {
            let mut tier = "";
            for (cand, t) in [(&self.local_tok, "read_write"), (&self.api_tok, "read_write"), (&self.api_tok_ro, "read_only")] {
                if !cand.is_empty() && crate::auth::const_eq(tok, cand) {
                    tier = t;
                    break;
                }
            }
            if !tier.is_empty() {
                let ap = api_path(&r.path);
                if !self.demo && self.accounts.has_default() && !ALLOWED_BEFORE_CHANGE.contains(&ap.as_str()) {
                    return Err(api_error(403, "change_password"));
                }
                if tier == "read_only" && r.method != "GET" && r.method != "HEAD" {
                    return Err(api_error(403, "read_only"));
                }
                return Ok(Ctx { user: String::new(), local: true, tier });
            }
        }
        if let Some(c) = r.cookie(COOKIE) {
            let mut st = self.mu.lock().unwrap();
            let mut ok = st.sessions.contains_key(&c);
            if ok {
                let user = st.sessions[&c].user.clone();
                if !self.accounts.exists(&user) {
                    st.sessions.remove(&c);
                    ok = false;
                }
            }
            if ok {
                let now = Instant::now();
                let se = st.sessions.get_mut(&c).unwrap();
                if now < se.exp && now < se.created + SESSION_MAX {
                    se.exp = now + SESSION_IDLE;
                    let end = se.created + SESSION_MAX;
                    if se.exp > end {
                        se.exp = end;
                    }
                    let se = se.clone();
                    drop(st);
                    if se.must_change && !ALLOWED_BEFORE_CHANGE.contains(&api_path(&r.path).as_str()) {
                        return Err(api_error(403, "change_password"));
                    }
                    return Ok(Ctx { user: se.user, local: false, tier: "" });
                }
            }
        }
        Err(api_error(401, "login"))
    }

    fn login(&self, r: &Request, c: &Ctx) -> Response {
        let v = match decode_body(r, 4096).and_then(|v| {
            jsonx::want_object(&v)?;
            Ok((jsonx::str_field(&v, "user")?, jsonx::str_field(&v, "password")?))
        }) {
            Ok(v) => v,
            Err(_) => return api_error(400, "bad_json"),
        };
        let (user, password) = v;
        let ip = client_ip(r);
        if self.blocked(&ip) {
            audit(r, c, "login refused while locked out", &[("user", user.clone())]);
            let mut resp = api_error(429, "too_many_attempts");
            resp.set("Retry-After", "60");
            return resp;
        }
        if !self.check_password(&user, &password) {
            audit(r, c, "login failed", &[("user", user.clone())]);
            if self.fail_login(&ip) {
                audit(r, c, "login locked out for a minute", &[("user", user.clone())]);
            }
            std::thread::sleep(Duration::from_millis(500));
            return api_error(401, "wrong_login");
        }
        self.ok_login(&ip);
        let tok = crate::auth::hex(&crate::auth::random_bytes(24));
        let must = self.must_change_now(&password);
        {
            let mut st = self.mu.lock().unwrap();
            let now = Instant::now();
            st.sessions.retain(|_, v| now <= v.exp);
            let mut mine: Vec<(String, Instant)> = st.sessions.iter().filter(|(_, v)| v.user == user).map(|(k, v)| (k.clone(), v.created)).collect();
            if mine.len() >= SESSIONS_PER_USER {
                mine.sort_by_key(|x| x.1);
                let n = mine.len() - SESSIONS_PER_USER + 1;
                for (k, _) in &mine[..n] {
                    st.sessions.remove(k);
                }
            }
            st.sessions.insert(tok.clone(), Session { user: user.clone(), exp: now + SESSION_IDLE, created: now, must_change: must });
        }
        audit(r, c, "login", &[("user", user.clone())]);
        let mut resp = write_json(200, &json!({"user": user, "must_change": must}));
        // Set-Cookie is set before the body is written in Go
        set_cookie(&mut resp, &tok, false, secure_cookie(r));
        resp
    }

    fn logout(&self, r: &Request, c: &Ctx) -> Response {
        if let Some(v) = r.cookie(COOKIE) {
            let se = self.mu.lock().unwrap().sessions.remove(&v);
            if let Some(se) = se {
                audit(r, c, "logout", &[("user", se.user)]);
            }
        }
        let mut resp = write_json(200, &json!({}));
        set_cookie(&mut resp, "", true, secure_cookie(r));
        resp
    }

    fn known(&self, p: &str) -> bool {
        let ap = api_path(p);
        if p != ap || p.starts_with("/api/") {
            // both spellings are registered for every route
            if routes().iter().any(|rt| !rt.path.contains('{') && rt.path == ap) {
                return true;
            }
        }
        for prefix in ["/api/manual/images/", "/api/v1/manual/images/"] {
            if p.starts_with(prefix) && p.len() > prefix.len() {
                return true;
            }
        }
        false
    }

    /// The methods methodsByPath holds for a path (no HEAD added).
    fn methods_by_path(&self, p: &str) -> Vec<&'static str> {
        let ap = api_path(p);
        let mut ms: Vec<&'static str> = routes().iter().filter(|rt| rt.path == ap).map(|rt| rt.method).collect();
        if ms.is_empty() {
            ms = vec!["GET"];
        }
        ms.sort();
        ms
    }

    fn run(&self, rt: &Route, r: &Request) -> Response {
        match rt.gate {
            Gate::Open => (rt.h)(self, r, &Ctx::default()),
            Gate::SameOrigin => {
                if !same_origin(r) {
                    return api_error(403, "cross_origin");
                }
                (rt.h)(self, r, &Ctx::default())
            }
            Gate::Auth | Gate::Admin | Gate::Data => {
                let c = match self.authenticate(r) {
                    Ok(c) => c,
                    Err(resp) => return resp,
                };
                if rt.gate == Gate::Admin && !self.is_admin(&c) {
                    return api_error(403, "not_admin");
                }
                if rt.gate == Gate::Data && !r.query().get("ds").is_empty() {
                    return api_error(400, "not_available");
                }
                (rt.h)(self, r, &c)
            }
        }
    }

    fn api(&self, r: &Request) -> Response {
        let p = &r.path;
        if !self.known(p) {
            return api_error(404, "not_found");
        }
        let ap = api_path(p);
        let versioned = p.starts_with("/api/v1/");
        let _ = versioned;
        let mut path_hit: Vec<&'static str> = Vec::new();
        for rt in routes() {
            if path_matches(rt.path, &ap) {
                if method_matches(rt.method, &r.method) {
                    return self.run(rt, r);
                }
                path_hit.push(rt.method);
            }
        }
        // no route takes this method; the catch-all GET / takes GET
        let mut resp;
        if r.method == "GET" || r.method == "HEAD" {
            let ms = self.methods_by_path(p);
            resp = api_error(405, "method_not_allowed");
            resp.set("Allow", &ms.join(", "));
        } else {
            let mut ms: Vec<&str> = path_hit;
            ms.push("GET");
            ms.push("HEAD");
            ms.sort();
            ms.dedup();
            resp = api_error(405, "method_not_allowed");
            resp.set("Allow", &ms.join(", "));
            resp.set("X-Content-Type-Options", "nosniff");
        }
        resp
    }

    /// The whole handler: API, logo, certificate and the embedded UI, with
    /// the security headers on every answer.
    pub fn handle(&self, r: &Request) -> Response {
        let mut resp = if r.path.starts_with("/api/") {
            self.api(r)
        } else if r.method == "GET" || r.method == "HEAD" {
            match r.path.as_str() {
                "/logo" => self.logo(r),
                "/tls.crt" => self.cert_download(r),
                _ => {
                    let mut resp = files::serve(r);
                    // an error from the file server drops Cache-Control,
                    // as Go's serveError does
                    if resp.status < 400 && resp.get("Cache-Control").is_none() {
                        resp.set("Cache-Control", "no-cache");
                    }
                    resp
                }
            }
        } else {
            let mut resp = Response::error(405, "Method Not Allowed");
            resp.set("Allow", "GET, HEAD");
            resp
        };
        let mut sec = vec![
            ("Content-Security-Policy", CONTENT_SECURITY_POLICY),
            ("X-Frame-Options", "DENY"),
            ("X-Content-Type-Options", "nosniff"),
            ("Referrer-Policy", "no-referrer"),
            ("Cross-Origin-Opener-Policy", "same-origin"),
        ];
        if r.tls {
            sec.push(("Strict-Transport-Security", "max-age=31536000"));
        }
        for (k, v) in sec {
            if resp.get(k).is_none() {
                resp.set(k, v);
            }
        }
        resp
    }

    pub fn now_sys() -> SystemTime {
        SystemTime::now()
    }
}
