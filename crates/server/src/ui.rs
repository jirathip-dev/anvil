use crate::gzip::{self, GzipCache};
use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const CACHE_CONTROL: &str = "public, max-age=0, must-revalidate";
const MIN_GZIP: usize = 1024;

struct Ui {
    root: PathBuf,
    gzip: GzipCache,
}

pub(crate) fn attach(router: Router, ui_dir: PathBuf) -> Router {
    let ui = Arc::new(Ui {
        root: ui_dir,
        gzip: GzipCache::default(),
    });
    router.fallback(move |req: Request<Body>| {
        let ui = Arc::clone(&ui);
        async move { serve(&ui, req.method(), req.uri().path(), req.headers()).await }
    })
}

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

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map_or_default(str::to_ascii_lowercase)
}

pub(crate) fn image_type(path: &Path) -> Option<&'static str> {
    match extension(path).as_str() {
        "svg" => Some("image/svg+xml"),
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "avif" => Some("image/avif"),
        "ico" => Some("image/x-icon"),
        _ => None,
    }
}

fn content_type(path: &Path) -> &'static str {
    if let Some(image) = image_type(path) {
        return image;
    }
    match extension(path).as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn is_compressible(ctype: &str) -> bool {
    ctype.starts_with("text/")
        || [
            "application/json",
            "application/manifest+json",
            "application/wasm",
            "font/otf",
            "font/ttf",
            "image/svg+xml",
        ]
        .contains(&ctype)
}

fn read_inside(root: &Path, candidate: &Path) -> Option<Vec<u8>> {
    let real_root = root.canonicalize().ok()?;
    let real = candidate.canonicalize().ok()?;
    if !real.starts_with(&real_root) || !real.is_file() {
        return None;
    }
    std::fs::read(real).ok()
}

pub(crate) fn content_etag(bytes: &[u8]) -> String {
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = OFFSET_BASIS;
    for &b in bytes {
        hash ^= u128::from(b);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("\"{:x}-{hash:032x}\"", bytes.len())
}

fn gzip_etag(etag: &str) -> String {
    format!("{}-gz\"", etag.strip_suffix('"').unwrap_or(etag))
}

fn etag_opaque_value(tag: &str) -> Option<&str> {
    let trimmed = tag.trim_matches([' ', '\t']);
    let rest = trimmed.strip_prefix("W/").unwrap_or(trimmed);
    rest.strip_prefix('"')?.strip_suffix('"')
}

fn header_if_none_match_matches(raw: &str, target_opaque: &str) -> bool {
    let trimmed = raw.trim_matches([' ', '\t']);
    if trimmed == "*" {
        return true;
    }
    let mut rest = trimmed;
    while !rest.is_empty() {
        rest = rest.trim_start_matches([' ', '\t']);
        if let Some(after_comma) = rest.strip_prefix(',') {
            rest = after_comma;
            continue;
        }
        if rest.is_empty() {
            break;
        }
        let after_weak = rest.strip_prefix("W/").unwrap_or(rest);
        let Some(after_open) = after_weak.strip_prefix('"') else {
            return false;
        };
        let Some(close_idx) = after_open.find('"') else {
            return false;
        };
        let Some((opaque, after_close)) = after_open.split_at_checked(close_idx) else {
            return false;
        };
        let Some(after_quote) = after_close.strip_prefix('"') else {
            return false;
        };
        let after_ws = after_quote.trim_start_matches([' ', '\t']);
        let next = if after_ws.is_empty() {
            ""
        } else if let Some(after_comma) = after_ws.strip_prefix(',') {
            after_comma
        } else {
            return false;
        };
        if opaque == target_opaque {
            return true;
        }
        rest = next;
    }
    false
}

fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
    let Some(target_opaque) = etag_opaque_value(etag) else {
        return false;
    };
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|raw| header_if_none_match_matches(raw, target_opaque))
}

fn not_modified(etag: &str) -> Response {
    let mut resp = StatusCode::NOT_MODIFIED.into_response();
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(CACHE_CONTROL));
    if let Ok(val) = HeaderValue::from_str(etag) {
        h.insert(header::ETAG, val);
    }
    resp
}

fn with_headers(status: StatusCode, ctype: &'static str, body: Bytes, etag: Option<&str>, head_only: bool) -> Response {
    let len = body.len();
    let payload = if head_only { Bytes::new() } else { body };
    let mut resp = (status, payload).into_response();
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ctype));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(CACHE_CONTROL));
    if head_only {
        if let Ok(val) = HeaderValue::from_str(&len.to_string()) {
            h.insert(header::CONTENT_LENGTH, val);
        }
    }
    if let Some(tag) = etag {
        if let Ok(val) = HeaderValue::from_str(tag) {
            h.insert(header::ETAG, val);
        }
    }
    resp
}

