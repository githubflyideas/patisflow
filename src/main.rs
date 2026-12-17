mod api;
mod auth;
mod blocklist;
mod collector;
mod decode;
mod dnsptr;
mod dnsres;
mod enrich;
mod flow;
mod fsutil;
mod goerr;
mod goflag;
mod goquote;
mod http;
mod jsonx;
mod logx;
mod netaddr;
mod netaddr_sock;
mod netif;
mod packet;
mod pipeline;
mod settings;
mod store;
mod timefmt;
mod tlscert;
mod tm;
mod web;
mod wire;

use std::io::Write;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub const VERSION: &str = "1.3.6";
pub const COMMIT: &str = "unknown";

const USAGE: &str = "vyos-sflow — Linux sFlow analytics with embedded DuckDB
Usage:
  vyos-sflow [serve] [flags]   receive sFlow and serve local analytics
  vyos-sflow passwd [flags]    set a persisted account password
  vyos-sflow version

Only sFlow v5 is accepted. NetFlow/IPFIX, packet capture and PCAP import are not included.
Use \"vyos-sflow serve -h\" for options. See packaging/ and docs/VYOS.md for installation.

Powered by githubflyideas/traffic66
";

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn getenv(k: &str) -> String {
    std::env::var(k).unwrap_or_default()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(args) {
        if e != goflag::ERR_HELP {
            logf!("vyos-sflow: {}", e);
            std::process::exit(1);
        }
    }
}

fn run(mut args: Vec<String>) -> Result<(), String> {
    let mut command = "serve".to_string();
    if !args.is_empty() && !args[0].starts_with('-') {
        command = args.remove(0);
    }
    if !args.is_empty() && (args[0] == "--version" || args[0] == "-version") {
        command = "version".into();
    }
    if !args.is_empty() && (args[0] == "--help" || args[0] == "-h") && command == "serve" && std::env::args().count() <= 2 {
        command = "help".into();
    }
    match command.as_str() {
        "version" => {
            println!("vyos-sflow {} ({})", VERSION, COMMIT);
            Ok(())
        }
        "help" => {
            print!("{}", USAGE);
            Ok(())
        }
        "serve" => serve(&args),
        "tui" => Err("the terminal UI is not part of this build".into()),
        "passwd" => passwd(&args),
        _ => Err(format!("unknown command {}; use 'vyos-sflow help'", goquote::q(&command))),
    }
}

fn is_terminal(fd: i32) -> bool {
    unsafe { libc::isatty(fd) == 1 }
}

fn local_addrs() -> Vec<settings::LocalAddr> {
    netif::addrs().into_iter().map(|a| settings::LocalAddr { ip: a.ip, iface: a.name }).collect()
}

fn mkdir_all(dir: &str) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| goerr::path_err("mkdir", dir, &e))
}

/// bootstrap.Ensure: seed an empty installation only.
fn ensure_accounts(dir: &str, user: &str, initial: &str) -> Result<Arc<auth::FileChecker>, String> {
    mkdir_all(dir)?;
    let entries = auth::load(dir)?;
    if !entries.is_empty() {
        auth::record_admin(dir, user)?;
        return Ok(Arc::new(auth::FileChecker::new(dir, None)));
    }
    let initial = if initial.is_empty() { auth::DEFAULT_PASSWORD } else { initial };
    if initial.len() < 12 {
        return Err("initial password must contain at least 12 characters".into());
    }
    auth::set(dir, user, initial)?;
    Ok(Arc::new(auth::FileChecker::new(dir, None)))
}

/// writePrivate: a file only this user can read, never written through
/// what an earlier run left.
fn write_private(path: &str, content: &str) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(goerr::path_err("remove", path, &e)),
    }
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path).map_err(|e| goerr::path_err("open", path, &e))?;
    f.write_all(content.as_bytes()).map_err(|e| goerr::path_err("write", path, &e))?;
    Ok(())
}

/// localURL is how a program on this machine reaches the web UI listening on
/// a: an all-interfaces address is reached through loopback.
fn local_url(scheme: &str, a: &str) -> String {
    let Ok((mut host, port)) = settings::split_host_port(a) else { return format!("{}://{}", scheme, a) };
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) if !ip.is_unspecified() => {}
        _ => host = "127.0.0.1".into(),
    }
    format!("{}://{}", scheme, settings::join_host_port(&host, &port))
}

