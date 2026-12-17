//! The embedded web UI, manual and API description.

include!(concat!(env!("OUT_DIR"), "/static_files.rs"));

pub static MANUAL: &[u8] = include_bytes!("../assets/docs/MANUAL.md");
pub static OPENAPI: &[u8] = include_bytes!("../assets/docs/openapi.json");

pub fn file(name: &str) -> Option<&'static [u8]> {
    STATIC.iter().find(|(n, _)| *n == name).map(|(_, b)| *b)
}

/// Names directly inside dir ("" for the top), as fs.ReadDir lists them:
/// sorted, directories with no trailing slash, and whether each is one.
pub fn read_dir(dir: &str) -> Option<Vec<(String, bool)>> {
    let prefix = if dir.is_empty() { String::new() } else { format!("{}/", dir) };
    let mut out: Vec<(String, bool)> = Vec::new();
    let mut found = dir.is_empty();
    for (n, _) in STATIC {
        if let Some(rest) = n.strip_prefix(&prefix) {
            found = true;
            match rest.split_once('/') {
                Some((d, _)) => {
                    if !out.iter().any(|(x, _)| x == d) {
                        out.push((d.to_string(), true));
                    }
                }
                None => out.push((rest.to_string(), false)),
            }
        }
    }
    if !found {
        return None;
    }
    out.sort();
    Some(out)
}

pub fn is_dir(name: &str) -> bool {
    name.is_empty() || STATIC.iter().any(|(n, _)| n.starts_with(&format!("{}/", name)))
}
