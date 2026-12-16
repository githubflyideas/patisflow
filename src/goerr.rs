//! Error text in the shape Go's os and syscall packages give it, since the
//! API and the log carry these messages.

use std::path::Path;

/// "no such file or directory" for an OS error, like Go's syscall.Errno.
pub fn errno_text(code: i32) -> String {
    let s = unsafe { std::ffi::CStr::from_ptr(libc::strerror(code)) }.to_string_lossy().into_owned();
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_lowercase().collect::<String>() + c.as_str(),
        None => s,
    }
}

pub fn io_text(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(code) => errno_text(code),
        None => e.to_string(),
    }
}

/// "open /x: permission denied" like *fs.PathError.
pub fn path_err<P: AsRef<Path> + ?Sized>(op: &str, p: &P, e: &std::io::Error) -> String {
    format!("{} {}: {}", op, p.as_ref().display(), io_text(e))
}

/// "rename a b: msg" like *os.LinkError.
pub fn link_err(op: &str, a: &str, b: &str, e: &std::io::Error) -> String {
    format!("{} {} {}: {}", op, a, b, io_text(e))
}