fn loopback_only(addr: &str) -> bool {
    let Ok((host, _)) = settings::split_host_port(addr) else { return false };
    if host == "localhost" {
        return true;
    }
    match netaddr::parse_addr(&host) {
        Some(ip) => netaddr::unmap(ip).is_loopback(),
        None => false,
    }
}

fn log_startup(scheme: &str, addr: &str, listen: &str, data: &str) {
    logf!("vyos-sflow {}: {}://{}; sFlow UDP {}; data {}", VERSION, scheme, addr, listen, data);
    logf!("Security notice: bind HTTP and sFlow to a private/internal interface and restrict access with firewall rules. TLS is optional; configure -tls-cert and -tls-key to encrypt web access. No routes or firewall rules are changed automatically.");
    if scheme == "http" {
        logf!("Security notice: HTTP traffic is unencrypted, including credentials; avoid untrusted networks.");
    }
    if loopback_only(addr) {
        logf!("Web UI is reachable from this machine only. For remote access use -addr PRIVATE_IP:8066 (or VYOS_SFLOW_ADDR), or an SSH tunnel: ssh -N -L 8066:127.0.0.1:8066 SSH_USER@ROUTER_IP");
    }
}

/// net.Listen("tcp", addr), with Go's wording on failure.
fn listen_tcp(addr: &str) -> Result<TcpListener, String> {
    let sa = netaddr_sock::resolve_tcp(addr).map_err(|e| format!("listen tcp {}: {}", addr, e))?;
    let (host, _) = settings::split_host_port(addr).unwrap_or_default();
    let wildcard = host.is_empty();
    let sa = if wildcard { std::net::SocketAddr::new(std::net::IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), sa.port()) } else { sa };
    let domain = if sa.is_ipv4() { socket2::Domain::IPV4 } else { socket2::Domain::IPV6 };
    let fmt_err = |op: &str, e: std::io::Error| format!("listen tcp {}: {}: {}", netaddr_sock::go_addr(&sa), op, goerr::io_text(&e));
    let s = socket2::Socket::new(domain, socket2::Type::STREAM, Some(socket2::Protocol::TCP)).map_err(|e| fmt_err("socket", e))?;
    let _ = s.set_reuse_address(true);
    if sa.is_ipv6() && sa.ip().is_unspecified() {
        let _ = s.set_only_v6(false);
    }
    s.bind(&sa.into()).map_err(|e| fmt_err("bind", e))?;
    s.listen(4096).map_err(|e| fmt_err("listen", e))?;
    Ok(s.into())
}

fn go_listen_addr(ln: &TcpListener) -> String {
    match ln.local_addr() {
        Ok(sa) => {
            if let std::net::IpAddr::V6(v) = sa.ip() {
                if v.is_unspecified() {
                    return format!("[::]:{}", sa.port());
                }
            }
            sa.to_string()
        }
        Err(_) => String::new(),
    }
}

fn healthz(pipe: &pipeline::Pipeline) -> http::Response {
    if pipe.write_errs.load(Ordering::Relaxed) != 0 {
        return http::Response::error(503, "storage unhealthy");
    }
    let mut r = http::Response::new(200);
    r.set("Content-Type", "application/json");
    r.body = format!("{{\"status\":\"ok\",\"version\":{}}}\n", goquote::q(VERSION)).into_bytes();
    r
}

/// url.URL{Path: p}.String() for the mux's redirect.
fn escape_path(p: &str) -> String {
    let mut out = String::new();
    for c in p.bytes() {
        if c.is_ascii_alphanumeric() || b"-._~$&+,/:;=@!*'()".contains(&c) {
            out.push(c as char);
        } else {
            out.push_str(&format!("%{:02X}", c));
        }
    }
    out
}

fn redirect(r: &http::Request, url: &str) -> http::Response {
    let mut resp = http::Response::new(301);
    resp.set("Location", url);
    if r.method == "GET" || r.method == "HEAD" {
        resp.set("Content-Type", "text/html; charset=utf-8");
        let esc = url.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&#34;").replace('\'', "&#39;");
        resp.body = format!("<a href=\"{}\">Moved Permanently</a>.\n\n", esc).into_bytes();
    }
    resp
}

