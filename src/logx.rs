//! Log lines in the reference's format: "YYYY/MM/DD HH:MM:SS message" on
//! stderr, local time.

use std::io::Write;

pub fn line(msg: &str) {
    let now = chrono::Local::now();
    let mut e = std::io::stderr().lock();
    let _ = writeln!(e, "{} {}", now.format("%Y/%m/%d %H:%M:%S"), msg);
}

#[macro_export]
macro_rules! logf {
    ($($arg:tt)*) => { $crate::logx::line(&format!($($arg)*)) };
}
