//! Static SPA serving for `anvil serve --ui-dir`: real files are served as-is, any other non-API
//! route falls back to `index.html` so client-side routes survive direct loads and reloads.

use axum::body::Body;
use axum::http::{header, HeaderValue, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const CACHE_CONTROL: &str = "no-store, must-revalidate";

/// Attach the UI as the router's fallback. Routes already on the router (API, git, MCP) win.
pub(crate) fn attach(router: Router, ui_dir: PathBuf) -> Router {
    let root = Arc::new(ui_dir);
    router.fallback(move |req: Request<Body>| {
        let root = Arc::clone(&root);
        async move { serve(&root, req.method(), req.uri().path()).await }
    })
}

/// `true` for paths owned by the backend, which must never fall back to `index.html`.
fn is_backend_path(path: &str) -> bool {
    ["/api", "/git", "/mcp"]
        .iter()
        .any(|p| path == *p || path.strip_prefix(p).is_some_and(|rest| rest.starts_with('/')))
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Map a URL path to a file under `root`, refusing anything that could escape it.
fn asset_path(root: &Path, url_path: &str) -> Option<PathBuf> {
    let decoded = percent_decode(url_path)?;
    let mut path = root.to_path_buf();
    for seg in decoded.split('/').filter(|s| !s.is_empty()) {
        if seg == "." || seg == ".." || seg.contains('\\') || seg.contains('\0') {
            return None;
        }
        path.push(seg);
    }
    Some(path)
}

fn content_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map_or_default(str::to_ascii_lowercase);
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Read `candidate` if it is a regular file whose real location is inside `root`.
fn read_inside(root: &Path, candidate: &Path) -> Option<Vec<u8>> {
    let real_root = root.canonicalize().ok()?;
    let real = candidate.canonicalize().ok()?;
    if !real.starts_with(&real_root) || !real.is_file() {
        return None;
    }
    std::fs::read(real).ok()
}

fn with_headers(status: StatusCode, ctype: &'static str, body: Vec<u8>) -> Response {
    let mut resp = (status, body).into_response();
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ctype));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(CACHE_CONTROL));
    resp
}

async fn serve(root: &Arc<PathBuf>, method: &Method, url_path: &str) -> Response {
    if is_backend_path(url_path) {
        return (StatusCode::NOT_FOUND, axum::Json(json!({ "error": "not found" }))).into_response();
    }
    if method != Method::GET && method != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let root = Arc::clone(root);
    let url_path = url_path.to_string();
    let found = tokio::task::spawn_blocking(move || {
        if let Some(p) = asset_path(&root, &url_path) {
            if let Some(bytes) = read_inside(&root, &p) {
                return Some((content_type(&p), bytes));
            }
        }
        read_inside(&root, &root.join("index.html")).map(|b| ("text/html; charset=utf-8", b))
    })
    .await
    .ok()
    .flatten();
    match found {
        Some((ctype, bytes)) => with_headers(StatusCode::OK, ctype, bytes),
        None => with_headers(
            StatusCode::NOT_FOUND,
            "text/plain; charset=utf-8",
            b"anvil: ui index.html not found".to_vec(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_paths_cannot_escape_root() {
        let root = Path::new("/srv/ui");
        assert_eq!(asset_path(root, "/assets/app.js"), Some(root.join("assets/app.js")));
        assert_eq!(asset_path(root, "/a%20b.txt"), Some(root.join("a b.txt")));
        assert_eq!(asset_path(root, "/"), Some(root.to_path_buf()));
        assert_eq!(asset_path(root, "/foo:bar.txt"), Some(root.join("foo:bar.txt")));
        for bad in ["/../etc/passwd", "/a/%2e%2e/%2e%2e/x", "/a%5cb", "/%00", "/%zz"] {
            assert_eq!(asset_path(root, bad), None, "{bad}");
        }
    }

    #[test]
    fn backend_paths_are_reserved() {
        for p in ["/api", "/api/v1/x", "/git/demo.git/info/refs", "/mcp", "/mcp/"] {
            assert!(is_backend_path(p), "{p}");
        }
        for p in ["/", "/apix", "/demo/pulls/3", "/mcpserver", "/gitlab/tree/main"] {
            assert!(!is_backend_path(p), "{p}");
        }
    }
}
