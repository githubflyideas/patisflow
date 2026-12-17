// Embeds the web UI (assets/static) the way Go's embed.FS does: every
// file, by its path under the directory.
use std::path::Path;

fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            walk(base, &p, out);
        } else {
            out.push(p.strip_prefix(base).unwrap().to_string_lossy().into_owned());
        }
    }
}

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let base = root.join("assets/static");
    let mut files = Vec::new();
    walk(&base, &base, &mut files);
    let mut src = String::from("pub static STATIC: &[(&str, &[u8])] = &[\n");
    for f in &files {
        src.push_str(&format!("    ({:?}, include_bytes!({:?})),\n", f, base.join(f).to_string_lossy()));
    }
    src.push_str("];\n");
    let out = Path::new(&std::env::var("OUT_DIR").unwrap()).join("static_files.rs");
    std::fs::write(out, src).unwrap();
    println!("cargo:rerun-if-changed=assets");
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let v = std::process::Command::new(rustc).arg("--version").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let v = v.split_whitespace().nth(1).map(|x| format!("rust{}", x)).unwrap_or_else(|| "rust".into());
    println!("cargo:rustc-env=RUSTC_VERSION={}", v);
}
