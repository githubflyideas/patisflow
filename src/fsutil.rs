//! File helpers shared by the data-directory writers.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Replace path through a randomly named temporary file in the same
/// directory, so a planted link at a predictable name is never followed.
pub fn write_atomic(path: &Path, body: &[u8], mode: u32) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let base = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mut tmp = None;
    for _ in 0..100 {
        let name = format!(".{}.{}.tmp", base, rand_digits());
        let p = dir.join(name);
        match std::fs::OpenOptions::new().write(true).create_new(true).mode_compat(0o600).open(&p) {
            Ok(f) => {
                tmp = Some((p, f));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let (p, mut f) = tmp.ok_or_else(|| std::io::Error::other("no temporary name"))?;
    let res = (|| {
        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        f.write_all(body)?;
        drop(f);
        std::fs::rename(&p, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&p);
    }
    res
}

trait ModeCompat {
    fn mode_compat(&mut self, m: u32) -> &mut Self;
}
impl ModeCompat for std::fs::OpenOptions {
    fn mode_compat(&mut self, m: u32) -> &mut Self {
        use std::os::unix::fs::OpenOptionsExt;
        self.mode(m)
    }
}

pub fn rand_digits() -> String {
    let mut b = [0u8; 8];
    getrandom(&mut b);
    format!("{}", u64::from_le_bytes(b) % 10_000_000_000)
}

pub fn getrandom(buf: &mut [u8]) {
    use std::io::Read;
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(buf).is_ok() {
            return;
        }
    }
    panic!("no randomness available");
}

/// os.CreateTemp(dir, prefix+"*"+suffix): a new file only this user can
/// read, under a random name.
pub fn create_temp(dir: &str, prefix: &str, suffix: &str) -> Result<(std::path::PathBuf, std::fs::File), String> {
    for _ in 0..10000 {
        let p = Path::new(dir).join(format!("{}{}{}", prefix, rand_digits(), suffix));
        match std::fs::OpenOptions::new().write(true).create_new(true).mode_compat(0o600).open(&p) {
            Ok(f) => return Ok((p, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(crate::goerr::path_err("open", &Path::new(dir).join(format!("{}*{}", prefix, suffix)), &e)),
        }
    }
    Err(format!("open {}: file exists", Path::new(dir).join(format!("{}*{}", prefix, suffix)).display()))
}
