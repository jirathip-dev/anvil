use crate::git_http::output_with_input;
use crate::ui::content_etag;
use axum::body::{to_bytes, Body, Bytes, HttpBody};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::process::Command;

const CACHE_LIMIT: usize = 32 * 1024 * 1024;
const ENTRY_OVERHEAD: usize = 256;
const MIN_JSON: u64 = 32 * 1024;

pub(crate) struct GzipCache {
    program: &'static str,
    limit: usize,
    entries: Mutex<Entries>,
}

#[derive(Default)]
struct Entries {
    by_tag: HashMap<String, Option<Bytes>>,
    oldest_first: VecDeque<String>,
    weight: usize,
}

fn weight(gzipped: Option<&Bytes>) -> usize {
    gzipped.map_or(0, Bytes::len).saturating_add(ENTRY_OVERHEAD)
}

impl Entries {
    fn insert(&mut self, tag: &str, gzipped: Option<Bytes>, limit: usize) {
        if self.by_tag.contains_key(tag) {
            return;
        }
        self.weight = self.weight.saturating_add(weight(gzipped.as_ref()));
        self.by_tag.insert(tag.to_string(), gzipped);
        self.oldest_first.push_back(tag.to_string());
        while self.weight > limit {
            let Some(oldest) = self.oldest_first.pop_front() else {
                break;
            };
            if let Some(dropped) = self.by_tag.remove(&oldest) {
                self.weight = self.weight.saturating_sub(weight(dropped.as_ref()));
            }
        }
    }
}

impl Default for GzipCache {
    fn default() -> Self {
        Self::new("gzip", CACHE_LIMIT)
    }
}

impl GzipCache {
    pub(crate) fn new(program: &'static str, limit: usize) -> Self {
        Self {
            program,
            limit,
            entries: Mutex::default(),
        }
    }

    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) async fn compress(&self, tag: &str, plain: &Bytes) -> Option<Bytes> {
        if plain.len().saturating_add(ENTRY_OVERHEAD) > self.limit {
            return None;
        }
        if let Some(known) = self.entries().by_tag.get(tag) {
            return known.clone();
        }
        let mut cmd = Command::new(self.program);
        cmd.args(["-n", "-c"]).env_remove("GZIP");
        let output = output_with_input(cmd, plain.clone()).await.ok()?;
        if !output.status.success() {
            return None;
        }
        let gzipped = Some(Bytes::from(output.stdout)).filter(|gz| gz.len() < plain.len());
        self.entries().insert(tag, gzipped.clone(), self.limit);
        gzipped
    }
}

pub(crate) fn accepted(headers: &HeaderMap) -> bool {
    let (mut gzip, mut any, mut identity) = (None, None, None);
    let values = headers.get_all(header::ACCEPT_ENCODING);
    for item in values.iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')) {
        let mut parts = item.split(';').map(str::trim);
        let coding = parts.next().unwrap_or_default().to_ascii_lowercase();
        let q = parts
            .find_map(|p| p.strip_prefix("q=").or_else(|| p.strip_prefix("Q=")))
            .map_or(1.0, |q| q.parse::<f32>().unwrap_or(0.0));
        match coding.as_str() {
            "gzip" | "x-gzip" => gzip = Some(q),
            "*" => any = Some(q),
            "identity" => identity = Some(q),
            _ => {}
        }
    }
    let gzip = gzip.or(any).unwrap_or(0.0);
    gzip > 0.0 && gzip >= identity.unwrap_or(0.0)
}

pub(crate) fn mark_variant(headers: &mut HeaderMap, gzipped: bool) {
    headers.append(header::VARY, HeaderValue::from_static("accept-encoding"));
    if gzipped {
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
}

pub(crate) async fn compress_json(State(cache): State<Arc<GzipCache>>, req: Request, next: Next) -> Response {
    let accepted = req.method() == Method::GET && accepted(req.headers());
    let mut resp = next.run(req).await;
    let json = HeaderValue::from_static("application/json");
    if resp.status() != StatusCode::OK || resp.headers().get(header::CONTENT_TYPE) != Some(&json) {
        return resp;
    }
    let large = resp.body().size_hint().exact().is_some_and(|len| len >= MIN_JSON);
    if !accepted || !large {
        mark_variant(resp.headers_mut(), false);
        return resp;
    }
    let (mut parts, body) = resp.into_parts();
    let Ok(plain) = to_bytes(body, usize::MAX).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let gzipped = cache.compress(&content_etag(&plain), &plain).await;
    mark_variant(&mut parts.headers, gzipped.is_some());
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(gzipped.unwrap_or(plain)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accepts(values: &[&'static str]) -> bool {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(header::ACCEPT_ENCODING, HeaderValue::from_static(value));
        }
        accepted(&headers)
    }

    #[test]
    fn accept_encoding_is_negotiated_with_weights_and_wildcards() {
        for yes in [
            "gzip",
            "br, gzip",
            "GZIP;q=0.5",
            "gzip ; q=1.0, identity;q=0.5",
            "*",
            "br;q=1, *;q=0.1",
            "x-gzip",
        ] {
            assert!(accepts(&[yes]), "{yes}");
        }
        for no in [
            "",
            "br",
            "identity",
            "gzip;q=0",
            "*, gzip;q=0",
            "*;q=0",
            "gzip;q=junk",
            "gzip;q=0.5, identity",
        ] {
            assert!(!accepts(&[no]), "{no}");
        }
        assert!(!accepts(&[]));
        assert!(accepts(&["br", "gzip"]));
    }

    #[tokio::test]
    async fn a_result_is_reused_and_evicted_oldest_first() {
        let cache = GzipCache::new("gzip", 2 * ENTRY_OVERHEAD + 1200);
        let text = |c: char| Bytes::from(c.to_string().repeat(1000));
        let first = cache.compress("a", &text('a')).await;
        assert!(first.is_some());
        assert_eq!(cache.compress("a", &text('z')).await, first, "cached by tag");

        assert_eq!(cache.compress("noise", &Bytes::from_static(b"x")).await, None);
        assert!(cache.entries().by_tag.contains_key("noise"), "`not smaller` is cached");

        for tag in ["b", "c", "d", "e", "f", "g", "h"] {
            assert!(cache.compress(tag, &text('b')).await.is_some());
        }
        let entries = cache.entries();
        assert!(!entries.by_tag.contains_key("a"));
        assert!(entries.by_tag.contains_key("h"));
        assert_eq!(entries.by_tag.len(), entries.oldest_first.len());
        assert!(entries.weight <= cache.limit);
    }

    #[tokio::test]
    async fn input_over_the_limit_or_a_failing_gzip_yields_nothing() {
        let plain = Bytes::from("a".repeat(1000));
        for cache in [
            GzipCache::new("gzip", 1000),
            GzipCache::new("anvil-no-such-gzip", CACHE_LIMIT),
            GzipCache::new("false", CACHE_LIMIT),
        ] {
            assert_eq!(cache.compress("a", &plain).await, None, "{}", cache.program);
            assert!(cache.entries().by_tag.is_empty());
        }
    }
}