fn serve(args: &[String]) -> Result<(), String> {
    let mut cfg = settings::parse(args, &getenv)?;
    let interactive = is_terminal(0) && is_terminal(1);
    let local = if interactive { local_addrs() } else { Vec::new() };
    {
        let mut input = std::io::stdin();
        let mut out = std::io::stdout();
        cfg.prompt_web_address(interactive, &mut input, &mut out, &local)?;
    }
    unsafe {
        libc::signal(libc::SIGINT, on_signal as usize);
        libc::signal(libc::SIGTERM, on_signal as usize);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    serve_configured(&cfg, &getenv("VYOS_SFLOW_PASSWORD"))
}

fn serve_configured(cfg: &settings::Config, initial_password: &str) -> Result<(), String> {
    let checker = ensure_accounts(&cfg.data, &cfg.user, initial_password)?;
    let st = Arc::new(store::Store::open(store::Options {
        dir: cfg.data.clone(),
        memory_fraction: cfg.memory_fraction,
        threads: cfg.db_threads,
        raw_days: 2,
        rollup_days: 2,
        accept_retention_change: cfg.accept_48h_retention,
        ..Default::default()
    })?);
    let mut errs: Vec<String> = Vec::new();
    let result = serve_store(cfg, &checker, &st, &mut errs);
    st.close();
    let mut all: Vec<String> = Vec::new();
    if let Err(e) = result {
        all.push(e);
    }
    all.extend(errs);
    if all.is_empty() {
        Ok(())
    } else {
        Err(all.join("\n"))
    }
}

fn serve_store(cfg: &settings::Config, checker: &Arc<auth::FileChecker>, st: &Arc<store::Store>, errs: &mut Vec<String>) -> Result<(), String> {
    let pipe = pipeline::Pipeline::new(18, st.clone());
    let col = collector::Collector::new(pipe.clone());
    logf!("sFlow header identities are recorded without sender filtering. Restrict UDP access with a firewall when needed.");
    let bl = Arc::new(blocklist::Blocklist::new(&cfg.data).map_err(|e| goerr::io_text(&e))?);
    col.set_block(Some(bl.clone()));
    let listener = col.listen(&cfg.listen, "sflow")?;

    let stop_producers = Arc::new(AtomicBool::new(false));
    let stop_pipe = Arc::new(AtomicBool::new(false));
    let pipe_thread = {
        let p = pipe.clone();
        let s = stop_pipe.clone();
        std::thread::spawn(move || p.run(s))
    };
    let mut producers = Vec::new();
    {
        let c = col.clone();
        let l = listener.clone();
        let s = stop_producers.clone();
        producers.push(std::thread::spawn(move || c.serve(l, s)));
    }
    {
        let c = col.clone();
        let s = stop_producers.clone();
        producers.push(std::thread::spawn(move || {
            let mut next = std::time::Instant::now() + Duration::from_secs(10);
            while !s.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(200));
                if std::time::Instant::now() >= next {
                    next += Duration::from_secs(10);
                    c.tick(std::time::SystemTime::now());
                }
            }
        }));
    }
    let result = serve_web(cfg, checker, st, &pipe, &col, &listener, &stop_producers);
    stop_producers.store(true, Ordering::SeqCst);
    for p in producers {
        let _ = p.join();
    }
    stop_pipe.store(true, Ordering::SeqCst);
    let _ = pipe_thread.join();
    if let Err(e) = bl.flush() {
        errs.push(e);
    }
    let n = pipe.write_errs.load(Ordering::Relaxed);
    if n > 0 {
        errs.push(format!("{} storage errors during this run: {}", n, pipe.last_error()));
    }
    result
}

