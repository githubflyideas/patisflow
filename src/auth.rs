//! The login password, stored as a salted PBKDF2 hash in the data
//! directory (file "password"), in the same format as the Go version so an
//! upgrade keeps every account.

use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD as B64;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const FILE_NAME: &str = "password";
pub const DEFAULT_PASSWORD: &str = "tryvyossflow66";
pub const MIN_LENGTH: usize = 12;
const ITERATIONS: u32 = 210000;
const ADMIN_MARK: &str = "# admin: ";
pub const ERR_LAST_USER: &str = "this is the only user; add another user first";

pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    crate::fsutil::getrandom(&mut b);
    b
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

fn pbkdf2(pw: &[u8], salt: &[u8], iter: u32, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    pbkdf2::pbkdf2_hmac::<Sha256>(pw, salt, iter, &mut out);
    out
}

/// "pbkdf2-sha256$<iterations>$<salt>$<key>" for pw.
pub fn hash(pw: &str) -> String {
    let salt = random_bytes(16);
    let key = pbkdf2(pw.as_bytes(), &salt, ITERATIONS, 32);
    format!("pbkdf2-sha256${}${}${}", ITERATIONS, B64.encode(&salt), B64.encode(&key))
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut d = 0u8;
    for (x, y) in a.iter().zip(b) {
        d |= x ^ y;
    }
    d == 0
}

pub fn const_eq(a: &str, b: &str) -> bool {
    ct_eq(a.as_bytes(), b.as_bytes())
}

/// Whether pw matches a hash made by hash().
pub fn verify(h: &str, pw: &str) -> bool {
    let parts: Vec<&str> = h.split('$').collect();
    if parts.len() != 4 || parts[0] != "pbkdf2-sha256" {
        return false;
    }
    let iter: i64 = match crate::goquote::atoi(parts[1]) {
        Some(n) if n >= 1 => n,
        _ => return false,
    };
    let (salt, want) = match (B64.decode(parts[2]), B64.decode(parts[3])) {
        (Ok(s), Ok(w)) if !w.is_empty() => (s, w),
        _ => return false,
    };
    if iter > u32::MAX as i64 {
        return false;
    }
    let got = pbkdf2(pw.as_bytes(), &salt, iter as u32, want.len());
    ct_eq(&got, &want)
}

/// A random password.
pub fn generate() -> String {
    hex(&random_bytes(8))
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub user: String,
    pub hash: String,
}

fn file(dir: &str) -> PathBuf {
    Path::new(dir).join(FILE_NAME)
}

pub fn load(dir: &str) -> Result<Vec<Entry>, String> {
    load_file(dir).map(|(e, _)| e)
}

fn load_file(dir: &str) -> Result<(Vec<Entry>, String), String> {
    let p = file(dir);
    let b = match std::fs::read(&p) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), String::new())),
        Err(e) => return Err(crate::goerr::path_err("open", &p, &e)),
    };
    let text = String::from_utf8_lossy(&b);
    let mut out = Vec::new();
    let mut admin = String::new();
    for raw in text.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        if raw.len() > 64 * 1024 {
            return Err("bufio.Scanner: token too long".into());
        }
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix(ADMIN_MARK) {
            admin = rest.trim().to_string();
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match line.split_once(':') {
            Some((u, h)) if !u.is_empty() => out.push(Entry { user: u.into(), hash: h.into() }),
            _ => return Err(format!("{}: malformed line", FILE_NAME)),
        }
    }
    Ok((out, admin))
}

fn admin_of(es: &[Entry], recorded: &str) -> String {
    if !recorded.is_empty() && es.iter().any(|e| e.user == recorded) {
        return recorded.to_string();
    }
    if es.iter().any(|e| e.user == "admin") {
        return "admin".into();
    }
    es.first().map(|e| e.user.clone()).unwrap_or_default()
}

static FILE_MU: Mutex<()> = Mutex::new(());

struct DirLock(Option<std::fs::File>);