async fn serve(ui: &Arc<Ui>, method: &Method, url_path: &str, headers: &HeaderMap) -> Response {
    if is_backend_path(url_path) {
        return (StatusCode::NOT_FOUND, axum::Json(json!({ "error": "not found" }))).into_response();
    }
    if method != Method::GET && method != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let head_only = method == Method::HEAD;
    let files = Arc::clone(ui);
    let url_path = url_path.to_string();
    let found = tokio::task::spawn_blocking(move || {
        let root = &files.root;
        let asset = asset_path(root, &url_path).and_then(|p| Some((content_type(&p), read_inside(root, &p)?)));
        let (ctype, bytes) =
            asset.or_else(|| Some(("text/html; charset=utf-8", read_inside(root, &root.join("index.html"))?)))?;
        let etag = content_etag(&bytes);
        Some((ctype, Bytes::from(bytes), etag))
    })
    .await
    .ok()
    .flatten();
    let Some((ctype, plain, etag)) = found else {
        return with_headers(
            StatusCode::NOT_FOUND,
            "text/plain; charset=utf-8",
            Bytes::from_static(b"anvil: ui index.html not found"),
            None,
            head_only,
        );
    };
    let compressible = is_compressible(ctype);
    let respond = |etag: &str, body: Bytes, gzipped: bool| {
        let unchanged = if_none_match_matches(headers, etag);
        let mut resp = if unchanged {
            not_modified(etag)
        } else {
            with_headers(StatusCode::OK, ctype, body, Some(etag), head_only)
        };
        if compressible {
            gzip::mark_variant(resp.headers_mut(), gzipped && !unchanged);
        }
        resp
    };
    if compressible && plain.len() >= MIN_GZIP && gzip::accepted(headers) {
        let gzip_tag = gzip_etag(&etag);
        let gzipped = if if_none_match_matches(headers, &gzip_tag) {
            Some(Bytes::new())
        } else {
            ui.gzip.compress(&etag, &plain).await
        };
        if let Some(body) = gzipped {
            return respond(&gzip_tag, body, true);
        }
    }
    respond(&etag, plain, false)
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

    #[test]
    fn etag_matching_handles_strong_weak_lists_and_wildcard() {
        let etag = content_etag(b"console.log(1)");
        assert!(etag.starts_with('"') && etag.ends_with('"'));
        assert_ne!(etag, content_etag(b"console.log(2)"));

        let mut headers = HeaderMap::new();
        assert!(!if_none_match_matches(&headers, &etag));

        if let Ok(v) = HeaderValue::from_str(&etag) {
            headers.insert(header::IF_NONE_MATCH, v);
        }
        assert!(if_none_match_matches(&headers, &etag));

        headers.clear();
        if let Ok(v) = HeaderValue::from_str(&format!("W/{etag}")) {
            headers.insert(header::IF_NONE_MATCH, v);
        }
        assert!(if_none_match_matches(&headers, &etag));

        headers.clear();
        if let Ok(v) = HeaderValue::from_str(&format!("\"stale\", W/{etag}, \"other\"")) {
            headers.insert(header::IF_NONE_MATCH, v);
        }
        assert!(if_none_match_matches(&headers, &etag));

        headers.clear();
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
        assert!(if_none_match_matches(&headers, &etag));

        headers.clear();
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("\"nope\""));
        assert!(!if_none_match_matches(&headers, &etag));
    }

    #[test]
    fn etag_matching_parses_quoted_tags_with_commas_and_asterisks() {
        let etag = content_etag(b"console.log(1)");
        let raw_opaque = etag.trim_matches('"');

        for non_matching in [
            "\"a,*,b\"".to_string(),
            "\"*\"".to_string(),
            format!("\"a,{raw_opaque},b\""),
            format!("\"a, {etag}, b\""),
            format!("w/{etag}"),
            format!("{etag}extra"),
            "\"unterminated".to_string(),
            "\"a\", *".to_string(),
        ] {
            let mut headers = HeaderMap::new();
            if let Ok(v) = HeaderValue::from_str(&non_matching) {
                headers.insert(header::IF_NONE_MATCH, v);
            }
            assert!(
                !if_none_match_matches(&headers, &etag),
                "unexpected match for {non_matching}"
            );
        }

        for matching in [
            format!("\"a,*,b\", {etag}"),
            format!(", \"a,b\", , W/{etag}, "),
            " * ".to_string(),
        ] {
            let mut headers = HeaderMap::new();
            if let Ok(v) = HeaderValue::from_str(&matching) {
                headers.insert(header::IF_NONE_MATCH, v);
            }
            assert!(if_none_match_matches(&headers, &etag), "expected match for {matching}");
        }

        let mut headers = HeaderMap::new();
        headers.append(header::IF_NONE_MATCH, HeaderValue::from_static("\"a,*,b\""));
        if let Ok(v) = HeaderValue::from_str(&etag) {
            headers.append(header::IF_NONE_MATCH, v);
        }
        assert!(if_none_match_matches(&headers, &etag));
    }

    #[tokio::test]
    async fn without_a_gzip_program_the_plain_file_and_its_304_are_served() -> anyhow::Result<()> {
        let base = crate::test_support::temp_base("ui-no-gzip");
        std::fs::create_dir_all(&*base)?;
        std::fs::write(base.join("app.js"), "a".repeat(4096))?;
        let ui = Arc::new(Ui {
            root: base.to_path_buf(),
            gzip: GzipCache::new("anvil-no-such-gzip", 1024 * 1024),
        });
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));

        let resp = serve(&ui, &Method::GET, "/app.js", &headers).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(header::CONTENT_ENCODING), None);
        let etag = resp.headers().get(header::ETAG).cloned();
        headers.insert(header::IF_NONE_MATCH, etag.ok_or_else(|| anyhow::anyhow!("no ETag"))?);
        let resp = serve(&ui, &Method::GET, "/app.js", &headers).await;
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        Ok(())
    }
}