fn serve_web(
    cfg: &settings::Config,
    checker: &Arc<auth::FileChecker>,
    st: &Arc<store::Store>,
    pipe: &Arc<pipeline::Pipeline>,
    col: &Arc<collector::Collector>,
    listener: &Arc<collector::Listener>,
    stop_producers: &Arc<AtomicBool>,
) -> Result<(), String> {
    let token = auth::hex(&auth::random_bytes(24));
    let token_path = format!("{}/.tui-token", cfg.data);
    write_private(&token_path, &token)?;
    struct Remove(String);
    impl Drop for Remove {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _token_guard = Remove(token_path);
    let port = settings::split_host_port(&listener.local_addr()).map(|x| x.1).unwrap_or_default();
    let dns = dnsres::Resolver::new(50.0, 32, Duration::from_secs(600));
    let mut srv = api::Server::new(st.clone(), pipe.clone(), col.clone(), dns, checker.clone());
    srv.version = VERSION.into();
    srv.build_kind = "community".into();
    srv.local_tok = token.clone();
    srv.data_dir = cfg.data.clone();
    srv.listen = vec![api::ListenInfo { name: "sflow".into(), port }];

    let ln = listen_tcp(&cfg.addr)?;
    let mut scheme = "http";
    let mut tls = None;
    if !cfg.tls_cert.is_empty() || !cfg.tls_key.is_empty() {
        let (conf, info) = tlscert::load(&cfg.tls_cert, &cfg.tls_key)?;
        srv.cert = Some(info);
        tls = Some(conf);
        scheme = "https";
    }
    let srv = Arc::new(srv);
    srv.start_sampling(stop_producers.clone());
    let pipe2 = pipe.clone();
    let srv2 = srv.clone();
    let handler: http::Handler = Arc::new(move |r: &http::Request| {
        let cleaned = http::clean_path(&r.path);
        if cleaned != r.path && r.method != "CONNECT" {
            let mut u = escape_path(&cleaned);
            if !r.raw_query.is_empty() {
                u.push('?');
                u.push_str(&r.raw_query);
            }
            return redirect(r, &u);
        }
        if r.path == "/healthz" && (r.method == "GET" || r.method == "HEAD") {
            return healthz(&pipe2);
        }
        srv2.handle(r)
    });
    let hs = http::Server::new(handler, tls);
    let bound = go_listen_addr(&ln);
    let mut threads = Vec::new();
    {
        let h = hs.clone();
        threads.push(std::thread::spawn(move || {
            let _ = h.serve(ln);
        }));
    }
    let url_path = format!("{}/.tui-url", cfg.data);
    write_private(&url_path, &local_url(scheme, &bound))?;
    let _url_guard = Remove(url_path);
    log_startup(scheme, &bound, &listener.local_addr(), &cfg.data);
    while !STOP.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(100));
    }
    stop_producers.store(true, Ordering::SeqCst);
    hs.shutdown(Duration::from_secs(10));
    for t in threads {
        let _ = t.join();
    }
    Ok(())
}

fn read_secret(prompt: &str) -> Result<String, String> {
    let mut out = std::io::stderr();
    let _ = write!(out, "{}", prompt);
    let _ = out.flush();
    let fd = 0;
    let mut old: libc::termios = unsafe { std::mem::zeroed() };
    let tty = unsafe { libc::tcgetattr(fd, &mut old) } == 0;
    if tty {
        let mut new = old;
        new.c_lflag &= !libc::ECHO;
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &new) };
    }
    let mut line = String::new();
    let r = std::io::stdin().read_line(&mut line);
    if tty {
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &old) };
        let _ = writeln!(out);
    }
    r.map_err(|e| e.to_string())?;
    Ok(line.trim_end_matches(['\n', '\r']).to_string())
}

fn passwd(args: &[String]) -> Result<(), String> {
    let data_default = {
        let d = getenv("VYOS_SFLOW_DATA");
        if d.is_empty() {
            settings::DEFAULT_DATA.to_string()
        } else {
            d
        }
    };
    let mut fs = goflag::FlagSet::new("passwd");
    fs.add("data", goflag::Val::Str(data_default), "service data directory");
    fs.add("user", goflag::Val::Str("admin".into()), "account name");
    fs.add("generate", goflag::Val::Bool(false), "generate and print a new password");
    fs.parse(args)?;
    let data = fs.str("data");
    let user = fs.str("user");
    let generate = fs.bool("generate");
    if user.is_empty() || user.contains([':', ' ', '\t', '\r', '\n']) || user.len() > 64 {
        return Err("a user name cannot be empty or contain spaces or colons".into());
    }
    let mut pw = getenv("VYOS_SFLOW_PASSWORD");
    if generate {
        pw = auth::generate();
    } else if pw.is_empty() {
        let a = read_secret("new password: ")?;
        let b = read_secret("again: ")?;
        if a != b {
            return Err("passwords differ".into());
        }
        pw = a;
    }
    if pw.len() < 12 {
        return Err("use at least 12 characters".into());
    }
    mkdir_all(&data)?;
    let es = auth::load(&data)?;
    let what = if es.iter().any(|e| e.user == user) { "changed the password of" } else { "added the new user" };
    auth::set(&data, &user, &pw)?;
    if generate {
        println!("{}", pw);
    }
    println!("{} {}; restart the service to end sessions opened with an old password", what, user);
    Ok(())
}
