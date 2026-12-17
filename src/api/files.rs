//! The embedded files: the UI as http.FileServer serves it, the logo, the
//! manual and the API description.

use super::{api_error, Ctx, Server};
use crate::http::{Request, Response};
use crate::web;

fn mime_type(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.').map(|x| x.1.to_ascii_lowercase())?;
    Some(match ext.as_str() {
        "avif" => "image/avif",
        "css" => "text/css; charset=utf-8",
        "gif" => "image/gif",
        "htm" | "html" => "text/html; charset=utf-8",
        "jpeg" | "jpg" => "image/jpeg",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "svg" => "image/svg+xml",
        "wasm" => "application/wasm",
        "webp" => "image/webp",
        "xml" => "text/xml; charset=utf-8",
        "md" => return None,
        _ => return None,
    })
}

fn path_base(p: &str) -> &str {
    let t = p.trim_end_matches('/');
    if t.is_empty() {
        return "/";
    }
    t.rsplit('/').next().unwrap_or(t)
}

fn local_redirect(r: &Request, new_path: &str) -> Response {
    let mut p = new_path.to_string();
    if !r.raw_query.is_empty() {
        p.push('?');
        p.push_str(&r.raw_query);
    }
    let mut resp = Response::new(301);
    resp.set("Location", &p);
    resp
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&#34;").replace('\'', "&#39;")
}

/// url.URL{Path: name}.String() for a plain file name.
fn path_escape(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.bytes().enumerate() {
        let keep = c.is_ascii_alphanumeric() || b"-._~$&+,/:;=@!*'()".contains(&c);
        if keep {
            if c == b':' && i == 0 {
                // a colon in the first segment would read as a scheme
                out.push_str("./:");
                continue;
            }
            out.push(c as char);
        } else {
            out.push_str(&format!("%{:02X}", c));
        }
    }
    out
}

fn serve_bytes(r: &Request, name: &str, b: &[u8]) -> Response {
    let mut resp = Response::new(200);
    let ctype = mime_type(name).unwrap_or_else(|| crate::http::sniff(&b[..b.len().min(512)]));
    resp.set("Content-Type", ctype);
    let size = b.len() as u64;
    let range = r.header("Range");
    if !range.is_empty() && (r.method == "GET" || r.method == "HEAD") {
        if let Some(spec) = range.strip_prefix("bytes=") {
            let parts: Vec<&str> = spec.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
            if parts.len() == 1 {
                let (a, z) = parts[0].split_once('-').unwrap_or(("", ""));
                let parsed: Option<(u64, u64)> = if a.is_empty() {
                    z.parse::<u64>().ok().map(|n| {
                        let n = n.min(size);
                        (size - n, size.saturating_sub(1))
                    })
                } else {
                    a.parse::<u64>().ok().and_then(|s| {
                        if s >= size {
                            return None;
                        }
                        let e = if z.is_empty() { size - 1 } else { z.parse::<u64>().ok()?.min(size - 1) };
                        if e < s {
                            None
                        } else {
                            Some((s, e))
                        }
                    })
                };
                match parsed {
                    Some((s, e)) if size > 0 && !(a.is_empty() && z == "0") => {
                        resp.status = 206;
                        resp.set("Content-Range", &format!("bytes {}-{}/{}", s, e, size));
                        resp.set("Accept-Ranges", "bytes");
                        resp.body = b[s as usize..=e as usize].to_vec();
                        return resp;
                    }
                    _ => {
                        let mut e = Response::error(416, "invalid range: failed to overlap");
                        e.set("Content-Range", &format!("bytes */{}", size));
                        return e;
                    }
                }
            }
        }
    }
    resp.set("Accept-Ranges", "bytes");
    resp.body = b.to_vec();
    resp
}

/// http.FileServer(http.FS(static)).
pub fn serve(r: &Request) -> Response {
    let mut upath = r.path.clone();
    if !upath.starts_with('/') {
        upath.insert(0, '/');
    }
    let name = crate::http::clean_path(&upath);
    let name = if name.len() > 1 { name.trim_end_matches('/').to_string() } else { name };
    if r.path.ends_with("/index.html") {
        return local_redirect(r, "./");
    }
    let rel = name.trim_start_matches('/');
    let is_dir = web::is_dir(rel);
    let file = if is_dir { None } else { web::file(rel) };
    if !is_dir && file.is_none() {
        return Response::error(404, "404 page not found");
    }
    let url = &r.path;
    if is_dir {
        if !url.ends_with('/') {
            return local_redirect(r, &format!("{}/", path_base(url)));
        }
    } else if url.ends_with('/') {
        return local_redirect(r, &format!("../{}", path_base(url)));
    }
    if is_dir {
        let index = if rel.is_empty() { "index.html".to_string() } else { format!("{}/index.html", rel) };
        if let Some(b) = web::file(&index) {
            return serve_bytes(r, &index, b);
        }
        let mut body = String::from("<!doctype html>\n<meta name=\"viewport\" content=\"width=device-width\">\n<pre>\n");
        for (n, d) in web::read_dir(rel).unwrap_or_default() {
            let n = if d { format!("{}/", n) } else { n };
            body.push_str(&format!("<a href=\"{}\">{}</a>\n", path_escape(&n), html_escape(&n)));
        }
        body.push_str("</pre>\n");
        let mut resp = Response::new(200);
        resp.set("Content-Type", "text/html; charset=utf-8");
        resp.body = body.into_bytes();
        return resp;
    }
    serve_bytes(r, rel, file.unwrap())
}


impl Server {
    pub(super) fn logo(&self, r: &Request) -> Response {
        let q = r.query();
        let name = if q.get("wide") == "1" { "logo-wide.svg" } else { "logo.svg" };
        let mut resp = Response::new(200);
        resp.set("Cache-Control", "no-cache");
        resp.set("X-Content-Type-Options", "nosniff");
        resp.set("Content-Security-Policy", "default-src 'none'; style-src 'unsafe-inline'; img-src data:; sandbox");
        let Some(b) = web::file(name) else {
            let mut nf = Response::error(404, "404 page not found");
            for k in ["Cache-Control", "X-Content-Type-Options", "Content-Security-Policy"] {
                if let Some(v) = resp.get(k) {
                    let v = v.to_string();
                    nf.set(k, &v);
                }
            }
            return nf;
        };
        let mut b = b.to_vec();
        if q.get("dark") == "1" {
            // the dark themes: light lettering
            let from: &[u8] = b"fill=\"#1b2432\"";
            if let Some(i) = b.windows(from.len()).position(|w| w == from) {
                b.splice(i..i + from.len(), b"fill=\"#f2f2f7\"".iter().copied());
            }
        }
        resp.set("Content-Type", "image/svg+xml");
        resp.body = b;
        resp
    }

    pub(super) fn manual(&self, _r: &Request, _c: &Ctx) -> Response {
        let mut resp = Response::new(200);
        resp.set("Content-Type", "text/markdown; charset=utf-8");
        resp.set("Cache-Control", "private, max-age=300");
        resp.set("X-Content-Type-Options", "nosniff");
        resp.body = web::MANUAL.to_vec();
        resp
    }

    pub(super) fn manual_image(&self, _r: &Request, _c: &Ctx) -> Response {
        // no screenshots are embedded, as in the Go build
        api_error(404, "not_found")
    }

}