impl Drop for DirLock {
    fn drop(&mut self) {
        if let Some(f) = &self.0 {
            use std::os::fd::AsRawFd;
            unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

fn lock_dir(dir: &str) -> DirLock {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).mode(0o600).open(Path::new(dir).join(format!("{}.lock", FILE_NAME)));
    match f {
        Ok(f) => {
            if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
                return DirLock(None);
            }
            DirLock(Some(f))
        }
        Err(_) => DirLock(None),
    }
}

/// Stores pw for user, replacing any earlier password of that user.
pub fn set(dir: &str, user: &str, pw: &str) -> Result<(), String> {
    if user.is_empty() || user.contains([':', '\r', '\n']) || user.starts_with('#') {
        return Err(format!("invalid user name {}", crate::goquote::q(user)));
    }
    let _m = FILE_MU.lock().unwrap();
    let _l = lock_dir(dir);
    let (mut entries, recorded) = load_file(dir)?;
    let mut admin = admin_of(&entries, &recorded);
    if admin.is_empty() {
        admin = user.to_string();
    }
    let mut found = false;
    for e in entries.iter_mut() {
        if e.user == user {
            e.hash = hash(pw);
            found = true;
        }
    }
    if !found {
        entries.push(Entry { user: user.into(), hash: hash(pw) });
    }
    write(dir, &entries, &admin)
}

/// Records user as the administrator of a file that records none yet.
pub fn record_admin(dir: &str, user: &str) -> Result<(), String> {
    let _m = FILE_MU.lock().unwrap();
    let _l = lock_dir(dir);
    let (entries, recorded) = load_file(dir)?;
    if !recorded.is_empty() {
        return Ok(());
    }
    if entries.iter().any(|e| e.user == user) {
        return write(dir, &entries, user);
    }
    Ok(())
}

pub fn delete(dir: &str, user: &str) -> Result<(), String> {
    let _m = FILE_MU.lock().unwrap();
    let _l = lock_dir(dir);
    let (entries, recorded) = load_file(dir)?;
    let mut admin = admin_of(&entries, &recorded);
    let out: Vec<Entry> = entries.iter().filter(|e| e.user != user).cloned().collect();
    if out.len() == entries.len() {
        return Err(format!("no user {}", crate::goquote::q(user)));
    }
    if out.is_empty() {
        return Err(ERR_LAST_USER.into());
    }
    if admin == user {
        admin = admin_of(&out, "");
    }
    write(dir, &out, &admin)
}

fn write(dir: &str, entries: &[Entry], admin: &str) -> Result<(), String> {
    let mut b = String::new();
    b.push_str("# vyos-sflow login, one user per line; change with: vyos-sflow passwd\n");
    b.push_str(ADMIN_MARK);
    b.push_str(admin);
    b.push('\n');
    for e in entries {
        b.push_str(&format!("{}:{}\n", e.user, e.hash));
    }
    let (tmp, mut f) = crate::fsutil::create_temp(dir, &format!("{}.", FILE_NAME), ".tmp")?;
    let mut res = f.write_all(b.as_bytes()).map_err(|e| crate::goerr::path_err("write", &tmp, &e));
    drop(f);
    if res.is_ok() {
        res = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).map_err(|e| crate::goerr::path_err("chmod", &tmp, &e));
    }
    if res.is_ok() {
        let dst = file(dir);
        res = std::fs::rename(&tmp, &dst).map_err(|e| crate::goerr::link_err("rename", &tmp.to_string_lossy(), &dst.to_string_lossy(), &e));
    }
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Verifies logins against fixed passwords or stored hashes, remembering
/// verified hash checks so PBKDF2 runs once per credentials.
pub struct Checker {
    plain: HashMap<String, String>,
    hashes: HashMap<String, String>,
    decoy: String,
    ok: Mutex<HashMap<[u8; 32], bool>>,
}

impl Checker {
    pub fn new(plain: HashMap<String, String>, hashed: &[Entry]) -> Checker {
        let mut c = Checker { plain, hashes: HashMap::new(), decoy: String::new(), ok: Mutex::new(HashMap::new()) };
        for e in hashed {
            c.hashes.insert(e.user.clone(), e.hash.clone());
            if c.decoy.is_empty() {
                c.decoy = e.hash.clone();
            }
        }
        c
    }

    pub fn check(&self, user: &str, pw: &str) -> bool {
        if let Some(want) = self.plain.get(user) {
            return const_eq(want, pw);
        }
        let h = match self.hashes.get(user) {
            Some(h) => h,
            None => {
                if !self.decoy.is_empty() {
                    verify(&self.decoy, pw);
                }
                return false;
            }
        };
        let mut d = Sha256::new();
        d.update(user.as_bytes());
        d.update([0]);
        d.update(pw.as_bytes());
        d.update([0]);
        d.update(h.as_bytes());
        let k: [u8; 32] = d.finalize().into();
        if self.ok.lock().unwrap().get(&k).copied().unwrap_or(false) {
            return true;
        }
        if !verify(h, pw) {
            return false;
        }
        let mut ok = self.ok.lock().unwrap();
        if ok.len() > 1000 {
            ok.clear();
        }
        ok.insert(k, true);
        true
    }

    fn has(&self, user: &str) -> bool {
        self.hashes.contains_key(user)
    }
}

struct FcState {
    stamp: String,
    c: Option<std::sync::Arc<Checker>>,
    def: bool,
    def_stamp: String,
}

/// Checks logins against the password file, re-reading it when it changes.
pub struct FileChecker {
    dir: String,
    fixed: Option<HashMap<String, String>>,
    st: Mutex<FcState>,
    fixed_c: Option<std::sync::Arc<Checker>>,
}

fn stamp_of(dir: &str) -> String {
    match std::fs::metadata(file(dir)) {
        Ok(m) => {
            let t = m.modified().map(crate::timefmt::unix_nano).unwrap_or(0);
            format!("{} {}", t, m.len())
        }
        Err(_) => String::new(),
    }
}

impl FileChecker {
    pub fn new(dir: &str, fixed: Option<HashMap<String, String>>) -> FileChecker {
        let fixed_c = fixed.as_ref().map(|f| std::sync::Arc::new(Checker::new(f.clone(), &[])));
        FileChecker { dir: dir.into(), fixed, st: Mutex::new(FcState { stamp: String::new(), c: None, def: false, def_stamp: String::new() }), fixed_c }
    }

    pub fn check(&self, user: &str, pw: &str) -> bool {
        self.current().check(user, pw)
    }

    fn current(&self) -> std::sync::Arc<Checker> {
        if let Some(c) = &self.fixed_c {
            return c.clone();
        }
        let stamp = stamp_of(&self.dir);
        let mut st = self.st.lock().unwrap();
        if st.c.is_none() || stamp != st.stamp {
            let es = load(&self.dir).unwrap_or_default();
            st.c = Some(std::sync::Arc::new(Checker::new(HashMap::new(), &es)));
            st.stamp = stamp;
        }
        st.c.clone().unwrap()
    }

    pub fn fixed(&self) -> bool {
        self.fixed.is_some()
    }

    pub fn users(&self) -> Vec<String> {
        if let Some(f) = &self.fixed {
            let mut out: Vec<String> = f.keys().cloned().collect();
            out.sort();
            return out;
        }
        load(&self.dir).unwrap_or_default().into_iter().map(|e| e.user).collect()
    }

    pub fn admin(&self) -> String {
        if let Some(f) = &self.fixed {
            if f.contains_key("admin") {
                return "admin".into();
            }
            return self.users().into_iter().next().unwrap_or_default();
        }
        let (es, rec) = load_file(&self.dir).unwrap_or_default();
        admin_of(&es, &rec)
    }

    pub fn has_default(&self) -> bool {
        if self.fixed.is_some() {
            return false;
        }
        let stamp = stamp_of(&self.dir);
        let mut st = self.st.lock().unwrap();
        if st.def_stamp == stamp && !stamp.is_empty() {
            return st.def;
        }
        let es = load(&self.dir).unwrap_or_default();
        st.def = es.iter().any(|e| verify(&e.hash, DEFAULT_PASSWORD));
        st.def_stamp = stamp;
        st.def
    }

    pub fn exists(&self, user: &str) -> bool {
        if let Some(f) = &self.fixed {
            return f.contains_key(user);
        }
        self.current().has(user)
    }
}
